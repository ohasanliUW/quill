//! The `card-bnpl` simulation: a loan-backed card, played event by event
//! against quill-server's HTTP API.
//!
//! Each event here is one an integrator's backend would book when Marqeta, the
//! loan platform, the card network or the bank tells it something. The booking
//! follows `docs/card-bnpl.md`, recipe for recipe. The simulator holds
//! no ledger: every action is a chain of transfers sent to the server, and
//! every balance is read back from it. What the admin dashboard shows for the
//! program is these same transfers.
//!
//! "A -> B" always means debit A, credit B. The cash accounts are credit-normal.

use std::collections::{HashMap, VecDeque};

use anyhow::{Context, Result, anyhow, bail};
use quill_sdk::{
    AccountDetails, AccountId, Amount, Balance, Currency, InternalSpec, Offset, OpenAccountRequest,
    TransferId, TransferSpec, TransferView, UserData128,
};
use tokio::sync::Mutex;

use crate::{
    client::Quill,
    codes::Code,
    world::{Entry, Leg, post_chain},
};

pub const CORE: &str = "core";
pub const BANK: &str = "bank";

const USERS: [(&str, &str); 3] = [("alice", "Alice"), ("bob", "Bob"), ("carol", "Carol")];
pub const PARTNERS: [&str; 2] = ["partner-a", "partner-b"];

/// The Funding buffer the program starts with, in cents.
pub const SEED: u128 = 100_000;
/// Flat interchange on each purchase, in cents.
pub const INTERCHANGE: u128 = 200;
const JOURNAL: usize = 80;

/// The program's accounts the events touch.
#[derive(Debug, Clone, Copy)]
pub struct Books {
    pub fbo: AccountId,
    pub funding: AccountId,
    pub settlement: AccountId,
    pub network: AccountId,
    pub activity: AccountId,
    pub origination: AccountId,
    pub control: [AccountId; 2],
    pub originator: [AccountId; 2],
    pub receivables: AccountId,
    pub originations: AccountId,
    pub write_off: AccountId,
    pub equity: AccountId,
    pub bank_fbo: AccountId,
    pub bank_funding: AccountId,
    pub bank_settlement: AccountId,
    pub bank_network: AccountId,
    pub bank_originator: [AccountId; 2],
    pub bank_ach: AccountId,
    pub bank_equity: AccountId,
}

impl Books {
    fn resolve(by_name: &HashMap<String, AccountId>) -> Result<Self> {
        let get = |name: &str| {
            by_name.get(name).copied().ok_or_else(|| {
                anyhow!(
                    "the program has no account {name}; restart quill-server so that it applies programs/card-bnpl.yaml"
                )
            })
        };
        let pair = |prefix: &str| -> Result<[AccountId; 2]> {
            Ok([
                get(&format!("{prefix}:{}:usd", PARTNERS[0]))?,
                get(&format!("{prefix}:{}:usd", PARTNERS[1]))?,
            ])
        };
        Ok(Self {
            fbo: get("liabilities:fbo:usd")?,
            funding: get("liabilities:funding:usd")?,
            settlement: get("liabilities:settlement:usd")?,
            network: get("liabilities:card-network:usd")?,
            activity: get("liabilities:network-activity:usd")?,
            origination: get("liabilities:loan-origination:usd")?,
            control: pair("liabilities:loan-control")?,
            originator: pair("liabilities:originator")?,
            receivables: get("assets:ach-receivables:usd")?,
            originations: get("assets:ach-originations:usd")?,
            write_off: get("expenses:overcapture-write-off:usd")?,
            equity: get("equity:opening-balance:usd")?,
            bank_fbo: get("bank:liabilities:fbo:usd")?,
            bank_funding: get("bank:liabilities:funding:usd")?,
            bank_settlement: get("bank:liabilities:settlement:usd")?,
            bank_network: get("bank:liabilities:card-network:usd")?,
            bank_originator: pair("bank:liabilities:originator")?,
            bank_ach: get("bank:liabilities:fed-ach:usd")?,
            bank_equity: get("bank:equity:opening-balance:usd")?,
        })
    }

