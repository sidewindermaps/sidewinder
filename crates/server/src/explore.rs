//! Embedded zero-credential local routing viewer served at `/`, `/explore`,
//! and `/demo` when `--explore` or `sidewinder demo` is enabled.

use axum::http::{HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Response};

const EXPLORE_HTML: &str = include_str!("explore.html");
const CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src https://tile.openstreetmap.org; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// Serves the self-contained interactive explorer HTML page with strict local
/// browser security headers.
pub(crate) async fn handler() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "no-referrer"),
            (HeaderName::from_static("content-security-policy"), CSP),
        ],
        EXPLORE_HTML,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::CSP;
    use crate::{App, router, test_util};
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use std::sync::Arc;
    use tower::ServiceExt;

    #[tokio::test]
    async fn explore_disabled_by_default_returns_404_on_root() {
        let app = Arc::new(App::new(test_util::fixture_graph()).with_workers(1));
        let r = router(app);
        for path in ["/", "/explore", "/demo"] {
            let res = r.clone().oneshot(Request::get(path).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn explore_enabled_serves_html_with_security_headers_on_root_explore_and_demo() {
        let app = Arc::new(App::new(test_util::fixture_graph()).with_workers(1).with_explore());
        let r = router(app);
        for path in ["/", "/explore", "/demo"] {
            let res = r.clone().oneshot(Request::get(path).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{path}");
            assert_eq!(res.headers()[header::CONTENT_TYPE], "text/html; charset=utf-8");
            assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(res.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert_eq!(res.headers()[header::X_FRAME_OPTIONS], "DENY");
            assert_eq!(res.headers()[header::REFERRER_POLICY], "no-referrer");
            assert_eq!(res.headers()["content-security-policy"], CSP);
            let bytes = to_bytes(res.into_body(), 256 * 1024).await.unwrap();
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(text.contains("<!doctype html>"), "{path}");
            assert!(text.contains("/v1/compare"), "{path}");
            assert!(text.contains("/v1/tradeoffs"), "{path}");
            assert!(text.contains("/v1/annotate"), "{path}");
        }
    }

    #[test]
    fn explore_html_lists_every_supported_tradeoff_objective_and_character_pref() {
        use sidewinder_core::graph::CHAR_CHANNEL_NAMES;
        use sidewinder_core::preferences::Mode;
        use sidewinder_core::tradeoffs::Objective;

        for mode in [Mode::Bike, Mode::Walk, Mode::Car] {
            for &obj in Objective::allowed_for_mode(mode) {
                let needle = format!("\"{}\"", obj.as_str());
                assert!(
                    super::EXPLORE_HTML.contains(&needle),
                    "explore.html missing {} objective {}",
                    mode.as_str(),
                    obj.as_str()
                );
            }
        }
        for &ch in &CHAR_CHANNEL_NAMES {
            let needle = format!("key: \"{ch}\"");
            assert!(
                super::EXPLORE_HTML.contains(&needle),
                "explore.html missing street-character preference slider {ch}"
            );
        }
    }
}
