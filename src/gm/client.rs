//! The Messages-for-Web client: pairing, token refresh, long-poll, and typed RPCs.
use crate::gm::auth::{AuthData, QR_NETWORK};
use crate::gm::proto::config::Config;
use crate::gm::events::Event;
use crate::gm::http;
use crate::gm::ids;
use crate::gm::proto::authentication::*;
use crate::gm::proto::client::*;
use crate::gm::proto::events::{RpcPairData, UpdateEvents, rpc_pair_data, update_events};
use crate::gm::proto::rpc::*;
use crate::gm::proto::util::EmptyArr;
use crate::gm::proto::{conversations, settings};
use crate::gm::session::{Incoming, Session, auth_message};
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use futures_util::StreamExt;
use prost::Message;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

fn browser_details() -> BrowserDetails {
    BrowserDetails { user_agent: http::USER_AGENT.into(), browser_type: BrowserType::Other as i32, os: "Bubo".into(), device_type: DeviceType::Tablet as i32 }
}

pub struct Client {
    pub auth: Mutex<AuthData>,
    http: reqwest::Client,
    lp_http: reqwest::Client,
    session: Session,
    events: async_channel::Sender<Event>,
    listen_id: AtomicU64,
    /// Number of replayed (old) events the server told us to expect on this listen.
    skip_count: AtomicI64,
    conversations_fetched: AtomicBool,
    refresh_lock: AsyncMutex<()>,
    me: std::sync::Weak<Client>,
    /// True while a ReceiveMessages stream is open; `stream_opened` wakes waiters on each (re)open.
    stream_open: AtomicBool,
    pub(crate) stream_opened: tokio::sync::Notify,
    /// The phone stopped pushing to this session (another client took over, or it timed us out).
    /// Cleared when it tells us we're the active browser again.
    inactive: AtomicBool,
    /// A reclaim of the active session is in progress (see `reclaim_active_session`).
    reclaiming: AtomicBool,
    /// `full_size_image` calls waiting for the phone's upload, keyed by the media part's action id.
    full_size_waiters: Mutex<FullSizeWaiters>,
}

type FullSizeWaiters = std::collections::HashMap<String, Vec<tokio::sync::oneshot::Sender<(String, Vec<u8>)>>>;

pub struct SendOpts {
    pub request_id: Option<String>,
    pub omit_ttl: bool,
    pub custom_ttl: Option<i64>,
    pub dont_encrypt: bool,
    pub message_type: MessageType,
    pub expect_response: bool,
    /// How long to wait for the phone's reply (default 60 s).
    pub timeout: Duration,
}
impl Default for SendOpts {
    fn default() -> Self { Self { request_id: None, omit_ttl: false, custom_ttl: None, dont_encrypt: false, message_type: MessageType::BugleMessage, expect_response: true, timeout: Duration::from_secs(60) } }
}

#[allow(dead_code)]
impl Client {
    pub fn new(auth: AuthData) -> Result<(Arc<Self>, async_channel::Receiver<Event>)> {
        let (tx, rx) = async_channel::unbounded();
        let (http, lp_http) = (http::build_client(false)?, http::build_client(true)?);
        let c = Arc::new_cyclic(|me| Self {
            auth: Mutex::new(auth), http, lp_http,
            session: Session::default(), events: tx, listen_id: AtomicU64::new(0), skip_count: AtomicI64::new(0),
            conversations_fetched: AtomicBool::new(false), refresh_lock: AsyncMutex::new(()), me: me.clone(), stream_open: AtomicBool::new(false), stream_opened: tokio::sync::Notify::new(),
            inactive: AtomicBool::new(false), reclaiming: AtomicBool::new(false), full_size_waiters: Mutex::default(),
        });
        c.session.reset_session_id();
        Ok((c, rx))
    }

    pub(crate) fn emit(&self, e: Event) { let _ = self.events.try_send(e); }

    /// Wait (bounded) for the ReceiveMessages stream to be open. Replies to RPCs arrive on that
    /// stream, so sending before it exists just burns the reply timeout; the web client opens the
    /// stream first too. Returns false if it did not open in time — callers proceed anyway, since
    /// Google queues replies and the stream may open a moment later.
    pub(crate) async fn wait_stream_open(&self, max: Duration) -> bool {
        let notified = self.stream_opened.notified();
        if self.stream_open.load(Ordering::SeqCst) { return true; }
        tokio::pin!(notified);
        notified.as_mut().enable();
        tokio::time::timeout(max, notified).await.is_ok()
    }
    pub(crate) fn is_google(&self) -> bool { self.auth.lock().unwrap().is_google() }
    fn network(&self) -> &'static str { self.auth.lock().unwrap().network() }
    /// POST through the relay, attaching Google cookies when we have them and absorbing any refreshed ones.
    pub(crate) async fn post(&self, long_poll: bool, url: &str, body: http::Body) -> Result<reqwest::Response> { self.post_as(long_poll, url, body, None).await }
    /// `post`, but presenting `user_agent` as the browser.
    pub(crate) async fn post_as(&self, long_poll: bool, url: &str, body: http::Body, user_agent: Option<&str>) -> Result<reqwest::Response> {
        let cookies = self.auth.lock().unwrap().cookie_headers();
        let cli = if long_poll { &self.lp_http } else { &self.http };
        let resp = http::post(cli, url, body, cookies, user_agent).await?;
        let set: Vec<String> = resp.headers().get_all("set-cookie").iter().filter_map(|v| v.to_str().ok().map(String::from)).collect();
        if !set.is_empty() { self.auth.lock().unwrap().absorb_set_cookies(set.iter().map(String::as_str)); }
        Ok(resp)
    }
    /// GET `/web/config` — the web client's bootstrap; yields our device/session ID.
    pub(crate) async fn fetch_config(&self) -> Result<Config> {
        let cookies = self.auth.lock().unwrap().cookie_headers();
        let mut h = http::relay_headers(None);
        h.remove("x-user-agent"); h.remove("origin");
        h.insert("sec-fetch-site", "same-origin".parse().unwrap());
        let mut req = self.http.get(http::URL_CONFIG).headers(h);
        if let Some((c, a)) = cookies { req = req.header("cookie", c).header("authorization", a); }
        let resp = req.send().await?;
        if resp.url().host_str() == Some("accounts.google.com") || resp.url().path().contains("ServiceLogin") {
            anyhow::bail!("the Google session cookies didn't authenticate (missing OSID?). Try signing in again.");
        }
        let cfg: Config = http::parse(resp).await?;
        if let Some(id) = cfg.device_info.as_ref().map(|d| d.device_id.clone()).filter(|s| !s.is_empty()) { self.auth.lock().unwrap().session_id = Some(id); }
        Ok(cfg)
    }
    fn token(&self) -> Vec<u8> { self.auth.lock().unwrap().tachyon_token.clone() }
    pub fn is_paired(&self) -> bool { self.auth.lock().unwrap().is_paired() }
    pub fn phone_id(&self) -> Option<String> { self.auth.lock().unwrap().phone_id().map(str::to_owned) }
    pub(crate) fn save_auth(&self) { if let Err(e) = self.auth.lock().unwrap().save() { tracing::error!("saving auth: {e:#}"); } }