    fn labelled(&self) -> Vec<(AccountId, String)> {
        let mut v = vec![
            (self.fbo, "FBO".to_owned()),
            (self.funding, "Funding".into()),
            (self.settlement, "Settlement".into()),
            (self.network, "Card network".into()),
            (self.activity, "Network Activity".into()),
            (self.origination, "Loan Origination".into()),
            (self.receivables, "ACH receivables".into()),
            (self.originations, "ACH originations".into()),
            (self.write_off, "Overcapture write-off".into()),
            (self.equity, "Opening balance".into()),
            (self.bank_fbo, "Bank · FBO".into()),
            (self.bank_funding, "Bank · Funding".into()),
            (self.bank_settlement, "Bank · Settlement".into()),
            (self.bank_network, "Bank · Card network".into()),
            (self.bank_ach, "Bank · Fed ACH".into()),
            (self.bank_equity, "Bank · Opening balance".into()),
        ];
        for (i, p) in PARTNERS.iter().enumerate() {
            v.push((self.control[i], format!("Loan Control · {p}")));
            v.push((self.originator[i], format!("Originator · {p}")));
            v.push((self.bank_originator[i], format!("Bank · Originator · {p}")));
        }
        v
    }
}

#[derive(Debug, Clone)]
pub struct User {
    pub name: &'static str,
    pub claim: AccountId,
}

#[derive(Debug, Clone)]
pub struct Loan {
    pub number: String,
    pub user: usize,
    pub partner: usize,
    pub claim: AccountId,
    pub principal: u128,
    pub disbursed: bool,
    pub cancelled: bool,
}

#[derive(Debug, Clone)]
pub struct Purchase {
    pub n: u32,
    /// The authorization token: the id of the hold, and `user_data_128` of
    /// every transfer of this purchase.
    pub token: TransferId,
    pub loan: usize,
    pub user: usize,
    pub merchant: String,
    pub authorized: u128,
    pub cleared: u128,
    pub refunded: u128,
    /// Cleared above what was authorized.
    pub over: u128,
    pub recovered: u128,
    pub written_off: u128,
    /// Nothing is held any more: finally cleared, or reversed.
    pub closed: bool,
}

impl Purchase {
    /// Still held on the card.
    pub fn held(&self) -> u128 {
        if self.closed {
            0
        } else {
            self.authorized.saturating_sub(self.cleared)
        }
    }

    /// The overcapture still owed to us.
    pub fn exposure(&self) -> u128 {
        self.over - self.recovered - self.written_off
    }
}

/// A line of the network's settlement file, not yet booked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileLine {
    Sale(u128),
    Refund(u128),
    Interchange(u128),
}

/// What the bank will report in its next BAI2 file, from what the core ledger
/// has booked since the last one. Positive is in the direction the recipe
/// names; a negative amount is booked the other way round.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BankDay {
    pub draws: i128,
    pub book: i128,
    pub wires: [i128; 2],
    pub vss: i128,
    pub ach: u128,
    pub sweep: u128,
}

impl BankDay {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Default)]
struct State {
    seq: u32,
    names: HashMap<AccountId, String>,
    loans: Vec<Loan>,
    purchases: Vec<Purchase>,
    file: Vec<FileLine>,
    bank: BankDay,
    over: HashMap<usize, AccountId>,
    journal: VecDeque<Entry>,
}

pub struct Snapshot {
    pub users: Vec<User>,
    pub loans: Vec<Loan>,
    pub purchases: Vec<Purchase>,
    pub file: Vec<FileLine>,
    pub bank: BankDay,
    pub books: Books,
    pub over: HashMap<usize, AccountId>,
    pub journal: Vec<Entry>,
    pub names: HashMap<AccountId, String>,
    pub balances: HashMap<AccountId, Balance>,
}

impl Snapshot {
    pub fn balance(&self, id: AccountId) -> i128 {
        self.balances.get(&id).map_or(0, |b| b.balance.get())
    }

    pub fn available(&self, id: AccountId) -> i128 {
        self.balances.get(&id).map_or(0, |b| b.available.get())
    }
}

