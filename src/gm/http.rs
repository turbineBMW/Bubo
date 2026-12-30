//! Relay endpoints and the browser-shaped headers Google expects.
use anyhow::{Context, Result, anyhow};
use prost::Message;
use prost_reflect::ReflectMessage;
use reqwest::header::HeaderMap;

pub const API_KEY: &str = "AIzaSyCA4RsOZUFrm9whhtGosPlJLmVPnfSHKz8";
pub const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";
const SEC_UA: &str = "\"Google Chrome\";v=\"146\", \"Chromium\";v=\"146\", \"Not-A.Brand\";v=\"24\"";
pub const QR_URL_BASE: &str = "https://support.google.com/messages/?p=web_computer#?c=";

const IM: &str = "https://instantmessaging-pa.googleapis.com";
const IM_G: &str = "https://instantmessaging-pa.clients6.google.com";
const PAIRING: &str = "/$rpc/google.internal.communications.instantmessaging.v1.Pairing";
const MESSAGING: &str = "/$rpc/google.internal.communications.instantmessaging.v1.Messaging";
const REGISTRATION: &str = "/$rpc/google.internal.communications.instantmessaging.v1.Registration";

pub fn url_register_phone_relay() -> String { format!("{IM}{PAIRING}/RegisterPhoneRelay") }
pub fn url_refresh_phone_relay() -> String { format!("{IM}{PAIRING}/RefreshPhoneRelay") }
pub fn url_revoke_relay_pairing() -> String { format!("{IM}{PAIRING}/RevokeRelayPairing") }
pub fn url_receive_messages(google: bool) -> String { format!("{}{MESSAGING}/ReceiveMessages", if google { IM_G } else { IM }) }
pub fn url_send_message(google: bool) -> String { format!("{}{MESSAGING}/SendMessage", if google { IM_G } else { IM }) }
pub fn url_ack_messages(google: bool) -> String { format!("{}{MESSAGING}/AckMessages", if google { IM_G } else { IM }) }
pub fn url_sign_in_gaia() -> String { format!("{IM_G}{REGISTRATION}/SignInGaia") }
pub const URL_CONFIG: &str = "https://messages.google.com/web/config";
pub fn url_register_refresh() -> String { format!("{IM_G}{REGISTRATION}/RegisterRefresh") }
#[allow(dead_code)]
pub fn url_upload_media() -> String { format!("{IM}/upload") }

/// Headers for a media download GET (metadata carries the auth token).
pub fn download_headers(metadata: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    let set = |h: &mut HeaderMap, k: &'static str, v: &str| { h.insert(k, v.parse().unwrap()); };
    set(&mut h, "x-goog-download-metadata", metadata);
    set(&mut h, "sec-ch-ua", SEC_UA);
    set(&mut h, "sec-ch-ua-mobile", "?1");
    set(&mut h, "user-agent", USER_AGENT);
    set(&mut h, "sec-ch-ua-platform", "\"Android\"");
    set(&mut h, "accept", "*/*");
    set(&mut h, "origin", "https://messages.google.com");
    set(&mut h, "sec-fetch-site", "cross-site");
    set(&mut h, "sec-fetch-mode", "cors");
    set(&mut h, "sec-fetch-dest", "empty");
    set(&mut h, "referer", "https://messages.google.com/");
    set(&mut h, "accept-language", "en-US,en;q=0.9");
    h
}

/// Headers for a resumable media upload POST.
pub fn upload_headers(size: usize, command: &str, offset: Option<usize>, mime: &str, protocol: Option<&str>) -> HeaderMap {
    let mut h = HeaderMap::new();
    let set = |h: &mut HeaderMap, k: &'static str, v: &str| { h.insert(k, v.parse().unwrap()); };
    set(&mut h, "sec-ch-ua", SEC_UA);
    if let Some(p) = protocol { set(&mut h, "x-goog-upload-protocol", p); }
    set(&mut h, "x-goog-upload-header-content-length", &size.to_string());
    set(&mut h, "sec-ch-ua-mobile", "?1");
    set(&mut h, "user-agent", USER_AGENT);
    if !mime.is_empty() { set(&mut h, "x-goog-upload-header-content-type", mime); }
    set(&mut h, "content-type", "application/x-www-form-urlencoded;charset=UTF-8");
    set(&mut h, "x-goog-upload-command", command);
    if let Some(o) = offset { set(&mut h, "x-goog-upload-offset", &o.to_string()); }
    set(&mut h, "sec-ch-ua-platform", "\"Android\"");
    set(&mut h, "accept", "*/*");
    set(&mut h, "origin", "https://messages.google.com");
    set(&mut h, "sec-fetch-site", "cross-site");
    set(&mut h, "sec-fetch-mode", "cors");
    set(&mut h, "sec-fetch-dest", "empty");
    set(&mut h, "referer", "https://messages.google.com/");
    set(&mut h, "accept-language", "en-US,en;q=0.9");
    h
}

pub const CT_PROTOBUF: &str = "application/x-protobuf";
pub const CT_PBLITE: &str = "application/json+protobuf";

