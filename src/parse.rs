//! Port of the Go `parse.go` source URL resolvers.
//!
//! Each resolver turns a user-supplied source URL (Twitter/X, Instagram,
//! Imgur, Streamable, Gfycat, Flickr, Tistory, Reddit) into a map of
//! downloadable media URL -> suggested filename, mirroring the Go
//! `map[string]string` results and error strings.
//!
//! The Go version reached Twitter through an authenticated
//! `twitter-scraper` session and Instagram through an authenticated
//! `goinsta` client. Those libraries have no Rust equivalents in the
//! dependency set, so the equivalent public behaviour is implemented
//! directly with `reqwest`:
//!
//! * Twitter/X statuses are resolved through public guest/embed
//!   endpoints (FxTwitter's status API, the syndication
//!   `tweet-result` endpoint, the `platform.twitter.com` embed page,
//!   and finally the `og:image`/`og:video` meta tags of the status
//!   page), tried in that order.
//! * Instagram posts are resolved through the public `?__a=1&__d=dis`
//!   JSON payload when available (which preserves carousels and the
//!   owner username), falling back to the `og:image`/`og:video` meta
//!   tags of the post/embed pages.
//!
//! All failures are returned as graceful `anyhow::Error`s; no network
//! path unwraps. Error messages keep the Go wording where callers
//! depend on it (for example `No status found` / `suspended` from the
//! Twitter resolver, which `downloads` uses to decide whether to log).
//!
//! Configuration is read through `crate::config::get()` with
//! snake_case fields mirroring the Go `configuration` struct (see
//! [`config_snapshot`]). Only the values the resolvers actually need
//! are captured there: the debug flag, the Flickr API key, and the
//! Twitter/Instagram proxy settings. The Discord-message argument
//! the Go resolvers accepted for `pruneCompletedLinks` is handled by
//! the caller's dispatch layer in Rust, so these functions take no
//! message parameter; media-link expansion equivalent to the Go
//! recursive `getParsedLinks` call for Twitter CDN URLs is done
//! internally by [`expand_media_url`].

use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use regex::Regex;
use reqwest::header::{ACCEPT, CONTENT_TYPE, LOCATION, USER_AGENT};
use reqwest::{Client, Proxy, StatusCode};
use scraper::{Html, Selector};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::time::sleep;
use url::Url;

const IMGUR_CLIENT_ID: &str = "08af502a9e70d65";
/// Firefox UA used for every outbound request (Go `sneakyUserAgent`).
pub(crate) const SNEAKY_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:122.0) Gecko/20100101 Firefox/122.0";

/// Tests that exercise the resolvers against a local axum server may opt in to
/// private addresses explicitly; release builds have no such switch.
#[cfg(test)]
static ALLOW_PRIVATE_TEST_HOSTS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
fn set_allow_private_test_hosts(allow: bool) {
    ALLOW_PRIVATE_TEST_HOSTS.store(allow, std::sync::atomic::Ordering::SeqCst);
}

// ---------------------------------------------------------------------
// Configuration snapshot
// ---------------------------------------------------------------------

/// Owned copy of exactly the configuration values the resolvers use.
/// Capturing it up front (instead of holding the config reference)
/// keeps no lock/guard alive across `.await` points.
struct ConfigSnapshot {
    debug: bool,
    flickr_api_key: String,
    twitter_proxy: String,
    instagram_proxy: String,
    instagram_proxy_insecure: bool,
    instagram_proxy_force_http2: bool,
}

fn config_snapshot() -> ConfigSnapshot {
    let cfg = crate::config::get();
    ConfigSnapshot {
        debug: cfg.debug,
        flickr_api_key: cfg.credentials.flickr_api_key.clone(),
        twitter_proxy: cfg.credentials.twitter_proxy.clone(),
        instagram_proxy: cfg.credentials.instagram_proxy.clone(),
        instagram_proxy_insecure: cfg.credentials.instagram_proxy_insecure.unwrap_or(false),
        instagram_proxy_force_http2: cfg.credentials.instagram_proxy_force_http2.unwrap_or(false),
    }
}

// ---------------------------------------------------------------------
// HTTP helpers (mirror common.go getJSON / getJSONwithHeaders)
// ---------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct ResolverHttpClient {
    proxy: Option<String>,
    insecure: bool,
    force_http2: bool,
}

impl ResolverHttpClient {
    fn build_for_target(&self, host: &str, addresses: &[std::net::SocketAddr]) -> Result<Client> {
        let mut builder = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(SNEAKY_USER_AGENT)
            // BUGFIX(review-2026-12): a redirect would otherwise cause reqwest
            // to resolve and connect to a new host without this request's DNS
            // validation. Redirects are handled only by explicitly guarded
            // paths (such as Flickr's short-link resolver).
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(host, addresses);
        if let Some(raw) = self.proxy.as_deref() {
            let url = Url::parse(raw).context("invalid proxy URL in configuration")?;
            builder = builder.proxy(Proxy::all(url).context("invalid proxy URL in configuration")?);
        }
        if self.insecure {
            builder = builder.danger_accept_invalid_certs(true);
        }
        if self.force_http2 {
            builder = builder.http2_prior_knowledge();
        }
        Ok(builder.build()?)
    }
}

fn build_http_client(
    proxy: Option<&str>,
    insecure: bool,
    force_http2: bool,
) -> Result<ResolverHttpClient> {
    let proxy = proxy
        .map(str::trim)
        .filter(|proxy| !proxy.is_empty())
        .map(str::to_string);
    if let Some(raw) = &proxy {
        let url = Url::parse(raw).context("invalid proxy URL in configuration")?;
        Proxy::all(url).context("invalid proxy URL in configuration")?;
    }
    Ok(ResolverHttpClient {
        proxy,
        insecure,
        force_http2,
    })
}

/// Client honouring a configured proxy, falling back to the shared
/// direct client (with a warning) if the proxy cannot be built. This
/// mirrors the Go behaviour of logging a proxy error and continuing.
fn http_client_with_proxy(proxy: &str, insecure: bool, force_http2: bool) -> ResolverHttpClient {
    match build_http_client(Some(proxy), insecure, force_http2) {
        Ok(client) => client,
        Err(e) => {
            tracing::warn!(
                "Failed to build proxied HTTP client, falling back to a direct connection: {e}"
            );
            json_http_client().clone()
        }
    }
}

/// Shared 30-second JSON client, mirroring Go's `jsonHTTPClient`.
fn json_http_client() -> &'static ResolverHttpClient {
    static CLIENT: OnceLock<ResolverHttpClient> = OnceLock::new();
    CLIENT.get_or_init(ResolverHttpClient::default)
}

/// `scheme://host/path` with no query or userinfo, so error messages
/// never leak signed/query parameters (e.g. a Flickr API key).
fn safe_json_endpoint(raw_url: &str) -> String {
    match Url::parse(raw_url) {
        Ok(parsed) if parsed.host_str().is_some() => match parsed.host_str() {
            Some(host) => format!("{}://{}{}", parsed.scheme(), host, parsed.path()),
            None => "request URL".to_string(),
        },
        _ => "request URL".to_string(),
    }
}

fn describe_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connection failed"
    } else if err.is_status() {
        "unexpected status"
    } else if err.is_body() {
        "body error"
    } else if err.is_decode() {
        "decode error"
    } else {
        "request failed"
    }
}

/// Mirrors Go's `safeJSONRequestError`: when the URL carries a query
/// string or userinfo, reqwest errors (which embed the full URL) are
/// replaced by a sanitized message; otherwise the error propagates.
fn safe_json_request_error(raw_url: &str, err: reqwest::Error) -> anyhow::Error {
    let must_sanitize = match Url::parse(raw_url) {
        Ok(parsed) => {
            parsed.query().is_some() || !parsed.username().is_empty() || parsed.password().is_some()
        }
        Err(_) => true,
    };
    if must_sanitize {
        anyhow!(
            "GET {}: request failed ({})",
            safe_json_endpoint(raw_url),
            describe_reqwest_error(&err)
        )
    } else {
        anyhow::Error::from(err)
    }
}

fn check_status(url: &str, status: StatusCode) -> Result<()> {
    // Go: < 200 or >= 300 is an error.
    if (200..300).contains(&status.as_u16()) {
        Ok(())
    } else {
        bail!(
            "GET {}: unexpected HTTP status {}",
            safe_json_endpoint(url),
            status
        )
    }
}

