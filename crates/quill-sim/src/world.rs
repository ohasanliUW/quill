//! The simulated business: users, their accounts, and the money flows, each
//! one a batch of transfers posted to quill-server.
//!
//! Double entry throughout. A transfer debits one account and credits another;
//! assets and expenses grow with debits, liabilities with credits. The comment
//! on each flow says what moves.

use std::collections::{HashMap, VecDeque};

use anyhow::{Context, Result, anyhow, bail};
use quill_sdk::{
    AccountDetails, AccountId, Amount, Balance, Currency, OpenAccountRequest, OutcomeStatus,
    TransferId, TransferSpec, TransferView, UserData128,
};
use tokio::sync::Mutex;

use crate::{client::Quill, codes::Code};

/// The ledger of the program's own books, and the one that holds what the bank
/// and the network report.
const CORE: &str = "core";
const EXTERNAL: &str = "external";

/// The users, created when the simulator starts.
const USERS: [(&str, &str); 3] = [("alice", "Alice"), ("bob", "Bob"), ("carol", "Carol")];

/// Journal entries kept for display.
const JOURNAL: usize = 60;

/// The program's internal accounts the flows touch.
#[derive(Debug, Clone, Copy)]
pub struct Books {
    pub fbo: AccountId,
    /// In-flight settlement with the processor.
    pub settlement: AccountId,
    pub network_payable: AccountId,
    /// Loan proceeds owed to us by the loan platform.
    pub funding: AccountId,
    pub origination: AccountId,
    /// Provisional credits for disputed transactions.
    pub adjustment: AccountId,
    pub ach: AccountId,
    pub external_settlement: AccountId,
    pub external_bank: AccountId,
    pub external_network: AccountId,
}

impl Books {
    fn resolve(by_name: &HashMap<String, AccountId>) -> Result<Self> {
        let get = |name: &str| {
            by_name.get(name).copied().ok_or_else(|| {
                anyhow!(
                    "the program has no account {name}; restart quill-server so that it applies programs/bnpl-debit.yaml"
                )
            })
        };
        Ok(Self {
            fbo: get("assets:fbo:usd")?,
            settlement: get("assets:settlement:marqeta:usd")?,
            network_payable: get("liabilities:network-payable:usd")?,
            funding: get("assets:funding:usd")?,
            origination: get("liabilities:loan-origination:usd")?,
            adjustment: get("assets:adjustment:usd")?,
            ach: get("assets:ach-originations:usd")?,
            external_settlement: get("external:settlement:marqeta:usd")?,
            external_bank: get("external:bank:usd")?,
            external_network: get("external:network-activity:usd")?,
        })
    }

    /// Every account, with the label the pages show.
    pub fn labelled(&self) -> [(AccountId, &'static str); 10] {
        [
            (self.fbo, "FBO deposit"),
            (self.ach, "ACH Originations"),
            (self.settlement, "Settlement (processor)"),
            (self.funding, "Funding"),
            (self.origination, "Loan origination"),
            (self.adjustment, "Adjustment"),
            (self.network_payable, "Network payable"),
            (self.external_settlement, "External settlement"),
            (self.external_bank, "External bank"),
            (self.external_network, "External network activity"),
        ]
    }
}

#[derive(Debug, Clone)]
pub struct User {
    pub name: &'static str,
    pub external_ref: String,
    pub deposit: AccountId,
}

#[derive(Debug, Clone)]
pub struct Loan {
    pub number: String,
    pub user: usize,
    pub claim: AccountId,
    /// The amount the loan was taken for. Unknown for a loan found at startup.
    pub principal: Option<u128>,
}

#[derive(Debug, Clone)]
pub struct Ach {
    pub n: u32,
    pub user: usize,
    pub amount: u128,
    pub settled: bool,
}

#[derive(Debug, Clone)]
pub struct Purchase {
    pub n: u32,
    /// The authorization token: the id of the first hold and the reference of
    /// every transfer of this purchase.
    pub auth: TransferId,
    pub user: usize,
    pub claim: AccountId,
    pub merchant: String,
    pub amount: u128,
    pub cleared: u128,
    pub reversed: bool,
    pub refunded: u128,
    pub disputed: u128,
    pub charged_back: u128,
}

impl Purchase {
    pub fn remaining(&self) -> u128 {
        if self.reversed {
            0
        } else {
            self.amount - self.cleared
        }
    }
}

/// A line of the settlement file the network and the bank will send, not yet
/// posted to the external ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileLine {
    Sale(u128),
    Refund(u128),
    Chargeback(u128),
    /// The net cash settled: positive when we paid the network.
    Settlement(i128),
}