    // ───────────────────────────── pairing ─────────────────────────────

    /// Begin QR pairing: registers with the relay, starts listening for the phone,
    /// returns the URL to encode into the QR code.
    pub async fn start_pairing(self: &Arc<Self>) -> Result<String> {
        let key = self.auth.lock().unwrap().refresh_key.public_der()?;
        let payload = AuthenticationContainer {
            auth_message: Some(auth_message(uuid::Uuid::new_v4().to_string(), &[], QR_NETWORK)),
            browser_details: Some(browser_details()),
            data: Some(authentication_container::Data::KeyData(KeyData { ecdsa_keys: Some(EcdsaKeys { field1: 2, encrypted_keys: key }), ..Default::default() })),
        };
        let resp: RegisterPhoneRelayResponse = http::parse(self.post(false, &http::url_register_phone_relay(), http::body_proto(&payload)).await?).await?;
        let tok = resp.auth_key_data.as_ref().ok_or_else(|| anyhow!("no auth key data in RegisterPhoneRelay response"))?;
        self.auth.lock().unwrap().update_token(tok);
        let me = self.clone();
        tokio::spawn(async move { me.long_poll_loop(false).await; });
        Ok(self.qr_url(&resp.pairing_key))
    }

    fn qr_url(&self, pairing_key: &[u8]) -> String {
        let a = self.auth.lock().unwrap();
        let d = UrlData { pairing_key: pairing_key.to_vec(), aes_key: a.request_crypto.aes_key.clone(), hmac_key: a.request_crypto.hmac_key.clone() };
        format!("{}{}", http::QR_URL_BASE, B64.encode(d.encode_to_vec()))
    }

    /// Ask for a fresh pairing key (the QR expires); returns a new QR URL.
    pub async fn refresh_pairing(&self) -> Result<String> {
        let payload = AuthenticationContainer { auth_message: Some(auth_message(uuid::Uuid::new_v4().to_string(), &self.token(), QR_NETWORK)), ..Default::default() };
        let resp: RefreshPhoneRelayResponse = http::parse(self.post(false, &http::url_refresh_phone_relay(), http::body_proto(&payload)).await?).await?;
        Ok(self.qr_url(&resp.pair_key))
    }

    fn complete_pairing(self: &Arc<Self>, data: &PairedData) {
        {
            let mut a = self.auth.lock().unwrap();
            if let Some(t) = &data.token_data { a.update_token(t); }
            a.mobile = data.mobile.as_ref().map(Into::into);
            a.browser = data.browser.as_ref().map(Into::into);
        }
        self.save_auth();
        self.emit(Event::Paired { phone_id: data.mobile.as_ref().map(|m| m.source_id.clone()).unwrap_or_default() });
        let me = self.clone();
        tokio::spawn(async move {
            // Give the phone a moment to persist the pairing before we reconnect as a paired browser.
            tokio::time::sleep(Duration::from_secs(2)).await;
            if let Err(e) = me.connect().await { tracing::error!("reconnect after pairing: {e:#}"); }
        });
    }

    pub async fn unpair(&self) -> Result<()> {
        if self.is_google() { return self.unpair_gaia().await; }
        let (tok, browser) = { let a = self.auth.lock().unwrap(); (a.tachyon_token.clone(), a.browser_device()) };
        if tok.is_empty() || browser.is_none() { return Ok(()); }
        let payload = RevokeRelayPairingRequest { auth_message: Some(auth_message(uuid::Uuid::new_v4().to_string(), &tok, "")), browser };
        let _: RevokeRelayPairingResponse = http::parse(self.post(false, &http::url_revoke_relay_pairing(), http::body_proto(&payload)).await?).await?;
        Ok(())
    }

    // ───────────────────────────── connection ─────────────────────────────

    /// Connect as a paired browser: refresh the token, open the stream, start ack/ping tasks.
    pub async fn connect(self: &Arc<Self>) -> Result<()> {
        if !self.is_paired() { bail!("not paired"); }
        self.refresh_token().await?;
        let generation = self.listen_id.fetch_add(1, Ordering::SeqCst) + 1;
        let me = self.clone();
        tokio::spawn(async move { me.listen(true, generation).await; });
        let me = self.clone();
        tokio::spawn(async move { me.ack_loop(generation).await; });
        let me = self.clone();
        tokio::spawn(async move { me.ping_loop(generation).await; });
        Ok(())
    }

    pub fn disconnect(&self) {
        self.listen_id.fetch_add(1, Ordering::SeqCst);
        self.session.cancel_all();
        self.full_size_waiters.lock().unwrap().clear();
        self.stream_open.store(false, Ordering::SeqCst);
    }

    async fn refresh_token(&self) -> Result<()> {
        let _g = self.refresh_lock.lock().await;
        let (needs, browser, key) = { let a = self.auth.lock().unwrap(); (a.token_needs_refresh(), a.browser_device(), a.refresh_key.clone()) };
        let Some(browser) = browser else { return Ok(()) };
        if !needs { return Ok(()); }
        let request_id = uuid::Uuid::new_v4().to_string();
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as i64 * 1000;
        let sig = key.sign_refresh(&request_id, ts)?;
        let payload = RegisterRefreshRequest {
            message_auth: Some(auth_message(request_id, &self.token(), self.network())),
            curr_browser_device: Some(browser), unix_timestamp: ts, signature: sig,
            parameters: Some(register_refresh_request::Parameters { empty_arr: Some(EmptyArr {}), more_parameters: None }),
            message_type: 2,
        };
        tracing::debug!("refreshing tachyon token");
        let resp: RegisterRefreshResponse = http::parse(self.post(false, &http::url_register_refresh(), http::body_pblite(&payload)?).await?).await?;
        let tok = resp.token_data.filter(|t| !t.tachyon_auth_token.is_empty()).ok_or_else(|| anyhow!("no token in RegisterRefresh response"))?;
        self.auth.lock().unwrap().update_token(&tok);
        self.save_auth();
        Ok(())
    }

    pub(crate) async fn long_poll_loop_pub(self: Arc<Self>, logged_in: bool) { self.long_poll_loop(logged_in).await }

    async fn long_poll_loop(self: Arc<Self>, logged_in: bool) {
        let my_id = self.listen_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.listen(logged_in, my_id).await;
    }