/// Sends a JSON GET and returns the status plus a size-capped body.
///
/// The request URL is resolved once, validated, and pinned in reqwest; the
/// response body is never allowed to exceed [`MAX_RESOLVER_BODY`].
///
/// BUGFIX(final #1): JSON resolver fetches used to call `send()` + `json()`
/// directly, so a redirect (or DNS answer) could reach loopback/link-local
/// metadata addresses and an unbounded response could exhaust memory. They now
/// share the text path's guard and size cap.
async fn get_json_bytes_with_headers(
    client: &ResolverHttpClient,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<(StatusCode, Vec<u8>)> {
    let resp = send_with_guarded_redirects(client, url, headers).await?;
    let status = resp.status();
    let body = read_resolver_body(resp, url).await?;
    Ok((status, body))
}

/// Maximum redirect hops, matching Go's `http.Client` default (10).
const MAX_RESOLVER_REDIRECTS: usize = 10;

/// Sends a GET and follows redirects manually, re-validating every hop
/// against the public-address policy. reqwest's own redirect handling is
/// disabled because it would connect to a new host without that validation.
/// Headers Go treats as sensitive are dropped on cross-host hops.
async fn send_with_guarded_redirects(
    client: &ResolverHttpClient,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<reqwest::Response> {
    let mut current = Url::parse(url).map_err(|err| anyhow!("invalid resolver URL: {err}"))?;
    let mut headers: Vec<(&str, &str)> = headers.to_vec();
    for _ in 0..=MAX_RESOLVER_REDIRECTS {
        let (host, addresses) = resolve_public_resolver_url(current.as_str()).await?;
        let pinned_client = client.build_for_target(&host, &addresses)?;
        let mut request = pinned_client.get(current.clone());
        for (key, value) in &headers {
            request = request.header(*key, *value);
        }
        let resp = request
            .send()
            .await
            .map_err(|e| safe_json_request_error(url, e))?;
        if !resp.status().is_redirection() {
            return Ok(resp);
        }
        let Some(location) = resp.headers().get(reqwest::header::LOCATION) else {
            return Ok(resp);
        };
        let location = location.to_str().map_err(|_| {
            anyhow!(
                "GET {}: redirect location is not valid UTF-8",
                safe_json_endpoint(url)
            )
        })?;
        let next = current.join(location).map_err(|err| {
            anyhow!(
                "GET {}: invalid redirect location ({err})",
                safe_json_endpoint(url)
            )
        })?;
        if next.host_str() != current.host_str() {
            headers.retain(|(key, _)| {
                !matches!(
                    key.to_ascii_lowercase().as_str(),
                    "authorization" | "cookie" | "proxy-authorization"
                )
            });
        }
        current = next;
    }
    bail!(
        "GET {}: stopped after {MAX_RESOLVER_REDIRECTS} redirects",
        safe_json_endpoint(url)
    )
}

fn decode_json<T: DeserializeOwned>(url: &str, body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).map_err(|e| {
        anyhow!(
            "GET {}: failed to decode JSON response ({e})",
            safe_json_endpoint(url)
        )
    })
}

async fn get_json_with_headers<T: DeserializeOwned>(
    client: &ResolverHttpClient,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<T> {
    let (status, body) = get_json_bytes_with_headers(client, url, headers).await?;
    check_status(url, status)?;
    decode_json(url, &body)
}

async fn get_json<T: DeserializeOwned>(url: &str) -> Result<T> {
    get_json_with_headers(json_http_client(), url, &[]).await
}

struct TextResponse {
    status: StatusCode,
    content_type: String,
    final_url: Url,
    body: String,
}

/// Maximum resolver response body kept in memory (8 MiB).
const MAX_RESOLVER_BODY: usize = 8 * 1024 * 1024;

/// Reject resolver URLs whose host resolves to loopback/private/link-local or
/// another non-public address.
///
/// BUGFIX(review #6): the media resolvers accepted any host matching their
/// regex (for example `http://localhost/123` or `http://169.254.169.254/123`),
/// turning a Discord message into an SSRF request. This applies the same
/// public-address policy as the download path before any request is sent.
async fn resolve_public_resolver_url(url: &str) -> Result<(String, Vec<std::net::SocketAddr>)> {
    // BUGFIX(review3 #5): never put the raw URL in an error. It can carry
    // secrets in the query (Flickr api_key, tokens) and this error is logged.
    let parsed = Url::parse(url).map_err(|err| anyhow!("invalid resolver URL: {err}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        bail!("resolver URL uses unsupported scheme {:?}", parsed.scheme());
    }
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| anyhow!("resolver URL is missing a host"))?
        .to_string();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| anyhow!("resolver URL has no valid port"))?;
    let addresses = tokio::net::lookup_host((host.as_str(), port))
        .await
        .with_context(|| format!("resolve resolver host {host}"))?
        .collect::<Vec<_>>();
    #[cfg(test)]
    let private_allowed = ALLOW_PRIVATE_TEST_HOSTS.load(std::sync::atomic::Ordering::SeqCst);
    #[cfg(not(test))]
    let private_allowed = false;
    if addresses.is_empty()
        || (!private_allowed
            && addresses
                .iter()
                .any(|address| !crate::downloads::is_public_unicast(address.ip())))
    {
        bail!("resolver host {host} resolves to a non-public address");
    }
    Ok((host, addresses))
}

async fn ensure_public_resolver_url(url: &str) -> Result<()> {
    resolve_public_resolver_url(url).await.map(|_| ())
}

/// Streams a response body into memory, rejecting anything over
/// [`MAX_RESOLVER_BODY`].
async fn read_resolver_body(resp: reqwest::Response, url: &str) -> Result<Vec<u8>> {
    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            anyhow!(
                "GET {}: failed to read response body ({})",
                safe_json_endpoint(url),
                describe_reqwest_error(&e)
            )
        })?;
        if body.len().saturating_add(chunk.len()) > MAX_RESOLVER_BODY {
            bail!(
                "GET {}: response body exceeds the {} byte resolver limit",
                safe_json_endpoint(url),
                MAX_RESOLVER_BODY
            );
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// GET a text/HTML document. Non-2xx statuses are returned to the
/// caller (which decides how to report them, mirroring the Go code);
/// only transport failures are errors here.
async fn get_text_with_headers(
    client: &ResolverHttpClient,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<TextResponse> {
    let resp = send_with_guarded_redirects(client, url, headers).await?;
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let final_url = resp.url().clone();
    // Every redirect hop was re-validated before being requested, so the
    // final URL is still subject to the public-address policy.
    let body = read_resolver_body(resp, url).await?;
    Ok(TextResponse {
        status,
        content_type,
        final_url,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn push_unique(urls: &mut Vec<String>, url: &str) {
    let url = url.trim();
    if !url.is_empty() && !urls.iter().any(|u| u == url) {
        urls.push(url.to_string());
    }
}

// ---------------------------------------------------------------------
// Regexes (from regex.go, compiled once)
// ---------------------------------------------------------------------

fn twitter_status_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^http(s?):\/\/(www\.)?(?:twitter\.com|x\.com)\/([A-Za-z0-9-_\.]+\/status\/|statuses\/|i\/web\/status\/)([0-9]+)\/?(?:\?[^#]*)?(?:#.*)?$",
        )
        .expect("static Twitter status regex must compile")
    })
}

fn streamable_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^http(s?):\/\/(www\.)?streamable\.com\/([0-9a-z]+)$")
            .expect("static Streamable regex must compile")
    })
}

fn flickr_photo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^http(s)?:\/\/(www\.)?flickr\.com\/photos\/([0-9]+)@([A-Z0-9]+)\/([0-9]+)(\/)?(\/in\/album-([0-9]+)(\/)?)?$",
        )
        .expect("static Flickr photo regex must compile")
    })
}

fn flickr_album_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^http(s)?:\/\/(www\.)?flickr\.com\/photos\/(([0-9]+)@([A-Z0-9]+)|[A-Za-z0-9]+)\/(albums\/(with\/)?|(sets\/)?)([0-9]+)(\/)?$",
        )
        .expect("static Flickr album regex must compile")
    })
}

fn tistory_legacy_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^http(s?):\/\/[a-z0-9]+\.uf\.tistory\.com\/(image|original)\/[A-Z0-9]+$")
            .expect("static Tistory legacy regex must compile")
    })
}

fn tistory_legacy_with_cdn_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^http(s)?:\/\/[0-9a-z]+.daumcdn.net\/[a-z]+\/[a-zA-Z0-9\.]+\/\?scode=mtistory&fname=http(s?)%3A%2F%2F[a-z0-9]+\.uf\.tistory\.com%2F(image|original)%2F[A-Z0-9]+$")
            .expect("static Tistory CDN regex must compile")
    })
}

fn imgur_subreddit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(r/[^/]+/)").expect("static Imgur subreddit regex must compile"))
}

fn imgur_anchor_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(#[A-Za-z0-9]+)?$").expect("static Imgur anchor regex must compile")
    })
}

// ---------------------------------------------------------------------
// filenameFromURL (common-str.go)
// ---------------------------------------------------------------------

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(value) = u8::from_str_radix(hex, 16) {
                    out.push(value);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Go `path.Base` semantics for the cases filename extraction hits.
fn path_base(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        if path.is_empty() {
            return Some(".");
        }
        return Some("/");
    }
    trimmed.rsplit('/').next()
}

fn filename_from_url(input_url: &str) -> String {
    if let Ok(parsed) = Url::parse(input_url) {
        if !parsed.path().is_empty() {
            let decoded = percent_decode(parsed.path());
            if let Some(base) = path_base(&decoded) {
                if base != "." && base != "/" {
                    return base.to_string();
                }
            }
        }
    }
    let without_fragment = input_url.split('#').next().unwrap_or("");
    let without_query = without_fragment.split('?').next().unwrap_or("");
    match path_base(without_query) {
        Some(base) => base.to_string(),
        None => ".".to_string(),
    }
}

/// Go `url.QueryEscape` equivalent (space -> '+', unreserved kept).
fn query_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

fn is_twitter_media_host(host: &str) -> bool {
    let host = host.to_lowercase();
    host == "pbs.twimg.com" || (host.starts_with("pbs-") && host.ends_with(".twimg.com"))
}

// ---------------------------------------------------------------------
// Twitter / X
// ---------------------------------------------------------------------