impl FileLine {
    pub fn describe(self) -> String {
        match self {
            Self::Sale(a) => format!("sale cleared {}", money(a)),
            Self::Refund(a) => format!("refund {}", money(a)),
            Self::Chargeback(a) => format!("chargeback won {}", money(a)),
            Self::Settlement(a) if a >= 0 => format!("settlement paid {}", money(a.unsigned_abs())),
            Self::Settlement(a) => format!("settlement received {}", money(a.unsigned_abs())),
        }
    }
}

/// One transfer of a posting, as shown.
#[derive(Debug, Clone)]
pub struct Row {
    pub ledger: &'static str,
    pub kind: &'static str,
    pub code: Code,
    pub debit: String,
    pub credit: String,
    pub amount: u128,
    pub outcome: String,
    pub ok: bool,
}

/// What one action did.
#[derive(Debug, Clone)]
pub struct Entry {
    pub n: u32,
    pub title: String,
    pub ok: bool,
    pub message: Option<String>,
    pub rows: Vec<Row>,
}

#[derive(Default)]
struct State {
    seq: u32,
    names: HashMap<AccountId, String>,
    loans: Vec<Loan>,
    purchases: Vec<Purchase>,
    aches: Vec<Ach>,
    file: Vec<FileLine>,
    journal: VecDeque<Entry>,
}

/// One transfer to make, with what the journal shows about it.
pub(crate) struct Leg {
    pub(crate) spec: TransferSpec,
    pub(crate) kind: &'static str,
    pub(crate) code: Code,
    pub(crate) debit: AccountId,
    pub(crate) credit: AccountId,
    pub(crate) amount: u128,
}

impl Leg {
    /// Moves money at once.
    pub(crate) fn single(
        code: Code,
        debit: AccountId,
        credit: AccountId,
        amount: u128,
        reference: u128,
    ) -> Self {
        Self {
            spec: TransferSpec::Single {
                id: TransferId::generate(),
                linked: false,
                debit,
                credit,
                amount: Amount::new(amount),
                code: code.number(),
                user_data_128: UserData128::new(reference),
                user_data_64: Default::default(),
                user_data_32: 0,
                balancing: None,
            },
            kind: "single",
            code,
            debit,
            credit,
            amount,
        }
    }

    /// Holds money for a card authorization. It is out of `available` and not
    /// yet out of the balance.
    fn hold(id: TransferId, debit: AccountId, credit: AccountId, amount: u128) -> Self {
        Self {
            spec: TransferSpec::Pending {
                id,
                linked: false,
                debit,
                credit,
                amount: Amount::new(amount),
                code: Code::CardSale.number(),
                user_data_128: UserData128::new(id.get()),
                user_data_64: Default::default(),
                user_data_32: 0,
                timeout_secs: 0,
                balancing: None,
            },
            kind: "hold",
            code: Code::CardSale,
            debit,
            credit,
            amount,
        }
    }

    /// Settles part or all of a hold. What is left stays held under a new id.
    fn clear(
        hold: &TransferView,
        amount: u128,
        finalize: bool,
        shown: (AccountId, AccountId),
    ) -> Self {
        Self {
            spec: TransferSpec::Post {
                id: TransferId::generate(),
                linked: false,
                pending_id: hold.id,
                amount: Some(Amount::new(amount)),
                user_data_128: Default::default(),
                user_data_64: Default::default(),
                user_data_32: 0,
                finalize,
                next_id: (!finalize).then(TransferId::generate),
                timeout_secs: (!finalize).then_some(0),
            },
            kind: "clearing",
            code: Code::CardSale,
            debit: shown.0,
            credit: shown.1,
            amount,
        }
    }

    fn release(hold: &TransferView, shown: (AccountId, AccountId)) -> Self {
        Self {
            spec: TransferSpec::Void {
                id: TransferId::generate(),
                linked: false,
                pending_id: hold.id,
                user_data_128: Default::default(),
                user_data_64: Default::default(),
                user_data_32: 0,
            },
            kind: "release",
            code: Code::CardSale,
            debit: shown.0,
            credit: shown.1,
            amount: hold.amount.get(),
        }
    }
}

pub(crate) fn link(spec: &mut TransferSpec) {
    match spec {
        TransferSpec::Single { linked, .. }
        | TransferSpec::Pending { linked, .. }
        | TransferSpec::Post { linked, .. }
        | TransferSpec::Replace { linked, .. }
        | TransferSpec::Void { linked, .. } => *linked = true,
    }
}

/// A snapshot of everything a page shows.
pub struct Snapshot {
    pub users: Vec<User>,
    pub loans: Vec<Loan>,
    pub purchases: Vec<Purchase>,
    pub aches: Vec<Ach>,
    pub file: Vec<FileLine>,
    pub journal: Vec<Entry>,
    pub books: Books,
    pub names: HashMap<AccountId, String>,
    pub balances: HashMap<AccountId, Balance>,
}