pub struct CardSim {
    q: Quill,
    books: Books,
    users: Vec<User>,
    /// Tells this run's account numbers from an earlier one's.
    run: String,
    state: Mutex<State>,
}

fn leg(code: Code, debit: AccountId, credit: AccountId, amount: u128, reference: u128) -> Leg {
    Leg::single(code, debit, credit, amount, reference)
}

/// A pending transfer: the card hold.
fn hold(id: TransferId, debit: AccountId, credit: AccountId, amount: u128) -> Leg {
    Leg {
        spec: TransferSpec::Pending {
            id,
            linked: false,
            debit,
            credit,
            amount: Amount::new(amount),
            code: Code::CardSpend.number(),
            user_data_128: UserData128::new(id.get()),
            user_data_64: Default::default(),
            user_data_32: 0,
            timeout_secs: 0,
            balancing: None,
        },
        kind: "hold",
        code: Code::CardSpend,
        debit,
        credit,
        amount,
    }
}

/// Posts all or part of a hold. With `finalize` false the rest stays held.
fn post_hold(
    hold: &TransferView,
    amount: u128,
    finalize: bool,
    shown: (AccountId, AccountId),
) -> Leg {
    Leg {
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
        kind: "post hold",
        code: Code::CardSpend,
        debit: shown.0,
        credit: shown.1,
        amount,
    }
}

fn void_hold(hold: &TransferView, shown: (AccountId, AccountId)) -> Leg {
    Leg {
        spec: TransferSpec::Void {
            id: TransferId::generate(),
            linked: false,
            pending_id: hold.id,
            user_data_128: Default::default(),
            user_data_64: Default::default(),
            user_data_32: 0,
        },
        kind: "release hold",
        code: Code::CardSpend,
        debit: shown.0,
        credit: shown.1,
        amount: hold.amount.get(),
    }
}

fn signed_amount(v: i128) -> u128 {
    v.unsigned_abs()
}

impl CardSim {
    /// Reads the program's accounts, opens a claim for each customer and seeds
    /// the Funding buffer on both ledgers if it has not been seeded. Safe to
    /// run again.
    pub async fn start(q: Quill) -> Result<Self> {
        q.ping().await?;
        let mut by_name = HashMap::new();
        for a in q.accounts(&[]).await? {
            if let AccountDetails::Internal(d) = &a.details {
                by_name.insert(d.name.clone(), a.id);
            }
        }
        let books = Books::resolve(&by_name)?;
        let mut state = State::default();
        for (id, label) in books.labelled() {
            state.names.insert(id, label);
        }
        let mut users = Vec::new();
        for (key, name) in USERS {
            let claim = q
                .open(&OpenAccountRequest::CustomerClaim {
                    currency: Currency::Usd,
                    account_number: format!("CUS-{}", key.to_uppercase()),
                    external_ref: format!("user_{key}"),
                    custodial_account_id: books.fbo,
                })
                .await
                .with_context(|| format!("opening {name}'s claim"))?;
            state.names.insert(claim.id, format!("{name} · claim"));
            users.push(User {
                name,
                claim: claim.id,
            });
        }
        let run = format!("{:x}", unix_secs() % 0xff_ffff);
        let sim = Self {
            q,
            books,
            users,
            run,
            state: Mutex::new(state),
        };
        sim.seed().await?;
        Ok(sim)
    }

    /// The opening balance of the Funding buffer: on core from equity, on bank
    /// from the bank's own opening balance. Skipped when Funding holds
    /// something already.
    async fn seed(&self) -> Result<()> {
        let b = &self.books;
        if self.q.balance(b.funding).await?.balance.get() != 0
            || self.q.balance(b.bank_funding).await?.balance.get() != 0
        {
            return Ok(());
        }
        let st = self.state.lock().await;
        let reference = TransferId::generate().get();
        let core = vec![leg(Code::FundingCash, b.equity, b.funding, SEED, reference)];
        let bank = vec![leg(
            Code::Bai2,
            b.bank_equity,
            b.bank_funding,
            SEED,
            reference,
        )];
        for (ledger, legs) in [(CORE, core), (BANK, bank)] {
            let e = post_chain(&self.q, &st.names, ledger, "Opening balance".into(), legs).await?;
            if !e.ok {
                bail!("seeding the Funding buffer: {:?}", e.message);
            }
        }
        Ok(())
    }

