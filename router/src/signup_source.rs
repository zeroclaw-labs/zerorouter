//! First landing before portal signup. All fields are optional, browser-supplied
//! reporting metadata. Never use them for authorization or billing.
use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, Uri, header},
    middleware::Next,
    response::Response,
};
use reqwest::Url;
use serde_json::{Map, Value};

use crate::{oidc::oidc_cookie_value, web::WebCtx};

const COOKIE: &str = "zr_signup_source";
const FIELDS: [&str; 4] = ["referrer_host", "utm_source", "utm_medium", "utm_campaign"];

fn host(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.domain()
        .filter(|domain| valid_host(domain))
        .map(str::to_owned)
}

fn valid_host(s: &str) -> bool {
    s.len() <= 253
        && s.contains('.')
        && s.parse::<std::net::IpAddr>().is_err()
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn valid_tag(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn first_landing(ctx: &WebCtx, headers: &HeaderMap, uri: &Uri) -> String {
    let mut parts: [String; 4] = Default::default();
    if let Some(domain) = headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(host)
    {
        let portal = host(&ctx.config.public_base_url);
        let issuer = ctx
            .config
            .oidc
            .as_ref()
            .and_then(|oidc| host(&oidc.issuer_url));
        if Some(&domain) != portal.as_ref() && Some(&domain) != issuer.as_ref() {
            parts[0] = domain;
        }
    }
    if let Ok(mut url) = Url::parse(&ctx.config.public_base_url) {
        url.set_query(uri.query());
        for (key, value) in url.query_pairs() {
            if let Some(i) = FIELDS[1..].iter().position(|field| *field == key)
                && parts[i + 1].is_empty()
                && valid_tag(&value)
            {
                parts[i + 1] = value.into_owned();
            }
        }
    }
    // Four empty fields explicitly remember an unknown first visit.
    parts.join("~")
}

fn metadata(raw: &str) -> Option<Value> {
    let parts: [&str; 4] = raw.split('~').collect::<Vec<_>>().try_into().ok()?;
    let mut values = Map::new();
    for (i, value) in parts.into_iter().enumerate() {
        if (i == 0 && valid_host(value)) || (i > 0 && valid_tag(value)) {
            values.insert(FIELDS[i].into(), Value::String(value.into()));
        }
    }
    (!values.is_empty()).then_some(Value::Object(values))
}

fn cookie(raw: &str, age: u32, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{COOKIE}={raw}; Path=/; Max-Age={age}; HttpOnly; SameSite=Lax{secure}"
    ))
    .expect("source contains only bounded cookie-safe fields")
}

pub(crate) fn for_login(
    ctx: &WebCtx,
    headers: &HeaderMap,
    uri: &Uri,
) -> (Option<Value>, Option<HeaderValue>) {
    if let Some(raw) = oidc_cookie_value(headers, COOKIE) {
        return (metadata(&raw), None);
    }
    let raw = first_landing(ctx, headers, uri);
    (
        metadata(&raw),
        Some(cookie(&raw, 86400, ctx.config.secure_cookies)),
    )
}

pub(crate) fn clear(secure: bool) -> HeaderValue {
    cookie("", 0, secure)
}

pub async fn capture_landing(State(ctx): State<WebCtx>, request: Request, next: Next) -> Response {
    // Capture document navigations only. Fetches and missing assets can also
    // reach the SPA fallback, but are not a visit to the portal.
    let accepts_html = request
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|s| s.split(';').next().unwrap_or("").trim() == "text/html")
        });
    let landing = (request.method() == Method::GET
        && accepts_html
        && ctx.config.oidc.is_some()
        && !request.uri().path().starts_with("/assets/")
        && oidc_cookie_value(request.headers(), crate::session::SESSION_COOKIE).is_none()
        && oidc_cookie_value(request.headers(), COOKIE).is_none())
    .then(|| first_landing(&ctx, request.headers(), request.uri()));
    let mut response = next.run(request).await;
    let html = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    if let Some(raw) = landing.filter(|_| {
        (html && response.status().is_success())
            || response.status() == axum::http::StatusCode::NOT_MODIFIED
    }) {
        response.headers_mut().append(
            header::SET_COOKIE,
            cookie(&raw, 86400, ctx.config.secure_cookies),
        );
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bounded_labels_and_hostnames_survive() {
        assert_eq!(
            host("https://news.example.org/story?email=private#section").as_deref(),
            Some("news.example.org")
        );
        assert_eq!(
            metadata("github.com~github~docs~quickstart"),
            Some(serde_json::json!({
                "referrer_host":"github.com","utm_source":"github","utm_medium":"docs","utm_campaign":"quickstart"
            }))
        );
        assert_eq!(metadata("127.0.0.1~a@b.example~~https://secret"), None);
        assert_eq!(metadata("~~~"), None);
        assert_eq!(metadata("x~y"), None);
        assert!(!valid_tag(&"x".repeat(65)));
    }
}
