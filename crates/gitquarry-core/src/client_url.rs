//! The address a client reached this server at, as its request tells it, for
//! the absolute URLs an answer carries.
//!
//! The server speaks no TLS, so the scheme is always what the reverse proxy in
//! front of it says in `X-Forwarded-Proto`.

use crate::app::AppContext;
use crate::storage::settings::get_settings;
use anyhow::Result;
use axum::http::uri::Authority;
use axum::http::{HeaderMap, HeaderValue, Uri, header};
use reqwest::Url;

const FORWARDED_PROTO: &str = "x-forwarded-proto";

/// The scheme the client used, by `X-Forwarded-Proto`: that of the first hop
/// if each proxy of a chain added its own (`https, http`), since that one faced
/// the client. `None` if the header is missing or names neither `http` nor
/// `https`, so its text never ends up in a URL.
///
/// A client can forge it. That only changes what the same client is answered.
pub fn forwarded_proto(headers: &HeaderMap) -> Option<&'static str> {
    let sent = headers.get(FORWARDED_PROTO)?.to_str().ok()?;
    let first = sent.split(',').next()?.trim();
    ["https", "http"]
        .into_iter()
        .find(|scheme| first.eq_ignore_ascii_case(scheme))
}

/// Scheme and host, with no trailing slash. `http` when the proxy names no
/// scheme, which is wrong behind one that terminates TLS, unless
/// [`settle_scheme`] ran on `headers` first. `None` without a `Host`, which
/// [`settle_host`] adds to an HTTP/2 request.
pub fn base_url(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    Some(format!("{}://{host}", forwarded_proto(headers).unwrap_or("http")))
}

/// The host alone, with no port, for the address of another port of this
/// server. An IPv6 one keeps its brackets. `None` without a `Host`, as in
/// [`base_url`], or with one that is no authority.
pub fn host_name(headers: &HeaderMap) -> Option<String> {
    let authority: Authority = headers.get(header::HOST)?.to_str().ok()?.parse().ok()?;
    Some(authority.host().to_string())
}

/// Gives `headers` the host that `uri` names if they have no `Host`: HTTP/2
/// carries it in `:authority`, which lands in the URI, as an absolute request
/// line does.
pub fn settle_host(headers: &mut HeaderMap, uri: &Uri) {
    if headers.contains_key(header::HOST) {
        return;
    }
    let named = uri.authority().map(|authority| {
        let authority = authority.as_str();
        authority.rsplit_once('@').map_or(authority, |(_, host)| host)
    });
    if let Some(host) = named.and_then(|host| HeaderValue::from_str(host).ok()) {
        headers.insert(header::HOST, host);
    }
}

/// Writes the scheme that [`base_url`] is to use into `headers` when the proxy
/// names none: that of the instance's `public_url`, as a client may not follow
/// to `http://` with the credentials it has for `https://`. Only when the
/// request came to that same host and port, as the server may also be reached
/// past the proxy, without TLS; `http` otherwise.
///
/// # Errors
///
/// A failed read of the settings. Guessing `http` instead would change the
/// `ETag` of every API resource, which covers its links.
pub async fn settle_scheme(ctx: &AppContext, headers: &mut HeaderMap) -> Result<()> {
    if forwarded_proto(headers).is_some() {
        return Ok(());
    }
    let Some(host) = headers.get(header::HOST).and_then(|host| host.to_str().ok()) else {
        return Ok(());
    };
    let (settings, _) = get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let is_https = settings
        .public_url
        .and_then(|url| Url::parse(url.trim()).ok())
        .is_some_and(|public| public.scheme() == "https" && is_at(&public, host));
    let scheme = if is_https { "https" } else { "http" };
    headers.insert(FORWARDED_PROTO, HeaderValue::from_static(scheme));
    Ok(())
}

/// Whether a request for `url` carries `host` in its `Host`, which leaves out
/// the scheme's default port or not.
fn is_at(url: &Url, host: &str) -> bool {
    Url::parse(&format!("{}://{host}", url.scheme())).is_ok_and(|asked| asked.origin() == url.origin())
}