pub fn relay_headers(content_type: Option<&str>) -> HeaderMap {
    let mut h = HeaderMap::new();
    let set = |h: &mut HeaderMap, k: &'static str, v: &str| { h.insert(k, v.parse().unwrap()); };
    set(&mut h, "sec-ch-ua", SEC_UA);
    set(&mut h, "x-user-agent", "grpc-web-javascript/0.1");
    set(&mut h, "x-goog-api-key", API_KEY);
    if let Some(ct) = content_type { set(&mut h, "content-type", ct); }
    set(&mut h, "sec-ch-ua-mobile", "?1");
    set(&mut h, "user-agent", USER_AGENT);
    set(&mut h, "sec-ch-ua-platform", "\"Android\"");
    set(&mut h, "accept", "*/*");
    set(&mut h, "origin", "https://messages.google.com");
    set(&mut h, "sec-fetch-site", "cross-site");
    set(&mut h, "sec-fetch-mode", "cors");
    set(&mut h, "sec-fetch-dest", "empty");
    set(&mut h, "referer", "https://messages.google.com/");
    set(&mut h, "accept-language", "en-US,en;q=0.9");
    h
}

pub fn build_client(long_poll: bool) -> Result<reqwest::Client> {
    // Keepalive probes notice a connection that died silently (suspend, Wi-Fi/VPN switch) instead
    // of leaving the long poll waiting on it until the 30-minute timeout.
    let mut b = reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(10))
        .tcp_keepalive(std::time::Duration::from_secs(30))
        .tcp_keepalive_interval(std::time::Duration::from_secs(10))
        .tcp_keepalive_retries(3);
    b = if long_poll { b.timeout(std::time::Duration::from_secs(30 * 60)) } else { b.timeout(std::time::Duration::from_secs(120)) };
    Ok(b.build()?)
}

pub enum Body { Proto(Vec<u8>), PbLite(Vec<u8>) }

pub fn body_proto<M: Message>(m: &M) -> Body { Body::Proto(m.encode_to_vec()) }
pub fn body_pblite<M: ReflectMessage>(m: &M) -> Result<Body> { Ok(Body::PbLite(crate::gm::pblite::encode(m)?)) }

/// Send as the browser called `user_agent` instead. The client hints describe Chrome, so they go.
fn set_browser(h: &mut HeaderMap, user_agent: &str) -> Result<()> {
    h.insert("user-agent", user_agent.parse().context("user agent")?);
    for k in ["sec-ch-ua", "sec-ch-ua-mobile", "sec-ch-ua-platform"] { h.remove(k); }
    Ok(())
}

/// POST with retries on 5xx; returns raw response. `cookies` = (Cookie, Authorization) for Google-account sessions.
pub async fn post(cli: &reqwest::Client, url: &str, body: Body, cookies: Option<(String, String)>, user_agent: Option<&str>) -> Result<reqwest::Response> {
    let (ct, bytes) = match body { Body::Proto(b) => (CT_PROTOBUF, b), Body::PbLite(b) => (CT_PBLITE, b) };
    let mut headers = relay_headers(Some(ct));
    if let Some(ua) = user_agent { set_browser(&mut headers, ua)?; }
    let mut attempt = 0;
    let started = std::time::Instant::now();
    let path = url.rsplit('/').next().unwrap_or(url);
    loop {
        attempt += 1;
        let t0 = std::time::Instant::now();
        let mut req = cli.post(url).headers(headers.clone()).body(bytes.clone());
        if let Some((c, a)) = &cookies { req = req.header("cookie", c).header("authorization", a); }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                // Name the phase (dns / connect / tls / timeout) so a stall on a flaky link is diagnosable from the log.
                let phase = if e.is_timeout() { "timeout" } else if e.is_connect() { "connect" } else if e.is_request() { "request" } else { "other" };
                tracing::warn!(rpc = path, attempt, phase, elapsed_ms = t0.elapsed().as_millis() as u64, "POST failed: {e}");
                return Err(anyhow::Error::new(e)).with_context(|| format!("POST {url}"));
            }
        };
        let ms = t0.elapsed().as_millis() as u64;
        // Slow-but-successful is the interesting case (VPN flaps, resolver timeouts): keep it in the log.
        if ms > 2000 { tracing::info!(rpc = path, attempt, status = resp.status().as_u16(), elapsed_ms = ms, "slow POST"); }
        else { tracing::trace!(rpc = path, status = resp.status().as_u16(), elapsed_ms = ms, "POST"); }
        if resp.status().as_u16() < 500 || attempt >= 3 { return Ok(resp); }
        tracing::warn!(rpc = path, status = %resp.status(), attempt, total_ms = started.elapsed().as_millis() as u64, "server error, retrying");
        tokio::time::sleep(std::time::Duration::from_secs(attempt)).await;
    }
}

/// Parse a response in whichever encoding Google chose (binary proto or pblite).
pub async fn parse<M: ReflectMessage + Default>(resp: reqwest::Response) -> Result<M> {
    let status = resp.status();
    let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").split(';').next().unwrap_or("").trim().to_string();
    let url = resp.url().to_string();
    let body = resp.bytes().await?;
    if !status.is_success() {
        let msg = if ct == CT_PBLITE || ct == "text/plain" {
            crate::gm::pblite::decode::<crate::gm::proto::authentication::ErrorResponse>(&body).map(|e| e.message).unwrap_or_default()
        } else { String::new() };
        return Err(anyhow!("{url}: HTTP {status} {msg} [{}]", String::from_utf8_lossy(&body[..body.len().min(300)])));
    }
    match ct.as_str() {
        CT_PROTOBUF => Ok(M::decode(body.as_ref())?),
        CT_PBLITE | "text/plain" => crate::gm::pblite::decode::<M>(&body),
        other => Err(anyhow!("{url}: unknown content-type {other:?}")),
    }
}