/// Port of Go `getTwitterUrls`: normalize a direct `pbs*.twimg.com`
/// media URL to its original-size form (`name=orig` query parameter,
/// or the legacy `:orig` path suffix).
pub fn get_twitter_urls(input_url: &str) -> Result<HashMap<String, String>> {
    let mut parsed =
        Url::parse(input_url).map_err(|e| anyhow!("unable to parse Twitter media URL: {e}"))?;
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    if !is_twitter_media_host(&host) {
        bail!("URL is not a Twitter media URL");
    }

    parsed.set_fragment(None);
    // BUGFIX(review3 #21): Go uses `query.Get("format")`, i.e. only the
    // first value; any later non-empty duplicate must not switch modes.
    let format_present = parsed
        .query_pairs()
        .find(|(key, _)| key == "format")
        .is_some_and(|(_, value)| !value.is_empty());
    if format_present {
        // Mirror Go: Values.Set("name", "orig") then Encode(), which
        // sorts pairs by key.
        let mut pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let mut name_set = false;
        pairs.retain(|(k, _)| {
            if k == "name" {
                if name_set {
                    return false;
                }
                name_set = true;
            }
            true
        });
        if name_set {
            for pair in pairs.iter_mut() {
                if pair.0 == "name" {
                    pair.1 = "orig".to_string();
                    break;
                }
            }
        } else {
            pairs.push(("name".to_string(), "orig".to_string()));
        }
        // Go's url.Values.Encode sorts by key *and* value.
        pairs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in &pairs {
            serializer.append_pair(k, v);
        }
        parsed.set_query(Some(&serializer.finish()));
    } else {
        // Older Twitter media URLs use a :large/:orig suffix instead
        // of query parameters.
        let path = parsed.path().to_string();
        let last_slash = path.rfind('/').unwrap_or(0);
        let truncated = match path.rfind(':') {
            Some(colon) if colon > last_slash => &path[..colon],
            _ => &path,
        };
        let new_path = format!("{truncated}:orig");
        parsed.set_path(&new_path);
    }

    let media_url = parsed.to_string();
    let filename = filename_from_url(&media_url);
    Ok(HashMap::from([(media_url, filename)]))
}

/// Expand one media URL the way the Go code's recursive
/// `getParsedLinks` call did for tweet media: direct Twitter CDN
/// (pbs) URLs are normalized via [`get_twitter_urls`]; everything
/// else passes through with an empty suggested filename (the
/// downloader derives it from the final response URL).
fn expand_media_url(url: &str, links: &mut HashMap<String, String>) {
    let is_pbs = Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .map(|h| is_twitter_media_host(&h))
        .unwrap_or(false);
    if is_pbs {
        match get_twitter_urls(url) {
            Ok(found) => {
                for (found_url, filename) in found {
                    links.insert(found_url, filename);
                }
                return;
            }
            Err(e) => {
                tracing::debug!("Twitter media URL normalization failed for {url}: {e}");
            }
        }
    }
    links.entry(url.to_string()).or_insert_with(String::new);
}

// --- FxTwitter (public status API) ---

#[derive(Deserialize, Default)]
struct FxTwitterResponse {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    tweet: Option<FxTweet>,
}

#[derive(Deserialize, Default)]
struct FxTweet {
    #[serde(default)]
    media: Option<FxMedia>,
}

#[derive(Deserialize, Default)]
struct FxMedia {
    #[serde(default)]
    all: Vec<FxMediaItem>,
}

#[derive(Deserialize, Default)]
struct FxMediaItem {
    #[serde(rename = "type", default)]
    media_type: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    variants: Vec<FxVariant>,
}

#[derive(Deserialize, Default)]
struct FxVariant {
    #[serde(default)]
    url: String,
    #[serde(default)]
    bitrate: Option<i64>,
}

fn fx_is_suspended(message: &str) -> bool {
    message.to_lowercase().contains("suspend")
}

async fn fetch_twitter_media_fxtwitter(
    client: &ResolverHttpClient,
    tweet_id: &str,
) -> Result<Vec<String>> {
    let url = format!("https://api.fxtwitter.com/status/{tweet_id}");
    // BUGFIX(final #1): guarded and size-capped like every other resolver
    // fetch. The status is deliberately not checked here: a 404 body still
    // carries the code/message used below.
    let (status, body) = get_json_bytes_with_headers(client, &url, &[]).await?;
    let parsed: FxTwitterResponse = decode_json(&url, &body)?;

    let mut urls = Vec::new();
    if let Some(tweet) = parsed.tweet {
        if let Some(media) = tweet.media {
            for item in media.all {
                let chosen = if item.media_type == "video" || !item.variants.is_empty() {
                    item.variants
                        .iter()
                        .filter(|v| !v.url.is_empty())
                        .max_by_key(|v| v.bitrate.unwrap_or(0))
                        .map(|v| v.url.clone())
                        .unwrap_or_default()
                } else {
                    item.url.clone()
                };
                let chosen = if chosen.is_empty() && !item.url.is_empty() {
                    item.url.clone()
                } else {
                    chosen
                };
                push_unique(&mut urls, &chosen);
            }
        }
        return Ok(urls);
    }

    // No tweet payload: surface a Go-compatible error. downloads.go
    // suppresses log noise for messages containing "suspended" or
    // "No status found", so preserve those substrings.
    if parsed.code == 404 || status == StatusCode::NOT_FOUND {
        bail!("No status found for tweet {tweet_id}");
    }
    if fx_is_suspended(&parsed.message) {
        bail!("suspended: {}", parsed.message);
    }
    if !status.is_success() {
        bail!(
            "FxTwitter returned HTTP status {status}: {}",
            parsed.message
        );
    }
    bail!(
        "FxTwitter returned code {}: {}",
        parsed.code,
        parsed.message
    )
}

// --- Syndication tweet-result endpoint ---

#[derive(Deserialize, Default)]
struct SyndicationResponse {
    #[serde(rename = "mediaDetails", default)]
    media_details: Vec<SyndicationMedia>,
}

#[derive(Deserialize, Default)]
struct SyndicationMedia {
    #[serde(rename = "media_url_https", default)]
    media_url_https: String,
    #[serde(rename = "media_url", default)]
    media_url: String,
    #[serde(default)]
    video_info: Option<SyndicationVideoInfo>,
}

#[derive(Deserialize, Default)]
struct SyndicationVideoInfo {
    #[serde(default)]
    variants: Vec<SyndicationVariant>,
}

#[derive(Deserialize, Default)]
struct SyndicationVariant {
    #[serde(rename = "content_type", default)]
    content_type: String,
    #[serde(default)]
    bitrate: Option<i64>,
    #[serde(default)]
    url: String,
}

async fn fetch_twitter_media_syndication(
    client: &ResolverHttpClient,
    tweet_id: &str,
) -> Result<Vec<String>> {
    let url =
        format!("https://cdn.syndication.twimg.com/tweet-result?id={tweet_id}&lang=en&token=0");
    // BUGFIX(final #1): guarded and size-capped like every other resolver
    // fetch.
    let parsed: SyndicationResponse = get_json_with_headers(client, &url, &[]).await?;

    let mut urls = Vec::new();
    for detail in parsed.media_details {
        let mut chosen = String::new();
        if let Some(info) = detail.video_info {
            chosen = info
                .variants
                .iter()
                .filter(|v| {
                    !v.url.is_empty() && (v.content_type.contains("mp4") || v.bitrate.is_some())
                })
                .max_by_key(|v| v.bitrate.unwrap_or(0))
                .map(|v| v.url.clone())
                .unwrap_or_default();
        }
        if chosen.is_empty() {
            chosen = detail.media_url_https.clone();
        }
        if chosen.is_empty() {
            chosen = detail.media_url.clone();
        }
        push_unique(&mut urls, &chosen);
    }
    Ok(urls)
}

// --- HTML scraping helpers (scraper in place of goquery) ---

fn meta_contents(doc: &Html, selector_str: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(selector) = Selector::parse(selector_str) {
        for el in doc.select(&selector) {
            if let Some(content) = el.value().attr("content") {
                let content = content.trim();
                if !content.is_empty() {
                    out.push(content.to_string());
                }
            }
        }
    }
    out
}

fn collect_attr_urls(doc: &Html, selector_str: &str, attr: &str, out: &mut Vec<String>) {
    if let Ok(selector) = Selector::parse(selector_str) {
        for el in doc.select(&selector) {
            if let Some(value) = el.value().attr(attr) {
                push_unique(out, value);
            }
        }
    }
}

fn host_ends_with(url: &str, suffix: &str) -> bool {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .map(|h| h == suffix || h.ends_with(&format!(".{suffix}")))
        .unwrap_or(false)
}

async fn fetch_twitter_media_embed(
    client: &ResolverHttpClient,
    tweet_id: &str,
) -> Result<Vec<String>> {
    let url = format!("https://platform.twitter.com/embed/Tweet.html?id={tweet_id}");
    let resp = get_text_with_headers(
        client,
        &url,
        &[
            (USER_AGENT.as_str(), SNEAKY_USER_AGENT),
            (ACCEPT.as_str(), "text/html"),
        ],
    )
    .await?;
    if !resp.status.is_success() {
        bail!("Twitter embed page returned HTTP status {}", resp.status);
    }
    let doc = Html::parse_document(&resp.body);
    let mut urls = Vec::new();
    collect_attr_urls(&doc, "img[src*=\"pbs.twimg.com\"]", "src", &mut urls);
    collect_attr_urls(&doc, "source[src*=\"video.twimg.com\"]", "src", &mut urls);
    collect_attr_urls(&doc, "video[src*=\"video.twimg.com\"]", "src", &mut urls);
    urls.retain(|u| host_ends_with(u, "twimg.com"));
    Ok(urls)
}

async fn fetch_twitter_media_og(
    client: &ResolverHttpClient,
    tweet_id: &str,
) -> Result<Vec<String>> {
    let url = format!("https://x.com/i/web/status/{tweet_id}");
    let resp = get_text_with_headers(
        client,
        &url,
        &[
            (USER_AGENT.as_str(), SNEAKY_USER_AGENT),
            (ACCEPT.as_str(), "text/html"),
        ],
    )
    .await?;
    if !resp.status.is_success() {
        bail!("Twitter status page returned HTTP status {}", resp.status);
    }
    let doc = Html::parse_document(&resp.body);
    let videos = meta_contents(
        &doc,
        "meta[property=\"og:video\"], meta[property=\"og:video:secure_url\"], \
         meta[name=\"twitter:player:stream\"]",
    );
    if let Some(video) = videos.into_iter().next() {
        // og:image on a video tweet is only the poster frame.
        return Ok(vec![video]);
    }
    let images = meta_contents(
        &doc,
        "meta[property=\"og:image\"], meta[property=\"og:image:secure_url\"], \
         meta[name=\"twitter:image\"]",
    );
    if let Some(image) = images.into_iter().next() {
        return Ok(vec![image]);
    }
    Ok(Vec::new())
}

