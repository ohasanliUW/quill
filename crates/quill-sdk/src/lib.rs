//! Rust SDK for the Quill ledger server.
//!
//! Holds the types shared between the server and its clients: the domain
//! enums and the JSON bodies of the HTTP API. No HTTP client yet.

mod accounts;
mod api;
mod currency;
mod program;
mod time_based_id;
mod transfers;
mod types;
pub mod validation;

pub use accounts::{AccountKind, AccountStatus, AccountType};
pub use api::{
    AccountDetails, AccountView, Balance, CloseRequest, CustodialDetails, CustomerDetails,
    DEFAULT_LEDGER, ErrorBody, ErrorCode, ErrorDetail, InternalDetails, InternalSpec,
    ListAccountsQuery, Offset, OpenAccountRequest, Page, StatusChangeRequest, StatusChangeResponse,
    StatusChangeView,
};
pub use currency::Currency;
pub use program::{MAX_PROGRAM_ID_LEN, Processor, ProgramId, ProgramView};
pub use transfers::{
    AccountBalancesQuery, AccountTransfersQuery, ActivePendingQuery, BalancePoint, BalancingSide,
    CreateTransfersRequest, CreateTransfersResponse, LedgerTimestamp, ListTransfersQuery,
    OffsetOutcome, OutcomeStatus, Rejection, RejectionCode, TransferFlagsView, TransferOutcome,
    TransferSide, TransferSpec, TransferView, UserData64,
};
pub use types::{AccountId, Amount, ParseError, SignedAmount, TransferId, UserData128};
pub use validation::ValidationError;
