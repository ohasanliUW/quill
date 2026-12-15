use std::sync::Arc;

use sqlx::PgPool;

use crate::{
    accounts::AccountService, ledger::LedgerBackend, programs::ProgramService,
    transfers::TransferService,
};

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub ledger: Arc<dyn LedgerBackend>,
    pub programs: ProgramService,
    pub accounts: AccountService,
    pub transfers: TransferService,
}

impl AppState {
    pub fn new(db: PgPool, ledger: Arc<dyn LedgerBackend>) -> Self {
        let accounts = AccountService::new(db.clone(), ledger.clone());
        Self {
            programs: ProgramService::new(db.clone()),
            transfers: TransferService::new(ledger.clone(), accounts.clone()),
            accounts,
            db,
            ledger,
        }
    }
}