fn record_twitter_error(
    err: anyhow::Error,
    priority: &mut Option<String>,
    last: &mut Option<String>,
) {
    let msg = err.to_string();
    let lower = msg.to_lowercase();
    if lower.contains("no status found") || lower.contains("suspend") {
        if priority.is_none() {
            *priority = Some(msg.clone());
        }
    }
    *last = Some(msg);
}

async fn fetch_twitter_media_urls(
    client: &ResolverHttpClient,
    tweet_id: &str,
) -> Result<Vec<String>> {
    let mut priority_error: Option<String> = None;
    let mut last_error: Option<String> = None;

    match fetch_twitter_media_fxtwitter(client, tweet_id).await {
        Ok(urls) if !urls.is_empty() => return Ok(urls),
        Ok(_) => {}
        Err(e) => record_twitter_error(e, &mut priority_error, &mut last_error),
    }
    match fetch_twitter_media_syndication(client, tweet_id).await {
        Ok(urls) if !urls.is_empty() => return Ok(urls),
        Ok(_) => {}
        Err(e) => record_twitter_error(e, &mut priority_error, &mut last_error),
    }
    match fetch_twitter_media_embed(client, tweet_id).await {
        Ok(urls) if !urls.is_empty() => return Ok(urls),
        Ok(_) => {}
        Err(e) => record_twitter_error(e, &mut priority_error, &mut last_error),
    }
    match fetch_twitter_media_og(client, tweet_id).await {
        Ok(urls) if !urls.is_empty() => return Ok(urls),
        Ok(_) => {}
        Err(e) => record_twitter_error(e, &mut priority_error, &mut last_error),
    }

    if let Some(msg) = priority_error {
        bail!("{msg}");
    }
    if let Some(msg) = last_error {
        bail!("{msg}");
    }
    Ok(Vec::new())
}

/// Port of Go `getTwitterStatusUrls`, without the authenticated
/// twitter-scraper session: public guest/embed endpoints are tried
/// instead (see module docs), with the same 3-attempt / 1s retry
/// behaviour and debug logging.
pub async fn get_twitter_status_urls(input_url: &str) -> Result<HashMap<String, String>> {
    let mut normalized = input_url.to_string();
    if let Some(idx) = normalized.find("/photo/") {
        normalized.truncate(idx);
    }
    if let Some(idx) = normalized.find("/video/") {
        normalized.truncate(idx);
    }

    let caps = twitter_status_re()
        .captures(&normalized)
        .ok_or_else(|| anyhow!("unable to parse Twitter status URL"))?;
    let tweet_id = caps.get(4).map(|m| m.as_str()).unwrap_or("");
    // Go validates the ID with strconv.ParseInt and returns its error.
    tweet_id.parse::<i64>()?;

    let cfg = config_snapshot();
    let client = if cfg.twitter_proxy.trim().is_empty() {
        json_http_client().clone()
    } else {
        http_client_with_proxy(&cfg.twitter_proxy, false, false)
    };

    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..3 {
        match fetch_twitter_media_urls(&client, tweet_id).await {
            Ok(urls) if !urls.is_empty() => {
                let mut links = HashMap::new();
                for url in &urls {
                    expand_media_url(url, &mut links);
                }
                if !links.is_empty() {
                    return Ok(links);
                }
                last_err = Some(anyhow!("Twitter status contains no downloadable media"));
            }
            Ok(_) => {
                last_err = Some(anyhow!("Twitter status contains no downloadable media"));
            }
            Err(e) => {
                last_err = Some(e);
            }
        }

        if attempt < 2 {
            if cfg.debug {
                tracing::debug!("No content found in post, retrying {tweet_id}...");
            }
            sleep(Duration::from_secs(1)).await;
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("Twitter status contains no downloadable media")))
}

// ---------------------------------------------------------------------
// Instagram
// ---------------------------------------------------------------------

struct IgItem {
    url: String,
    is_video: bool,
}

struct IgParsed {
    username: String,
    items: Vec<IgItem>,
    carousel: bool,
}

fn ig_str<'a>(node: &'a Value, key: &str) -> &'a str {
    node.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

fn ig_best_image_url(node: &Value) -> String {
    for key in ["resources", "display_resources"] {
        if let Some(arr) = node.get(key).and_then(|v| v.as_array()) {
            let mut best: Option<(&Value, i64)> = None;
            for resource in arr {
                let width = resource
                    .get("config_width")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                if best.map_or(true, |(_, best_width)| width > best_width) {
                    best = Some((resource, width));
                }
            }
            if let Some((resource, _)) = best {
                let src = ig_str(resource, "src");
                if !src.is_empty() {
                    return src.to_string();
                }
            }
        }
    }
    ig_str(node, "display_url").to_string()
}

fn ig_parse_node(node: &Value) -> Option<IgItem> {
    let typename = ig_str(node, "__typename");
    let video_url = ig_str(node, "video_url");
    if typename == "GraphQLVideo" || (!video_url.is_empty() && typename != "GraphQLImage") {
        // A video item without a playable URL contributes nothing; it must
        // not be downloaded as its thumbnail (Go adds no link for it).
        return (!video_url.is_empty()).then(|| IgItem {
            url: video_url.to_string(),
            is_video: true,
        });
    }
    let url = ig_best_image_url(node);
    if url.is_empty() {
        None
    } else {
        Some(IgItem {
            url,
            is_video: false,
        })
    }
}

fn ig_parse_media(root: &Value) -> Option<IgParsed> {
    let node = root
        .get("graphql")
        .and_then(|g| g.get("shortcode_media"))
        .or_else(|| root.get("data").and_then(|d| d.get("shortcode_media")))
        .or_else(|| root.get("shortcode_media"))
        .or_else(|| {
            if root.get("__typename").is_some() {
                Some(root)
            } else {
                None
            }
        })?;

    let username = node
        .get("owner")
        .map(|o| ig_str(o, "username").to_string())
        .unwrap_or_default();
    let typename = ig_str(node, "__typename");

    let is_carousel =
        typename == "GraphQLCarouselMedia" || node.get("edge_sidecar_to_children").is_some();
    if is_carousel {
        let mut items = Vec::new();
        if let Some(edges) = node
            .get("edge_sidecar_to_children")
            .and_then(|e| e.get("edges"))
            .and_then(|e| e.as_array())
        {
            for edge in edges {
                if let Some(child) = edge.get("node") {
                    if let Some(item) = ig_parse_node(child) {
                        items.push(item);
                    }
                }
            }
        }
        return Some(IgParsed {
            username,
            items,
            carousel: true,
        });
    }

    let item = ig_parse_node(node)?;
    Some(IgParsed {
        username,
        items: vec![item],
        carousel: false,
    })
}

async fn fetch_instagram_graphql(
    client: &ResolverHttpClient,
    kind: &str,
    shortcode: &str,
) -> Result<Option<IgParsed>> {
    let url = format!("https://www.instagram.com/{kind}/{shortcode}/?__a=1&__d=dis");
    let resp = get_text_with_headers(
        client,
        &url,
        &[
            (ACCEPT.as_str(), "application/json"),
            ("X-Requested-With", "XMLHttpRequest"),
        ],
    )
    .await?;
    if !resp.status.is_success() {
        bail!("Instagram returned HTTP status {}", resp.status);
    }
    // Unauthenticated requests are often answered with a login-wall
    // HTML page instead of JSON; that is not an error, just a miss.
    let Ok(value) = serde_json::from_str::<Value>(&resp.body) else {
        return Ok(None);
    };
    Ok(ig_parse_media(&value))
}

async fn fetch_instagram_og(client: &ResolverHttpClient, page_url: &str) -> Result<Option<IgItem>> {
    let resp = get_text_with_headers(
        client,
        page_url,
        &[
            (USER_AGENT.as_str(), SNEAKY_USER_AGENT),
            (ACCEPT.as_str(), "text/html"),
        ],
    )
    .await?;
    if !resp.status.is_success() {
        bail!("Instagram page returned HTTP status {}", resp.status);
    }
    let doc = Html::parse_document(&resp.body);
    let videos = meta_contents(
        &doc,
        "meta[property=\"og:video\"], meta[property=\"og:video:secure_url\"]",
    );
    if let Some(video) = videos.into_iter().next() {
        return Ok(Some(IgItem {
            url: video,
            is_video: true,
        }));
    }
    let images = meta_contents(
        &doc,
        "meta[property=\"og:image\"], meta[property=\"og:image:secure_url\"], \
         meta[name=\"twitter:image\"]",
    );
    if let Some(image) = images.into_iter().next() {
        return Ok(Some(IgItem {
            url: image,
            is_video: false,
        }));
    }
    Ok(None)
}

