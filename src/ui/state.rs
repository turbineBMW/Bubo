//! Plain-data view of conversations and messages, kept on the GTK thread.
use crate::gm::proto::conversations::{Conversation, Message, message_info};

#[derive(Clone, Debug, PartialEq)]
pub struct Msg {
    pub reply_to: Option<String>,
    pub local: Option<Delivery>,
    pub id: String,
    pub tmp_id: String,
    pub conversation_id: String,
    pub from_me: bool,
    pub sender: String,
    /// Sender's full display name, participant id and avatar colour (for group-chat attribution).
    pub sender_full: String,
    pub sender_id: String,
    pub sender_color: String,
    /// Whether the sender is in the phone's address book (initials) or a bare number (blank).
    pub sender_is_contact: bool,
    pub text: String,
    pub media: Vec<Media>,
    /// Microseconds since epoch.
    pub ts: i64,
    pub status: i32,
    /// One entry per distinct emoji, in the order the phone lists them.
    pub reactions: Vec<Reaction>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reaction {
    pub emoji: String,
    /// Who reacted with it; ours shows up under one of the conversation's `self_ids`.
    pub participant_ids: Vec<String>,
}

impl Msg {
    /// A line the phone adds itself ("Texting with …", someone joined), shown as ours.
    pub fn is_tombstone(&self) -> bool { self.status >= 200 }