    async fn listen(self: Arc<Self>, logged_in: bool, my_id: u64) {
        let listen_req_id = uuid::Uuid::new_v4().to_string();
        let mut errors = 0u64;
        let mut first = true;
        let mut disconnected_at: Option<std::time::Instant> = None;
        while self.listen_id.load(Ordering::SeqCst) == my_id {
            if logged_in
                && let Err(e) = self.refresh_token().await {
                    let fatal = e.to_string().contains("HTTP 401") || e.to_string().contains("HTTP 403") || e.to_string().contains("HTTP 404");
                    if fatal { self.emit(Event::ListenFatal(format!("token refresh: {e:#}"))); return; }
                    errors += 1; tracing::warn!(errors, "listen: token refresh: {e:#}"); self.emit(Event::ListenError(format!("token refresh: {e:#}")));
                    tokio::time::sleep(Duration::from_secs(((errors + 1) * 5).min(60))).await; continue;
                }
            let payload = ReceiveMessagesRequest {
                auth: Some(auth_message(listen_req_id.clone(), &self.token(), self.network())),
                unknown: Some(receive_messages_request::UnknownEmptyObject2 { unknown: Some(receive_messages_request::UnknownEmptyObject1 {}) }),
            };
            let body = match http::body_pblite(&payload) { Ok(b) => b, Err(e) => { tracing::error!("encode: {e:#}"); return; } };
            let open_started = std::time::Instant::now();
            let resp = match self.post(true, &http::url_receive_messages(self.is_google()), body).await {
                Ok(r) => r,
                Err(e) => { errors += 1; tracing::warn!(errors, "listen: open stream: {e:#}"); self.emit(Event::ListenError(e.to_string())); tokio::time::sleep(Duration::from_secs(((errors + 1) * 5).min(60))).await; continue; }
            };
            let status = resp.status().as_u16();
            if status == 401 || status == 403 {
                let b = resp.text().await.unwrap_or_default();
                self.emit(Event::ListenFatal(format!("HTTP {status}: {b}"))); return;
            } else if status >= 400 {
                errors += 1; tracing::warn!(errors, status, "listen: open stream rejected"); self.emit(Event::ListenError(format!("HTTP {status}")));
                tokio::time::sleep(Duration::from_secs(((errors + 1) * 5).min(60))).await; continue;
            }
            if self.listen_id.load(Ordering::SeqCst) != my_id { return; }
            errors = 0;
            tracing::debug!(listen = my_id, open_ms = open_started.elapsed().as_millis() as u64, "long poll opened");
            self.stream_open.store(true, Ordering::SeqCst);
            self.stream_opened.notify_waiters();
            if logged_in {
                if first { first = false; let me = self.clone(); tokio::spawn(async move { me.post_connect(my_id).await; }); }
                else if disconnected_at.map(|t| t.elapsed() > Duration::from_secs(60)).unwrap_or(false) {
                    let me = self.clone(); tokio::spawn(async move { me.get_updates_after_gap().await; });
                }
                self.emit(Event::Connected);
            }
            self.read_stream(resp, my_id).await;
            if self.listen_id.load(Ordering::SeqCst) != my_id { return; }
            self.stream_open.store(false, Ordering::SeqCst);
            disconnected_at = Some(std::time::Instant::now());
            tracing::info!(listen = my_id, lived_s = open_started.elapsed().as_secs(), "long poll closed");
        }
    }

    /// Consume one ReceiveMessages stream: `[[` then comma-separated pblite arrays, then `]]`.
    async fn read_stream(&self, resp: reqwest::Response, my_id: u64) {
        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut opened = false;
        let mut scanner = FrameScanner::default();
        while let Some(chunk) = stream.next().await {
            if self.listen_id.load(Ordering::SeqCst) != my_id { return; }
            let chunk = match chunk { Ok(c) => c, Err(e) => { tracing::warn!("stream read: {e}"); return; } };
            buf.extend_from_slice(&chunk);
            loop {
                // trim leading whitespace / separators
                let mut i = 0;
                while i < buf.len() && (buf[i] == b',' || buf[i].is_ascii_whitespace()) { i += 1; }
                if !opened {
                    if buf.len() < i + 2 { buf.drain(..i); break; }
                    if &buf[i..i + 2] != b"[[" { tracing::warn!("stream did not open with [[: {:?}", String::from_utf8_lossy(&buf[..buf.len().min(40)])); return; }
                    // Body is `[[` frame `,` frame … `]]` — each frame is itself a JSON array.
                    opened = true; i += 2;
                }
                if i >= buf.len() { buf.clear(); break; }
                if buf[i] == b']' { tracing::debug!("stream end marker"); return; }
                match scanner.scan(&buf[i..]) {
                    Some(len) => {
                        self.handle_frame(&buf[i..i + len]);
                        scanner = FrameScanner::default();
                        buf.drain(..i + len);
                    }
                    None => {
                        if buf.len()-i > 32*1024*1024 { tracing::warn!("oversized incomplete stream frame"); return; }
                        buf.drain(..i);
                        break;
                    }
                }
            }
        }
        tracing::debug!("stream closed");
    }

    fn handle_frame(&self, frame: &[u8]) {
        let payload: LongPollingPayload = match crate::gm::pblite::decode(frame) {
            Ok(p) => p, Err(e) => { tracing::warn!("bad frame: {e:#} {}", String::from_utf8_lossy(&frame[..frame.len().min(200)])); return; }
        };
        if let Some(data) = payload.data { self.handle_rpc(data); }
        else if let Some(ack) = payload.ack { let n = ack.count.unwrap_or(0) as i64; tracing::debug!(n, "startup ack count"); self.skip_count.store(n, Ordering::SeqCst); }
        else if payload.heartbeat.is_some() { tracing::trace!("heartbeat"); }
        else if payload.start_read.is_some() { tracing::trace!("startRead"); }
    }

    fn handle_rpc(&self, raw: IncomingRpcMessage) {
        let msg = match self.decode_incoming(raw) {
            Ok(m) => m,
            Err((id, e)) => { tracing::warn!("decode incoming {id}: {e:#}"); self.session.queue_ack(&id); return; }
        };
        self.session.queue_ack(&msg.response_id);
        tracing::debug!(id = %msg.response_id, route = ?msg.route, action = ?msg.action(), session = msg.message.as_ref().map(|m| m.session_id.as_str()).unwrap_or(""),
            enc = msg.message.as_ref().map(|m| m.encrypted_data.len()).unwrap_or(0), unenc = msg.message.as_ref().map(|m| m.unencrypted_data.len()).unwrap_or(0), "← frame");
        if self.session.deliver(&msg, self.is_google()) { return; }
        match msg.route {
            BugleRoute::PairEvent => {
                if let Some(p) = &msg.pair {
                    match &p.event {
                        Some(rpc_pair_data::Event::Paired(d)) => { let me = self.as_arc(); me.complete_pairing(d); }
                        Some(rpc_pair_data::Event::Revoked(_)) => { self.emit(Event::Unpaired); }
                        None => {}
                    }
                }
            }
            BugleRoute::DataEvent => self.handle_update(msg),
            _ => tracing::debug!(route = ?msg.route, "ignoring route"),
        }
    }

