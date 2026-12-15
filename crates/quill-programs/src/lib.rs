//! Reads and checks the YAML files that declare programs.
//!
//! Everything here is pure: no database, no ledger. That is what lets the
//! server's build script check every file in `programs/` at compile time, and
//! the server reuse the same code when it starts. The server then applies the
//! files (see `quill_server::programs::onboarding`).
//!
//! A file declares a program, its currencies, the ledgers that are
//! [paired](ProgramFile::paired_ledgers), and the internal accounts it starts
//! with. Customer claims are opened over the API, never declared here.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use quill_sdk::{Currency, DEFAULT_LEDGER, Offset, OpenAccountRequest, Processor, ProgramId};
use serde::Deserialize;

/// One program file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramFile {
    pub program_id: ProgramId,
    pub processor: Processor,
    /// The currencies the program works in. Each gets a ledger of its own when
    /// the program is onboarded, and only these can be used afterwards. The
    /// currencies of `internal_accounts` are always included.
    #[serde(default)]
    pub currencies: Vec<Currency>,
    /// The ledgers that keep their accounts paired with cash. On one, every
    /// account declares an `offset`, and Quill books the cash leg of each
    /// transfer. It is fixed when the ledger is first made.
    #[serde(default)]
    pub paired_ledgers: Vec<String>,
    /// Opened in order, in this program. Customer claims are not declared
    /// here: they are opened over the API.
    #[serde(default)]
    pub internal_accounts: Vec<OpenAccountRequest>,
}