/// Port of Go `getInstagramUrls`, without the authenticated goinsta
/// client: the public `?__a=1` JSON payload is tried first (full
/// carousel support with owner username), then the canonical and
/// embed pages' `og:` meta tags. Filename formats mirror Go exactly:
/// `{shortcode} {index} {username}` for carousel items (0-based, as
/// in Go) and `{shortcode} {username}` otherwise.
pub async fn get_instagram_urls(input_url: &str) -> Result<HashMap<String, String>> {
    let parsed =
        Url::parse(input_url).map_err(|e| anyhow!("unable to parse Instagram URL: {e}"))?;
    let trimmed = parsed.path().trim_matches('/');
    let segments: Vec<&str> = if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('/').collect()
    };

    let mut kind = "p";
    let mut shortcode = "";
    for (index, segment) in segments.iter().enumerate() {
        if (*segment == "p" || *segment == "reel" || *segment == "tv") && index + 1 < segments.len()
        {
            kind = segment;
            shortcode = segments[index + 1];
            break;
        }
    }
    if shortcode.is_empty() {
        bail!("unable to find Instagram shortcode");
    }

    let cfg = config_snapshot();
    let client = if cfg.instagram_proxy.trim().is_empty() {
        json_http_client().clone()
    } else {
        http_client_with_proxy(
            &cfg.instagram_proxy,
            cfg.instagram_proxy_insecure,
            cfg.instagram_proxy_force_http2,
        )
    };

    let mut parsed_media: Option<IgParsed> = None;
    let mut last_error: Option<String> = None;

    match fetch_instagram_graphql(&client, kind, shortcode).await {
        Ok(Some(parsed)) => parsed_media = Some(parsed),
        Ok(None) => {}
        Err(e) => last_error = Some(e.to_string()),
    }
    if parsed_media.is_none() {
        let canonical = format!("https://www.instagram.com/{kind}/{shortcode}/");
        let embed = format!("https://www.instagram.com/{kind}/{shortcode}/embed/captioned/");
        for page_url in [canonical.as_str(), embed.as_str()] {
            match fetch_instagram_og(&client, page_url).await {
                Ok(Some(item)) => {
                    parsed_media = Some(IgParsed {
                        username: String::new(),
                        items: vec![item],
                        carousel: false,
                    });
                    break;
                }
                Ok(None) => {}
                Err(e) => last_error = Some(e.to_string()),
            }
        }
    }

    let Some(parsed_media) = parsed_media else {
        return Err(match last_error {
            Some(msg) => anyhow!(msg),
            None => anyhow!("Instagram post contains no downloadable media"),
        });
    };

    let username = if parsed_media.username.is_empty() {
        "instagram".to_string()
    } else {
        parsed_media.username.clone()
    };

    let mut links = HashMap::new();
    if parsed_media.carousel {
        for (index, item) in parsed_media.items.iter().enumerate() {
            if !item.url.is_empty() {
                let filename = format!("{shortcode} {index} {username}");
                links.insert(item.url.clone(), filename);
            }
        }
    } else if let Some(item) = parsed_media.items.first() {
        if !item.url.is_empty() {
            let filename = format!("{shortcode} {username}");
            links.insert(item.url.clone(), filename);
        }
    }
    if links.is_empty() {
        bail!("Instagram post contains no downloadable media");
    }
    Ok(links)
}

// ---------------------------------------------------------------------
// Imgur
// ---------------------------------------------------------------------

/// Port of Go `getImgurSingleUrls`.
pub fn get_imgur_single_urls(url: &str) -> Result<HashMap<String, String>> {
    let url = imgur_subreddit_re().replace_all(url, ""); // remove subreddit segment
    let url = url.replace("imgur.com/", "imgur.com/download/");
    let url = url.replace(".gifv", "");
    Ok(HashMap::from([(url.to_string(), String::new())]))
}

#[derive(Deserialize, Default)]
struct ImgurAlbumObject {
    #[serde(default)]
    data: Vec<ImgurAlbumImage>,
}

#[derive(Deserialize, Default)]
struct ImgurAlbumImage {
    #[serde(default)]
    link: String,
}

/// Port of Go `getImgurAlbumUrls`, falling back to the single-image
/// transform when the album API call fails or yields nothing.
pub async fn get_imgur_album_urls(url: &str) -> Result<HashMap<String, String>> {
    let url = imgur_anchor_re().replace_all(url, "").to_string(); // remove anchor
    let album_id = url.rsplit('/').next().unwrap_or("");
    let api_url = format!("https://api.imgur.com/3/album/{album_id}/images");
    let headers = [("Authorization", format!("Client-ID {IMGUR_CLIENT_ID}"))];
    let header_refs: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let album: ImgurAlbumObject =
        match get_json_with_headers(json_http_client(), &api_url, &header_refs).await {
            Ok(album) => album,
            Err(_) => return get_imgur_single_urls(&url),
        };

    let mut links = HashMap::new();
    for image in album.data {
        // BUGFIX: Go inserted empty Link values into the map as an
        // "" key, which could make an empty album look non-empty and
        // suppress the single-URL fallback. Skip empty links.
        if !image.link.is_empty() {
            links.insert(image.link, String::new());
        }
    }
    if links.is_empty() {
        return get_imgur_single_urls(&url);
    }
    tracing::info!("Found imgur album with {} images (url: {url})", links.len());
    Ok(links)
}

// ---------------------------------------------------------------------
// Streamable
// ---------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct StreamableObject {
    #[serde(default)]
    status: i64,
    #[serde(default)]
    files: StreamableFiles,
}

#[derive(Deserialize, Default)]
struct StreamableFiles {
    #[serde(default)]
    mp4: StreamableFile,
}

#[derive(Deserialize, Default)]
struct StreamableFile {
    #[serde(default)]
    url: String,
}

/// Port of Go `getStreamableUrls`.
pub async fn get_streamable_urls(url: &str) -> Result<HashMap<String, String>> {
    let caps = streamable_re()
        .captures(url)
        .ok_or_else(|| anyhow!("unable to parse Streamable URL"))?;
    let shortcode = caps.get(3).map(|m| m.as_str()).unwrap_or("");
    if shortcode.is_empty() {
        bail!("unable to get shortcode from URL");
    }
    let req_url = format!("https://api.streamable.com/videos/{shortcode}");
    let streamable: StreamableObject = get_json(&req_url).await?;
    if streamable.status != 2 || streamable.files.mp4.url.is_empty() {
        bail!("streamable object has no download candidate");
    }
    let link = streamable.files.mp4.url;
    let link = if !link.starts_with("http") {
        format!("https:{link}")
    } else {
        link
    };
    Ok(HashMap::from([(link, String::new())]))
}

// ---------------------------------------------------------------------
// Gfycat
// ---------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct GfycatObject {
    #[serde(rename = "gfyItem", default)]
    gfy_item: GfycatItem,
}

#[derive(Deserialize, Default)]
struct GfycatItem {
    #[serde(rename = "mp4Url", default)]
    mp4_url: String,
}

/// Gfycat id from a URL: Go `getGfycatUrls` splits on '/', requires at
/// least three parts, then strips at most one trailing `.html`
/// (`strings.TrimSuffix`), unlike `trim_end_matches` which strips all.
fn gfycat_id(url: &str) -> Option<&str> {
    let parts: Vec<&str> = url.split('/').collect();
    if parts.len() < 3 {
        return None;
    }
    let last = parts[parts.len() - 1];
    Some(last.strip_suffix(".html").unwrap_or(last))
}

/// Port of Go `getGfycatUrls`.
pub async fn get_gfycat_urls(url: &str) -> Result<HashMap<String, String>> {
    let Some(gfycat_id) = gfycat_id(url) else {
        bail!("unable to parse Gfycat URL");
    };
    let req_url = format!("https://api.gfycat.com/v1/gfycats/{gfycat_id}");
    let gfycat: GfycatObject = get_json(&req_url).await?;
    let gfycat_url = gfycat.gfy_item.mp4_url;
    if gfycat_url.is_empty() {
        bail!("failed to read response from Gfycat");
    }
    Ok(HashMap::from([(gfycat_url, String::new())]))
}

// ---------------------------------------------------------------------
// Flickr
// ---------------------------------------------------------------------

#[derive(Deserialize, Default, Clone)]
struct FlickrPhotoSizeObject {
    #[serde(default)]
    label: String,
    #[serde(default)]
    width: i64,
    #[serde(default)]
    height: i64,
    #[serde(default)]
    source: String,
}

#[derive(Deserialize, Default)]
struct FlickrPhotoObject {
    #[serde(default)]
    sizes: FlickrSizes,
    #[serde(default)]
    stat: String,
}

#[derive(Deserialize, Default)]
struct FlickrSizes {
    #[serde(default)]
    size: Vec<FlickrPhotoSizeObject>,
}

/// Base URL for Flickr's REST API. Tests point it at a local server; release
/// builds always use the real endpoint.
fn flickr_api_base() -> String {
    #[cfg(test)]
    {
        if let Some(base) = TEST_FLICKR_BASE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return base;
        }
    }
    "https://www.flickr.com".to_string()
}

#[cfg(test)]
static TEST_FLICKR_BASE: once_cell::sync::Lazy<std::sync::Mutex<Option<String>>> =
    once_cell::sync::Lazy::new(|| std::sync::Mutex::new(None));

#[cfg(test)]
fn set_test_flickr_base(base: Option<String>) {
    *TEST_FLICKR_BASE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = base;
}

fn flickr_rest_url(method: &str, api_key: &str, params: &[(&str, &str)]) -> String {
    let mut out = format!(
        "{}/services/rest/?format=json&nojsoncallback=1&method={method}&api_key={}",
        flickr_api_base(),
        query_escape(api_key)
    );
    for (k, v) in params {
        out.push('&');
        out.push_str(k);
        out.push('=');
        out.push_str(&query_escape(v));
    }
    out
}

/// Port of Go `getFlickrUrlFromPhotoId`.
pub async fn get_flickr_url_from_photo_id(photo_id: &str) -> Result<String> {
    get_flickr_url_from_photo_id_with_client(json_http_client(), photo_id).await
}

