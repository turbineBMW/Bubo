//! User preferences, stored as JSON next to auth.json.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Which sound the notification daemon is asked to play. Bubo never plays audio itself: the
/// choice travels as a hint on the notification so the shell (and its do-not-disturb logic)
/// stays in charge of whether anything is actually heard.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", content = "path", rename_all = "kebab-case")]
pub enum Sound {
    /// `sound-name = message-new-instant`, resolved from the system sound theme.
    #[default]
    SystemDefault,
    /// `sound-file = <path>`.
    File(PathBuf),
    /// `suppress-sound = true`.
    None,
}

/// What the spam filter does with texts from unknown numbers (see `crate::spam`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SpamFilter {
    /// Nothing is sent to a model.
    #[default]
    Off,
    /// Likely spam still notifies, labelled as such.
    Flag,
    /// Likely spam is marked read and archived without a notification.
    Archive,
}

/// Which command-line agent judges texts for the spam filter.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SpamChecker {
    /// Claude Haiku through `claude -p`.
    #[default]
    Claude,
    /// OpenAI's small model through `codex exec`.
    Codex,
}

impl SpamChecker {
    /// The command it runs.
    pub fn command(self) -> &'static str { match self { Self::Claude => "claude", Self::Codex => "codex" } }
    /// How the UI names it.
    pub fn label(self) -> &'static str { match self { Self::Claude => "Claude", Self::Codex => "Codex" } }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub notification_sound: Sound,
    pub follow_omarchy_theme: bool,
    /// Underline misspelled words in the composer.
    pub spell_check: bool,
    /// Closing the window hides it, so messages keep arriving as notifications.
    pub run_in_background: bool,
    /// What "Start at login" was last set to; the portal, systemd or the autostart entry
    /// holds the real thing (see `autostart`).
    pub start_at_login: bool,
    /// The one-time notice that closing left Bubo running has been shown.
    pub background_notice_shown: bool,
    /// The user's own KLIPY key for GIF search (see `gif`); empty until they add one.
    pub klipy_api_key: String,
    pub spam_filter: SpamFilter,
    pub spam_checker: SpamChecker,
    /// Who might legitimately text out of the blue, told to the model so it lets them through.
    pub spam_context: String,
    /// Fade the conversation list's background so the desktop shows through (see `sidebar`).
    pub transparent_sidebar: bool,
    /// How opaque that background is, from 0 (clear) to 1 (solid).
    pub sidebar_opacity: f32,
    /// The composer cursor glides to its new position instead of jumping there.
    pub cursor_smooth: bool,
    /// The composer cursor leaves a fading trail when it jumps further than one character.
    pub cursor_trail: bool,
    /// How long the cursor glide and trail last, in milliseconds (0 disables both).
    pub cursor_animation_ms: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self { notification_sound: Sound::default(), follow_omarchy_theme: true, spell_check: true, run_in_background: false, start_at_login: false, background_notice_shown: false, klipy_api_key: String::new(),
            spam_filter: SpamFilter::Off, spam_checker: SpamChecker::Claude, spam_context: String::new(),
            transparent_sidebar: false, sidebar_opacity: 0.8,
            cursor_smooth: false, cursor_trail: false, cursor_animation_ms: 150 }
    }
}

pub fn path() -> PathBuf {
    directories::ProjectDirs::from("dev", "turbinebmw", "bubo").map(|d| d.config_dir().join("settings.json")).expect("no config dir")
}

thread_local! {
    static SHARED: std::rc::Rc<std::cell::RefCell<Settings>> = std::rc::Rc::new(std::cell::RefCell::new(Settings::load()));
}

/// The UI's one copy, so a save from one place (the close handler, Preferences) never writes back
/// another's stale view. GTK thread only.
pub fn shared() -> std::rc::Rc<std::cell::RefCell<Settings>> { SHARED.with(|s| s.clone()) }

impl Settings {
    pub fn load() -> Self {
        let raw = std::fs::read(path()).ok();
        let mut settings: Self = raw.as_deref().and_then(|b| serde_json::from_slice(b).ok()).unwrap_or_default();
        if settings.adopt_theme_opacity(raw.as_deref(), crate::omarchy::legacy_sidebar_opacity) {
            settings.save();
        }
        settings
    }