    pub fn from_proto(m: &Message) -> Self {
        let (mut text, mut media) = (Vec::new(), Vec::new());
        for i in &m.message_info {
            match &i.data {
                Some(message_info::Data::MessageContent(c)) => text.push(c.content.clone()),
                Some(message_info::Data::MediaContent(mc)) => media.push(Media {
                    id: mc.media_id.clone(), key: mc.decryption_key.clone(),
                    thumb_id: mc.thumbnail_media_id.clone(), thumb_key: mc.thumbnail_decryption_key.clone(),
                    inline: mc.media_data.clone(), name: mc.media_name.clone(), mime: mc.mime_type.clone(),
                    msg_id: m.message_id.clone(), action_id: i.action_message_id.clone().unwrap_or_default(),
                }),
                None => {}
            }
        }
        let sp = m.sender_participant.as_ref();
        Self {
            reply_to: m.reply_message.as_ref().map(|r| r.message_id.clone()).filter(|id| !id.is_empty()),
            local: None,
            id: m.message_id.clone(), tmp_id: m.tmp_id.clone(), conversation_id: m.conversation_id.clone(),
            from_me: sp.map(|p| p.is_me).unwrap_or(false),
            sender: sp.map(|p| if !p.first_name.is_empty() { p.first_name.clone() } else if !p.full_name.is_empty() { p.full_name.clone() } else { p.formatted_number.clone() }).unwrap_or_default(),
            sender_full: sp.map(|p| if !p.full_name.is_empty() { p.full_name.clone() } else if !p.first_name.is_empty() { p.first_name.clone() } else { p.formatted_number.clone() }).unwrap_or_default(),
            sender_id: sp.and_then(|p| p.id.as_ref()).map(|i| i.participant_id.clone()).unwrap_or_default(),
            sender_color: sp.map(|p| p.avatar_hex_color.clone()).unwrap_or_default(),
            sender_is_contact: sp.is_some_and(|p| !p.contact_id.is_empty()),
            text: text.join("\n"), media, ts: m.timestamp,
            status: m.message_status.as_ref().map(|s| s.status).unwrap_or(0),
            reactions: m.reactions.iter().filter_map(|r| {
                let emoji = crate::gm::client::reaction_emoji(r.data.as_ref()?);
                (!emoji.is_empty() && !r.participant_i_ds.is_empty()).then(|| Reaction { emoji, participant_ids: r.participant_i_ds.clone() })
            }).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Media {
    pub id: String,
    pub key: Vec<u8>,
    pub thumb_id: String,
    pub thumb_key: Vec<u8>,
    /// Small attachments arrive with their bytes inline instead of a downloadable id.
    pub inline: Vec<u8>,
    pub name: String,
    pub mime: String,
    /// The message this belongs to and the media part's action id: what the phone needs to
    /// upload the full-size original of an image it sent only as a thumbnail.
    pub msg_id: String,
    pub action_id: String,
}
impl Media {
    pub fn is_image(&self) -> bool { self.mime.starts_with("image/") }
    pub fn is_video(&self) -> bool { self.mime.starts_with("video/") }
    pub fn label(&self) -> String { if self.name.is_empty() { self.mime.clone() } else { self.name.clone() } }
    /// The best (attachment_id, key) to download, preferring the full image over the thumbnail.
    pub fn source(&self) -> Option<(String, Vec<u8>)> {
        if !self.id.is_empty() { Some((self.id.clone(), self.key.clone())) }
        else if !self.thumb_id.is_empty() { Some((self.thumb_id.clone(), self.thumb_key.clone())) }
        else { None }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Conv {
    pub pinned: bool,
    pub read_only: bool,
    pub id: String,
    pub name: String,
    pub snippet: String,
    /// Whether the latest message was sent by us (drives the "You: " prefix in the list).
    pub last_from_me: bool,
    /// Display name of the latest message's sender, when the phone provides one (group chats).
    pub last_sender: String,
    pub ts: i64,
    pub unread: bool,
    /// Incoming messages seen since the conversation was last opened. Tracked locally — the
    /// phone only reports a boolean — so it starts at 0 for conversations already unread at launch.
    pub unread_count: u32,
    pub is_group: bool,
    pub default_outgoing_id: String,
    /// Every participant id that is us in this conversation (for spotting our own reactions).
    pub self_ids: Vec<String>,
    pub latest_message_id: String,
    pub is_rcs: bool,
    /// The people on the other end, in the phone's order. Their ids are the keys used to fetch
    /// contact photos from the phone.
    pub members: Vec<Member>,
    /// The phone reports deleted conversations as updates with `status = DELETED` rather than
    /// dropping them, so the list has to filter them out itself.
    pub deleted: bool,
    /// Moved to the phone's archive, so not in the inbox Bubo lists.
    pub archived: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub id: String,
    pub name: String,
    /// In the phone's address book. Without a photo, contacts show their initials and bare
    /// numbers a blank silhouette.
    pub is_contact: bool,
}

impl Conv {
    pub fn from_proto(c: &Conversation) -> Self {
        let lm = c.latest_message.as_ref();
        Self {
            pinned: c.pinned, read_only: c.read_only,
            id: c.conversation_id.clone(), name: c.name.clone(),
            snippet: lm.map(|m| m.display_content.clone()).unwrap_or_default(),
            last_from_me: lm.map(|m| m.from_me != 0).unwrap_or(false),
            last_sender: lm.map(|m| m.display_name.clone()).unwrap_or_default(),
            ts: c.last_message_timestamp, unread: c.unread, unread_count: 0, is_group: c.is_group_chat,
            default_outgoing_id: c.default_outgoing_id.clone(),
            self_ids: {
                let mut ids: Vec<String> = c.participants.iter().filter(|p| p.is_me)
                    .filter_map(|p| p.id.as_ref().map(|i| i.participant_id.clone())).filter(|s| !s.is_empty()).collect();
                if !c.default_outgoing_id.is_empty() && !ids.contains(&c.default_outgoing_id) { ids.push(c.default_outgoing_id.clone()); }
                ids
            },
            latest_message_id: c.latest_message_id.clone(),
            is_rcs: c.r#type == 2,
            deleted: c.status == 3,
            archived: matches!(c.status, 2 | 4),
            members: {
                // `otherParticipants` is only filled for groups; 1:1 chats list everyone in `participants`,
                // including hidden entries such as our own address-book card (not flagged `isMe`), so
                // only visible participants count.
                let mut ms: Vec<Member> = c.participants.iter().filter(|p| !p.is_me && p.is_visible).filter_map(|p| {
                    let id = p.id.as_ref().map(|i| i.participant_id.clone()).filter(|s| !s.is_empty())?;
                    let name = if !p.full_name.is_empty() { p.full_name.clone() } else if !p.first_name.is_empty() { p.first_name.clone() } else { p.formatted_number.clone() };
                    Some(Member { id, name, is_contact: !p.contact_id.is_empty() })
                }).collect();
                for o in &c.other_participants {
                    if !ms.iter().any(|m| &m.id == o) { ms.push(Member { id: o.clone(), name: String::new(), is_contact: false }); }
                }
                ms
            },
        }
    }
}

pub fn fmt_time(ts_us: i64) -> String {
    let Ok(dt) = gtk4::glib::DateTime::from_unix_local(ts_us / 1_000_000) else { return String::new() };
    let now = gtk4::glib::DateTime::now_local().unwrap();
    let fmt = if dt.ymd() == now.ymd() { "%H:%M" } else if dt.year() == now.year() { "%-d %b" } else { "%-d %b %Y" };
    dt.format(fmt).map(|s| s.to_string()).unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Delivery { Queued, Uploading, Sending, Accepted, Failed, Unknown }