async fn get_flickr_url_from_photo_id_with_client(
    client: &ResolverHttpClient,
    photo_id: &str,
) -> Result<String> {
    let cfg = config_snapshot();
    let req_url = flickr_rest_url(
        "flickr.photos.getSizes",
        &cfg.flickr_api_key,
        &[("photo_id", photo_id)],
    );
    let flickr_photo: FlickrPhotoObject = get_json_with_headers(client, &req_url, &[]).await?;
    if flickr_photo.stat != "ok" {
        bail!("Flickr could not return photo sizes");
    }
    let mut best_size = FlickrPhotoSizeObject::default();
    for size in flickr_photo.sizes.size {
        if best_size.label.is_empty() {
            best_size = size;
        } else if size.width > best_size.width || size.height > best_size.height {
            best_size = size;
        }
    }
    if best_size.source.is_empty() {
        bail!("Flickr photo has no downloadable media");
    }
    Ok(best_size.source)
}

/// Port of Go `getFlickrPhotoUrls`.
pub async fn get_flickr_photo_urls(url: &str) -> Result<HashMap<String, String>> {
    get_flickr_photo_urls_with_client(json_http_client(), url).await
}

async fn get_flickr_photo_urls_with_client(
    client: &ResolverHttpClient,
    url: &str,
) -> Result<HashMap<String, String>> {
    if config_snapshot().flickr_api_key.is_empty() {
        bail!("invalid Flickr API Key Set");
    }
    let caps = flickr_photo_re()
        .captures(url)
        .ok_or_else(|| anyhow!("unable to parse Flickr photo URL"))?;
    let photo_id = caps.get(5).map(|m| m.as_str()).unwrap_or("");
    if photo_id.is_empty() {
        bail!("unable to get Photo ID from URL");
    }
    let link = get_flickr_url_from_photo_id_with_client(client, photo_id).await?;
    Ok(HashMap::from([(link, String::new())]))
}

#[derive(Deserialize, Default)]
struct FlickrAlbumObject {
    #[serde(default)]
    photoset: FlickrPhotoset,
    #[serde(default)]
    stat: String,
}

#[derive(Deserialize, Default)]
struct FlickrPhotoset {
    #[serde(default)]
    photo: Vec<FlickrAlbumPhoto>,
    #[serde(default)]
    page: i64,
    #[serde(default)]
    pages: i64,
}

#[derive(Deserialize, Default)]
struct FlickrAlbumPhoto {
    #[serde(default)]
    id: String,
}

#[derive(Deserialize, Default)]
struct FlickrUserLookup {
    #[serde(default)]
    stat: String,
    #[serde(default)]
    user: FlickrLookupUser,
}

#[derive(Deserialize, Default)]
struct FlickrLookupUser {
    #[serde(default)]
    nsid: String,
}

/// Port of Go `getFlickrAlbumUrls`, including owner-NSID lookup for
/// username-based album URLs and pagination cursor checks.
pub async fn get_flickr_album_urls(input_url: &str) -> Result<HashMap<String, String>> {
    get_flickr_album_urls_with_client(json_http_client(), input_url).await
}

async fn get_flickr_album_urls_with_client(
    client: &ResolverHttpClient,
    input_url: &str,
) -> Result<HashMap<String, String>> {
    let cfg = config_snapshot();
    if cfg.flickr_api_key.is_empty() {
        bail!("invalid Flickr API Key Set");
    }
    let caps = flickr_album_re()
        .captures(input_url)
        .ok_or_else(|| anyhow!("unable to find Flickr Album ID in URL"))?;
    let album_id = caps.get(9).map(|m| m.as_str()).unwrap_or("");
    if album_id.is_empty() {
        bail!("unable to get Album ID from URL");
    }
    // Flickr requires the owner's NSID even when the album URL uses a
    // custom username instead of that ID.
    let mut owner_id = caps
        .get(3)
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();
    if !owner_id.contains('@') {
        let lookup_url = flickr_rest_url(
            "flickr.people.findByUsername",
            &cfg.flickr_api_key,
            &[("username", &owner_id)],
        );
        let lookup: FlickrUserLookup = get_json_with_headers(client, &lookup_url, &[]).await?;
        if lookup.stat != "ok" || lookup.user.nsid.is_empty() {
            bail!("Flickr could not resolve album owner");
        }
        owner_id = lookup.user.nsid;
    }

    let mut links = HashMap::new();
    let mut page: i64 = 1;
    loop {
        let page_str = page.to_string();
        let req_url = flickr_rest_url(
            "flickr.photosets.getPhotos",
            &cfg.flickr_api_key,
            &[
                ("photoset_id", album_id),
                ("user_id", &owner_id),
                ("per_page", "500"),
                ("page", &page_str),
            ],
        );
        let album: FlickrAlbumObject = get_json_with_headers(client, &req_url, &[]).await?;
        if album.stat != "ok" {
            bail!("Flickr could not return album photos");
        }
        if album.photoset.page != page {
            bail!("Flickr album pagination cursor did not advance");
        }
        let photo_count = album.photoset.photo.len();
        let total_pages = album.photoset.pages;
        for photo in album.photoset.photo {
            let link = get_flickr_url_from_photo_id_with_client(client, &photo.id).await?;
            links.insert(link, String::new());
        }
        if page >= total_pages {
            break;
        }
        if photo_count == 0 {
            bail!("Flickr returned an empty page before the end of the album");
        }
        page += 1;
    }
    Ok(links)
}

/// Port of Go `getFlickrAlbumShortUrls`: follow the short redirect
/// and, if it lands on a Flickr album URL, resolve that album.
pub async fn get_flickr_album_short_urls(url: &str) -> Result<HashMap<String, String>> {
    // BUGFIX(review #6): follow the short URL manually with redirects disabled
    // so every hop can be checked against the public-address policy. Blindly
    // following redirects allowed a public short URL to reach an internal host.
    let client = ResolverHttpClient::default();
    let mut current = Url::parse(url).context("invalid short Flickr Album URL")?;
    // Go's http.Client follows up to 10 redirects by default.
    for _ in 0..10 {
        let (host, addresses) = resolve_public_resolver_url(current.as_str()).await?;
        let pinned_client = client.build_for_target(&host, &addresses)?;
        let resp = pinned_client
            .get(current.clone())
            .send()
            .await
            .map_err(|e| {
                anyhow!(
                    "Error getting long URL from shortened Flickr Album URL: {}",
                    describe_reqwest_error(&e)
                )
            })?;
        let status = resp.status();
        if status.is_redirection() {
            let location = resp
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| anyhow!("short Flickr Album URL redirect has no Location"))?;
            current = current
                .join(location)
                .context("invalid Flickr redirect URL")?;
            continue;
        }
        if !(200..300).contains(&status.as_u16()) {
            bail!("short Flickr Album URL returned HTTP status {status}");
        }
        let final_url = current.to_string();
        if flickr_album_re().is_match(&final_url) {
            return get_flickr_album_urls(&final_url).await;
        }
        bail!("encountered invalid URL while trying to get long URL from short Flickr Album URL");
    }
    bail!("too many redirects while resolving the short Flickr Album URL")
}

// ---------------------------------------------------------------------
// Tistory
// ---------------------------------------------------------------------

/// Port of Go `getTistoryUrls`: ensure the `original` query flag.
pub fn get_tistory_urls(link: &str) -> Result<HashMap<String, String>> {
    let mut parsed = Url::parse(link).map_err(|e| anyhow!("unable to parse Tistory URL: {e}"))?;
    if parsed.scheme().is_empty() || parsed.host_str().unwrap_or("").is_empty() {
        bail!("unable to parse Tistory URL");
    }
    let has_original = parsed.query_pairs().any(|(k, _)| k == "original");
    if !has_original {
        match parsed.query() {
            None | Some("") => parsed.set_query(Some("original")),
            Some(existing) => {
                let new_query = format!("{existing}&original");
                parsed.set_query(Some(&new_query));
            }
        }
    }
    Ok(HashMap::from([(parsed.to_string(), String::new())]))
}

/// Port of Go `getLegacyTistoryUrls`.
pub fn get_legacy_tistory_urls(link: &str) -> Result<HashMap<String, String>> {
    let link = link.replace("/image/", "/original/");
    Ok(HashMap::from([(link, String::new())]))
}

/// Port of Go `getTistoryWithCDNUrls`: extract the encoded legacy
/// `fname` parameter from a Tistory CDN URL. Returns an empty map
/// (Go's `nil, nil`) when no usable `fname` is present.
pub fn get_tistory_with_cdn_urls(url: &str) -> Result<HashMap<String, String>> {
    let parsed = Url::parse(url).map_err(|e| anyhow!("unable to parse Tistory URL: {e}"))?;
    // Go reads only the first `fname` value (`val[0]`), even when it is empty.
    if let Some((_, value)) = parsed.query_pairs().find(|(key, _)| key == "fname") {
        if !value.is_empty() && tistory_legacy_re().is_match(&value) {
            return get_legacy_tistory_urls(&value);
        }
    }
    Ok(HashMap::new())
}

/// Port of Go `getPossibleTistorySiteUrls`: fetch a possible Tistory
/// article page and collect article images (via `scraper` in place
/// of goquery), resolving CDN/legacy image URLs to originals.
pub async fn get_possible_tistory_site_urls(url: &str) -> Result<HashMap<String, String>> {
    get_possible_tistory_site_urls_with_client(json_http_client(), url).await
}

