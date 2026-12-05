//! The embedded Modemist web page and PWA static assets shared by both
//! `modemist-cap` (inside a module) and `modemist-host` (desktop/Android app).

use std::sync::OnceLock;

use axum::Router;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

const INDEX_HTML: &str = include_str!("../../../web/index.html");
const MANIFEST: &str = include_str!("../../../web/manifest.webmanifest");
const SW_TEMPLATE: &str = include_str!("../../../web/sw.js");
const ICON_192: &[u8] = include_bytes!("../../../web/icons/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../../../web/icons/icon-512.png");
const ICON_MASKABLE_512: &[u8] = include_bytes!("../../../web/icons/icon-maskable-512.png");
/// 180x180 opaque PNG icon for iOS Home Screen and `.mobileconfig` WebClip.
pub const APPLE_TOUCH_ICON: &[u8] = include_bytes!("../../../web/icons/apple-touch-icon.png");

/// FNV-1a 64-bit over the embedded shell assets so every web update yields a
/// distinct Service Worker cache name and triggers browser SW refresh.
fn shell_version() -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for chunk in [
        env!("CARGO_PKG_VERSION").as_bytes(),
        INDEX_HTML.as_bytes(),
        MANIFEST.as_bytes(),
        SW_TEMPLATE.as_bytes(),
        // the icons too: the worker serves them from its cache first
        ICON_192,
        ICON_512,
        ICON_MASKABLE_512,
        APPLE_TOUCH_ICON,
    ] {
        for &b in chunk {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    format!("{h:016x}")
}

fn sw_script() -> &'static str {
    static SW: OnceLock<String> = OnceLock::new();
    SW.get_or_init(|| SW_TEMPLATE.replace("__VERSION__", &shell_version()))
}

fn asset(body: impl IntoResponse, content_type: &'static str, cache_control: &'static str) -> Response {
    let mut r = body.into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_control));
    r
}

/// Routes for the page shell, PWA manifest, Service Worker, and icons.
pub fn routes() -> Router {
    Router::new()
        .route("/", get(|| async { asset(INDEX_HTML, "text/html; charset=utf-8", "no-cache") }))
        .route("/index.html", get(|| async { asset(INDEX_HTML, "text/html; charset=utf-8", "no-cache") }))
        .route(
            "/manifest.webmanifest",
            get(|| async { asset(MANIFEST, "application/manifest+json; charset=utf-8", "no-cache") }),
        )
        .route(
            "/sw.js",
            get(|| async {
                let mut r = asset(sw_script(), "application/javascript; charset=utf-8", "no-cache");
                r.headers_mut().insert("service-worker-allowed", HeaderValue::from_static("/"));
                r
            }),
        )
        .route("/icons/icon-192.png", get(|| async { asset(ICON_192, "image/png", "public, max-age=86400") }))
        .route("/icons/icon-512.png", get(|| async { asset(ICON_512, "image/png", "public, max-age=86400") }))
        .route(
            "/icons/icon-maskable-512.png",
            get(|| async { asset(ICON_MASKABLE_512, "image/png", "public, max-age=86400") }),
        )
        .route(
            "/icons/apple-touch-icon.png",
            get(|| async { asset(APPLE_TOUCH_ICON, "image/png", "public, max-age=86400") }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use tower::ServiceExt;

    async fn get_path(path: &str) -> (StatusCode, String, String, Vec<u8>) {
        let req = axum::http::Request::builder().uri(path).body(axum::body::Body::empty()).unwrap();
        let resp = routes().oneshot(req).await.unwrap();
        let status = resp.status();
        let ct = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let cc = resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap().to_vec();
        (status, ct, cc, body)
    }

    #[tokio::test]
    async fn pwa_assets_served() {
        let (st, ct, cc, html) = get_path("/").await;
        assert_eq!(st, StatusCode::OK);
        assert!(ct.starts_with("text/html"), "{ct}");
        assert_eq!(cc, "no-cache");
        assert!(std::str::from_utf8(&html).unwrap().contains("/manifest.webmanifest"));

        let (st, ct, _, manifest) = get_path("/manifest.webmanifest").await;
        assert_eq!(st, StatusCode::OK);
        assert!(ct.starts_with("application/manifest+json"), "{ct}");
        let v: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
        assert_eq!(v["display"], "standalone");
        assert_eq!(v["start_url"], "/");

        let (st, ct, cc, sw) = get_path("/sw.js").await;
        assert_eq!(st, StatusCode::OK);
        assert!(ct.starts_with("application/javascript"), "{ct}");
        assert_eq!(cc, "no-cache");
        let sw_str = std::str::from_utf8(&sw).unwrap();
        assert!(!sw_str.contains("__VERSION__"), "sw.js version placeholder was not substituted");
        assert!(sw_str.contains("modemist-shell-"));

        for p in [
            "/icons/icon-192.png",
            "/icons/icon-512.png",
            "/icons/icon-maskable-512.png",
            "/icons/apple-touch-icon.png",
        ] {
            let (st, ct, _, png) = get_path(p).await;
            assert_eq!(st, StatusCode::OK, "{p}");
            assert_eq!(ct, "image/png", "{p}");
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "{p} is not a PNG");
        }
    }
}
