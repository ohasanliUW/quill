//! Markup: the page types handlers return, and the pieces they are built from.

pub mod components;
pub mod fmt;
pub mod icons;
pub mod layout;

use axum::{
    body::Body,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use maud::Markup;

/// A place in the navigation. A detail page highlights the list it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    Overview,
    Balances,
    Internal,
    Claims,
    Changes,
    Transfers,
    Pending,
    System,
    Find,
    Reconciliation,
    None,
}

impl Nav {
    /// The path of the page, for a program.
    pub fn href(self, program: &str) -> String {
        let tail = match self {
            Self::Overview | Self::None => "",
            Self::Balances => "/accounts/balances",
            Self::Internal => "/accounts/internal",
            Self::Claims => "/accounts/claims",
            Self::Changes => "/accounts/changes",
            Self::Transfers => "/transfers/all",
            Self::Pending => "/transfers/pending",
            Self::System => "/transfers/system",
            Self::Find => "/transfers/find",
            Self::Reconciliation => "/reconciliation",
        };
        format!("/p/{program}{tail}")
    }
}

/// A whole page: the shell middleware puts it in the layout, or in a fragment
/// if HTMX asked for the content only.
#[derive(Debug, Clone)]
pub struct Page {
    pub title: String,
    pub nav: Nav,
    pub status: StatusCode,
    pub body: Markup,
}

impl Page {
    pub fn new(title: impl Into<String>, nav: Nav, body: Markup) -> Self {
        Self {
            title: title.into(),
            nav,
            status: StatusCode::OK,
            body,
        }
    }

    pub fn with_status(mut self, status: StatusCode) -> Self {
        self.status = status;
        self
    }
}

impl IntoResponse for Page {
    /// The body is left empty and the page rides along as an extension, for the
    /// shell middleware to render around it.
    fn into_response(self) -> Response {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = self.status;
        response.extensions_mut().insert(self);
        response
    }
}

/// What a handler answers with.
pub enum Reply {
    Page(Page),
    /// A piece of a page, swapped in as it is: filter results, or more rows.
    Fragment(Markup),
}

impl IntoResponse for Reply {
    fn into_response(self) -> Response {
        match self {
            Self::Page(page) => page.into_response(),
            Self::Fragment(markup) => markup.into_response(),
        }
    }
}
