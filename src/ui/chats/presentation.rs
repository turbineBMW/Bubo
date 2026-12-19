use super::*;

pub(super) fn emoji_count(text: &str) -> Option<usize> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut count = 0;
    for glyph in text.graphemes(true).filter(|s| !s.trim().is_empty()) {
        if count == 3 || glyph.is_ascii() || matches!(glyph, "©" | "®" | "™") {
            return None;
        }
        emojis::get(glyph)?;
        count += 1;
    }
    (count > 0).then_some(count)
}

pub(super) fn links(text: &str) -> String {
    let mut out = String::new();
    for span in linkify::LinkFinder::new().spans(text) {
        let s = span.as_str();
        let escaped = glib::markup_escape_text(s);
        if s.starts_with("https://") || s.starts_with("http://") {
            out.push_str(&format!(r#"<a href="{escaped}">{escaped}</a>"#));
        } else {
            out.push_str(&escaped);
        }
    }
    out
}

pub(super) fn status(code: i32, local: Option<Delivery>) -> &'static str {
    use crate::gm::proto::conversations::MessageStatusType::*;
    if let Some(state) = local {
        return match state {
            Delivery::Queued => " · queued",
            Delivery::Uploading => " · uploading…",
            Delivery::Sending => " · sending…",
            Delivery::Accepted => " · accepted by phone",
            Delivery::Failed => " · not sent",
            Delivery::Unknown => " · delivery unknown",
        };
    }
    match code.try_into().unwrap_or(StatusUnknown) {
        OutgoingComplete => " · sent",
        OutgoingDelivered => " · delivered",
        OutgoingDisplayed => " · read",
        OutgoingCanceled => " · canceled",
        OutgoingDraft => " · draft",
        OutgoingScheduled => " · scheduled",
        OutgoingAwaitingRetry => " · awaiting retry",
        OutgoingNotDeliveredYet => " · not delivered yet",
        OutgoingRestricted => " · restricted",
        OutgoingDeleted => " · deleted",
        OutgoingSendAfterProcessing
        | OutgoingValidating
        | OutgoingYetToSend
        | OutgoingSending
        | OutgoingResending => " · sending…",
        OutgoingFailedGeneric
        | OutgoingFailedEmergencyNumber
        | OutgoingFailedTooLarge
        | OutgoingFailedRecipientLostRcs
        | OutgoingFailedNoRetryNoFallback
        | OutgoingFailedRecipientDidNotDecrypt
        | OutgoingFailedRecipientLostEncryption
        | OutgoingFailedRecipientDidNotDecryptNoMoreRetry
        | OutgoingFailedRecipientNegativeDelivery
        | MessageStatusOutgoingFailedEmergencyProtocolDeterminationMessage
        | OutgoingFailedToEncrypt => " · failed",
        _ => "",
    }
}

#[test]
fn standalone_clusters() {
    for s in ["👍🏽", "👨‍👩‍👧‍👦", "🇨🇦", "1️⃣", "❤️", "😂"] {
        assert_eq!(emoji_count(s), Some(1), "{s}");
    }
    assert_eq!(emoji_count(" 🔥 🔥🔥 "), Some(3));
    for s in ["©", "1", "hi 👍", "", "   ", "😂😂😂😂", "#"] {
        assert_eq!(emoji_count(s), None);
    }
}
#[test]
fn escaped_links() {
    assert_eq!(
        links("<x> https://example.org/?a=1&b=2."),
        r#"&lt;x&gt; <a href="https://example.org/?a=1&amp;b=2">https://example.org/?a=1&amp;b=2</a>."#
    );
    assert!(!links("file:///tmp/example").contains("<a "));
}
#[test]
fn receipts() {
    for (code, label) in [
        (2, " · delivered"),
        (11, " · read"),
        (12, " · canceled"),
        (27, " · failed"),
        (100, ""),
    ] {
        assert_eq!(status(code, None), label);
    }
}

pub(super) fn retryable(code: i32) -> bool {
    use crate::gm::proto::conversations::MessageStatusType::*;
    matches!(
        code.try_into(),
        Ok(OutgoingFailedGeneric
            | OutgoingFailedToEncrypt
            | OutgoingFailedRecipientLostRcs
            | OutgoingFailedRecipientDidNotDecrypt
            | OutgoingFailedRecipientNegativeDelivery)
    )
}
