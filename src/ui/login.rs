//! Google sign-in in a WebView. Once messages.google.com has a SAPISID cookie we own a
//! signed-in session; hand the cookies to the client and run the emoji pairing.
use crate::gm::client::Client;
use crate::gm::gaia::BotGuardNeeded;
use anyhow::Context;
#[allow(unused_imports)] use adw::prelude::*;
#[allow(unused_imports)] use gtk4::prelude::*;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use webkit6::prelude::*;

const START_URL: &str = "https://messages.google.com/web/authentication";

pub struct LoginPage { pub widget: adw::NavigationPage }

fn network_session() -> webkit6::NetworkSession {
    let dirs = directories::ProjectDirs::from("dev", "turbinebmw", "bubo").unwrap();
    webkit6::NetworkSession::new(Some(dirs.data_dir().join("webkit").to_str().unwrap()), Some(dirs.cache_dir().join("webkit").to_str().unwrap()))
}

/// Forget the WebView's Google sign-in (cookies, storage, cache), then call `done`. Goes through
/// WebKit rather than deleting the directories, since its network process may still have them open.
pub fn clear_signin(done: impl FnOnce() + 'static) {
    let mgr = network_session().website_data_manager().unwrap();
    // WebKit wants a Send callback; it is invoked on the main thread, which the guard checks.
    let done = gtk4::glib::thread_guard::ThreadGuard::new(done);
    mgr.clear(webkit6::WebsiteDataTypes::ALL, gtk4::glib::TimeSpan::from_seconds(0), None::<&gtk4::gio::Cancellable>, move |res| {
        if let Err(e) = res { tracing::warn!("clearing WebView data: {e}"); }
        (done.into_inner())();
    });
}

impl LoginPage {
    /// `on_cookies` fires once with the harvested cookies.
    pub fn new(on_cookies: impl Fn(std::collections::HashMap<String, String>) + 'static) -> Self {
        let session = network_session();
        let web = webkit6::WebView::builder().network_session(&session).vexpand(true).build();
        if let Some(s) = WebViewExt::settings(&web) { s.set_user_agent(Some(crate::gm::http::USER_AGENT)); }
        let header = adw::HeaderBar::builder().title_widget(&adw::WindowTitle::new("Sign in to Google", "Bubo never sees your password — only the session cookies")).build();
        let tv = adw::ToolbarView::builder().content(&web).build();
        tv.add_top_bar(&header);
        let widget = adw::NavigationPage::builder().title("Sign in").child(&tv).build();

        let done = Rc::new(Cell::new(false));
        let on_cookies = Rc::new(on_cookies);
        // messages.google.com authenticates with an OSID cookie that is only issued while the
        // /web app page loads, so we must let that page load. We poll the cookie jar until both
        // SAPISID and OSID are present, then harvest and tear the WebView down — starting our own
        // pairing only afterwards, so the web app's rival handshake can't supersede ours.
        // `waited` counts polls made signed in *and* on the app: the signed-out page also lives
        // under /web (/web/welcome), and SAPISID appears on accounts.google.com before the redirect
        // that issues OSID, so neither time spent signing in nor that gap may use up the wait.
        let polling = Cell::new(false);
        fn try_harvest(wv: &webkit6::WebView, done: Rc<Cell<bool>>, on_cookies: Rc<dyn Fn(std::collections::HashMap<String, String>)>, waited: u32) {
            if done.get() { return; }
            let mgr = wv.network_session().unwrap().cookie_manager().unwrap();
            let (wv, done, on_cookies) = (wv.clone(), done.clone(), on_cookies.clone());
            mgr.cookies("https://messages.google.com/", None::<&gtk4::gio::Cancellable>, move |res| {
                if done.get() { return; }
                let map: std::collections::HashMap<String, String> = res.ok().map(|mut c| c.iter_mut().filter_map(|c| Some((c.name()?.to_string(), c.value()?.to_string()))).collect()).unwrap_or_default();
                let on_app = wv.uri().is_some_and(|u| is_app_url(&u));
                let step = harvest_step(map.contains_key("SAPISID"), map.contains_key("OSID"), on_app, waited);
                if step == Harvest::Take {
                    if done.replace(true) { return; }
                    if !map.contains_key("OSID") { tracing::warn!("proceeding without OSID cookie; /web/config may 401"); }
                    let (wv, on_cookies) = (wv.clone(), on_cookies.clone());
                    gtk4::glib::idle_add_local_once(move || { wv.stop_loading(); wv.load_uri("about:blank"); on_cookies(map); });
                } else {
                    let waited = if step == Harvest::WaitForOsid { waited + 1 } else { 0 };
                    gtk4::glib::timeout_add_local_once(std::time::Duration::from_millis(400), move || try_harvest(&wv, done, on_cookies, waited));
                }
            });
        }
        web.connect_load_changed(move |wv, ev| {
            if !matches!(ev, webkit6::LoadEvent::Committed | webkit6::LoadEvent::Finished) { return; }
            if wv.uri().is_some_and(|u| is_app_url(&u)) && !polling.replace(true) { try_harvest(wv, done.clone(), on_cookies.clone(), 0); }
        });
        web.load_uri(START_URL);
        Self { widget }
    }
}

