//! BotGuard tokens. Google refuses to pair some accounts (`TachyonError [49]`) until the browser
//! proves itself with one, so we let Google's own script make it in a hidden WebView. The page
//! gets no cookies: the token is bound to the account by a salted hash of its email.
use crate::gm::gaia::{BotGuardNeeded, BotGuardProof};
use anyhow::{Context, Result, anyhow};
use gtk4::glib;
use webkit6::prelude::*;

/// Any page on this origin will do; this one is small and starts no web app to compete with ours.
const PAGE: &str = "https://messages.google.com/web/config";
const SCRIPT: &str = include_str!("botguard.js");

/// Must be called on the GTK main thread.
pub async fn mint(need: &BotGuardNeeded) -> Result<BotGuardProof> {
    glib::future_with_timeout(std::time::Duration::from_secs(30), run(need)).await.map_err(|_| anyhow!("timed out"))?
}

async fn run(need: &BotGuardNeeded) -> Result<BotGuardProof> {
    // WebKit's own user agent, not the Chrome one: the script can tell which engine it runs in.
    let web = webkit6::WebView::builder().network_session(&webkit6::NetworkSession::new_ephemeral()).build();
    let (tx, rx) = async_channel::unbounded::<Result<(), String>>();
    let failed = tx.clone();
    web.connect_load_failed(move |_, _, _, e| { let _ = failed.try_send(Err(e.to_string())); false });
    web.connect_load_changed(move |_, ev| if ev == webkit6::LoadEvent::Finished { let _ = tx.try_send(Ok(())); });
    web.load_uri(PAGE);
    rx.recv().await?.map_err(|e| anyhow!("loading {PAGE}: {e}"))?;

    let args = glib::VariantDict::new(None);
    args.insert("email", need.email.as_str());
    args.insert("requestKey", need.request_key.as_str());
    let out = web.call_async_javascript_function_future(SCRIPT, Some(&args.end()), None, None).await?;
    serde_json::from_str(out.to_str().as_str()).context("unexpected result from the BotGuard script")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "asks Google for a real challenge; needs a display"]
    fn live_mint() {
        gtk4::init().unwrap();
        // The request key Google serves everyone in /web/config; the email only gets hashed.
        let need = BotGuardNeeded { email: "nobody@example.com".into(), request_key: "k7V9x2P4mQ8zW1yR3a5B".into() };
        let p = glib::MainContext::default().block_on(mint(&need)).unwrap();
        assert!(p.token.len() > 500, "{}", p.token);
        assert_eq!(p.salt.len(), 36);
        assert!(!p.user_agent.contains("Chrome"));
    }
}