impl Snapshot {
    pub fn name(&self, id: AccountId) -> String {
        self.names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| id.to_string())
    }

    /// The signed posted balance, or zero for an account that cannot be read.
    pub fn balance(&self, id: AccountId) -> i128 {
        self.balances.get(&id).map_or(0, |b| b.balance.get())
    }

    pub fn available(&self, id: AccountId) -> i128 {
        self.balances.get(&id).map_or(0, |b| b.available.get())
    }

    pub fn user_loans(&self, user: usize) -> impl Iterator<Item = &Loan> {
        self.loans.iter().filter(move |l| l.user == user)
    }

    /// Assets less liabilities over the core ledger. Zero when every transfer
    /// has been a balanced entry, as the ledger guarantees.
    pub fn books_check(&self) -> (i128, i128) {
        let b = &self.books;
        let assets: i128 = [b.fbo, b.ach, b.settlement, b.funding, b.adjustment]
            .iter()
            .map(|a| self.balance(*a))
            .sum();
        let claims: i128 = self
            .users
            .iter()
            .map(|u| self.balance(u.deposit))
            .chain(self.loans.iter().map(|l| self.balance(l.claim)))
            .sum();
        let liabilities = claims + self.balance(b.origination) + self.balance(b.network_payable);
        (assets, liabilities)
    }
}

pub struct Sim {
    q: Quill,
    books: Books,
    users: Vec<User>,
    state: Mutex<State>,
}

impl Sim {
    /// Reads the program's accounts, and opens a deposit claim for each user
    /// that has none. Safe to run again.
    pub async fn start(q: Quill) -> Result<Self> {
        q.ping().await?;
        let internal = q.accounts(&[]).await?;
        let mut by_name = HashMap::new();
        for a in &internal {
            if let AccountDetails::Internal(d) = &a.details {
                by_name.insert(d.name.clone(), a.id);
            }
        }
        let books = Books::resolve(&by_name)?;

        let mut state = State::default();
        for (id, label) in books.labelled() {
            state.names.insert(id, label.to_owned());
        }
        let mut users = Vec::new();
        for (i, (key, name)) in USERS.iter().enumerate() {
            let external_ref = format!("user_{key}");
            let deposit = q
                .open(&OpenAccountRequest::CustomerClaim {
                    currency: Currency::Usd,
                    account_number: format!("DEP-{}", key.to_uppercase()),
                    external_ref: external_ref.clone(),
                    custodial_account_id: books.fbo,
                })
                .await
                .with_context(|| format!("opening {name}'s deposit claim"))?;
            state.names.insert(deposit.id, format!("{name} · deposit"));
            // Loans taken before a restart are still the user's.
            for claim in q
                .accounts(&[("external_ref", &external_ref), ("type", "customer_claim")])
                .await?
            {
                if let AccountDetails::Customer(c) = &claim.details
                    && c.account_number.starts_with("LN-")
                {
                    state
                        .names
                        .insert(claim.id, format!("{name} · {}", c.account_number));
                    state.loans.push(Loan {
                        number: c.account_number.clone(),
                        user: i,
                        claim: claim.id,
                        principal: None,
                    });
                }
            }
            users.push(User {
                name,
                external_ref,
                deposit: deposit.id,
            });
        }
        state.loans.sort_by(|a, b| a.number.cmp(&b.number));
        state.seq = u32::try_from(state.loans.len()).unwrap_or(0);
        Ok(Self {
            q,
            books,
            users,
            state: Mutex::new(state),
        })
    }

    pub async fn snapshot(&self) -> Snapshot {
        let st = self.state.lock().await;
        let mut balances = HashMap::new();
        let ids: Vec<AccountId> = st.names.keys().copied().collect();
        for id in ids {
            if let Ok(b) = self.q.balance(id).await {
                balances.insert(id, b);
            }
        }
        Snapshot {
            users: self.users.clone(),
            loans: st.loans.clone(),
            purchases: st.purchases.clone(),
            aches: st.aches.clone(),
            file: st.file.clone(),
            journal: st.journal.iter().cloned().collect(),
            books: self.books,
            names: st.names.clone(),
            balances,
        }
    }

    /// Runs an action under the lock and records what it did, or why it could
    /// not.
    async fn act<F>(&self, title: &str, run: F)
    where
        F: AsyncFnOnce(&Self, &mut State) -> Result<Entry>,
    {
        let mut st = self.state.lock().await;
        st.seq += 1;
        let n = st.seq;
        let entry = match run(self, &mut st).await {
            Ok(mut entry) => {
                entry.n = n;
                entry
            }
            Err(e) => Entry {
                n,
                title: title.to_owned(),
                ok: false,
                message: Some(format!("{e:#}")),
                rows: Vec::new(),
            },
        };
        st.journal.push_front(entry);
        st.journal.truncate(JOURNAL);
    }