    pub async fn snapshot(&self) -> Snapshot {
        let st = self.state.lock().await;
        let mut names = st.names.clone();
        for (loan, id) in &st.over {
            names.insert(*id, format!("Overcapture · {}", st.loans[*loan].number));
        }
        let mut balances = HashMap::new();
        for id in names.keys() {
            if let Ok(b) = self.q.balance(*id).await {
                balances.insert(*id, b);
            }
        }
        Snapshot {
            users: self.users.clone(),
            loans: st.loans.clone(),
            purchases: st.purchases.clone(),
            file: st.file.clone(),
            bank: st.bank,
            books: self.books,
            over: st.over.clone(),
            journal: st.journal.iter().cloned().collect(),
            names,
            balances,
        }
    }

    /// Runs an event under the lock and records what it did, or why it could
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

    /// Records an event that could not even be asked of the ledger, such as
    /// one with an amount that is not money.
    pub async fn reject(&self, title: &str, message: String) {
        self.act(title, async |_, _| Err(anyhow!(message))).await;
    }

    async fn post(
        &self,
        st: &State,
        ledger: &'static str,
        title: String,
        legs: Vec<Leg>,
    ) -> Result<Entry> {
        post_chain(&self.q, &st.names, ledger, title, legs).await
    }

    fn loan(st: &State, i: usize) -> Result<Loan> {
        st.loans
            .get(i)
            .cloned()
            .ok_or_else(|| anyhow!("no such loan"))
    }

    fn purchase(st: &State, n: u32) -> Result<(usize, Purchase)> {
        st.purchases
            .iter()
            .position(|p| p.n == n)
            .map(|i| (i, st.purchases[i].clone()))
            .ok_or_else(|| anyhow!("no such purchase"))
    }

    /// The open hold of a purchase, found by its authorization token.
    async fn open_hold(&self, p: &Purchase) -> Result<Option<TransferView>> {
        self.q
            .open_hold(CORE, UserData128::new(p.token.get()))
            .await
    }

    // ----------------------------------------------------------------- loans --

