//! Browser security headers on every control-plane response (security
//! review S-L14).
//!
//! One layer over the whole router, so the SPA shell, the bundle, the JSON
//! API and the error envelopes all carry them:
//!
//! - `Content-Security-Policy`: the bundle is self-hosted, so scripts come
//!   from `'self'` only (the theme bootstrap is the file `/theme-init.js`,
//!   not an inline script). Styles allow `'unsafe-inline'` because the toast
//!   library injects a `<style>` element at runtime; the stylesheet and
//!   fonts come from Google Fonts. `frame-ancestors 'none'` stops a hosted
//!   site on the same registrable domain from framing the panel with the
//!   operator's `SameSite=Lax` session (clickjacking).
//! - `X-Frame-Options: DENY`: the same, for browsers without CSP level 2.
//! - `X-Content-Type-Options: nosniff`.
//! - `Strict-Transport-Security`, only when `public_url` is `https`.
//!
//! A header a handler already set is kept.

use axum::{
    extract::State,
    http::{header, HeaderName, HeaderValue},
    response::Response,
};

/// The panel's `Content-Security-Policy`.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; \
script-src 'self'; \
style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; \
font-src 'self' https://fonts.gstatic.com; \
img-src 'self' data:; \
connect-src 'self'; \
object-src 'none'; \
frame-ancestors 'none'; \
base-uri 'none'; \
form-action 'self'";

/// `Strict-Transport-Security` sent when `public_url` is `https` (one year;
/// no `includeSubDomains`: the panel does not own its parent's names).
pub const STRICT_TRANSPORT_SECURITY: &str = "max-age=31536000";

/// Whether HSTS is sent for this `public_url`.
#[must_use]
pub fn hsts_for(public_url: &url::Url) -> bool {
    public_url.scheme() == "https"
}

/// `map_response` layer: adds the headers above that the response lacks.
/// The state is [`hsts_for`] of the configured `public_url`.
pub async fn apply(State(hsts): State<bool>, mut res: Response) -> Response {
    let headers = res.headers_mut();
    let mut set = |name: HeaderName, value: &'static str| {
        headers
            .entry(name)
            .or_insert_with(|| HeaderValue::from_static(value));
    };
    set(header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY);
    set(header::X_FRAME_OPTIONS, "DENY");
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if hsts {
        set(header::STRICT_TRANSPORT_SECURITY, STRICT_TRANSPORT_SECURITY);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, routing::get, Router};
    use tower::ServiceExt;

    async fn headers_of(hsts: bool, preset: Option<&'static str>) -> axum::http::HeaderMap {
        let app = Router::new()
            .route(
                "/",
                get(move || async move {
                    let mut res = Response::new(Body::from("ok"));
                    if let Some(v) = preset {
                        res.headers_mut()
                            .insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(v));
                    }
                    res
                }),
            )
            .layer(axum::middleware::map_response_with_state(hsts, apply));
        let res = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        res.headers().clone()
    }

    #[tokio::test]
    async fn every_header_is_set_and_hsts_only_for_https() {
        let h = headers_of(false, None).await;
        assert_eq!(h[header::CONTENT_SECURITY_POLICY], CONTENT_SECURITY_POLICY);
        assert_eq!(h[header::X_FRAME_OPTIONS], "DENY");
        assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert!(h.get(header::STRICT_TRANSPORT_SECURITY).is_none());

        let h = headers_of(true, None).await;
        assert_eq!(
            h[header::STRICT_TRANSPORT_SECURITY],
            STRICT_TRANSPORT_SECURITY
        );
    }

    #[tokio::test]
    async fn a_handler_set_header_is_kept() {
        let h = headers_of(false, Some("default-src 'none'")).await;
        assert_eq!(h[header::CONTENT_SECURITY_POLICY], "default-src 'none'");
        assert_eq!(h.get_all(header::CONTENT_SECURITY_POLICY).iter().count(), 1);
    }

    #[test]
    fn hsts_follows_the_public_url_scheme() {
        assert!(hsts_for(&"https://panel.example/".parse().expect("url")));
        assert!(!hsts_for(&"http://127.0.0.1:7100/".parse().expect("url")));
    }

    #[test]
    fn the_policy_blocks_framing_and_inline_script() {
        assert!(CONTENT_SECURITY_POLICY.contains("frame-ancestors 'none'"));
        let script = CONTENT_SECURITY_POLICY
            .split(';')
            .map(str::trim)
            .find(|d| d.starts_with("script-src"))
            .expect("script-src");
        assert_eq!(script, "script-src 'self'");
    }
}
