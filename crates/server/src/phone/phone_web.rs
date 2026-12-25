use std::net::TcpStream;

use crate::http;

pub(crate) fn serve(stream: &mut TcpStream, path: &str, gzip: bool, https_origin: Option<&str>) -> bool {
    let (content_type, body): (&str, &[u8]) = match path {
        "/" => (
            "text/html; charset=utf-8",
            include_bytes!(concat!(env!("OUT_DIR"), "/index.html")),
        ),
        "/webapp/startup.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../webapp/startup.js"),
        ),
        "/webapp/app.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!(concat!(env!("OUT_DIR"), "/app.js")),
        ),
        "/webapp/settings.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!(concat!(env!("OUT_DIR"), "/settings.js")),
        ),
        "/webapp/workspace.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!(concat!(env!("OUT_DIR"), "/workspace.js")),
        ),
        "/webapp/share.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!(concat!(env!("OUT_DIR"), "/share.js")),
        ),
        "/webapp/markdown.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!(concat!(env!("OUT_DIR"), "/markdown.js")),
        ),
        "/webapp/app.css" => (
            "text/css; charset=utf-8",
            include_bytes!(concat!(env!("OUT_DIR"), "/app.css")),
        ),
        "/webapp/manifest.webmanifest" => (
            "application/manifest+json",
            include_bytes!(concat!(env!("OUT_DIR"), "/manifest.webmanifest")),
        ),
        "/webapp/icon-192.png" => ("image/png", include_bytes!("../../webapp/icon-192.png")),
        "/webapp/icon-512.png" => ("image/png", include_bytes!("../../webapp/icon-512.png")),
        "/webapp/sw.js" => {
            let body = include_str!("../../webapp/sw.js")
                .replace("__HISYOCODE_VERSION__", env!("CARGO_PKG_VERSION"));
            let _ = http::write_text_response(
                stream,
                gzip,
                200,
                "ok",
                "text/javascript; charset=utf-8",
                &[
                    ("Service-Worker-Allowed", "/"),
                    ("Cache-Control", "no-cache"),
                ],
                body.as_bytes(),
            );
            return true;
        }
        _ => return false,
    };
    // A page opened over HTTP checks that it can reach the HTTPS address before moving there.
    let policy = format!("default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self' ws: wss: {}; manifest-src 'self'; worker-src 'self'; frame-ancestors 'none'; form-action 'self'; base-uri 'none'",
        https_origin.unwrap_or_default());
    let _ = http::write_text_response(
        stream, gzip && content_type != "image/png", 200, "ok", content_type,
        &[
            ("Cache-Control", "no-cache"),
            ("X-Content-Type-Options", "nosniff"),
            ("Referrer-Policy", "no-referrer"),
            ("Content-Security-Policy", &policy),
        ],
        body,
    );
    true
}

// Fetch Metadata describes the browser-visible origin even behind a TLS proxy.
// On older browsers, compare Origin to the request's Host.
pub(crate) fn secure_origin(
    origin: Option<&str>,
    host: Option<&str>,
    fetch_site: Option<&str>,
) -> Option<bool> {
    let raw = origin?;
    let origin = url::Url::parse(raw).ok()?;
    if !matches!(origin.scheme(), "http" | "https") || origin.origin().ascii_serialization() != raw
    {
        return None;
    }
    match fetch_site {
        Some("same-origin") => {}
        Some(_) => return None,
        None => {
            let expected = url::Url::parse(&format!("{}://{}", origin.scheme(), host?)).ok()?;
            if origin.origin() != expected.origin() {
                return None;
            }
        }
    }
    Some(origin.scheme() == "https")
}

pub(crate) fn token(cookies: &str) -> Option<&str> {
    cookies
        .split(';')
        .find_map(|cookie| cookie.trim().strip_prefix("hisyocode_web="))
}

pub(crate) fn cookie(token: &str, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("hisyocode_web={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=31536000{secure}")
}