async fn get_possible_tistory_site_urls_with_client(
    client: &ResolverHttpClient,
    url: &str,
) -> Result<HashMap<String, String>> {
    let resp = get_text_with_headers(
        client,
        url,
        &[
            ("Accept-Encoding", "identity"),
            (USER_AGENT.as_str(), SNEAKY_USER_AGENT),
        ],
    )
    .await?;
    if !resp.status.is_success() {
        bail!("Tistory page returned HTTP status {}", resp.status);
    }
    if !resp.content_type.to_lowercase().contains("text/html") {
        return Ok(HashMap::new());
    }

    let doc = Html::parse_document(&resp.body);
    let selector =
        Selector::parse(".article img, #content img, div[role=main] img, .section_blogview img")
            .map_err(|e| anyhow!("invalid Tistory page selector: {e}"))?;

    let mut links = HashMap::new();
    for el in doc.select(&selector) {
        let Some(found_url) = el.value().attr("src") else {
            continue;
        };
        let filename = el.value().attr("filename").unwrap_or("").to_string();
        if tistory_legacy_with_cdn_re().is_match(found_url) {
            if let Ok(found) = get_tistory_with_cdn_urls(found_url) {
                for final_url in found.into_keys() {
                    links.insert(final_url, filename.clone());
                }
            }
        } else if tistory_legacy_re().is_match(found_url) {
            if let Ok(found) = get_legacy_tistory_urls(found_url) {
                for final_url in found.into_keys() {
                    links.insert(final_url, filename.clone());
                }
            }
        }
    }

    if !links.is_empty() {
        let stamp = chrono::Local::now().format("%b %e %H:%M:%S");
        tracing::info!(
            "[{stamp}] Found tistory album with {} images (url: {url})",
            links.len()
        );
    }
    Ok(links)
}

// ---------------------------------------------------------------------
// Reddit
// ---------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct RedditListing {
    #[serde(default)]
    data: RedditListingData,
}

#[derive(Deserialize, Default)]
struct RedditListingData {
    #[serde(default)]
    children: Vec<RedditChild>,
}

#[derive(Deserialize, Default)]
struct RedditChild {
    #[serde(default)]
    data: RedditPostData,
}

#[derive(Deserialize, Default)]
struct RedditPostData {
    #[serde(rename = "url_overridden_by_dest", default)]
    url: String,
    #[serde(default)]
    subreddit: String,
    #[serde(default)]
    id: String,
}

/// Port of Go `getRedditPostUrls`. Returns an empty map (Go's
/// `nil, nil`) when the post carries no destination URL.
pub async fn get_reddit_post_urls(link: &str) -> Result<HashMap<String, String>> {
    get_reddit_post_urls_with_client(json_http_client(), link).await
}

async fn get_reddit_post_urls_with_client(
    client: &ResolverHttpClient,
    link: &str,
) -> Result<HashMap<String, String>> {
    let link = match link.find('?') {
        Some(idx) => &link[..idx],
        None => link,
    };
    let json_url = format!("{link}.json");
    let headers = [
        ("Accept-Encoding", "identity"),
        (USER_AGENT.as_str(), SNEAKY_USER_AGENT),
    ];
    let thread: Vec<RedditListing> = get_json_with_headers(client, &json_url, &headers)
        .await
        .map_err(|e| anyhow!("failed to parse json from reddit post:\t{e}"))?;

    let post = thread
        .first()
        .and_then(|listing| listing.data.children.first())
        .map(|child| &child.data)
        .ok_or_else(|| anyhow!("Reddit response contains no posts"))?;
    if !post.url.is_empty() {
        let filename = format!(
            "Reddit-{}_{} {}",
            post.subreddit,
            post.id,
            filename_from_url(&post.url)
        );
        return Ok(HashMap::from([(post.url.clone(), filename)]));
    }
    Ok(HashMap::new())
}

