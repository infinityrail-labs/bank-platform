//! The two web dashboards, served by the backend itself.
//!
//!   /dashboard   the operator console (needs the operator token; keep it on your office network)
//!   /portal      the client portal (needs a client's API key; test or live)
//!
//! They are plain HTML, CSS and JavaScript files compiled INTO the program, so there is nothing
//! to deploy separately. Security: no external scripts or fonts; a strict Content-Security-Policy
//! (only our own files may run, no inline script, cannot be framed); data from the server is only
//! ever shown as text, never as HTML; the token lives in the browser tab's session storage.

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;

use crate::routes::AppState;

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; \
                   base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

fn page(content_type: &'static str, body: &'static str) -> Response {
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/dashboard", get(|| async { page("text/html; charset=utf-8", include_str!("../ui/operator.html")) }))
        .route("/portal", get(|| async { page("text/html; charset=utf-8", include_str!("../ui/portal.html")) }))
        .route("/ui/app.css", get(|| async { page("text/css; charset=utf-8", include_str!("../ui/app.css")) }))
        .route(
            "/ui/common.js",
            get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/common.js")) }),
        )
        .route(
            "/ui/operator.js",
            get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/operator.js")) }),
        )
        .route(
            "/ui/portal.js",
            get(|| async { page("text/javascript; charset=utf-8", include_str!("../ui/portal.js")) }),
        )
}

#[cfg(test)]
mod tests {
    /// The Content-Security-Policy forbids inline styles and scripts. This keeps the pages honest.
    #[test]
    fn the_pages_use_no_inline_styles_scripts_or_html_injection() {
        let files = [
            ("operator.html", include_str!("../ui/operator.html")),
            ("portal.html", include_str!("../ui/portal.html")),
            ("common.js", include_str!("../ui/common.js")),
            ("operator.js", include_str!("../ui/operator.js")),
            ("portal.js", include_str!("../ui/portal.js")),
        ];
        for (name, text) in files {
            assert!(!text.contains("style:") || name.ends_with(".html"), "{name}: inline style attribute");
            assert!(!text.contains("innerHTML"), "{name}: innerHTML would let data become markup");
            assert!(!text.contains("insertAdjacentHTML"), "{name}: insertAdjacentHTML would let data become markup");
            assert!(!text.contains("eval("), "{name}: eval");
            assert!(!text.contains("document.write"), "{name}: document.write");
        }
        for html in [include_str!("../ui/operator.html"), include_str!("../ui/portal.html")] {
            assert!(!html.contains("style="), "inline style in html");
            assert!(!html.contains("<style"), "inline <style> in html");
            assert!(!html.contains("onclick="), "inline event handler in html");
            assert_eq!(html.matches("<script").count(), html.matches("<script src=").count(), "inline <script>");
        }
    }
}