    fn decode_incoming(&self, raw: IncomingRpcMessage) -> std::result::Result<Incoming, (String, anyhow::Error)> {
        let id = raw.response_id.clone();
        let route = BugleRoute::try_from(raw.bugle_route).unwrap_or(BugleRoute::Unknown);
        let mut inc = Incoming { response_id: id.clone(), route, is_old: false, pair: None, message: None, decrypted: None };
        let r: Result<()> = (|| {
            match route {
                BugleRoute::PairEvent => inc.pair = Some(RpcPairData::decode(raw.message_data.as_slice())?),
                BugleRoute::DataEvent => {
                    let m = RpcMessageData::decode(raw.message_data.as_slice())?;
                    if !m.encrypted_data.is_empty() {
                        inc.decrypted = Some(self.auth.lock().unwrap().request_crypto.decrypt(&m.encrypted_data)?);
                    }
                    inc.message = Some(m);
                }
                BugleRoute::GaiaEvent => {}
                BugleRoute::Unknown => bail!("unknown bugle route {}", raw.bugle_route),
            }
            Ok(())
        })();
        r.map_err(|e| (id, e))?;
        Ok(inc)
    }

    fn handle_update(&self, mut msg: Incoming) {
        if self.skip_count.load(Ordering::SeqCst) > 0 { self.skip_count.fetch_sub(1, Ordering::SeqCst); msg.is_old = true; }
        if matches!(msg.action(), ActionType::GetParticipantsThumbnail | ActionType::GetContactsThumbnail) {
            // Large thumbnail batches arrive split across multiple frames sharing the same
            // request id; the first satisfies the RPC waiter and subsequent frames land here.
            if !msg.is_old && let Some(dec) = &msg.decrypted {
                match GetThumbnailResponse::decode(dec.as_slice()) {
                    Ok(thumbs) if !thumbs.thumbnail.is_empty() => {
                        self.emit(Event::Thumbnails { contacts: msg.action() == ActionType::GetContactsThumbnail, thumbs });
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("follow-up {:?} decode: {e}", msg.action()),
                }
            }
            return;
        }
        if msg.action() != ActionType::GetUpdates { tracing::debug!(action = ?msg.action(), "unsolicited response"); return; }
        if msg.decrypted.is_none() && msg.message.as_ref().map(|m| m.unencrypted_data == [0x72, 0x00]).unwrap_or(false) {
            tracing::info!("phone reports this pairing expired; re-pairing needed");
            self.emit(Event::SessionExpired); return;
        }
        let Some(dec) = &msg.decrypted else { return };
        let ev = match UpdateEvents::decode(dec.as_slice()) { Ok(e) => e, Err(e) => { tracing::warn!("UpdateEvents decode: {e}"); return; } };
        match ev.event {
            Some(update_events::Event::ConversationEvent(c)) => { if !msg.is_old { for mut conv in c.data { ids::conversation(&mut conv); self.emit(Event::Conversation(conv)); } } }
            Some(update_events::Event::MessageEvent(m)) => {
                for mut part in m.data { ids::message(&mut part); self.resolve_full_size(&part); self.emit(Event::Message { msg: part, is_old: msg.is_old }); }
            }
            Some(update_events::Event::TypingEvent(t)) => { if !msg.is_old && let Some(mut d) = t.data { ids::typing(&mut d); self.emit(Event::Typing(d)); } }
            Some(update_events::Event::UserAlertEvent(a)) => {
                if !msg.is_old {
                    let t = crate::gm::proto::events::AlertType::try_from(a.alert_type).unwrap_or_default();
                    self.on_alert(t);
                    self.emit(Event::Alert(t));
                }
            }
            Some(update_events::Event::SettingsEvent(s)) => self.emit(Event::Settings(s)),
            Some(update_events::Event::BrowserPresenceCheckEvent(_)) => {
                let me = self.as_arc();
                tokio::spawn(async move { let _ = me.send_rpc(ActionType::AckBrowserPresence, None::<EmptyArr>, SendOpts { expect_response: false, ..Default::default() }).await; });
            }
            Some(update_events::Event::AccountChange(a)) => tracing::info!(?a, "account change"),
            None => tracing::debug!("empty UpdateEvents"),
        }
    }

    /// Track whether the phone is still pushing to us. When it drops this session for being idle
    /// or timed out, take it back: nothing else wants it, and otherwise new messages silently stop
    /// arriving until a restart. When another client took over (the plain BROWSER_INACTIVE), leave
    /// it be — fighting over the session would starve both — and let the UI offer "Use here".
    fn on_alert(&self, t: crate::gm::proto::events::AlertType) {
        use crate::gm::proto::events::AlertType as A;
        match t {
            A::BrowserActive => {
                if self.inactive.swap(false, Ordering::SeqCst) { tracing::info!("this session is active again"); }
            }
            A::BrowserInactive => { tracing::info!("phone moved to another browser session"); self.inactive.store(true, Ordering::SeqCst); }
            A::BrowserInactiveFromTimeout | A::BrowserInactiveFromInactivity => {
                tracing::info!(alert = ?t, "phone dropped this session; reclaiming");
                self.inactive.store(true, Ordering::SeqCst);
                let me = self.as_arc();
                tokio::spawn(async move { me.reclaim_active_session().await; });
            }
            _ => {}
        }
    }

    /// Make this the session the phone pushes to, retrying with backoff until the phone confirms
    /// with BROWSER_ACTIVE. Runs after a timeout/inactivity drop or an explicit "Use here".
    pub async fn reclaim_active_session(self: Arc<Self>) {
        if self.reclaiming.swap(true, Ordering::SeqCst) { return; }
        let my_id = self.listen_id.load(Ordering::SeqCst);
        for delay in [1u64, 5, 15, 30, 60, 120] {
            if self.listen_id.load(Ordering::SeqCst) != my_id { break; }
            if let Err(e) = self.set_active_session().await { tracing::warn!("reclaim active session: {e:#}"); }
            tokio::time::sleep(Duration::from_secs(delay)).await;
            if !self.inactive.load(Ordering::SeqCst) { break; }
        }
        self.reclaiming.store(false, Ordering::SeqCst);
    }

    fn as_arc(&self) -> Arc<Self> { self.me.upgrade().expect("client dropped") }

    async fn post_connect(self: Arc<Self>, generation:u64) {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if self.listen_id.load(Ordering::SeqCst) != generation { return; }
        self.send_acks().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        if self.listen_id.load(Ordering::SeqCst) != generation { return; }
        if let Err(e) = self.set_active_session().await { tracing::error!("set active session: {e:#}"); }
    }

    async fn get_updates_after_gap(self: Arc<Self>) {
        let sid = self.session.session_id();
        let _ = self.send_rpc(ActionType::GetUpdates, None::<EmptyArr>, SendOpts { request_id: Some(sid), omit_ttl: true, expect_response: false, ..Default::default() }).await;
    }

    /// GET_UPDATES with a fresh session ID: tells the phone which session receives pushes.
    pub async fn set_active_session(&self) -> Result<()> {
        let sid = self.session.reset_session_id();
        self.send_rpc(ActionType::GetUpdates, None::<EmptyArr>, SendOpts { request_id: Some(sid), omit_ttl: true, expect_response: false, ..Default::default() }).await.map(|_| ())
    }

    async fn ack_loop(self: Arc<Self>, my_id: u64) {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if self.listen_id.load(Ordering::SeqCst) != my_id { return; }
            self.send_acks().await;
        }
    }

