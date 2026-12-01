//! Whether the system is in its power-saver profile.
//!
//! power-profiles-daemon owns `org.freedesktop.UPower.PowerProfiles` on the
//! system bus; older releases only own `net.hadess.PowerProfiles`. Both
//! publish the profile as `ActiveProfile` and announce changes with
//! `PropertiesChanged`, which a [`gio::DBusProxy`] keeps cached for us. With
//! neither daemon around, or no system bus, nothing is ever reported and Bubo
//! looks the way it always has.
use gtk4::gio::{self, prelude::*};
use gtk4::glib;
use std::cell::RefCell;

/// Name and object path; each name is also its interface's name.
const SERVICES: [(&str, &str); 2] = [
    ("org.freedesktop.UPower.PowerProfiles", "/org/freedesktop/UPower/PowerProfiles"),
    ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles"),
];

thread_local! {
    /// Kept for the life of the app: its signals stop with it.
    static PROXY: RefCell<Option<gio::DBusProxy>> = const { RefCell::new(None) };
}

/// Whether `profile`, an `ActiveProfile` value, is power-saver.
pub fn is_power_saver(profile: Option<&str>) -> bool {
    profile == Some("power-saver")
}

/// Tell `changed` whether power-saver is on: once the daemon answers, and
/// again whenever the profile changes or the daemon comes or goes. Doesn't
/// block; GTK thread only.
pub fn watch(changed: fn(bool)) {
    glib::spawn_future_local(async move {
        let Some(proxy) = connect().await else { return };
        let report = move |proxy: &gio::DBusProxy| {
            let profile = proxy.cached_property("ActiveProfile");
            changed(is_power_saver(profile.as_ref().and_then(|v| v.str())));
        };
        proxy.connect_g_properties_changed(move |proxy, _, _| report(proxy));
        // A restarted daemon: gio reloads the properties before this fires.
        proxy.connect_g_name_owner_notify(move |proxy| report(proxy));
        report(&proxy);
        PROXY.with(|cell| cell.replace(Some(proxy)));
    });
}

/// The first service with an owner. With none running, the current one, so a
/// daemon that starts later is still noticed. Never starts the daemon itself.
async fn connect() -> Option<gio::DBusProxy> {
    let mut idle = None;
    for (name, path) in SERVICES {
        let proxy = gio::DBusProxy::for_bus_future(
            gio::BusType::System,
            gio::DBusProxyFlags::DO_NOT_AUTO_START,
            None,
            name,
            path,
            name,
        )
        .await;
        match proxy {
            Ok(proxy) if proxy.name_owner().is_some() => return Some(proxy),
            Ok(proxy) => {
                idle.get_or_insert(proxy);
            }
            Err(e) => tracing::debug!("power profiles: {name}: {e}"),
        }
    }
    idle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_power_saver_is_power_saver() {
        assert!(is_power_saver(Some("power-saver")));
        for profile in [Some("balanced"), Some("performance"), Some(""), None] {
            assert!(!is_power_saver(profile), "{profile:?}");
        }
    }

    /// The proxy finds the daemon and reads a profile it knows.
    #[test]
    #[ignore = "requires power-profiles-daemon; run explicitly with --ignored"]
    fn reads_the_live_profile() {
        let proxy = glib::MainContext::default().block_on(connect()).expect("system bus");
        assert!(proxy.name_owner().is_some(), "no power-profiles-daemon running");
        let profile = proxy.cached_property("ActiveProfile").expect("ActiveProfile");
        let profile = profile.str().expect("a string");
        assert!(["power-saver", "balanced", "performance"].contains(&profile), "{profile}");
    }
}
