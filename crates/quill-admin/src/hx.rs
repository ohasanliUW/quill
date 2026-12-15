//! What the server needs to know about an HTMX request.

use std::convert::Infallible;

use axum::{extract::FromRequestParts, http::HeaderMap, http::request::Parts};

/// The HTMX headers of a request. A request with none is a plain page load.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hx {
    /// Sent by HTMX on every request it makes.
    pub request: bool,
    /// The id of the element the response will be swapped into.
    /// HTMX 4 sends `HX-Target` as `tag#id`.
    pub target_id: Option<String>,
}

impl Hx {
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        Self {
            request: text("hx-request") == Some("true")
                && text("hx-history-restore-request") != Some("true"),
            target_id: text("hx-target")
                .and_then(|t| t.split_once('#'))
                .map(|(_, id)| id.to_owned())
                .filter(|id| !id.is_empty()),
        }
    }

    /// Does the response replace only the results of a filter form?
    pub fn wants_results(&self) -> bool {
        self.request && self.target_id.as_deref() == Some("results")
    }

    /// Does the response replace the page's content area?
    pub fn wants_content(&self) -> bool {
        self.request && self.target_id.as_deref() == Some("content")
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Hx {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self::from_headers(&parts.headers))
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(k, v)| (k.parse().unwrap(), HeaderValue::from_static(v)))
            .collect()
    }

    #[test]
    fn a_plain_request_is_not_htmx() {
        assert_eq!(Hx::from_headers(&HeaderMap::new()), Hx::default());
    }

    #[test]
    fn the_target_is_read_from_tag_and_id() {
        let hx = Hx::from_headers(&headers(&[
            ("hx-request", "true"),
            ("hx-target", "div#results"),
        ]));
        assert!(hx.wants_results() && !hx.wants_content());
        let hx = Hx::from_headers(&headers(&[
            ("hx-request", "true"),
            ("hx-target", "main#content"),
        ]));
        assert!(hx.wants_content());
    }

    #[test]
    fn a_target_without_an_id_has_none() {
        let hx = Hx::from_headers(&headers(&[("hx-request", "true"), ("hx-target", "tr")]));
        assert!(hx.request && hx.target_id.is_none());
    }

    #[test]
    fn a_history_restore_is_a_full_page_load() {
        let hx = Hx::from_headers(&headers(&[
            ("hx-request", "true"),
            ("hx-history-restore-request", "true"),
        ]));
        assert!(!hx.request);
    }
}