    /// Records an action that could not even be asked of the ledger, such as
    /// one with an amount that is not money.
    pub async fn reject(&self, title: &str, message: String) {
        self.act(title, async |_, _| Err(anyhow!(message))).await;
    }

    /// Posts the legs as one chain: all of them or none. Returns what the
    /// ledger said about each.
    async fn post(
        &self,
        st: &State,
        ledger: &'static str,
        title: String,
        legs: Vec<Leg>,
    ) -> Result<Entry> {
        post_chain(&self.q, &st.names, ledger, title, legs).await
    }

    fn user(&self, i: usize) -> Result<&User> {
        self.users.get(i).ok_or_else(|| anyhow!("no such user"))
    }

    // ------------------------------------------------------------ deposits --

    /// An ACH deposit. The customer is credited at once, against ACH
    /// Originations (an asset: cash the bank has yet to deliver).
    ///
    /// Debit ACH Originations, credit the customer's deposit claim.
    pub async fn ach_deposit(&self, user: usize, amount: u128) {
        self.act("ACH deposit", async |s, st| {
            let u = s.user(user)?;
            let n = u32::try_from(st.aches.len() + 1).unwrap_or(u32::MAX);
            let reference = TransferId::generate().get();
            let legs = vec![Leg::single(
                Code::Ach,
                s.books.ach,
                u.deposit,
                amount,
                reference,
            )];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!("ACH deposit #{n}: {} deposits {}", u.name, money(amount)),
                    legs,
                )
                .await?;
            if entry.ok {
                st.aches.push(Ach {
                    n,
                    user,
                    amount,
                    settled: false,
                });
            }
            Ok(entry)
        })
        .await
    }

    /// The bank settles the ACH: the cash reaches the FBO deposit.
    ///
    /// Debit FBO, credit ACH Originations.
    pub async fn ach_settle(&self, n: u32) {
        self.act("ACH settles", async |s, st| {
            let ach = st
                .aches
                .iter()
                .find(|a| a.n == n && !a.settled)
                .cloned()
                .ok_or_else(|| anyhow!("that ACH is not waiting to settle"))?;
            let legs = vec![Leg::single(
                Code::Ach,
                s.books.fbo,
                s.books.ach,
                ach.amount,
                TransferId::generate().get(),
            )];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!("ACH #{n} settles at the bank: {}", money(ach.amount)),
                    legs,
                )
                .await?;
            if entry.ok
                && let Some(a) = st.aches.iter_mut().find(|a| a.n == n)
            {
                a.settled = true;
            }
            Ok(entry)
        })
        .await
    }

    // --------------------------------------------------------------- cards --

    /// A card swipe: the authorization holds the amount on the claim that
    /// funds it. The hold lowers `available` and leaves the balance alone.
    ///
    /// Hold: debit the claim, credit Settlement. Nothing posts until it clears.
    pub async fn swipe(&self, claim: AccountId, merchant: String, amount: u128) {
        self.act("Card swipe", async |s, st| {
            let user = s
                .users
                .iter()
                .position(|u| u.deposit == claim)
                .or_else(|| st.loans.iter().find(|l| l.claim == claim).map(|l| l.user))
                .ok_or_else(|| anyhow!("that is not a customer's claim"))?;
            let auth = TransferId::generate();
            let n = u32::try_from(st.purchases.len() + 1).unwrap_or(u32::MAX);
            let merchant = if merchant.trim().is_empty() {
                "Coffee Shop".to_owned()
            } else {
                merchant.trim().chars().take(40).collect()
            };
            let legs = vec![Leg::hold(auth, claim, s.books.settlement, amount)];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Swipe #{n}: {} at {merchant} for {}",
                        s.users[user].name,
                        money(amount)
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                st.purchases.push(Purchase {
                    n,
                    auth,
                    user,
                    claim,
                    merchant,
                    amount,
                    cleared: 0,
                    reversed: false,
                    refunded: 0,
                    disputed: 0,
                    charged_back: 0,
                });
            } else if let Some(m) = &entry.message {
                // A decline is a normal answer to a swipe.
                return Ok(Entry {
                    message: Some(format!("Declined. {m}")),
                    ..entry
                });
            }
            Ok(entry)
        })
        .await
    }

    fn purchase(st: &State, n: u32) -> Result<Purchase> {
        st.purchases
            .iter()
            .find(|p| p.n == n)
            .cloned()
            .ok_or_else(|| anyhow!("no such purchase"))
    }

    /// The merchant clears the purchase, in whole or in part. The cleared
    /// amount posts; what is left stays held under a new id.
    ///
    /// Post: debit the claim, credit Settlement, for the cleared amount.
    pub async fn clear(&self, n: u32, amount: u128) {
        self.act("Clearing", async |s, st| {
            let p = Self::purchase(st, n)?;
            if amount == 0 || amount > p.remaining() {
                bail!(
                    "a clearing must be between $0.01 and the {} still held",
                    money(p.remaining())
                );
            }
            let hold =
                s.q.open_hold(CORE, UserData128::new(p.auth.get()))
                    .await?
                    .ok_or_else(|| anyhow!("this purchase has no open hold"))?;
            let finalize = amount == p.remaining();
            let legs = vec![Leg::clear(
                &hold,
                amount,
                finalize,
                (p.claim, s.books.settlement),
            )];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!("Purchase #{n} clears {}", money(amount)),
                    legs,
                )
                .await?;
            if entry.ok {
                if let Some(x) = st.purchases.iter_mut().find(|x| x.n == n) {
                    x.cleared += amount;
                }
                st.file.push(FileLine::Sale(amount));
            }
            Ok(entry)
        })
        .await
    }

    /// The authorization is reversed: whatever is still held is released.
    pub async fn reverse(&self, n: u32) {
        self.act("Reversal", async |s, st| {
            let p = Self::purchase(st, n)?;
            let hold =
                s.q.open_hold(CORE, UserData128::new(p.auth.get()))
                    .await?
                    .ok_or_else(|| anyhow!("this purchase has no open hold"))?;
            let legs = vec![Leg::release(&hold, (p.claim, s.books.settlement))];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!("Purchase #{n} reversed: {} released", money(p.remaining())),
                    legs,
                )
                .await?;
            if entry.ok
                && let Some(x) = st.purchases.iter_mut().find(|x| x.n == n)
            {
                x.reversed = true;
            }
            Ok(entry)
        })
        .await
    }

    /// The merchant refunds a cleared purchase. The network owes us.
    ///
    /// Debit Settlement, credit the claim.
    pub async fn refund(&self, n: u32, amount: u128) {
        self.act("Card refund", async |s, st| {
            let p = Self::purchase(st, n)?;
            if amount == 0 || amount > p.cleared - p.refunded {
                bail!(
                    "a refund must be between $0.01 and the {} cleared and not yet refunded",
                    money(p.cleared - p.refunded)
                );
            }
            let legs = vec![Leg::single(
                Code::CardRefund,
                s.books.settlement,
                p.claim,
                amount,
                p.auth.get(),
            )];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!("Purchase #{n} refunded {}", money(amount)),
                    legs,
                )
                .await?;
            if entry.ok {
                if let Some(x) = st.purchases.iter_mut().find(|x| x.n == n) {
                    x.refunded += amount;
                }
                st.file.push(FileLine::Refund(amount));
            }
            Ok(entry)
        })
        .await
    }

    /// The customer disputes a charge and is credited provisionally, before
    /// the network has decided.
    ///
    /// Debit Adjustment (an asset: owed back to us), credit the claim.
    pub async fn dispute(&self, n: u32, amount: u128) {
        self.act("Dispute", async |s, st| {
            let p = Self::purchase(st, n)?;
            if amount == 0 || amount > p.cleared - p.disputed {
                bail!(
                    "a dispute must be between $0.01 and the {} cleared and not yet disputed",
                    money(p.cleared - p.disputed)
                );
            }
            let legs = vec![Leg::single(
                Code::CardChargeback,
                s.books.adjustment,
                p.claim,
                amount,
                p.auth.get(),
            )];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Purchase #{n} disputed: provisional credit {}",
                        money(amount)
                    ),
                    legs,
                )
                .await?;
            if entry.ok
                && let Some(x) = st.purchases.iter_mut().find(|x| x.n == n)
            {
                x.disputed += amount;
            }
            Ok(entry)
        })
        .await
    }

    /// The network rules for the customer and returns the money.
    ///
    /// Debit Settlement, credit Adjustment: the provisional credit is
    /// recovered, and Adjustment is back to zero.
    pub async fn chargeback(&self, n: u32) {
        self.act("Chargeback", async |s, st| {
            let p = Self::purchase(st, n)?;
            let amount = p.disputed - p.charged_back;
            if amount == 0 {
                bail!("this purchase has no provisional credit to recover");
            }
            let legs = vec![Leg::single(
                Code::CardChargeback,
                s.books.settlement,
                s.books.adjustment,
                amount,
                p.auth.get(),
            )];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Purchase #{n} chargeback settles: {} recovered",
                        money(amount)
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                if let Some(x) = st.purchases.iter_mut().find(|x| x.n == n) {
                    x.charged_back += amount;
                }
                st.file.push(FileLine::Chargeback(amount));
            }
            Ok(entry)
        })
        .await
    }

    // ---------------------------------------------------------- settlement --

    /// The net of what the network and we owe each other is settled in cash
    /// through the FBO deposit. Settlement goes back to zero.
    ///
    /// Owing the network: debit Settlement, credit FBO. Owed by the network:
    /// the other way round.
    pub async fn network_settlement(&self) {
        self.act("Network settlement", async |s, st| {
            let net = s.q.balance(s.books.settlement).await?.balance.get();
            if net == 0 {
                bail!("Settlement is at zero: there is nothing to settle");
            }
            let owed = net.unsigned_abs();
            let leg = if net < 0 {
                Leg::single(
                    Code::CardSale,
                    s.books.settlement,
                    s.books.fbo,
                    owed,
                    TransferId::generate().get(),
                )
            } else {
                Leg::single(
                    Code::CardSale,
                    s.books.fbo,
                    s.books.settlement,
                    owed,
                    TransferId::generate().get(),
                )
            };
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Network settlement: {} {}",
                        if net < 0 { "we pay" } else { "we receive" },
                        money(owed)
                    ),
                    vec![leg],
                )
                .await?;
            if entry.ok {
                st.file.push(FileLine::Settlement(-net));
            }
            Ok(entry)
        })
        .await
    }

    /// The bank's and the network's settlement file arrives and is posted to
    /// the external ledger, line by line. None of it touches the core ledger.
    ///
    /// Sale: debit Network activity, credit External settlement. Refund and
    /// chargeback: the other way round. Cash settled: External settlement
    /// against External bank.
    pub async fn receive_file(&self) {
        self.act("Settlement file", async |s, st| {
            if st.file.is_empty() {
                bail!("no settlement file is waiting");
            }
            let b = &s.books;
            let reference = TransferId::generate().get();
            let legs: Vec<Leg> = st
                .file
                .iter()
                .map(|line| match *line {
                    FileLine::Sale(a) => Leg::single(
                        Code::CardSale,
                        b.external_network,
                        b.external_settlement,
                        a,
                        reference,
                    ),
                    FileLine::Refund(a) => Leg::single(
                        Code::CardRefund,
                        b.external_settlement,
                        b.external_network,
                        a,
                        reference,
                    ),
                    FileLine::Chargeback(a) => Leg::single(
                        Code::CardChargeback,
                        b.external_settlement,
                        b.external_network,
                        a,
                        reference,
                    ),
                    FileLine::Settlement(a) if a >= 0 => Leg::single(
                        Code::CardSale,
                        b.external_settlement,
                        b.external_bank,
                        a.unsigned_abs(),
                        reference,
                    ),
                    FileLine::Settlement(a) => Leg::single(
                        Code::CardSale,
                        b.external_bank,
                        b.external_settlement,
                        a.unsigned_abs(),
                        reference,
                    ),
                })
                .collect();
            let count = legs.len();
            let entry = s
                .post(
                    st,
                    EXTERNAL,
                    format!(
                        "Settlement file received: {count} line(s) posted to the external ledger"
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                st.file.clear();
            }
            Ok(entry)
        })
        .await
    }

    // --------------------------------------------------------------- loans --

    /// Moves a loan's proceeds into (positive) or out of (negative) its claim,
    /// by way of Funding and Loan origination, as one chain.
    ///
    /// In: debit Funding, credit Loan origination; debit Loan origination,
    /// credit the loan claim. Out: the same two the other way round.
    fn fund_legs(
        &self,
        code: Code,
        claim: AccountId,
        amount: u128,
        into_claim: bool,
        reference: u128,
    ) -> Vec<Leg> {
        let b = &self.books;
        if into_claim {
            vec![
                Leg::single(code, b.funding, b.origination, amount, reference),
                Leg::single(code, b.origination, claim, amount, reference),
            ]
        } else {
            vec![
                Leg::single(code, claim, b.origination, amount, reference),
                Leg::single(code, b.origination, b.funding, amount, reference),
            ]
        }
    }

    /// A loan is taken and captured: a claim is opened for it and funded.
    /// The lender owes us the proceeds until treasury settles.
    pub async fn loan_capture(&self, user: usize, amount: u128) {
        self.act("Loan capture", async |s, st| {
            let u = s.user(user)?.clone();
            let number = format!("LN-{:04}", st.loans.len() + 1);
            let claim =
                s.q.open(&OpenAccountRequest::CustomerClaim {
                    currency: Currency::Usd,
                    account_number: number.clone(),
                    external_ref: u.external_ref.clone(),
                    custodial_account_id: s.books.fbo,
                })
                .await?;
            st.names.insert(claim.id, format!("{} · {number}", u.name));
            st.loans.push(Loan {
                number: number.clone(),
                user,
                claim: claim.id,
                principal: Some(amount),
            });
            let legs = s.fund_legs(
                Code::LoanCapture,
                claim.id,
                amount,
                true,
                TransferId::generate().get(),
            );
            s.post(
                st,
                CORE,
                format!("Loan {number} captured for {}: {}", u.name, money(amount)),
                legs,
            )
            .await
        })
        .await
    }

    fn loan<'a>(st: &'a State, number: &str) -> Result<&'a Loan> {
        st.loans
            .iter()
            .find(|l| l.number == number)
            .ok_or_else(|| anyhow!("no such loan"))
    }

    /// The customer pays their share of the purchase from their deposit.
    ///
    /// Debit the deposit claim, credit the loan claim.
    pub async fn downpayment(&self, number: &str, amount: u128) {
        self.act("Loan downpayment", async |s, st| {
            let loan = Self::loan(st, number)?.clone();
            let deposit = s.user(loan.user)?.deposit;
            let legs = vec![Leg::single(
                Code::LoanDownpayment,
                deposit,
                loan.claim,
                amount,
                TransferId::generate().get(),
            )];
            s.post(
                st,
                CORE,
                format!("Downpayment on {number}: {}", money(amount)),
                legs,
            )
            .await
        })
        .await
    }

    /// The downpayment goes back to the customer's deposit.
    ///
    /// Debit the loan claim, credit the deposit claim.
    pub async fn downpayment_refund(&self, number: &str, amount: u128) {
        self.act("Loan downpayment refund", async |s, st| {
            let loan = Self::loan(st, number)?.clone();
            let deposit = s.user(loan.user)?.deposit;
            let legs = vec![Leg::single(
                Code::LoanDownpaymentRefund,
                loan.claim,
                deposit,
                amount,
                TransferId::generate().get(),
            )];
            s.post(
                st,
                CORE,
                format!("Downpayment refunded on {number}: {}", money(amount)),
                legs,
            )
            .await
        })
        .await
    }

    /// The loan is cancelled or expires: what is still available on its claim
    /// goes back to the lender.
    pub async fn loan_refund(&self, number: &str) {
        self.act("Loan refund", async |s, st| {
            let loan = Self::loan(st, number)?.clone();
            let available = s.q.balance(loan.claim).await?.available.get();
            if available <= 0 {
                bail!("{number} has nothing available to return");
            }
            let legs = s.fund_legs(
                Code::LoanRefund,
                loan.claim,
                available.unsigned_abs(),
                false,
                TransferId::generate().get(),
            );
            s.post(
                st,
                CORE,
                format!(
                    "Loan {number} refunded: {} returned",
                    money(available.unsigned_abs())
                ),
                legs,
            )
            .await
        })
        .await
    }

    /// The loan amount is changed after the fact.
    pub async fn loan_adjustment(&self, number: &str, amount: u128, increase: bool) {
        self.act("Loan adjustment", async |s, st| {
            let loan = Self::loan(st, number)?.clone();
            let legs = s.fund_legs(
                Code::LoanAdjustment,
                loan.claim,
                amount,
                increase,
                TransferId::generate().get(),
            );
            let sign = if increase { "+" } else { "-" };
            s.post(
                st,
                CORE,
                format!("Loan {number} adjusted {sign}{}", money(amount)),
                legs,
            )
            .await
        })
        .await
    }

    // ------------------------------------------------------------ treasury --

    /// Treasury settles the loan platform: it wires the proceeds it owes us,
    /// or we wire back what we owe it, through the FBO deposit.
    ///
    /// Owed to us: debit FBO, credit Funding. Owed by us: the other way round.
    pub async fn treasury_settlement(&self, amount: Option<u128>) {
        self.act("Treasury settlement", async |s, st| {
            let net = s.q.balance(s.books.funding).await?.balance.get();
            if net == 0 {
                bail!("Funding is at zero: the lender and we are square");
            }
            let amount = amount.unwrap_or(net.unsigned_abs());
            if amount == 0 || amount > net.unsigned_abs() {
                bail!(
                    "the amount must be between $0.01 and the {} outstanding",
                    money(net.unsigned_abs())
                );
            }
            let reference = TransferId::generate().get();
            let (leg, what) = if net > 0 {
                (
                    Leg::single(
                        Code::LoanCapture,
                        s.books.fbo,
                        s.books.funding,
                        amount,
                        reference,
                    ),
                    "the lender wires us",
                )
            } else {
                (
                    Leg::single(
                        Code::LoanCapture,
                        s.books.funding,
                        s.books.fbo,
                        amount,
                        reference,
                    ),
                    "we wire the lender",
                )
            };
            s.post(
                st,
                CORE,
                format!("Treasury settlement: {what} {}", money(amount)),
                vec![leg],
            )
            .await
        })
        .await
    }
}

