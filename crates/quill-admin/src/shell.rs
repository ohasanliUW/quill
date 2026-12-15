//! Puts pages in their frame, and sets the headers every response carries.
//!
//! Handlers answer with a [`Page`](crate::ui::Page): the content, with no
//! frame. This middleware chooses the frame, because only it sees both the
//! request (a plain load, or HTMX asking for the content area) and the
//! operator's identity and programs.

use axum::{
    extract::{Request, State},
    http::{HeaderValue, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::{
    Admin,
    hx::Hx,
    ui::{
        Page,
        layout::{self, Frame, Operator, ProgramLink},
    },
};

/// Nothing is loaded from anywhere but this server, and nothing inline runs.
/// HTMX is used without `hx-on` and `js:` values, so it needs no `unsafe-eval`.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
     img-src 'self' data:; connect-src 'self'; form-action 'self'; base-uri 'none'; \
     frame-ancestors 'none'";

pub async fn shell(State(admin): State<Admin>, request: Request, next: Next) -> Response {
    let hx = Hx::from_headers(request.headers());
    let operator = admin.operator(request.headers());
    let program = program_in(request.uri().path()).map(str::to_owned);

    let mut response = next.run(request).await;
    let rendered = match response.extensions_mut().remove::<Page>() {
        Some(page) => render(&admin, &hx, &operator, program.as_deref(), &page).await,
        None => response,
    };
    with_headers(rendered)
}

async fn render(
    admin: &Admin,
    hx: &Hx,
    operator: &Operator,
    program: Option<&str>,
    page: &Page,
) -> Response {
    // Swapped into something other than the content area (a table, a row):
    // only the page's own markup fits there.
    if hx.request && !hx.wants_content() {
        return (page.status, page.body.clone()).into_response();
    }
    let programs = match admin.app.programs.list().await {
        Ok(programs) => programs
            .into_iter()
            .map(|p| ProgramLink {
                id: p.id.to_string(),
                processor: format!("{:?}", p.processor).to_lowercase(),
            })
            .collect::<Vec<_>>(),
        Err(e) => {
            tracing::warn!(error = %e, "listing programs for the sidebar failed");
            Vec::new()
        }
    };
    let current = program.and_then(|id| programs.iter().find(|p| p.id == id));
    let frame = Frame {
        page,
        operator,
        programs: &programs,
        current,
    };
    let markup = if hx.wants_content() {
        layout::fragment(&frame)
    } else {
        layout::document(&frame)
    };
    (page.status, markup).into_response()
}

fn with_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    let set = |headers: &mut axum::http::HeaderMap, name, value: &'static str| {
        headers
            .entry(name)
            .or_insert(HeaderValue::from_static(value));
    };
    set(
        headers,
        header::CONTENT_SECURITY_POLICY,
        CONTENT_SECURITY_POLICY,
    );
    set(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(headers, header::X_FRAME_OPTIONS, "DENY");
    set(headers, header::REFERRER_POLICY, "same-origin");
    // Pages show live money; only assets, which set their own, may be cached.
    set(headers, header::CACHE_CONTROL, "no-store");
    // A response that depends on HTMX's headers must not be mixed up in a cache
    // with one that does not.
    headers.append(
        header::VARY,
        HeaderValue::from_static("HX-Request, HX-Target"),
    );
    response
}

/// The program a path `/p/{program}/...` names.
fn program_in(path: &str) -> Option<&str> {
    path.strip_prefix("/p/")
        .and_then(|rest| rest.split('/').next())
        .filter(|id| !id.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_program_comes_from_the_path() {
        assert_eq!(program_in("/p/acme"), Some("acme"));
        assert_eq!(program_in("/p/acme/accounts/balances"), Some("acme"));
        assert_eq!(program_in("/p/"), None);
        assert_eq!(program_in("/assets/app.css"), None);
        assert_eq!(program_in("/"), None);
    }
}
