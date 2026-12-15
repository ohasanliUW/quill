//! The static files, compiled into the binary: the server needs nothing on
//! disk and the pages load nothing from elsewhere.

use axum::{
    Router,
    http::{HeaderValue, header},
    response::IntoResponse,
    routing::get,
};

const APP_CSS: &str = include_str!("../assets/app.css");
// htmx 4.0.0, from the htmx.org package. See assets/HTMX-LICENSE.
const HTMX_JS: &str = include_str!("../assets/htmx.min.js");

/// The addresses carry the release (`?v=`), so a year of caching is safe.
const CACHE: &str = "public, max-age=31536000, immutable";

pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(
            "/assets/app.css",
            get(|| file("text/css; charset=utf-8", APP_CSS)),
        )
        .route(
            "/assets/htmx.min.js",
            get(|| file("text/javascript; charset=utf-8", HTMX_JS)),
        )
}

async fn file(content_type: &'static str, body: &'static str) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (header::CACHE_CONTROL, HeaderValue::from_static(CACHE)),
        ],
        body,
    )
}