fn is_app_url(u: &str) -> bool { u.starts_with("https://messages.google.com/web") && !u.starts_with("https://messages.google.com/web/authentication") }

#[derive(Debug, PartialEq)]
enum Harvest { Take, WaitForOsid, SigningIn }

/// What to do with the cookie jar as it is now. Without OSID we only give up waiting after 25
/// polls (10 s) of being signed in with the app page open.
fn harvest_step(sapisid: bool, osid: bool, on_app: bool, waited: u32) -> Harvest {
    match (sapisid, osid, on_app) {
        (true, true, _) => Harvest::Take,
        (true, false, true) if waited >= 25 => Harvest::Take,
        (true, false, true) => Harvest::WaitForOsid,
        _ => Harvest::SigningIn,
    }
}

pub struct EmojiPage { pub widget: adw::StatusPage }

impl EmojiPage {
    pub fn new() -> Self {
        let widget = adw::StatusPage::builder().title("Signing in…").icon_name("phone-symbolic").build();
        Self { widget }
    }
    pub fn show_emoji(&self, emoji: &str) {
        let l = gtk4::Label::builder().label(emoji).css_classes(["bubo-emoji"]).build();
        let css = gtk4::CssProvider::new();
        css.load_from_string(".bubo-emoji { font-size: 96px; }");
        gtk4::style_context_add_provider_for_display(&gtk4::gdk::Display::default().unwrap(), &css, gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION);
        self.widget.set_title("Tap this emoji on your phone");
        self.widget.set_description(Some("Messages on the phone is asking you to confirm a new device.\nPick the emoji that matches this one."));
        self.widget.set_child(Some(&l));
    }
    pub fn error(&self, e: &str) { self.widget.set_title("Pairing failed"); self.widget.set_description(Some(&gtk4::glib::markup_escape_text(e))); self.widget.set_child(None::<&gtk4::Widget>); }
    /// Like `error`, with a button labelled `label` that runs `retry`.
    pub fn error_with_retry(&self, e: &str, label: &str, retry: impl Fn() + 'static) {
        self.error(e);
        let b = gtk4::Button::builder().label(label).css_classes(["pill", "suggested-action"]).halign(gtk4::Align::Center).build();
        b.connect_clicked(move |_| retry());
        self.widget.set_child(Some(&b));
    }
    pub fn signing_in(&self) { self.widget.set_title("Signing in…"); self.widget.set_description(None); self.widget.set_child(Some(&adw::Spinner::new())); }
    pub fn paired(&self) { self.widget.set_title("Paired!"); self.widget.set_description(Some("Connecting…")); self.widget.set_child(None::<&gtk4::Widget>); }
}

/// Run both pairing phases on tokio; results come back on `tx`.
pub enum PairProgress { Emoji(String), Done, Failed(String) }

/// Must be called on the GTK main thread: a BotGuard token, if Google wants one, is made in a WebView.
pub fn run_gaia_pairing(client: Arc<Client>, tx: async_channel::Sender<PairProgress>) {
    gtk4::glib::spawn_future_local(async move {
        let last = match pair(client, &tx).await { Ok(()) => PairProgress::Done, Err(e) => PairProgress::Failed(format!("{e:#}")) };
        let _ = tx.send(last).await;
    });
}

async fn pair(client: Arc<Client>, tx: &async_channel::Sender<PairProgress>) -> anyhow::Result<()> {
    let start = |proof| { let c = client.clone(); crate::rt::handle().spawn(async move { c.start_gaia_pairing(proof).await }) };
    let mut started = start(None).await?;
    if let Some(need) = started.as_ref().err().and_then(|e| e.downcast_ref::<BotGuardNeeded>()).cloned() {
        tracing::info!("Google wants a BotGuard token; making one");
        let proof = super::botguard::mint(&need).await.context("making the BotGuard token Google asked for")?;
        tracing::info!(len = proof.token.len(), "got a BotGuard token; signing in with it");
        started = start(Some(proof)).await?;
    }
    let (emoji, ps) = started?;
    let _ = tx.send(PairProgress::Emoji(emoji)).await;
    crate::rt::handle().spawn(async move { client.finish_gaia_pairing(ps).await }).await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_sign_in_does_not_use_up_the_osid_wait() {
        assert_eq!(harvest_step(false, false, true, 0), Harvest::SigningIn); // /web/welcome, signed out
        assert_eq!(harvest_step(true, false, false, 99), Harvest::SigningIn); // still on accounts.google.com
        assert_eq!(harvest_step(true, false, true, 0), Harvest::WaitForOsid);
        assert_eq!(harvest_step(true, false, true, 25), Harvest::Take);
        assert_eq!(harvest_step(true, true, true, 0), Harvest::Take);
    }
}