/// Posts the legs as one chain: all of them or none. Returns what the ledger
/// said about each.
pub(crate) async fn post_chain(
    q: &Quill,
    names: &HashMap<AccountId, String>,
    ledger: &'static str,
    title: String,
    mut legs: Vec<Leg>,
) -> Result<Entry> {
    let last = legs.len().saturating_sub(1);
    for leg in legs.iter_mut().take(last) {
        link(&mut leg.spec);
    }
    let specs = legs.iter().map(|l| l.spec.clone()).collect();
    let outcomes = q.transfer(ledger, specs).await?;
    let name = |id: AccountId| names.get(&id).cloned().unwrap_or_else(|| id.to_string());
    let mut ok = true;
    let mut message = None;
    let rows = legs
        .iter()
        .zip(&outcomes)
        .map(|(leg, o)| {
            let good = o.status != OutcomeStatus::Rejected;
            if !good
                && o.rejection
                    .as_ref()
                    .is_some_and(|r| r.code != quill_sdk::RejectionCode::LinkedEventFailed)
            {
                message = o
                    .rejection
                    .as_ref()
                    .map(|r| format!("the ledger refused it: {}", why(r)));
            }
            ok &= good;
            Row {
                ledger,
                kind: leg.kind,
                code: leg.code,
                debit: name(leg.debit),
                credit: name(leg.credit),
                amount: leg.amount,
                outcome: match (&o.status, &o.rejection) {
                    (OutcomeStatus::Created, _) => "created".into(),
                    (OutcomeStatus::Existed, _) => "already existed".into(),
                    (OutcomeStatus::Rejected, Some(r)) => format!("rejected: {}", why(r)),
                    (OutcomeStatus::Rejected, None) => "rejected".into(),
                },
                ok: good,
            }
        })
        .collect();
    Ok(Entry {
        n: 0,
        title,
        ok,
        message,
        rows,
    })
}