// ---------------------------------------------------------------------
// Tests (pure resolvers only; mirrors the Go *_test.go expectations)
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Regression for review #6: resolver fetches must reject internal hosts
    // before sending a request.
    #[tokio::test]
    async fn resolver_fetches_reject_non_public_hosts() {
        let _guard = crate::common::test_support::lock_global_state();
        set_allow_private_test_hosts(false);
        for url in [
            "http://localhost/123",
            "http://127.0.0.1/123",
            "http://169.254.169.254/123",
            "http://[::1]/123",
        ] {
            assert!(
                ensure_public_resolver_url(url).await.is_err(),
                "SSRF-capable resolver URL was accepted: {url}"
            );
        }
    }

    // BUGFIX(final #1): JSON resolver fetches must use the public-address
    // guard and the 8 MiB body cap, not only the text/HTML path.
    #[tokio::test]
    async fn json_resolver_fetches_are_guarded_and_size_capped() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _guard = crate::common::test_support::lock_global_state();

        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let base = spawn_router(axum::Router::new().fallback(move || {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    r#"{"ok":true}"#,
                )
            }
        }))
        .await;

        set_allow_private_test_hosts(false);
        let blocked: Result<serde_json::Value> = get_json(&format!("{base}/status")).await;
        assert!(
            blocked.is_err(),
            "JSON fetch accepted a loopback resolver URL"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "JSON request was sent before the public-address guard ran"
        );

        let oversized_body = Arc::new("x".repeat(MAX_RESOLVER_BODY + 1));
        let body = Arc::clone(&oversized_body);
        let oversized_base = spawn_router(axum::Router::new().fallback(move || {
            let body = Arc::clone(&body);
            async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    body.to_string(),
                )
            }
        }))
        .await;
        set_allow_private_test_hosts(true);
        let oversized: Result<serde_json::Value> =
            get_json(&format!("{oversized_base}/too-big")).await;
        set_allow_private_test_hosts(false);
        let error = oversized.expect_err("oversized JSON response was accepted");
        assert!(
            error.to_string().contains("resolver limit"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn twitter_media_query_format_normalized_to_orig() {
        let links = get_twitter_urls("https://pbs.twimg.com/media/abc123?format=jpg&name=large")
            .expect("valid Twitter media URL");
        assert!(links.contains_key("https://pbs.twimg.com/media/abc123?format=jpg&name=orig"));
    }

    #[test]
    fn twitter_media_legacy_suffix_becomes_orig() {
        let links = get_twitter_urls("https://pbs.twimg.com/media/abc123:large")
            .expect("valid Twitter media URL");
        assert!(links.contains_key("https://pbs.twimg.com/media/abc123:orig"));
        let links = get_twitter_urls("https://pbs-1.twimg.com/media/abc123.jpg:small")
            .expect("valid regional Twitter media URL");
        assert!(links.contains_key("https://pbs-1.twimg.com/media/abc123.jpg:orig"));
    }

    // Regression for review3 #21: Go's query.Get("format") only looks at the
    // first value, so a later non-empty duplicate must not switch modes.
    #[test]
    fn twitter_format_uses_first_query_value() {
        let links = get_twitter_urls("https://pbs.twimg.com/media/abc123?format=&format=png")
            .expect("valid Twitter media URL");
        let media = links.keys().next().expect("media URL");
        assert!(
            media.contains(":orig"),
            "empty first format should use the legacy path: {media}"
        );
        assert!(
            !media.contains("name=orig"),
            "later format value switched modes: {media}"
        );

        let links = get_twitter_urls("https://pbs.twimg.com/media/abc123?format=png&format=")
            .expect("valid Twitter media URL");
        let media = links.keys().next().expect("media URL");
        assert!(
            media.contains("name=orig"),
            "non-empty first format should use query mode: {media}"
        );
    }

    #[test]
    fn twitter_media_rejects_non_twitter_host() {
        assert!(get_twitter_urls("https://example.test/media/abc123").is_err());
        assert!(get_twitter_urls("not a URL").is_err());
    }

    #[test]
    fn tistory_original_query_appended_safely() {
        let input = "https://t1.daumcdn.net/cfile/tistory/%E6%97%A5%E6%9C%AC%E8%AA%9E.png?token=abc#preview";
        let links = get_tistory_urls(input).expect("valid Tistory URL");
        let want = "https://t1.daumcdn.net/cfile/tistory/%E6%97%A5%E6%9C%AC%E8%AA%9E.png?token=abc&original#preview";
        assert!(links.contains_key(want), "links: {links:?}");
        for link in links.keys() {
            assert_eq!(link.matches('?').count(), 1, "link: {link}");
        }
    }

    #[test]
    fn tistory_cdn_extracts_encoded_original() {
        let input = "https://blogthumb.pstatic.daumcdn.net/test/file.jpg/?scode=mtistory&fname=https%3A%2F%2Fabc.uf.tistory.com%2Fimage%2FABC123";
        let links = get_tistory_with_cdn_urls(input).expect("valid Tistory CDN URL");
        assert!(links.contains_key("https://abc.uf.tistory.com/original/ABC123"));
    }

    #[test]
    fn imgur_single_transforms_subreddit_and_gifv() {
        let links = get_imgur_single_urls("https://imgur.com/r/funny/abc123.gifv")
            .expect("imgur single transform");
        assert!(links.contains_key("https://imgur.com/download/abc123"));
    }

    #[test]
    fn filename_from_url_decodes_path_like_go() {
        assert_eq!(
            filename_from_url("https://example.test/path/my%20photo.png#preview"),
            "my photo.png"
        );
        assert_eq!(
            filename_from_url("https://example.test/path/archive.zip?download=1"),
            "archive.zip"
        );
    }

    #[tokio::test]
    async fn streamable_rejects_malformed_url() {
        assert!(get_streamable_urls("not a URL").await.is_err());
    }

    #[test]
    fn social_url_patterns_match_go_cases() {
        crate::common::compile_regex().expect("built-in regexes compile");
        let regexes = crate::common::regexes();
        assert!(
            regexes
                .twitter
                .is_match("https://pbs.twimg.com/media/abc123?format=jpg&name=large")
        );
        assert!(
            regexes
                .twitter_status
                .is_match("https://x.com/user/status/123456789?s=20")
        );
        assert!(
            regexes
                .instagram
                .is_match("https://www.instagram.com/p/ABC123/?utm_source=share")
        );
        assert!(
            regexes
                .instagram_reel
                .is_match("https://instagram.com/reel/ABC123/")
        );
        assert!(
            regexes
                .instagram_tv
                .is_match("https://instagram.com/tv/ABC123/")
        );
    }

    #[tokio::test]
    async fn social_parsers_reject_malformed_urls_without_panicking() {
        assert!(get_streamable_urls("not a URL").await.is_err());

        let _guard = crate::common::test_support::lock_global_state();
        let saved = crate::config::get();
        let mut cfg = (*saved).clone();
        cfg.credentials.flickr_api_key = "test-key".to_string();
        crate::config::set(cfg);
        assert!(get_flickr_photo_urls("not a URL").await.is_err());
        crate::config::set((*saved).clone());
    }

    // -----------------------------------------------------------------
    // Ported from bugfix_test.go / audit_regression_test.go /
    // audit_round2_test.go.
    // -----------------------------------------------------------------

    async fn spawn_router(router: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{address}")
    }

    fn test_client() -> ResolverHttpClient {
        ResolverHttpClient::default()
    }

    // Ported from bugfix_test.go:
    // TestRedditParserRejectsEmptyListingsWithoutPanicking.
    #[tokio::test]
    async fn reddit_parser_rejects_empty_listings_without_panicking() {
        let _guard = crate::common::test_support::lock_global_state();
        let base = spawn_router(axum::Router::new().fallback(|| async {
            (
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                "[]",
            )
        }))
        .await;
        set_allow_private_test_hosts(true);
        let result = get_reddit_post_urls_with_client(&test_client(), &base).await;
        set_allow_private_test_hosts(false);
        assert!(
            result.is_err(),
            "getRedditPostUrls() accepted an empty listing"
        );
    }

    // Ported from audit_round2_test.go:
    // TestTistoryPageResolverWorksWhenHEADIsRejected.
    #[tokio::test]
    async fn tistory_page_resolver_works_when_head_is_rejected() {
        let _guard = crate::common::test_support::lock_global_state();
        use axum::response::IntoResponse;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let get_count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&get_count);
        let router = axum::Router::new().fallback(move |method: axum::http::Method| {
            let counter = Arc::clone(&counter);
            async move {
                if method == axum::http::Method::HEAD {
                    return axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response();
                }
                counter.fetch_add(1, Ordering::SeqCst);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    "<html><body><div id=content></div></body></html>",
                )
                    .into_response()
            }
        });
        let base = spawn_router(router).await;
        set_allow_private_test_hosts(true);
        let result = get_possible_tistory_site_urls_with_client(&test_client(), &base).await;
        set_allow_private_test_hosts(false);
        result.expect("Tistory resolver must use GET even when HEAD is rejected");
        assert_eq!(get_count.load(Ordering::SeqCst), 1, "GET request count");
    }

    // Ported from audit_regression_test.go:
    // TestAuditFlickrAlbumPaginatesAndEscapesAPIKey.
    #[tokio::test]
    async fn flickr_album_paginates_and_escapes_api_key() {
        use std::collections::HashMap;

        let _guard = crate::common::test_support::lock_global_state();
        let saved = crate::config::get();
        let mut cfg = (*saved).clone();
        cfg.credentials.flickr_api_key = "test+key&suffix".to_string();
        crate::config::set(cfg);

        let router = axum::Router::new().fallback(|uri: axum::http::Uri| async move {
            let url =
                url::Url::parse(&format!("http://localhost{uri}")).expect("request URL");
            let query: HashMap<String, String> = url
                .query_pairs()
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect();
            assert_eq!(
                query.get("api_key").map(String::as_str),
                Some("test+key&suffix"),
                "API key corrupted in query"
            );
            let body = match query.get("method").map(String::as_str) {
                Some("flickr.people.findByUsername") => {
                    assert_eq!(query.get("username").map(String::as_str), Some("testuser"));
                    r#"{"stat":"ok","user":{"nsid":"123@N01"}}"#.to_string()
                }
                Some("flickr.photosets.getPhotos") => {
                    assert_eq!(query.get("user_id").map(String::as_str), Some("123@N01"));
                    let page = query.get("page").cloned().unwrap_or_else(|| "1".to_string());
                    format!(
                        r#"{{"stat":"ok","photoset":{{"page":{page},"pages":2,"photo":[{{"id":"{page}"}}]}}}}"#
                    )
                }
                _ => {
                    let photo = query.get("photo_id").cloned().unwrap_or_default();
                    format!(
                        r#"{{"stat":"ok","sizes":{{"size":[{{"label":"Original","width":100,"height":100,"source":"https://example.com/{photo}.png"}}]}}}}"#
                    )
                }
            };
            ([(axum::http::header::CONTENT_TYPE, "application/json")], body)
        });
        let base = spawn_router(router).await;
        set_test_flickr_base(Some(base));
        set_allow_private_test_hosts(true);
        let links = get_flickr_album_urls_with_client(
            &test_client(),
            "https://www.flickr.com/photos/testuser/albums/123",
        )
        .await
        .expect("album resolves");
        set_allow_private_test_hosts(false);
        set_test_flickr_base(None);
        crate::config::set((*saved).clone());
        assert_eq!(
            links.len(),
            2,
            "got {} photos, want both album pages",
            links.len()
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditFlickrRejectsAPIErrorResponse.
    #[tokio::test]
    async fn flickr_rejects_api_error_response() {
        let _guard = crate::common::test_support::lock_global_state();
        let saved = crate::config::get();
        let mut cfg = (*saved).clone();
        cfg.credentials.flickr_api_key = "test-key".to_string();
        crate::config::set(cfg);
        let base = spawn_router(axum::Router::new().fallback(|| async {
            (
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                r#"{"stat":"fail","message":"Invalid API key"}"#,
            )
        }))
        .await;
        set_test_flickr_base(Some(base.clone()));
        set_allow_private_test_hosts(true);
        let album = get_flickr_album_urls_with_client(
            &test_client(),
            "https://www.flickr.com/photos/testuser/albums/123",
        )
        .await;
        let photo = get_flickr_photo_urls_with_client(
            &test_client(),
            "https://www.flickr.com/photos/123@N00/456",
        )
        .await;
        set_allow_private_test_hosts(false);
        set_test_flickr_base(None);
        crate::config::set((*saved).clone());
        assert!(
            album.is_err(),
            "Flickr API error treated as an empty successful album"
        );
        assert!(
            photo.is_err(),
            "Flickr API error returned a blank media URL"
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditHTTPJSONErrorsDoNotExposeAPIKey (parse module half).
    #[tokio::test]
    async fn http_json_errors_do_not_expose_api_key() {
        let _guard = crate::common::test_support::lock_global_state();
        let base = spawn_router(
            axum::Router::new().fallback(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        )
        .await;
        let secret_url = format!("{base}/services/rest/?api_key=private-api-key&photo_id=123");
        set_allow_private_test_hosts(true);
        let target: Result<serde_json::Value> =
            get_json_with_headers(&test_client(), &secret_url, &[]).await;
        set_allow_private_test_hosts(false);
        let error = target.expect_err("401 must be an error");
        assert!(
            !error.to_string().contains("private-api-key"),
            "HTTP error exposed API key: {error}"
        );
    }

    // Resolver requests follow redirects like Go's http.Client, but every hop
    // is re-validated first (send_with_guarded_redirects;
    // resolve_public_resolver_url has its own rejection tests).
    #[tokio::test]
    async fn resolver_requests_follow_validated_redirects() {
        let _guard = crate::common::test_support::lock_global_state();
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let target_hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&target_hits);
        let target = spawn_router(axum::Router::new().fallback(move || {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                "reached redirect target"
            }
        }))
        .await;
        let redirect = spawn_router(axum::Router::new().fallback(move || {
            let target = target.clone();
            async move {
                (
                    axum::http::StatusCode::FOUND,
                    [(axum::http::header::LOCATION, target)],
                )
            }
        }))
        .await;

        set_allow_private_test_hosts(true);
        let response = get_text_with_headers(&test_client(), &redirect, &[])
            .await
            .expect("redirect should be followed after hop validation");
        set_allow_private_test_hosts(false);

        assert_eq!(response.status, axum::http::StatusCode::OK);
        assert_eq!(target_hits.load(Ordering::SeqCst), 1);
    }

    // Regression for review3 #5: a malformed resolver URL must not leak its
    // query secrets through the error context.
    #[tokio::test]
    async fn malformed_resolver_url_errors_do_not_expose_secrets() {
        for url in [
            "http://example.com:notaport/media?api_key=SECRET&token=TOKEN",
            "http://[invalid-host/photo?password=PASSWORD",
        ] {
            let error = ensure_public_resolver_url(url)
                .await
                .expect_err("malformed URL must be rejected");
            let rendered = format!("{error:#}");
            for secret in ["SECRET", "TOKEN", "PASSWORD", "api_key"] {
                assert!(
                    !rendered.contains(secret),
                    "resolver error leaked {secret}: {rendered}"
                );
            }
        }
    }

    #[test]
    fn gfycat_id_strips_at_most_one_html_suffix() {
        assert_eq!(gfycat_id("https://gfycat.com/abc.html"), Some("abc"));
        assert_eq!(
            gfycat_id("https://gfycat.com/abc.html.html"),
            Some("abc.html"),
            "Go's strings.TrimSuffix removes only one occurrence"
        );
        assert_eq!(gfycat_id("https://gfycat.com/abc"), Some("abc"));
        assert_eq!(gfycat_id("abc"), None);
    }
}