    async fn send_acks(&self) {
        let ids = self.session.take_acks();
        if ids.is_empty() { return; }
        let (tok, browser) = { let a = self.auth.lock().unwrap(); (a.tachyon_token.clone(), a.browser_device()) };
        let payload = AckMessageRequest {
            auth_data: Some(auth_message(uuid::Uuid::new_v4().to_string(), &tok, self.network())),
            empty_arr: Some(EmptyArr {}),
            acks: ids.iter().map(|id| ack_message_request::Message { request_id: id.clone(), device: browser.clone() }).collect(),
        };
        let r: Result<OutgoingRpcResponse> = async { http::parse(self.post(false, &http::url_ack_messages(self.is_google()), http::body_pblite(&payload)?).await?).await }.await;
        if let Err(e) = r { tracing::warn!("acks failed, requeueing: {e:#}"); self.session.requeue_acks(ids); }
    }

    /// Ping the phone every minute; report when it stops answering.
    async fn ping_loop(self: Arc<Self>, my_id: u64) {
        let mut failures = 0;
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if self.listen_id.load(Ordering::SeqCst) != my_id { return; }
            let r = tokio::time::timeout(Duration::from_secs(60), self.send_rpc(ActionType::NotifyDittoActivity, Some(NotifyDittoActivityRequest { success: true }), SendOpts::default())).await;
            match r {
                Ok(Ok(_)) => { if failures >= 4 { self.emit(Event::PhoneRespondingAgain); } failures = 0; }
                _ => { failures += 1; if failures == 4 { self.emit(Event::PhoneNotResponding); }
                    if failures == 2 { let _ = self.set_active_session().await; } }
            }
        }
    }

    // ───────────────────────────── RPC ─────────────────────────────

    /// Send an action to the phone. With `expect_response`, waits (≤60 s) for the phone's reply.
    pub async fn send_rpc<M: Message>(&self, action: ActionType, data: Option<M>, opts: SendOpts) -> Result<Option<Incoming>> {
        let request_id = opts.request_id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let (tok, mobile, ttl, crypto, dest) = { let a = self.auth.lock().unwrap(); (a.tachyon_token.clone(), a.mobile_device(), a.tachyon_ttl, a.request_crypto.clone(), a.dest_reg_id.clone()) };
        let raw = data.map(|d| d.encode_to_vec());
        let (unencrypted, encrypted) = match raw { None => (vec![], vec![]), Some(r) if opts.dont_encrypt => (r, vec![]), Some(r) => (vec![], crypto.encrypt(&r)) };
        let inner = OutgoingRpcData { request_id: request_id.clone(), action: action as i32, unencrypted_proto_data: unencrypted, encrypted_proto_data: encrypted, session_id: self.session.session_id() };
        let msg = OutgoingRpcMessage {
            mobile,
            data: Some(outgoing_rpc_message::Data {
                request_id: request_id.clone(), bugle_route: BugleRoute::DataEvent as i32, message_data: inner.encode_to_vec(),
                message_type_data: Some(outgoing_rpc_message::data::Type { empty_arr: Some(EmptyArr {}), message_type: opts.message_type as i32 }),
            }),
            auth: Some(outgoing_rpc_message::Auth { request_id: request_id.clone(), tachyon_auth_token: tok, config_version: Some(crate::gm::auth::config_version()) }),
            ttl: opts.custom_ttl.unwrap_or(if opts.omit_ttl { 0 } else { ttl }),
            dest_registration_i_ds: dest.into_iter().collect(),
        };
        struct Cancel<'a>(&'a Session, &'a str);
        impl Drop for Cancel<'_> {
            fn drop(&mut self) { self.0.cancel(self.1); }
        }
        let _cancel = opts.expect_response.then(|| Cancel(&self.session, &request_id));
        let rx = if opts.expect_response { Some(self.session.wait_for(&request_id)) } else { None };
        if opts.expect_response && !self.wait_stream_open(Duration::from_secs(15)).await {
            tracing::warn!(?action, %request_id, "sending with no open ReceiveMessages stream");
        }
        tracing::debug!(?action, %request_id, "→ phone");
        let sent: Result<OutgoingRpcResponse> = async { http::parse(self.post(false, &http::url_send_message(self.is_google()), http::body_pblite(&msg)?).await?).await }.await;
        if let Err(e) = sent { self.session.cancel(&request_id); return Err(e); }
        let Some(rx) = rx else { return Ok(None) };
        match tokio::time::timeout(opts.timeout, rx).await {
            Ok(Ok(inc)) => { tracing::debug!(?action, %request_id, "← phone answered"); Ok(Some(inc)) }
            Ok(Err(_)) => { bail!("connection closed before {action:?} was answered") }
            Err(_) => { self.session.cancel(&request_id); bail!("phone did not respond to {action:?} within {:?}", opts.timeout) }
        }
    }

    async fn call<Req: Message, Resp: Message + Default>(&self, action: ActionType, req: Req, user: bool) -> Result<Resp> {
        let _ = user;
        let inc = self.send_rpc(action, Some(req), SendOpts::default()).await?.ok_or_else(|| anyhow!("no response"))?;
        inc.decode::<Resp>().with_context(|| format!("decoding {action:?} response"))
    }

    // ───────────────────────────── typed API ─────────────────────────────

    pub async fn list_conversations(&self, count: i64, folder: list_conversations_request::Folder) -> Result<ListConversationsResponse> {
        self.conversation_page(count, folder, None).await
    }
    pub async fn conversation_page(&self, count: i64, folder: list_conversations_request::Folder, cursor: Option<Cursor>) -> Result<ListConversationsResponse> {
        // The first fetch after connecting goes out as an "annotation" — mirrors the web client.
        let mt = if self.conversations_fetched.swap(true, Ordering::SeqCst) { MessageType::BugleMessage } else { MessageType::BugleAnnotation };
        let req = ListConversationsRequest { count, folder: folder as i32, cursor };
        let inc = self.send_rpc(ActionType::ListConversations, Some(req), SendOpts { message_type: mt, ..Default::default() }).await?.ok_or_else(|| anyhow!("no response"))?;
        let mut r: ListConversationsResponse = inc.decode()?;
        r.conversations.iter_mut().for_each(ids::conversation);
        Ok(r)
    }
    pub async fn get_conversation(&self, id: &str) -> Result<Option<conversations::Conversation>> {
        let mut c = self.call::<_, GetConversationResponse>(ActionType::GetConversation, GetConversationRequest { conversation_id: id.into() }, false).await?.conversation;
        c.iter_mut().for_each(ids::conversation);
        Ok(c)
    }
    pub async fn list_messages(&self, conversation_id: &str, count: i64, cursor: Option<Cursor>) -> Result<ListMessagesResponse> {
        let mut r: ListMessagesResponse = self.call(ActionType::ListMessages, ListMessagesRequest { conversation_id: conversation_id.into(), count, cursor }, false).await?;
        r.messages.iter_mut().for_each(ids::message);
        Ok(r)
    }
    pub async fn send_text(&self, conversation_id: &str, participant_id: &str, text: &str, sim: Option<settings::SimPayload>) -> Result<()> {
        self.send_text_id(conversation_id, participant_id, text, sim, uuid::Uuid::new_v4().to_string()).await
    }
    pub async fn send_text_id(&self, conversation_id: &str, participant_id: &str, text: &str, sim: Option<settings::SimPayload>, tmp: String) -> Result<()> {
        let req = SendMessageRequest {
            conversation_id: conversation_id.into(),
            message_payload: Some(MessagePayload {
                tmp_id: tmp.clone(), conversation_id: conversation_id.into(), participant_id: participant_id.into(), tmp_id2: tmp.clone(),
                message_payload_content: Some(MessagePayloadContent { message_content: Some(conversations::MessageContent { content: text.into() }) }),
                message_info: vec![conversations::MessageInfo { action_message_id: None, data: Some(conversations::message_info::Data::MessageContent(conversations::MessageContent { content: text.into() })) }],
            }),
            sim_payload: sim, tmp_id: tmp, force_rcs: false, reply: None,
        };
        accepted(self.call(ActionType::SendMessage, req, true).await?)
    }
    /// Captions must be separate sends. Combining them can stall the phone queue.
    pub async fn send_media(&self, conversation_id: &str, participant_id: &str, media: conversations::MediaContent, tmp: String) -> Result<()> {
        let info = vec![conversations::MessageInfo { action_message_id: None, data: Some(conversations::message_info::Data::MediaContent(media)) }];
        let req = SendMessageRequest {
            conversation_id: conversation_id.into(),
            message_payload: Some(MessagePayload { tmp_id: tmp.clone(), conversation_id: conversation_id.into(), participant_id: participant_id.into(), tmp_id2: tmp.clone(), message_payload_content: None, message_info: info }),
            sim_payload: None, tmp_id: tmp, force_rcs: false, reply: None,
        };
        accepted(self.call(ActionType::SendMessage, req, true).await?)
    }

    pub async fn resend(&self, message_id: String) -> Result<()> {
        self.send_rpc(ActionType::ResendMessage, Some(ResendMessageRequest { message_id }), SendOpts::default()).await.map(|_| ())
    }

    pub async fn mark_read(&self, conversation_id: &str, message_id: &str) -> Result<()> {
        self.send_rpc(ActionType::MessageRead, Some(MessageReadRequest { conversation_id: conversation_id.into(), message_id: message_id.into() }), SendOpts::default()).await.map(|_| ())
    }
    pub async fn set_typing(&self, conversation_id: &str, typing: bool) -> Result<()> {
        let req = TypingUpdateRequest { data: Some(typing_update_request::Data { conversation_id: conversation_id.into(), typing }), sim_payload: None };
        self.send_rpc(ActionType::TypingUpdates, Some(req), SendOpts { expect_response: false, ..Default::default() }).await.map(|_| ())
    }
    async fn call_thumbnails(&self, action: ActionType, ids: &[String]) -> Result<GetThumbnailResponse> {
        let inc = self.send_rpc(action, Some(GetThumbnailRequest { identifiers: ids.to_vec() }), SendOpts::default()).await?.ok_or_else(|| anyhow!("no response"))?;
        decode_thumbnails(&inc).with_context(|| format!("decoding {action:?} response"))
    }
    pub async fn participant_thumbnails(&self, ids: &[String]) -> Result<GetThumbnailResponse> {
        self.call_thumbnails(ActionType::GetParticipantsThumbnail, ids).await
    }
    /// Photos for address-book entries, keyed by `Contact.contact_id` (a different namespace
    /// from participant ids — the phone answers the two from different tables).
    pub async fn contact_thumbnails(&self, contact_ids: &[String]) -> Result<GetThumbnailResponse> {
        self.call_thumbnails(ActionType::GetContactsThumbnail, contact_ids).await
    }
    pub async fn list_contacts(&self) -> Result<ListContactsResponse> {
        self.call(ActionType::ListContacts, ListContactsRequest { i1: 1, i2: 350, i3: 50 }, false).await
    }
    pub async fn get_or_create_conversation(&self, numbers: &[String]) -> Result<GetOrCreateConversationResponse> {
        let req = GetOrCreateConversationRequest { numbers: numbers.iter().map(|n| conversations::ContactNumber { mysterious_int: 2, number: n.clone(), number2: n.clone(), ..Default::default() }).collect(), ..Default::default() };
        let mut r: GetOrCreateConversationResponse = self.call(ActionType::GetOrCreateConversation, req, true).await?;
        r.conversation.iter_mut().for_each(ids::conversation);
        Ok(r)
    }
    // ───────────────────────────── media ─────────────────────────────

    /// The phone sends images as a thumbnail only; the original exists just on the phone until
    /// something asks for it. Ask for it (`action_id` is the media part's `MessageInfo` action
    /// id) and wait for the phone to upload it. Returns the full image's (media id, key).
    pub async fn full_size_image(&self, message_id: &str, action_id: &str) -> Result<(String, Vec<u8>)> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        // Several opens of the same image (viewer closed and reopened) all wait on the one upload.
        self.full_size_waiters.lock().unwrap().entry(action_id.to_string()).or_default().push(tx);
        let req = GetFullSizeImageRequest { message_id: message_id.into(), action_message_id: action_id.into() };
        let r = async {
            let resp: GetFullSizeImageResponse = self.call(ActionType::GetFullSizeImage, req, false).await?;
            // Already uploaded (asked before): the reply has the id and no update will follow.
            if let Some(found) = resp.message.as_ref().and_then(|m| full_size_media(m, action_id)) { return Ok(found); }
            match tokio::time::timeout(Duration::from_secs(90), rx).await {
                Ok(Ok(found)) => Ok(found),
                _ => bail!("the phone did not send the full-size image"),
            }
        }.await;
        // Our receiver is gone now; drop its sender but leave other waiters for this image alone.
        let mut waiters = self.full_size_waiters.lock().unwrap();
        if let Some(txs) = waiters.get_mut(action_id) {
            txs.retain(|t| !t.is_closed());
            if txs.is_empty() { waiters.remove(action_id); }
        }
        r
    }

    fn resolve_full_size(&self, m: &conversations::Message) {
        let mut waiters = self.full_size_waiters.lock().unwrap();
        if waiters.is_empty() { return; }
        let ready: Vec<String> = waiters.keys().filter(|a| full_size_media(m, a).is_some()).cloned().collect();
        for a in ready {
            if let (Some(txs), Some(found)) = (waiters.remove(&a), full_size_media(m, &a)) {
                for tx in txs { let _ = tx.send(found.clone()); }
            }
        }
    }

    /// Download an attachment and decrypt it with its per-message key.
    pub async fn download_media(&self, attachment_id: &str, key: &[u8]) -> Result<Vec<u8>> {
        let (tok, net) = { let a = self.auth.lock().unwrap(); (a.tachyon_token.clone(), a.network()) };
        let req = DownloadAttachmentRequest {
            info: Some(AttachmentInfo { attachment_id: attachment_id.into(), encrypted: true }),
            auth_data: Some(auth_message(uuid::Uuid::new_v4().to_string(), &tok, net)),
        };
        let metadata = B64.encode(req.encode_to_vec());
        let resp = self.http.get(http::url_upload_media()).headers(http::download_headers(&metadata)).send().await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            tracing::warn!(%attachment_id, %status, key_len = key.len(), body = %String::from_utf8_lossy(&body[..body.len().min(300)]), "media download failed");
            bail!("media download HTTP {status}");
        }
        if key.is_empty() { return Ok(body.to_vec()); } // unencrypted attachment
        crate::gm::crypto::MediaCrypto::new(key)?.decrypt(&body)
    }

    /// Encrypt and upload a file; returns a `MediaContent` ready to attach to a message.
    pub async fn upload_media(&self, data: &[u8], file_name: &str, mime: &str) -> Result<conversations::MediaContent> {
        let (mc, key) = crate::gm::crypto::MediaCrypto::generate();
        let enc = mc.encrypt(data)?;
        // start (resumable)
        let (tok, net, mobile) = { let a = self.auth.lock().unwrap(); (a.tachyon_token.clone(), a.network(), a.mobile_device()) };
        let start_req = StartMediaUploadRequest { attachment_type: 1, auth_data: Some(auth_message(uuid::Uuid::new_v4().to_string(), &tok, net)), mobile };
        let payload = B64.encode(start_req.encode_to_vec());
        let start = self.http.post(http::url_upload_media()).headers(http::upload_headers(enc.len(), "start", None, mime, Some("resumable"))).body(payload).send().await?;
        if !start.status().is_success() { bail!("upload start HTTP {}", start.status()); }
        let upload_url = start.headers().get("x-goog-upload-url").and_then(|v| v.to_str().ok()).ok_or_else(|| anyhow!("no upload URL"))?.to_string();
        // finalize (single chunk)
        let fin = self.http.post(&upload_url).headers(http::upload_headers(enc.len(), "upload, finalize", Some(0), mime, None)).body(enc.clone()).send().await?;
        if !fin.status().is_success() { bail!("upload finalize HTTP {}", fin.status()); }
        let mut raw = fin.bytes().await?.to_vec();
        // response may be base64
        if raw.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/' || c == b'=') && raw.len() % 4 == 0
            && let Ok(dec) = B64.decode(&raw) { raw = dec; }
        let resp = UploadMediaResponse::decode(raw.as_slice())?;
        let media = resp.media.ok_or_else(|| anyhow!("no media in upload response"))?;
        let mt = media_format_for_mime(mime);
        Ok(conversations::MediaContent {
            format: mt as i32, media_id: media.media_id, media_name: file_name.into(), size: data.len() as i64,
            decryption_key: key, mime_type: mime.into(), ..Default::default()
        })
    }

    /// Delete a conversation on the phone. The phone follows up with a `Conversation` event
    /// carrying `status = DELETED`, which is what drops it from the list.
    pub async fn delete_conversation(&self, conversation_id: &str) -> Result<()> {
        let req = UpdateConversationRequest {
            action: ConversationActionStatus::Delete as i32,
            conversation_id: conversation_id.into(),
            action5: Some(ConversationAction5 { field2: true }),
            data: Some(update_conversation_request::Data::DeleteData(DeleteConversationData { conversation_id: conversation_id.into(), phone: None })),
        };
        let r: UpdateConversationResponse = self.call(ActionType::UpdateConversation, req, true).await?;
        if !r.success { bail!("phone refused to delete the conversation") }
        Ok(())
    }
    /// Move a conversation to the phone's archive, or back to the inbox. The phone follows up
    /// with a `Conversation` event carrying the new status.
    pub async fn set_archived(&self, conversation_id: &str, archived: bool) -> Result<()> {
        let status = if archived { conversations::ConversationStatus::Archived } else { conversations::ConversationStatus::Active };
        let req = UpdateConversationRequest {
            action: ConversationActionStatus::UnknownActionStatus as i32,
            conversation_id: conversation_id.into(),
            action5: None,
            data: Some(update_conversation_request::Data::UpdateData(UpdateConversationData {
                conversation_id: conversation_id.into(),
                data: Some(update_conversation_data::Data::Status(status as i32)),
            })),
        };
        let r: UpdateConversationResponse = self.call(ActionType::UpdateConversation, req, true).await?;
        if !r.success { bail!("phone refused to {} the conversation", if archived { "archive" } else { "unarchive" }) }
        Ok(())
    }
    /// React to a message: `Add` a first reaction, `Switch` ours to a different emoji, or
    /// `Remove` it. Everyone gets one reaction per message, as in the Messages app.
    pub async fn send_reaction(&self, message_id: &str, emoji: &str, action: send_reaction_request::Action) -> Result<()> {
        let req = SendReactionRequest { message_id: message_id.into(), reaction_data: Some(reaction_data(emoji)), action: action as i32, sim_payload: None };
        let r: SendReactionResponse = self.call(ActionType::SendReaction, req, true).await?;
        if !r.success { bail!("phone refused the reaction") }
        Ok(())
    }
    pub async fn is_bugle_default(&self) -> Result<bool> {
        Ok(self.call::<_, IsBugleDefaultResponse>(ActionType::IsBugleDefault, EmptyArr {}, false).await?.success)
    }
}