/// What the ledger's refusal means here. A claim cannot be overdrawn, so a debit
/// that "exceeds credits" is a balance that is too small.
pub(crate) fn why(r: &quill_sdk::Rejection) -> String {
    match r.code {
        quill_sdk::RejectionCode::ExceedsCredits => {
            "insufficient available balance on the debited account (claims cannot be overdrawn)"
                .into()
        }
        _ => r.message.clone(),
    }
}

/// Dollars and cents.
pub fn money(cents: u128) -> String {
    format!("${}.{:02}", group(cents / 100), cents % 100)
}

pub fn signed(cents: i128) -> String {
    let m = money(cents.unsigned_abs());
    if cents < 0 { format!("-{m}") } else { m }
}

fn group(n: u128) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Reads "12", "12.5" or "12.34" as cents. Nothing finer than a cent.
pub fn parse_cents(text: &str) -> Result<u128> {
    let text = text.trim().trim_start_matches('$').replace(',', "");
    let (whole, frac) = text.split_once('.').unwrap_or((&text, ""));
    if whole.is_empty() && frac.is_empty()
        || frac.len() > 2
        || !whole
            .chars()
            .chain(frac.chars())
            .all(|c| c.is_ascii_digit())
    {
        bail!("{text:?} is not an amount in dollars and cents");
    }
    let whole: u128 = if whole.is_empty() {
        0
    } else {
        whole
            .parse()
            .map_err(|_| anyhow!("{text:?} is too large"))?
    };
    let frac: u128 = match frac.len() {
        0 => 0,
        1 => frac.parse::<u128>().unwrap_or(0) * 10,
        _ => frac.parse().unwrap_or(0),
    };
    let cents = whole
        .checked_mul(100)
        .and_then(|w| w.checked_add(frac))
        .ok_or_else(|| anyhow!("{text:?} is too large"))?;
    if cents == 0 {
        bail!("an amount must be more than zero");
    }
    Ok(cents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dollars_become_cents() {
        assert_eq!(parse_cents("12").unwrap(), 1200);
        assert_eq!(parse_cents("12.5").unwrap(), 1250);
        assert_eq!(parse_cents("$1,234.56").unwrap(), 123_456);
        assert_eq!(parse_cents(".07").unwrap(), 7);
        for bad in ["", "0", "0.00", "1.234", "-5", "abc", "1.2.3"] {
            assert!(parse_cents(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn money_is_grouped_and_signed() {
        assert_eq!(money(5), "$0.05");
        assert_eq!(money(123_456_789), "$1,234,567.89");
        assert_eq!(signed(-250), "-$2.50");
    }
}