    /// The sidebar's opacity used to come from the Omarchy theme's `bubo.css`. The first time
    /// settings without `transparent_sidebar` load, a see-through sidebar the theme asked for is
    /// carried over, so nothing changes on screen; after that the theme has no say. Returns
    /// whether the settings need saving.
    fn adopt_theme_opacity(&mut self, raw: Option<&[u8]>, theme_opacity: impl FnOnce() -> Option<f32>) -> bool {
        let migrated = raw
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
            .is_some_and(|v| v.get("transparent_sidebar").is_some());
        if migrated { return false; }
        // Only a followed theme was ever applied.
        if self.follow_omarchy_theme
            && let Some(opacity) = theme_opacity().filter(|o| *o < 1.0) {
                self.transparent_sidebar = true;
                self.sidebar_opacity = opacity;
            }
        true
    }
    pub fn save(&self) {
        let p = path();
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        if let Err(e) = serde_json::to_vec_pretty(self).map_err(anyhow::Error::from).and_then(|b| crate::storage::write_private(&p, &b).map_err(Into::into)) {
            tracing::warn!("saving settings: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_preferences_follow_omarchy_and_preserve_sound() {
        let settings: Settings = serde_json::from_str(r#"{"notification_sound":{"kind":"none"}}"#).unwrap();
        assert!(settings.follow_omarchy_theme);
        assert!(settings.spell_check);
        assert_eq!(settings.notification_sound, Sound::None);
        assert_eq!(settings.spam_filter, SpamFilter::Off);
        let opted_out = Settings { follow_omarchy_theme: false, ..settings };
        let saved = serde_json::to_string(&opted_out).unwrap();
        let loaded: Settings = serde_json::from_str(&saved).unwrap();
        assert!(!loaded.follow_omarchy_theme);
        assert_eq!(loaded.notification_sound, Sound::None);
    }

    #[test]
    fn a_theme_opacity_is_adopted_once() {
        let old = br#"{"spam_filter":"off"}"#;
        let mut s: Settings = serde_json::from_slice(old).unwrap();
        assert!(!s.transparent_sidebar);
        assert_eq!(s.sidebar_opacity, 0.8);
        assert!(s.adopt_theme_opacity(Some(old), || Some(0.6)));
        assert!(s.transparent_sidebar && s.sidebar_opacity == 0.6);

        // Saved, the theme no longer matters, even if it changes.
        let saved = serde_json::to_vec(&s).unwrap();
        let mut again: Settings = serde_json::from_slice(&saved).unwrap();
        assert!(!again.adopt_theme_opacity(Some(&saved), || panic!("theme read after migration")));
        assert!(again.transparent_sidebar && again.sidebar_opacity == 0.6);

        // An opaque or absent theme value, or an unfollowed theme, leaves it off.
        for (theme, follow) in [(Some(1.0), true), (None, true), (Some(0.5), false)] {
            let mut s = Settings { follow_omarchy_theme: follow, ..Settings::default() };
            assert!(s.adopt_theme_opacity(None, || theme));
            assert!(!s.transparent_sidebar, "{theme:?} {follow}");
        }
    }

    #[test]
    fn spam_filter_choices_round_trip() {
        let s: Settings = serde_json::from_str(r#"{"spam_filter":"archive","spam_checker":"codex"}"#).unwrap();
        assert_eq!((s.spam_filter, s.spam_checker), (SpamFilter::Archive, SpamChecker::Codex));
        assert!(serde_json::to_string(&s).unwrap().contains(r#""spam_filter":"archive","spam_checker":"codex""#));
    }

    #[test]
    fn cursor_animation_defaults_and_round_trip() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert!(!s.cursor_smooth);
        assert!(!s.cursor_trail);
        assert_eq!(s.cursor_animation_ms, 150);

        let custom = Settings { cursor_smooth: true, cursor_trail: true, cursor_animation_ms: 220, ..s };
        let saved = serde_json::to_string(&custom).unwrap();
        let loaded: Settings = serde_json::from_str(&saved).unwrap();
        assert!(loaded.cursor_smooth);
        assert!(loaded.cursor_trail);
        assert_eq!(loaded.cursor_animation_ms, 220);
    }
}