    /// The loan platform authorizes the loan (`auth_charge`, the
    /// pre-purchase loan going `CREATED`). Opens the loan's account and funds
    /// it from the partner's Loan Control. No cash moves: the Funding buffer
    /// covers the spend.
    ///
    /// Recipe 1. Debit Loan Control, credit the loan account.
    pub async fn loan_authorized(&self, user: usize, partner: usize, principal: u128) {
        self.act("Loan authorized", async |s, st| {
            let u = s
                .users
                .get(user)
                .ok_or_else(|| anyhow!("no such customer"))?;
            let p = *PARTNERS
                .get(partner)
                .ok_or_else(|| anyhow!("no such funding partner"))?;
            let number = format!("LN-{}-{}", s.run, st.loans.len() + 1);
            let claim =
                s.q.open(&OpenAccountRequest::CustomerClaim {
                    currency: Currency::Usd,
                    account_number: number.clone(),
                    external_ref: format!("user_{}", u.name.to_lowercase()),
                    custodial_account_id: s.books.funding,
                })
                .await?;
            st.names.insert(claim.id, format!("{} · {number}", u.name));
            let legs = vec![leg(
                Code::LoanAuthorization,
                s.books.control[partner],
                claim.id,
                principal,
                TransferId::generate().get(),
            )];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Loan {number} authorized for {}: {} from {p}",
                        u.name,
                        crate::world::money(principal)
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                st.loans.push(Loan {
                    number,
                    user,
                    partner,
                    claim: claim.id,
                    principal,
                    disbursed: false,
                    cancelled: false,
                });
            }
            Ok(entry)
        })
        .await
    }

    /// The loan platform: the user cancels or the loan expires (`void_charge`,
    /// `expire_loan`). What is undrawn goes back to the control, and if Treasury
    /// already disbursed it, the disbursement is reversed.
    ///
    /// Recipe 9.
    pub async fn loan_cancelled(&self, i: usize) {
        self.act("Loan cancelled", async |s, st| {
            let l = Self::loan(st, i)?;
            if l.cancelled {
                bail!("that loan is already cancelled");
            }
            let undrawn = s.q.balance(l.claim).await?.balance.get();
            let undrawn = u128::try_from(undrawn).unwrap_or(0);
            if undrawn == 0 {
                bail!("nothing is left undrawn on {}", l.number);
            }
            let r = TransferId::generate().get();
            let mut legs = vec![leg(
                Code::LoanCancel,
                l.claim,
                s.books.control[l.partner],
                undrawn,
                r,
            )];
            if l.disbursed {
                legs.push(leg(
                    Code::TreasuryControl,
                    s.books.control[l.partner],
                    s.books.originator[l.partner],
                    undrawn,
                    r,
                ));
                legs.push(leg(
                    Code::TreasuryFunding,
                    s.books.funding,
                    s.books.origination,
                    undrawn,
                    r,
                ));
            }
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Loan {} cancelled: {} undrawn returned",
                        l.number,
                        crate::world::money(undrawn)
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                st.loans[i].cancelled = true;
                if l.disbursed {
                    st.bank.wires[l.partner] -= i128::try_from(undrawn).unwrap_or(0);
                }
            }
            Ok(entry)
        })
        .await
    }

    // ----------------------------------------------------------------- cards --

    /// Marqeta: `authorization` (and the JIT funding decision that precedes
    /// it). The loan is drawn, the cash moves from Funding to FBO, and the
    /// claim is held against Network Activity. The draw and the cash are
    /// posted; only the hold is pending.
    ///
    /// Recipe 2. A decline is the ledger refusing the chain.
    pub async fn authorization(&self, loan: usize, merchant: String, amount: u128) {
        self.act("Card authorization", async |s, st| {
            let l = Self::loan(st, loan)?;
            if l.cancelled {
                bail!("{} is cancelled", l.number);
            }
            let claim = s.users[l.user].claim;
            let token = TransferId::generate();
            let n = u32::try_from(st.purchases.len() + 1).unwrap_or(u32::MAX);
            let merchant = if merchant.trim().is_empty() {
                "Coffee Shop".to_owned()
            } else {
                merchant.trim().chars().take(40).collect()
            };
            let r = token.get();
            let legs = vec![
                leg(Code::Draw, l.claim, claim, amount, r),
                hold(token, claim, s.books.activity, amount),
            ];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Authorization #{n}: {} at {merchant} for {} on {}",
                        s.users[l.user].name,
                        crate::world::money(amount),
                        l.number
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                st.bank.draws += i128::try_from(amount).unwrap_or(0);
                st.purchases.push(Purchase {
                    n,
                    token,
                    loan,
                    user: l.user,
                    merchant,
                    authorized: amount,
                    cleared: 0,
                    refunded: 0,
                    over: 0,
                    recovered: 0,
                    written_off: 0,
                    closed: false,
                });
            } else if let Some(m) = &entry.message {
                return Ok(Entry {
                    message: Some(format!("Declined. {m}")),
                    ..entry
                });
            }
            Ok(entry)
        })
        .await
    }

    /// Marqeta: `authorization.clearing`. Posts the hold and pays the cash out
    /// toward the network. Less than the hold, and last: the rest of the hold
    /// is released and the unspent draw given back. More than the hold: an
    /// overcapture, which is booked, not refused.
    ///
    /// Recipe 3.
    pub async fn clearing(&self, n: u32, amount: u128, last: bool) {
        self.act("Clearing", async |s, st| {
            let (pi, p) = Self::purchase(st, n)?;
            let l = Self::loan(st, p.loan)?;
            let claim = s.users[p.user].claim;
            let b = &s.books;
            let held = p.held();
            let hold = if held > 0 {
                Some(
                    s.open_hold(&p)
                        .await?
                        .ok_or_else(|| anyhow!("this purchase has no open hold"))?,
                )
            } else {
                None
            };
            let r = p.token.get();
            let (legs, over, unspent) = if amount > held {
                // What the network cleared above what we drew.
                let x = amount - held;
                let mut legs = Vec::new();
                if let Some(h) = &hold {
                    legs.push(post_hold(h, held, true, (claim, b.activity)));
                }
                let account = s.overcapture_account(st, p.loan, &l.number).await?;
                legs.push(leg(Code::OvercaptureDraw, account, claim, x, r));
                legs.push(leg(Code::CardSpend, claim, b.activity, x, r));
                (legs, x, 0)
            } else {
                let finalize = last || amount == held;
                let h = hold
                    .as_ref()
                    .ok_or_else(|| anyhow!("this purchase has no open hold"))?;
                let mut legs = vec![post_hold(h, amount, finalize, (claim, b.activity))];
                let unspent = if finalize { held - amount } else { 0 };
                if unspent > 0 {
                    legs.push(leg(Code::Draw, claim, l.claim, unspent, r));
                }
                (legs, 0, unspent)
            };
            let title = if over > 0 {
                format!(
                    "Clearing of purchase #{n}: {} against {} held, an overcapture of {}",
                    crate::world::money(amount),
                    crate::world::money(held),
                    crate::world::money(over)
                )
            } else {
                format!("Clearing of purchase #{n}: {}", crate::world::money(amount))
            };
            let entry = s.post(st, CORE, title, legs).await?;
            if entry.ok {
                let first = p.cleared == 0;
                let x = &mut st.purchases[pi];
                x.cleared += amount;
                x.over += over;
                x.closed = last || amount >= held;
                st.file.push(FileLine::Sale(amount));
                if first {
                    st.file.push(FileLine::Interchange(INTERCHANGE));
                }
                st.bank.book += i128::try_from(amount).unwrap_or(0);
                st.bank.draws +=
                    i128::try_from(over).unwrap_or(0) - i128::try_from(unspent).unwrap_or(0);
            }
            Ok(entry)
        })
        .await
    }

    /// Marqeta: `authorization.reversal` or `.issuerexpiration`. The hold is
    /// released and the draw and the cash given back. The loan itself is not
    /// voided: that is a later event.
    ///
    /// Recipe 3, nothing cleared.
    pub async fn reversal(&self, n: u32) {
        self.act("Reversal", async |s, st| {
            let (pi, p) = Self::purchase(st, n)?;
            let l = Self::loan(st, p.loan)?;
            let claim = s.users[p.user].claim;
            let held = p.held();
            let h = s
                .open_hold(&p)
                .await?
                .ok_or_else(|| anyhow!("this purchase has no open hold"))?;
            let r = p.token.get();
            let legs = vec![
                void_hold(&h, (claim, s.books.activity)),
                leg(Code::Draw, claim, l.claim, held, r),
            ];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Reversal of purchase #{n}: {} released",
                        crate::world::money(held)
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                st.purchases[pi].closed = true;
                st.bank.draws -= i128::try_from(held).unwrap_or(0);
            }
            Ok(entry)
        })
        .await
    }

    /// Marqeta: `refund` or `refund.authorization.clearing`, matched to the
    /// purchase's loan. The money goes back into the loan's account, not the
    /// customer's claim.
    ///
    /// Recipe 4.
    pub async fn refund(&self, n: u32, amount: u128) {
        self.act("Refund", async |s, st| {
            let (pi, p) = Self::purchase(st, n)?;
            let l = Self::loan(st, p.loan)?;
            if amount > p.cleared - p.refunded {
                bail!(
                    "a refund cannot exceed the {} cleared and not yet refunded",
                    crate::world::money(p.cleared - p.refunded)
                );
            }
            let claim = s.users[p.user].claim;
            let b = &s.books;
            let r = p.token.get();
            let legs = vec![
                leg(Code::CardSpend, b.activity, claim, amount, r),
                leg(Code::Draw, claim, l.claim, amount, r),
            ];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Refund of purchase #{n}: {} back into {}",
                        crate::world::money(amount),
                        l.number
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                st.purchases[pi].refunded += amount;
                st.file.push(FileLine::Refund(amount));
                let a = i128::try_from(amount).unwrap_or(0);
                st.bank.book -= a;
                st.bank.draws -= a;
            }
            Ok(entry)
        })
        .await
    }

    async fn overcapture_account(
        &self,
        st: &mut State,
        loan: usize,
        number: &str,
    ) -> Result<AccountId> {
        if let Some(id) = st.over.get(&loan) {
            return Ok(*id);
        }
        let account = self
            .q
            .open(&OpenAccountRequest::Suspense(InternalSpec {
                currency: Currency::Usd,
                name: format!("assets:overcapture:{}:usd", number.to_lowercase()),
                description: format!("What the network cleared above the draw on {number}"),
                is_program_account: false,
                ledger: CORE.to_owned(),
                // Its cash is Funding: the company advanced it.
                offset: Some(Offset::Account("liabilities:funding:usd".to_owned())),
            }))
            .await?;
        st.over.insert(loan, account.id);
        Ok(account.id)
    }

    // ------------------------------------------------------- overcapture end --

    /// The ACH pull on the customer settles. The claim and FBO are credited,
    /// the claim is applied to the exposure, and Funding is refilled.
    ///
    /// Recipe 8, recovered.
    pub async fn recover(&self, n: u32) {
        self.act("Overcapture recovered", async |s, st| {
            let (pi, p) = Self::purchase(st, n)?;
            let x = p.exposure();
            if x == 0 {
                bail!("there is no overcapture to recover on purchase #{n}");
            }
            let account = *st
                .over
                .get(&p.loan)
                .ok_or_else(|| anyhow!("no overcapture account"))?;
            let claim = s.users[p.user].claim;
            let b = &s.books;
            let r = p.token.get();
            let legs = vec![
                leg(Code::Recovery, b.receivables, claim, x, r),
                leg(Code::Recovery, claim, account, x, r),
            ];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "ACH recovers the overcapture of purchase #{n}: {}",
                        crate::world::money(x)
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                st.purchases[pi].recovered += x;
                st.bank.ach += x;
                st.bank.sweep += x;
            }
            Ok(entry)
        })
        .await
    }

    /// The overcapture cannot be recovered: the loss is booked.
    ///
    /// Recipe 8, written off.
    pub async fn write_off(&self, n: u32) {
        self.act("Overcapture written off", async |s, st| {
            let (pi, p) = Self::purchase(st, n)?;
            let x = p.exposure();
            if x == 0 {
                bail!("there is no overcapture to write off on purchase #{n}");
            }
            let account = *st
                .over
                .get(&p.loan)
                .ok_or_else(|| anyhow!("no overcapture account"))?;
            let legs = vec![leg(
                Code::WriteOff,
                s.books.write_off,
                account,
                x,
                p.token.get(),
            )];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Overcapture of purchase #{n} written off: {}",
                        crate::world::money(x)
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                st.purchases[pi].written_off += x;
            }
            Ok(entry)
        })
        .await
    }

    // ------------------------------------------------------------------ files --

    /// The network's settlement files: the CSV per transaction and the VSS-115
    /// net. One chain per batch. The VSS-115 net is a control total, shown, not
    /// booked.
    ///
    /// Recipe 5.
    pub async fn network_batch(&self) {
        self.act("Network settlement batch", async |s, st| {
            if st.file.is_empty() {
                bail!("the network has sent nothing to settle");
            }
            let (mut sales, mut refunds, mut fees) = (0u128, 0u128, 0u128);
            for l in &st.file {
                match l {
                    FileLine::Sale(a) => sales += a,
                    FileLine::Refund(a) => refunds += a,
                    FileLine::Interchange(a) => fees += a,
                }
            }
            let b = &s.books;
            let r = TransferId::generate().get();
            let mut legs = Vec::new();
            if sales > 0 {
                legs.push(leg(Code::NetworkSale, b.settlement, b.network, sales, r));
            }
            if refunds > 0 {
                legs.push(leg(Code::NetworkRefund, b.network, b.settlement, refunds, r));
            }
            if fees > 0 {
                legs.push(leg(Code::Interchange, b.network, b.settlement, fees, r));
            }
            let net = i128::try_from(sales).unwrap_or(0)
                - i128::try_from(refunds).unwrap_or(0)
                - i128::try_from(fees).unwrap_or(0);
            let count = st.file.len();
            let mut entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Network batch of {count} lines: sales {} − refunds {} − interchange {} = VSS-115 net {}",
                        crate::world::money(sales),
                        crate::world::money(refunds),
                        crate::world::money(fees),
                        crate::world::signed(net),
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                st.file.clear();
                st.bank.vss += net;
                entry.message = Some(format!(
                    "Control total: the lines add up to the VSS-115 net of {}.",
                    crate::world::signed(net)
                ));
            }
            Ok(entry)
        })
        .await
    }

    /// Treasury disburses a loan. An internal event of ours, not the bank's
    /// file: the control clears and Funding is refilled.
    ///
    /// Recipe 6.
    pub async fn treasury(&self, i: usize) {
        self.act("Treasury disbursement", async |s, st| {
            let l = Self::loan(st, i)?;
            if l.disbursed {
                bail!("{} is already disbursed", l.number);
            }
            if l.cancelled {
                bail!("{} is cancelled", l.number);
            }
            let r = TransferId::generate().get();
            let legs = vec![
                leg(
                    Code::TreasuryControl,
                    s.books.originator[l.partner],
                    s.books.control[l.partner],
                    l.principal,
                    r,
                ),
                leg(
                    Code::TreasuryFunding,
                    s.books.origination,
                    s.books.funding,
                    l.principal,
                    r,
                ),
            ];
            let entry = s
                .post(
                    st,
                    CORE,
                    format!(
                        "Treasury disburses {} of {}",
                        crate::world::money(l.principal),
                        l.number
                    ),
                    legs,
                )
                .await?;
            if entry.ok {
                st.loans[i].disbursed = true;
                st.bank.wires[l.partner] += i128::try_from(l.principal).unwrap_or(0);
            }
            Ok(entry)
        })
        .await
    }

    /// The bank's BAI2 file: what the bank saw, booked on the bank ledger. It
    /// is not copied from core: the lines are what the bank reports, derived
    /// here from what happened since the last file.
    ///
    /// Recipe 7.
    pub async fn bai2(&self) {
        self.act("BAI2 file", async |s, st| {
            let d = st.bank;
            if d.is_empty() {
                bail!("the bank has nothing new to report");
            }
            let b = &s.books;
            let r = TransferId::generate().get();
            let mut legs = Vec::new();
            let mut both = |amount: i128, forward: (AccountId, AccountId)| {
                if amount > 0 {
                    legs.push(leg(
                        Code::Bai2,
                        forward.0,
                        forward.1,
                        signed_amount(amount),
                        r,
                    ));
                } else if amount < 0 {
                    legs.push(leg(
                        Code::Bai2,
                        forward.1,
                        forward.0,
                        signed_amount(amount),
                        r,
                    ));
                }
            };
            both(d.draws, (b.bank_funding, b.bank_fbo));
            both(d.book, (b.bank_fbo, b.bank_settlement));
            for p in 0..PARTNERS.len() {
                both(d.wires[p], (b.bank_originator[p], b.bank_funding));
            }
            both(d.vss, (b.bank_settlement, b.bank_network));
            both(i128::try_from(d.ach).unwrap_or(0), (b.bank_ach, b.bank_fbo));
            both(
                i128::try_from(d.sweep).unwrap_or(0),
                (b.bank_fbo, b.bank_funding),
            );
            let lines = legs.len();
            let entry = s
                .post(st, BANK, format!("BAI2 file of {lines} transactions"), legs)
                .await?;
            if entry.ok {
                st.bank = BankDay::default();
            }
            Ok(entry)
        })
        .await
    }
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
