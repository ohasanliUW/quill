//! Applies the YAML files that declare programs, and the internal accounts each
//! one starts with.
//!
//! The server reads every `*.yaml` or `*.yml` file of the programs directory at
//! startup and reconciles it with what exists: what is missing is created, what
//! is there with the same facts is accepted, and a clash is an error. Nothing
//! is ever deleted or changed, so applying the same files again is a no-op.
//!
//! Everything is read and checked before anything is written, so a typo in the
//! third file does not leave the first two half applied. Reading and checking
//! live in [`quill_programs`], which this crate's build script also runs over
//! the repository's `programs/` directory, so a file that breaks the rules
//! fails `cargo build` before it can fail a deploy.

use std::collections::HashSet;

use anyhow::Context;
pub use quill_programs::{LoadedFile, ProgramFile, load_dir};

use super::{model::ProgramSpec, service::ProgramService};
use crate::accounts::{AccountService, NewAccount};

/// The program a file declares, as the registry holds it.
fn spec_of(file: &ProgramFile) -> ProgramSpec {
    ProgramSpec {
        id: file.program_id.clone(),
        processor: file.processor,
    }
}

/// The accounts a file declares, to open, in file order.
fn accounts_of(file: &ProgramFile) -> Vec<NewAccount> {
    file.internal_accounts
        .iter()
        .cloned()
        .map(NewAccount::from)
        .collect()
}

/// Reconciles the files with the database and the ledger.
pub async fn apply(
    programs: &ProgramService,
    accounts: &AccountService,
    files: &[LoadedFile],
) -> anyhow::Result<()> {
    for LoadedFile { path, file } in files {
        let at = |what: String| format!("{}: {what}", path.display());
        let program = programs
            .register(&spec_of(file))
            .await
            .with_context(|| at(format!("registering program {}", file.program_id)))?;
        // Ledgers exist only from here: the rest of the server reads them and
        // never allocates one.
        for (name, currency) in file.all_ledgers() {
            accounts
                .provision_ledger_with(&program, currency, &name, file.is_paired(&name))
                .await
                .with_context(|| at(format!("allocating the {name} {currency} ledger")))?;
        }
        let mut declared = HashSet::new();
        for (i, account) in accounts_of(file).into_iter().enumerate() {
            if let NewAccount::Fbo { name, .. } | NewAccount::Internal { name, .. } = &account {
                declared.insert(name.clone());
            }
            accounts
                .open_or_replay(&program, account)
                .await
                .with_context(|| at(format!("internal_accounts[{i}]")))?;
        }
        for name in accounts.internal_names(&program).await? {
            if !declared.contains(&name) {
                tracing::warn!(
                    program = %program.id,
                    account = %name,
                    "account exists but is not declared in {}; left alone",
                    path.display()
                );
            }
        }
        tracing::info!(program = %program.id, accounts = declared.len(), "program onboarded");
    }
    Ok(())
}