#[cfg(test)]
mod stream_tests {
    use super::FrameScanner;
    #[test]
    fn frames() {
        let body = br#"[[[null,null,null,[0]],[null,null,[]],[null,["id",19]]]]"#;
        let mut i = 2; let mut frames = vec![];
        loop {
            while body[i] == b',' { i += 1; }
            if body[i] == b']' { break; }
            let n = FrameScanner::default().scan(&body[i..]).unwrap();
            frames.push(std::str::from_utf8(&body[i..i + n]).unwrap().to_string());
            i += n;
        }
        assert_eq!(frames, vec!["[null,null,null,[0]]", "[null,null,[]]", r#"[null,["id",19]]"#]);
    }
}

/// The reactions the phone knows by name, and the emoji each stands for. The phone uses the
/// type for things like SMS fallback text ("Liked …"); any other emoji goes out as `CUSTOM`.
const NAMED_REACTIONS: &[(conversations::EmojiType, &str)] = {
    use conversations::EmojiType as T;
    &[
        (T::Like, "👍"), (T::Love, "😍"), (T::Laugh, "😂"), (T::Surprised, "😮"), (T::Sad, "😥"), (T::Angry, "😠"),
        (T::Dislike, "👎"), (T::Questioning, "🤔"), (T::CryingFace, "😢"), (T::PoutingFace, "😡"), (T::RedHeart, "❤️"),
    ]
};

/// Emoji compare equal with or without the U+FE0F presentation selector ("❤" vs "❤️").
pub fn same_emoji(a: &str, b: &str) -> bool { a.replace('\u{fe0f}', "") == b.replace('\u{fe0f}', "") }

/// The wire form of reacting with `emoji`.
pub fn reaction_data(emoji: &str) -> conversations::ReactionData {
    let ty = NAMED_REACTIONS.iter().find(|(_, e)| same_emoji(e, emoji)).map(|(t, _)| *t).unwrap_or(conversations::EmojiType::Custom);
    conversations::ReactionData { unicode: emoji.into(), r#type: ty as i32, custom_emoji: None }
}

/// The emoji a received reaction shows as: its Unicode, or the named type's emoji when the
/// phone sent only the type. Empty for custom (image) reactions we can't draw.
pub fn reaction_emoji(d: &conversations::ReactionData) -> String {
    if !d.unicode.is_empty() { return d.unicode.clone(); }
    NAMED_REACTIONS.iter().find(|(t, _)| *t as i32 == d.r#type).map(|(_, e)| e.to_string()).unwrap_or_default()
}

#[cfg(test)]
mod reaction_tests {
    use super::*;
    use conversations::EmojiType as T;
    #[test]
    fn named_and_custom() {
        assert_eq!(reaction_data("👍").r#type, T::Like as i32);
        assert_eq!(reaction_data("❤").r#type, T::RedHeart as i32);
        assert_eq!(reaction_data("🦉").r#type, T::Custom as i32);
        assert_eq!(reaction_data("🦉").unicode, "🦉");
        assert_eq!(reaction_emoji(&conversations::ReactionData { unicode: String::new(), r#type: T::Laugh as i32, custom_emoji: None }), "😂");
    }

    #[test]
    fn followup_thumbnail_frames_emit_events_and_empty_frame_decodes_empty() {
        let (client, rx) = Client::new(AuthData::new()).unwrap();
        let make_frame = |action: ActionType, decrypted: Option<Vec<u8>>| Incoming {
            response_id: "r1".into(),
            route: BugleRoute::DataEvent,
            is_old: false,
            pair: None,
            message: Some(RpcMessageData { session_id: "req-1".into(), action: action as i32, ..Default::default() }),
            decrypted,
        };
        // Empty payload (no photos in chunk) decodes cleanly instead of failing.
        let empty = make_frame(ActionType::GetParticipantsThumbnail, None);
        assert!(decode_thumbnails(&empty).unwrap().thumbnail.is_empty());

        // Follow-up participant thumbnail frame (after the RPC waiter was popped by frame 1) is emitted.
        let payload = GetThumbnailResponse {
            thumbnail: vec![get_thumbnail_response::Thumbnail {
                identifier: "42".into(),
                data: Some(ThumbnailData { image_buffer: vec![0x89, b'P', b'N', b'G'], ..Default::default() }),
            }],
        };
        client.handle_update(make_frame(ActionType::GetParticipantsThumbnail, Some(payload.encode_to_vec())));
        match rx.try_recv().unwrap() {
            Event::Thumbnails { contacts, thumbs } => {
                assert!(!contacts);
                assert_eq!(thumbs.thumbnail.len(), 1);
                assert_eq!(thumbs.thumbnail[0].identifier, "42");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Follow-up contact thumbnail frame marks `contacts = true`.
        client.handle_update(make_frame(ActionType::GetContactsThumbnail, Some(payload.encode_to_vec())));
        match rx.try_recv().unwrap() {
            Event::Thumbnails { contacts, .. } => assert!(contacts),
            other => panic!("unexpected event: {other:?}"),
        }
    }
}

/// Decode a thumbnail RPC frame; an empty `GetThumbnailResponse` encodes to zero bytes, so the
/// phone omits `encryptedData` when none of the requested ids have photos.
fn decode_thumbnails(inc: &Incoming) -> Result<GetThumbnailResponse> {
    if inc.decrypted.is_none() && inc.message.as_ref().is_none_or(|m| m.unencrypted_data.is_empty()) {
        return Ok(GetThumbnailResponse::default());
    }
    inc.decode()
}

/// The (media id, key) of `m`'s media part with this action id, once the phone has uploaded it.
fn full_size_media(m: &conversations::Message, action_id: &str) -> Option<(String, Vec<u8>)> {
    m.message_info.iter().filter(|i| i.action_message_id.as_deref() == Some(action_id)).find_map(|i| match &i.data {
        Some(conversations::message_info::Data::MediaContent(mc)) if !mc.media_id.is_empty() => Some((mc.media_id.clone(), mc.decryption_key.clone())),
        _ => None,
    })
}

/// The phone answers non-success when it won't send a message; make that an error.
#[derive(Debug, thiserror::Error)]
#[error("phone rejected the message (status {0})")]
pub struct Rejected(pub i32);

fn accepted(r: SendMessageResponse) -> Result<()> {
    if r.status == send_message_response::Status::Success as i32 { Ok(()) } else { Err(Rejected(r.status).into()) }
}

/// Best-effort MediaFormats for a MIME type (covers the common cases; unknowns → *_UNSPECIFIED).
fn media_format_for_mime(mime: &str) -> conversations::MediaFormats {
    use conversations::MediaFormats as F;
    match mime {
        "image/jpeg" => F::ImageJpeg, "image/jpg" => F::ImageJpg, "image/png" => F::ImagePng,
        "image/gif" => F::ImageGif, "image/bmp" | "image/x-ms-bmp" => F::ImageXMsBmp,
        "video/mp4" => F::VideoMp4, "video/webm" => F::VideoWebm, "video/3gpp" => F::Video3gpp,
        "audio/aac" => F::AudioAac, "audio/mp3" => F::AudioMp3, "audio/mpeg" => F::AudioMpeg, "audio/ogg" => F::AudioOgg,
        "application/pdf" => F::AppPdf, "text/vcard" => F::TextVcard, "text/calendar" => F::CalTextCalendar,
        m => match m.split('/').next().unwrap_or("") {
            "image" => F::ImageUnspecified, "video" => F::VideoUnspecified, "audio" => F::AudioUnspecified, _ => F::AppUnspecified,
        },
    }
}

/// Retain the scan offset and string escaping across network chunk boundaries.
#[derive(Default)]
struct FrameScanner {
    offset: usize,
    depth: i32,
    quoted: bool,
    escape: bool,
}

impl FrameScanner {
    fn scan(&mut self, bytes: &[u8]) -> Option<usize> {
        for &b in &bytes[self.offset..] {
            self.offset += 1;
            if self.quoted {
                if self.escape { self.escape = false; }
                else if b == b'\\' { self.escape = true; }
                else if b == b'"' { self.quoted = false; }
                continue;
            }
            match b {
                b'"' => self.quoted = true,
                b'[' | b'{' => self.depth += 1,
                b']' | b'}' => {
                    self.depth -= 1;
                    if self.depth == 0 { return Some(self.offset); }
                }
                _ => {}
            }
        }
        None
    }
}

#[test]
fn frames_across_every_split() {
    let frame = br#"["a\"[b]",{"key":[1,2]}]"#;
    for i in 0..frame.len() {
        let mut scanner = FrameScanner::default();
        assert_eq!(scanner.scan(&frame[..i]), None);
        assert_eq!(scanner.scan(frame), Some(frame.len()));
    }
}