impl ProgramFile {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let file: Self = serde_norway::from_str(text)?;
        file.validate()?;
        Ok(file)
    }

    /// Every currency the program works in: the declared ones and those of its
    /// accounts, each once, in a fixed order.
    pub fn all_currencies(&self) -> Vec<Currency> {
        let mut all: Vec<Currency> = self
            .currencies
            .iter()
            .copied()
            .chain(
                self.internal_accounts
                    .iter()
                    .map(OpenAccountRequest::currency),
            )
            .collect();
        all.sort();
        all.dedup();
        all
    }

    /// Every ledger the program needs, as a name and a currency, each once, in
    /// a fixed order: its `core` ledger in each declared currency, and the
    /// ledger each account names in the account's currency.
    pub fn all_ledgers(&self) -> Vec<(String, Currency)> {
        let mut all: Vec<(String, Currency)> = self
            .currencies
            .iter()
            .map(|c| (DEFAULT_LEDGER.to_owned(), *c))
            .chain(
                self.internal_accounts
                    .iter()
                    .map(|a| (a.ledger_name().to_owned(), a.currency())),
            )
            .collect();
        all.sort();
        all.dedup();
        all
    }

    /// Is the ledger one of the file's paired ones?
    pub fn is_paired(&self, ledger: &str) -> bool {
        self.paired_ledgers.iter().any(|l| l == ledger)
    }

    /// Checks everything a single file can answer: the text of each account,
    /// that names are not repeated, and the rules of paired ledgers. [`Self::parse`]
    /// runs it.
    pub fn validate(&self) -> anyhow::Result<()> {
        let ledgers = self.all_ledgers();
        for paired in &self.paired_ledgers {
            if !ledgers.iter().any(|(name, _)| name == paired) {
                bail!("paired_ledgers: no currency or account is on the {paired:?} ledger");
            }
        }
        let mut names: HashSet<&str> = HashSet::new();
        // The cash accounts declared so far, by ledger and name: an offset
        // can name only one of these.
        let mut cash: HashSet<(&str, &str)> = HashSet::new();
        for (i, account) in self.internal_accounts.iter().enumerate() {
            let at = format!("internal_accounts[{i}]");
            let Some(name) = account.name() else {
                bail!("{at}: customer claims are opened over the API, not declared here");
            };
            account.validate().with_context(|| at.clone())?;
            if !names.insert(name) {
                bail!("{at}: name {name:?} is used twice in this file");
            }
            let ledger = account.ledger_name();
            let paired = self.is_paired(ledger);
            match (account, account.offset()) {
                // An FBO is always cash.
                (OpenAccountRequest::Fbo { .. }, _) if paired => {
                    cash.insert((ledger, name));
                }
                (OpenAccountRequest::Fbo { .. }, _) => {}
                (_, None) if paired => bail!(
                    "{at}: {name:?} is on the paired {ledger:?} ledger and must declare an \
                     offset: a cash account, `none` or `self`"
                ),
                (_, Some(_)) if !paired => bail!(
                    "{at}: {name:?} declares an offset, but the {ledger:?} ledger is not \
                     in paired_ledgers"
                ),
                (_, Some(Offset::Cash)) => {
                    cash.insert((ledger, name));
                }
                (_, Some(Offset::Account(target))) if !cash.contains(&(ledger, target)) => {
                    bail!(
                        "{at}: offset {target:?} of {name:?} must be a cash account \
                         declared earlier on the same ledger: an fbo, or an account \
                         with `offset: self`"
                    );
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// A parsed file and where it came from.
#[derive(Debug)]
pub struct LoadedFile {
    pub path: PathBuf,
    pub file: ProgramFile,
}

/// Reads and checks every YAML file of a directory, in file name order.
pub fn load_dir(dir: &Path) -> anyhow::Result<Vec<LoadedFile>> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("reading programs directory {}", dir.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<_, _>>()
        .with_context(|| format!("reading programs directory {}", dir.display()))?;
    paths.retain(|p| p.is_file() && p.extension().is_some_and(|e| e == "yaml" || e == "yml"));
    paths.sort();

    let mut loaded = Vec::new();
    for path in paths {
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let file = ProgramFile::parse(&text).with_context(|| path.display().to_string())?;
        loaded.push(LoadedFile { path, file });
    }
    check_together(&loaded)?;
    Ok(loaded)
}

/// What no single file can see: two files claiming the same program.
fn check_together(files: &[LoadedFile]) -> anyhow::Result<()> {
    let mut by_id: HashMap<&ProgramId, &Path> = HashMap::new();
    for LoadedFile { path, file } in files {
        if let Some(first) = by_id.insert(&file.program_id, path) {
            bail!(
                "program {} is declared in both {} and {}",
                file.program_id,
                first.display(),
                path.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use quill_sdk::InternalSpec;

    use super::*;

    const GOOD: &str = r#"
program_id: acme-debit
processor: marqeta
internal_accounts:
  - type: fbo
    currency: USD
    name: assets:fbo:usd
    sponsor_bank: Acme Bank
    bank_account_number: "123456"
    account_holder_name: Acme Debit FBO
  - type: revenue
    currency: USD
    name: revenue:interchange:usd
    description: Interchange income
"#;

    fn err(text: &str) -> String {
        format!("{:#}", ProgramFile::parse(text).unwrap_err())
    }

    #[test]
    fn a_complete_file_parses() {
        let file = ProgramFile::parse(GOOD).unwrap();
        assert_eq!(file.program_id.as_str(), "acme-debit");
        assert_eq!(file.processor, Processor::Marqeta);
        let accounts = &file.internal_accounts;
        assert_eq!(accounts.len(), 2);
        assert!(matches!(accounts[0], OpenAccountRequest::Fbo { .. }));
        assert!(matches!(accounts[1], OpenAccountRequest::Revenue(_)));
    }

    #[test]
    fn the_program_account_flag_is_read_per_account() {
        let yaml = GOOD.replace(
            "    description: Interchange income",
            "    description: Interchange income\n    is_program_account: true",
        );
        let accounts = ProgramFile::parse(&yaml).unwrap().internal_accounts;
        assert!(matches!(
            &accounts[1],
            OpenAccountRequest::Revenue(InternalSpec {
                is_program_account: true,
                ..
            })
        ));
        // Left out, an internal account is only a book of ours.
        let defaulted = ProgramFile::parse(GOOD).unwrap().internal_accounts;
        assert!(matches!(
            &defaulted[1],
            OpenAccountRequest::Revenue(InternalSpec {
                is_program_account: false,
                ..
            })
        ));
        // An FBO is always a program account and takes no such field.
        let fbo = GOOD.replace(
            "    sponsor_bank:",
            "    is_program_account: true\n    sponsor_bank:",
        );
        assert!(err(&fbo).contains("is_program_account"));
    }

    /// Every file of the repository's `programs/` is valid and none clashes.
    /// The server's build script runs the same check, so this is the same
    /// guarantee at test time, plus a check that nothing was skipped.
    #[test]
    fn the_shipped_programs_are_valid_and_do_not_clash() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../programs");
        let loaded = load_dir(&dir).unwrap();
        let on_disk = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.path()
                    .extension()
                    .is_some_and(|x| x == "yaml" || x == "yml")
            })
            .count();
        assert!(on_disk > 0, "no program files in {}", dir.display());
        assert_eq!(loaded.len(), on_disk);
    }

    #[test]
    fn the_account_list_may_be_empty_or_absent() {
        let head = "program_id: p\nprocessor: direct\n";
        assert!(
            ProgramFile::parse(head)
                .unwrap()
                .internal_accounts
                .is_empty()
        );
        let empty = format!("{head}internal_accounts: []\n");
        assert!(
            ProgramFile::parse(&empty)
                .unwrap()
                .internal_accounts
                .is_empty()
        );
    }

    #[test]
    fn typos_and_unknown_fields_are_errors() {
        assert!(err(&GOOD.replace("processor:", "procesor:")).contains("procesor"));
        // The bank and partner ids are gone; a file that still has them is refused.
        assert!(err(&GOOD.replace("processor:", "bank_id: 1\nprocessor:")).contains("bank_id"));
        assert!(err(&GOOD.replace("description:", "descripton:")).contains("descripton"));
        assert!(err(&format!("{GOOD}extra: 1\n")).contains("extra"));
        assert!(err(&GOOD.replace("marqeta", "visa")).contains("visa"));
        // A typo of `paired_ledgers` must not quietly leave a ledger unpaired.
        assert!(err(&format!("{GOOD}paired_ledger: [core]\n")).contains("paired_ledger"));
    }

    #[test]
    fn the_program_id_must_be_a_url_safe_name() {
        assert!(err(&GOOD.replace("acme-debit", "Acme Debit")).contains("program id"));
    }

    #[test]
    fn a_program_works_in_the_currencies_it_declares_and_those_of_its_accounts() {
        use Currency::{Eur, Gbp, Usd};
        // The accounts are all USD.
        assert_eq!(ProgramFile::parse(GOOD).unwrap().all_currencies(), [Usd]);
        let more = GOOD.replace(
            "processor: marqeta\n",
            "processor: marqeta\ncurrencies: [GBP, EUR, USD]\n",
        );
        assert_eq!(
            ProgramFile::parse(&more).unwrap().all_currencies(),
            [Usd, Eur, Gbp]
        );
        assert!(
            err(&GOOD.replace(
                "processor: marqeta\n",
                "processor: marqeta\ncurrencies: [XXX]\n"
            ))
            .contains("XXX")
        );
    }

    #[test]
    fn claims_and_control_accounts_cannot_be_declared() {
        let claim = format!(
            "{GOOD}  - type: customer_claim\n    currency: USD\n    account_number: A-1\n    \
             external_ref: c1\n    custodial_account_id: 00000000-0000-0000-0000-000000000001\n"
        );
        assert!(err(&claim).contains("internal_accounts[2]"));
        assert!(err(&claim).contains("opened over the API"));
        let control = format!("{GOOD}  - type: control\n    currency: USD\n    name: c\n");
        assert!(err(&control).contains("control"));
    }

    #[test]
    fn each_entry_is_validated_and_named_in_the_error() {
        let blank = GOOD.replace("name: revenue:interchange:usd", "name: \"  \"");
        let e = err(&blank);
        assert!(
            e.contains("internal_accounts[1]") && e.contains("name"),
            "{e}"
        );
        let twice = GOOD.replace("revenue:interchange:usd", "assets:fbo:usd");
        assert!(err(&twice).contains("used twice"));
    }

    /// GOOD plus an account on a ledger of its own.
    fn with_bank(ledger: &str) -> String {
        format!(
            "{GOOD}  - type: settlement\n    currency: USD\n    name: bank:settlement:usd\n    \
             ledger: {ledger}\n"
        )
    }

    #[test]
    fn an_account_names_the_ledger_it_lives_on() {
        let file = ProgramFile::parse(&with_bank("bank")).unwrap();
        assert_eq!(
            file.all_ledgers(),
            [
                ("bank".to_owned(), Currency::Usd),
                ("core".to_owned(), Currency::Usd)
            ]
        );
        let accounts = &file.internal_accounts;
        assert_eq!(accounts[0].ledger_name(), "core");
        assert_eq!(accounts[1].ledger_name(), "core");
        assert_eq!(accounts[2].ledger_name(), "bank");
        // Left out, an account is on core.
        assert_eq!(
            ProgramFile::parse(GOOD).unwrap().all_ledgers(),
            [("core".to_owned(), Currency::Usd)]
        );
    }

    #[test]
    fn an_fbo_can_live_on_a_ledger_of_its_own() {
        let yaml = GOOD.replace(
            "    account_holder_name: Acme Debit FBO\n",
            "    account_holder_name: Acme Debit FBO\n    ledger: bank\n",
        );
        let accounts = ProgramFile::parse(&yaml).unwrap().internal_accounts;
        assert_eq!(accounts[0].ledger_name(), "bank");
        assert_eq!(accounts[1].ledger_name(), "core");
    }

    #[test]
    fn a_core_ledger_exists_for_each_declared_currency() {
        use Currency::{Eur, Usd};
        let declared = GOOD.replace(
            "processor: marqeta\n",
            "processor: marqeta\ncurrencies: [EUR]\n",
        );
        assert_eq!(
            ProgramFile::parse(&declared).unwrap().all_ledgers(),
            [("core".to_owned(), Usd), ("core".to_owned(), Eur)]
        );
    }

    #[test]
    fn ledger_names_are_checked() {
        for bad in ["Bank", "ba nk", "-x", "", &"x".repeat(33)] {
            let yaml = with_bank(&format!("{bad:?}"));
            assert!(err(&yaml).contains("ledger"), "{bad:?}: {}", err(&yaml));
        }
    }

    #[test]
    fn mirrors_are_no_longer_a_thing() {
        let yaml = GOOD.replace(
            "    description: Interchange income",
            "    description: Interchange income\n    mirror: x",
        );
        assert!(err(&yaml).contains("mirror"));
    }

    fn loaded(path: &str, text: &str) -> LoadedFile {
        LoadedFile {
            path: path.into(),
            file: ProgramFile::parse(text).unwrap(),
        }
    }

    #[test]
    fn files_may_not_share_a_program() {
        let a = loaded("a.yaml", GOOD);
        let same_program = loaded("b.yaml", GOOD);
        let e = check_together(&[a, same_program]).unwrap_err().to_string();
        assert!(
            e.contains("acme-debit") && e.contains("a.yaml") && e.contains("b.yaml"),
            "{e}"
        );

        let a = loaded("a.yaml", GOOD);
        let other = loaded("b.yaml", &GOOD.replace("acme-debit", "acme-credit"));
        assert!(check_together(&[a, other]).is_ok());
    }

    const PAIRED: &str = r#"
program_id: p
processor: direct
paired_ledgers: [core]
internal_accounts:
  - type: fbo
    currency: USD
    name: liabilities:fbo:usd
    sponsor_bank: Bank
    bank_account_number: "1"
    account_holder_name: Holder
  - type: liability
    currency: USD
    name: liabilities:settlement:usd
    offset: self
  - type: liability
    currency: USD
    name: liabilities:activity:usd
    offset: liabilities:settlement:usd
  - type: equity
    currency: USD
    name: equity:opening:usd
    offset: none
"#;

    #[test]
    fn a_paired_ledger_needs_every_offset_to_name_cash_declared_before_it() {
        assert!(ProgramFile::parse(PAIRED).is_ok());
        // Left out.
        let e = err(&PAIRED.replace("    offset: none\n", ""));
        assert!(e.contains("must declare an offset"), "{e}");
        // Declared after the account that names it.
        let reordered = PAIRED.replace(
            "offset: liabilities:settlement:usd",
            "offset: liabilities:late:usd",
        ) + "  - type: liability\n    currency: USD\n    name: liabilities:late:usd\n    offset: self\n";
        assert!(err(&reordered).contains("declared earlier"));
        // An account that is not cash.
        let e = err(&PAIRED.replace(
            "offset: liabilities:settlement:usd",
            "offset: equity:opening:usd",
        ));
        assert!(e.contains("declared earlier"), "{e}");
        // An offset on a ledger that is not paired.
        let e = err(&PAIRED.replace("paired_ledgers: [core]\n", ""));
        assert!(e.contains("not in paired_ledgers"), "{e}");
        // A paired ledger nothing is on.
        let e = err(&PAIRED.replace("[core]", "[nowhere]"));
        assert!(e.contains("nowhere"), "{e}");
    }

    #[test]
    fn an_offset_is_an_account_name_none_or_self() {
        let accounts = ProgramFile::parse(PAIRED).unwrap().internal_accounts;
        let offsets: Vec<_> = accounts
            .iter()
            .filter_map(|a| a.offset().cloned())
            .collect();
        assert_eq!(
            offsets,
            [
                Offset::Cash,
                Offset::Account("liabilities:settlement:usd".into()),
                Offset::Neutral
            ]
        );
    }

    #[test]
    fn only_yaml_files_are_read_in_name_order() {
        let dir = std::env::temp_dir().join(format!("quill-programs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let program = |id: &str| format!("program_id: {id}\nprocessor: direct\n");
        for (name, text) in [
            ("b.yml", program("bravo")),
            ("a.yaml", program("alpha")),
            ("notes.txt", "not yaml: [".into()),
            ("c.yaml.bak", "not yaml: [".into()),
        ] {
            fs::write(dir.join(name), text).unwrap();
        }
        let loaded = load_dir(&dir).unwrap();
        let ids: Vec<_> = loaded.iter().map(|f| f.file.program_id.as_str()).collect();
        assert_eq!(ids, ["alpha", "bravo"]);
        assert!(load_dir(&dir.join("missing")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
