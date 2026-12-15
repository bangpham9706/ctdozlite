//! Pure, IO-free Sync V2 protobuf decoder, message/conversation normalizer,
//! bounded payload decompression, and shared V1 `ChatContent` normalization helpers.
//!
//! Wire schemas match Zalo PC `Ho1Y` (`Sync2.Conversation.SyncChunk`),
//! `1y5R` (`Sync2.Message.SyncChunk`), `N3ek` (`Sync2.Shared.PlatformType`),
//! `xi` -> `ji` message-type tables, and `GV-065` phantom-thread guards.

use std::collections::HashMap;
use std::io::{Cursor, Read};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::chat::{
    extract_oa_rich_card, is_missing_or_raw_quote_text, is_safe_external_image_url,
    normalize_quote_raw_msg, quote_preview_text, OaRichCard, Thread,
};
use crate::store::StoredMessage;

/// Maximum decompressed size allowed for a single Sync V2 payload (64 MiB).
pub const MAX_SYNC_PAYLOAD_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Maximum conversation records allowed in a single [`Sync2ConversationChunk`].
pub const MAX_CONVERSATIONS_PER_CHUNK: usize = 100_000;

/// Maximum partition records allowed in a single [`Sync2MessageChunk`].
pub const MAX_PARTITIONS_PER_CHUNK: usize = 65_536;

/// Maximum total messages allowed across all partitions in one [`Sync2MessageChunk`].
pub const MAX_MESSAGES_PER_CHUNK: usize = 500_000;

/// Maximum attachments allowed on a single [`Sync2MessageRecord`].
pub const MAX_ATTACHS_PER_MESSAGE: usize = 1_024;

/// Maximum mentions allowed on a single [`Sync2MessageRecord`].
pub const MAX_MENTIONS_PER_MESSAGE: usize = 2_048;

/// Maximum total attachments allowed across one [`Sync2MessageChunk`].
pub const MAX_ATTACHS_PER_CHUNK: usize = 500_000;

/// Maximum total mentions allowed across one [`Sync2MessageChunk`].
pub const MAX_MENTIONS_PER_CHUNK: usize = 500_000;

/// Version constant for friend-accept ECard messages (`VERSION_ECARD_NEW_FR`).
pub const VERSION_ECARD_NEW_FR: i32 = 1;

/// ECard type values that qualify for `versionEcardNewFr`.
const ECARD_TYPE_FRIEND_ACCEPT: &str = "1";
const ECARD_TYPE_FRIEND_ACCEPT_PASSIVE: &str = "2";

/// Decoded `Sync2.Shared.PlatformType` (`N3ek`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(u32)]
pub enum PlatformType {
    /// Unspecified platform (`0`).
    #[default]
    Unspecified = 0,
    /// Mobile client (`1`).
    Mobile = 1,
    /// Web client (`2`).
    Web = 2,
    /// Desktop PC client (`3`).
    Pc = 3,
    /// System-generated event (`4`).
    System = 4,
}

impl PlatformType {
    /// Convert a raw protobuf enum value into [`PlatformType`].
    #[must_use]
    pub const fn from_u32(value: u32) -> Self {
        match value {
            1 => Self::Mobile,
            2 => Self::Web,
            3 => Self::Pc,
            4 => Self::System,
            _ => Self::Unspecified,
        }
    }

    /// Return the wire enum discriminant.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Decoded `Sync2.Conversation.ConvType` (`Ho1Y`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(u32)]
pub enum ConvType {
    /// Unspecified conversation type (`0`).
    #[default]
    Unspecified = 0,
    /// Direct 1-on-1 conversation (`1`).
    OneOne = 1,
    /// Group conversation (`2`).
    Group = 2,
}

impl ConvType {
    /// Convert a raw protobuf enum value into [`ConvType`].
    #[must_use]
    pub const fn from_u32(value: u32) -> Self {
        match value {
            1 => Self::OneOne,
            2 => Self::Group,
            _ => Self::Unspecified,
        }
    }

    /// Return the wire enum discriminant.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Decoded `Sync2.Conversation.Conversation` (`Ho1Y`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync2ConversationRecord {
    /// Raw conversation identifier (may be a global noised ID or `g<id>`).
    pub conv_id: String,
    /// Wire `ConvType` (`1` = 1-1, `2` = Group).
    pub conv_type: u32,
    /// Whether the current user has responded in this conversation.
    pub responded_by_me: bool,
    /// Timestamp (ms) of the last message in this conversation.
    pub last_ts: u64,
    /// Global message ID of the last message.
    pub last_global_id: String,
    /// Client message ID of the last message.
    pub last_client_id: u64,
}

impl Sync2ConversationRecord {
    /// Return the typed [`ConvType`] for this record.
    #[must_use]
    pub const fn conv_type_enum(&self) -> ConvType {
        ConvType::from_u32(self.conv_type)
    }
}

/// Decoded `Sync2.Conversation.SyncChunk` (`Ho1Y`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync2ConversationChunk {
    /// Wire `PlatformType` value.
    pub platform: u32,
    /// Repeated conversation records in this chunk.
    pub conversations: Vec<Sync2ConversationRecord>,
}

impl Sync2ConversationChunk {
    /// Return the typed [`PlatformType`] for this chunk.
    #[must_use]
    pub const fn platform_type(&self) -> PlatformType {
        PlatformType::from_u32(self.platform)
    }
}

/// Decoded `Sync2.Message.Attach` (`1y5R`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync2Attach {
    /// Field 1: attachment type string.
    pub attach_type: Option<String>,
    /// Field 2: extended JSON metadata string.
    pub ext_info: Option<String>,
    /// Field 3: action discriminator (e.g. `rtf`, `recommened.user`, `recommened.calltime`).
    pub action: Option<String>,
    /// Field 4: JSON or identifier parameters string.
    pub params: Option<String>,
    /// Field 5: title or filename.
    pub title: Option<String>,
    /// Field 6: primary URL or link target.
    pub href: Option<String>,
    /// Field 7: thumbnail URL.
    pub thumb: Option<String>,
    /// Field 8: description text.
    pub description: Option<String>,
    /// Field 9: sticker category ID.
    pub cat_id: Option<i32>,
    /// Field 10: sticker ID.
    pub id: Option<i32>,
    /// Field 11: child attachment count.
    pub child_number: Option<i32>,
    /// Field 12: residual JSON metadata string.
    pub remains: Option<String>,
    /// Field 13: ZInstant V2 payload data string.
    pub zinstant_data: Option<String>,
    /// Field 14: ZInstant V2 message envelope string.
    pub zinstant_msg: Option<String>,
}

/// Decoded `Sync2.Message.Mention` (`1y5R`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync2Mention {
    /// Field 1: mentioned user ID (`"-1"` represents `@All`).
    pub uid: String,
    /// Field 2: character start offset.
    pub pos: i32,
    /// Field 3: character length.
    pub len: i32,
    /// Field 4: mention type discriminant.
    pub mention_type: i32,
}

/// Decoded `Sync2.Message.Reference` (`1y5R`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync2Reference {
    /// Field 1: reference type discriminant.
    pub ref_type: i32,
    /// Field 2: reference payload string.
    pub data: String,
}

/// Decoded `Sync2.Message.Properties` (`1y5R`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync2Properties {
    /// Field 1: optional text size.
    pub size: Option<i32>,
    /// Field 2: optional color code.
    pub color: Option<i32>,
    /// Field 3: optional property type.
    pub prop_type: Option<i32>,
    /// Field 4: optional property sub-type.
    pub sub_type: Option<i32>,
    /// Field 5: optional extended JSON string.
    pub ext: Option<String>,
}

/// Decoded `Sync2.Message.Quote` (`1y5R`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync2Quote {
    /// Field 1: quoted attachment JSON string.
    pub attach: String,
    /// Field 2: quoted message owner UID.
    pub owner_id: String,
    /// Field 3: quoted message timestamp (ms).
    pub ts: i64,
    /// Field 4: quoted sender display name.
    pub from_d: String,
    /// Field 5: quoted client message ID.
    pub cli_msg_id: u64,
    /// Field 6: quoted global message ID.
    pub global_msg_id: String,
    /// Field 7: quoted message text.
    pub msg: String,
    /// Field 8: quoted client message type.
    pub cli_msg_type: i32,
    /// Field 9: optional quoted message TTL.
    pub ttl: Option<u64>,
    /// Field 10: optional partial quote text.
    pub partial_quote: Option<String>,
}

/// Decoded `Sync2.Message.MetaData` (`1y5R`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync2MetaData {
    /// Field 1: repeated attachment descriptors.
    pub attachs: Vec<Sync2Attach>,
    /// Field 2: repeated mention descriptors.
    pub mentions: Vec<Sync2Mention>,
    /// Field 3: optional reference metadata.
    pub reference: Option<Sync2Reference>,
    /// Field 4: optional quote metadata.
    pub quote: Option<Sync2Quote>,
    /// Field 5: optional display properties.
    pub property: Option<Sync2Properties>,
    /// Field 6: optional time-to-live (ms).
    pub ttl: Option<u64>,
}

/// Decoded `Sync2.Message.Message` (`1y5R`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync2MessageRecord {
    /// Field 1: sender UID (possibly global noised).
    pub sender_id: String,
    /// Field 2: client message ID.
    pub client_id: u64,
    /// Field 3: wire message status enum.
    pub msg_status: u32,
    /// Field 4: `xi` message type discriminant.
    pub msg_type: i32,
    /// Field 5: message timestamp (ms).
    pub timestamp: u64,
    /// Field 6: global message ID string.
    pub global_id: String,
    /// Field 7: message content string.
    pub content: String,
    /// Field 8: optional structured metadata.
    pub meta: Option<Sync2MetaData>,
}

/// Decoded `Sync2.Message.Partition` (`1y5R`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync2PartitionRecord {
    /// Field 1: partition identifier (`oneone/<id>`, `group/<id>`, or bare ID).
    pub id: String,
    /// Field 2: messages belonging to this partition.
    pub messages: Vec<Sync2MessageRecord>,
}

/// Decoded `Sync2.Message.SyncChunk` (`1y5R`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync2MessageChunk {
    /// Field 1: wire `PlatformType` value.
    pub platform: u32,
    /// Field 2: repeated partitions in this chunk.
    pub partitions: Vec<Sync2PartitionRecord>,
}

impl Sync2MessageChunk {
    /// Return the typed [`PlatformType`] for this chunk.
    #[must_use]
    pub const fn platform_type(&self) -> PlatformType {
        PlatformType::from_u32(self.platform)
    }
}

/// Verified Sync V2 `xi` message type enum (`s16_sync2_message_chunks_msgtype_enum.js`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(i32)]
pub enum Sync2MsgType {
    /// Plain or RTF text (`0`).
    Text = 0,
    /// Hand-drawn doodle (`2`).
    Doodle = 2,
    /// Photo (`3`).
    Photo = 3,
    /// Photo V2 legacy (`4`).
    PhotoV2Legacy = 4,
    /// Voice note (`6`).
    Voice = 6,
    /// Sticker (`10`).
    Sticker = 10,
    /// Contact card, link preview, or call bubble (`12`).
    Contact = 12,
    /// Official Account action list (`15`).
    Oa = 15,
    /// Location pin (`18`).
    Location = 18,
    /// Video message (`19`).
    Video = 19,
    /// System/chat info event (`20`).
    ChatInfo = 20,
    /// ECard (`21`).
    ECard = 21,
    /// File attachment (`22`).
    File = 22,
    /// Animated GIF (`23`).
    Gift = 23,
    /// Webcontent / ZInstant V1 (`24`).
    Webcontent = 24,
    /// Live video message (`25`).
    VideoLive = 25,
    /// Group poll (`26`).
    Poll = 26,
    /// Photo V2 (`31`).
    PhotoV2 = 31,
    /// Chat delete event (`33`).
    ChatDelete = 33,
    /// Recalled/undone message (`36`).
    Undo = 36,
    /// Webcontent / ZInstant V2 (`53`).
    WebcontentV2 = 53,
}

impl Sync2MsgType {
    /// Convert a raw protobuf `msgType` (`xi`) integer into [`Sync2MsgType`].
    #[must_use]
    pub const fn from_i32(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Text),
            2 => Some(Self::Doodle),
            3 => Some(Self::Photo),
            4 => Some(Self::PhotoV2Legacy),
            6 => Some(Self::Voice),
            10 => Some(Self::Sticker),
            12 => Some(Self::Contact),
            15 => Some(Self::Oa),
            18 => Some(Self::Location),
            19 => Some(Self::Video),
            20 => Some(Self::ChatInfo),
            21 => Some(Self::ECard),
            22 => Some(Self::File),
            23 => Some(Self::Gift),
            24 => Some(Self::Webcontent),
            25 => Some(Self::VideoLive),
            26 => Some(Self::Poll),
            31 => Some(Self::PhotoV2),
            33 => Some(Self::ChatDelete),
            36 => Some(Self::Undo),
            53 => Some(Self::WebcontentV2),
            _ => None,
        }
    }

    /// Map this `xi` message type to its canonical `ji` wire type string.
    #[must_use]
    pub const fn to_wire_type(self) -> &'static str {
        match self {
            Self::Text => "webchat",
            Self::Doodle => "chat.doodle",
            Self::Photo | Self::PhotoV2Legacy | Self::PhotoV2 => "chat.photo",
            Self::Voice => "chat.voice",
            Self::Sticker => "chat.sticker",
            Self::Contact => "chat.recommended",
            Self::Oa => "chat.list.action",
            Self::Location => "chat.location.new",
            Self::Video => "chat.video.msg",
            Self::ChatInfo => "chat.system",
            Self::ECard => "chat.ecard",
            Self::File => "share.file",
            Self::Gift => "chat.gif",
            Self::Webcontent => "chat.webcontent",
            Self::VideoLive => "chat.video.live.msg",
            Self::Poll => "group.poll",
            Self::ChatDelete => "chat.delete",
            Self::Undo => "chat.undo",
            Self::WebcontentV2 => "chat.webcontent.v2",
        }
    }
}

/// Map a raw Sync V2 `xi` message type integer to its `ji` wire type string.
#[must_use]
pub const fn map_sync2_msg_type(raw_msg_type: i32) -> Option<&'static str> {
    match Sync2MsgType::from_i32(raw_msg_type) {
        Some(kind) => Some(kind.to_wire_type()),
        None => None,
    }
}

/// Bidirectional map between local PC conversation/user IDs and Zalo global noised IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZNoiseIdMap {
    /// Local canonical ID to global noised ID.
    pub local_to_global: HashMap<String, String>,
    /// Global noised ID to local canonical ID.
    pub global_to_local: HashMap<String, String>,
}

fn strip_group_prefix_safe(id: &str) -> Option<&str> {
    if let Some(rest) = id
        .strip_prefix("group/")
        .or_else(|| id.strip_prefix("group_"))
    {
        return (!rest.is_empty()).then_some(rest);
    }
    if !id.starts_with("group") {
        if let Some(rest) = id.strip_prefix('g') {
            return (!rest.is_empty()).then_some(rest);
        }
    }
    None
}

impl ZNoiseIdMap {
    /// Insert a bidirectional mapping between a local canonical ID and a global noised ID.
    pub fn insert_pair(&mut self, local: &str, global: &str) {
        let local = local.trim();
        let global = global.trim();
        if local.is_empty() || global.is_empty() {
            return;
        }
        self.local_to_global
            .insert(local.to_owned(), global.to_owned());
        self.global_to_local
            .insert(global.to_owned(), local.to_owned());
        if let Some(bare_global) = strip_group_prefix_safe(global) {
            self.global_to_local
                .entry(bare_global.to_owned())
                .or_insert_with(|| strip_group_prefix_safe(local).unwrap_or(local).to_owned());
        }
        if let Some(bare_local) = strip_group_prefix_safe(local) {
            self.local_to_global
                .entry(bare_local.to_owned())
                .or_insert_with(|| global.to_owned());
        }
    }

    /// Resolve a global noised ID to its local canonical ID, returning the trimmed input if unmapped.
    #[must_use]
    pub fn resolve_to_local<'a>(&'a self, id: &'a str) -> &'a str {
        let trimmed = id.trim();
        self.global_to_local
            .get(trimmed)
            .or_else(|| {
                trimmed
                    .strip_prefix('g')
                    .and_then(|bare| self.global_to_local.get(bare))
            })
            .map_or(trimmed, String::as_str)
    }

    /// Resolve a local canonical ID to its global noised ID if known.
    #[must_use]
    pub fn resolve_to_global(&self, local_id: &str) -> Option<&str> {
        let trimmed = local_id.trim();
        self.local_to_global
            .get(trimmed)
            .or_else(|| {
                trimmed
                    .strip_prefix('g')
                    .and_then(|bare| self.local_to_global.get(bare))
            })
            .map(String::as_str)
    }
}

/// Ensure a group conversation ID has a single leading `g` prefix at Zalo wire boundaries.
#[must_use]
pub fn ensure_group_conv_id(id: &str) -> String {
    crate::chat::group_wire_id(id)
}

/// Return `true` when `thread_id` is a canonical numeric UID or bare numeric `<gid>`
/// (or legacy `g<numeric_gid>`). Rejects unresolved base32 Sync V2 `globalNoisedId` (`GV-065`).
#[must_use]
pub fn is_canonical_thread_id(thread_id: &str) -> bool {
    let trimmed = thread_id.trim();
    if trimmed.is_empty() {
        return false;
    }
    let digits = trimmed.strip_prefix('g').unwrap_or(trimmed);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Return `true` when `raw` looks like an unresolved alphanumeric/base32 `globalNoisedId`.
#[must_use]
pub fn is_global_noised_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("group/")
        .or_else(|| trimmed.strip_prefix("group_"))
        .or_else(|| trimmed.strip_prefix("oneone/"))
        .or_else(|| trimmed.strip_prefix("oneone_"))
        .or_else(|| trimmed.strip_prefix('g'))
        .unwrap_or(trimmed);
    stripped.len() >= 12
        && stripped
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && stripped.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Canonicalize a Sync V2 conversation or partition ID into `(thread_id, is_group)`.
///
/// Returns `None` for empty inputs or unresolved base32 `globalNoisedId` values (`GV-065`)
/// so phantom threads are never inserted into local storage.
#[must_use]
pub fn normalize_sync2_conv_id(
    raw: &str,
    conv_type_hint: Option<u32>,
    noise_map: &ZNoiseIdMap,
) -> Option<(String, bool)> {
    let raw_trimmed = raw.trim();
    if raw_trimmed.is_empty() {
        return None;
    }
    let (stripped, explicit_group) = if let Some(g) = raw_trimmed
        .strip_prefix("group/")
        .or_else(|| raw_trimmed.strip_prefix("group_"))
    {
        (g.trim(), Some(true))
    } else if let Some(u) = raw_trimmed
        .strip_prefix("oneone/")
        .or_else(|| raw_trimmed.strip_prefix("oneone_"))
    {
        (u.trim(), Some(false))
    } else if let Some(g) = raw_trimmed.strip_prefix('g') {
        (g.trim(), Some(true))
    } else {
        (raw_trimmed, None)
    };
    let resolved = {
        let full = noise_map.resolve_to_local(raw_trimmed);
        if full != raw_trimmed {
            full
        } else {
            noise_map.resolve_to_local(stripped)
        }
    };
    let is_group = explicit_group.unwrap_or_else(|| {
        conv_type_hint == Some(ConvType::Group.as_u32()) || resolved.starts_with('g')
    });
    let thread_id = if is_group {
        crate::chat::canonical_group_id(resolved)
    } else {
        resolved.strip_prefix('g').unwrap_or(resolved).to_owned()
    };
    is_canonical_thread_id(&thread_id).then_some((thread_id, is_group))
}

/// Parse a `Sync2.Message.Partition.id` into `(thread_id, is_group)`.
///
/// Drops unresolved base32 `globalNoisedId` partitions (`GV-065`).
#[must_use]
pub fn parse_partition_conv_id(partition: &str, noise_map: &ZNoiseIdMap) -> Option<(String, bool)> {
    normalize_sync2_conv_id(partition, None, noise_map)
}

/// Normalize a sender UID via `noise_map`, collapsing the active user's own UID to `"0"`.
#[must_use]
pub fn normalize_sender_uid(raw_sender: &str, self_uid: &str, noise_map: &ZNoiseIdMap) -> String {
    let resolved = noise_map.resolve_to_local(raw_sender.trim());
    let self_trimmed = self_uid.trim();
    if resolved == "0" || (!self_trimmed.is_empty() && resolved == self_trimmed) {
        "0".to_owned()
    } else {
        resolved.to_owned()
    }
}

/// Normalize a mention UID via `noise_map`, preserving `"-1"` (`@All`) verbatim.
#[must_use]
pub fn normalize_mention_uid(raw_uid: &str, noise_map: &ZNoiseIdMap) -> String {
    let trimmed = raw_uid.trim();
    if trimmed == "-1" {
        "-1".to_owned()
    } else {
        noise_map.resolve_to_local(trimmed).to_owned()
    }
}

/// Normalized conversation entry produced from `Sync2.Conversation.Conversation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedSync2Conversation {
    /// Canonical thread ID (bare `<uid>` or `<gid>`).
    pub thread_id: String,
    /// `true` when this conversation is a group.
    pub is_group: bool,
    /// Whether the current user has responded in this conversation.
    pub responded_by_me: bool,
    /// Timestamp (ms) of the latest message.
    pub last_ts: i64,
    /// Latest global message ID if non-zero.
    pub last_global_id: Option<String>,
    /// Latest client message ID if non-zero.
    pub last_client_id: Option<String>,
}

/// Normalize a decoded `Sync2.Conversation.Conversation` record.
///
/// Drops unresolved base32 `globalNoisedId` records (`GV-065`) and empty stubs
/// without a last message ID or timestamp.
#[must_use]
pub fn normalize_sync2_conversation(
    rec: &Sync2ConversationRecord,
    noise_map: &ZNoiseIdMap,
) -> Option<NormalizedSync2Conversation> {
    let (thread_id, is_group) =
        normalize_sync2_conv_id(&rec.conv_id, Some(rec.conv_type), noise_map)?;
    let has_last_msg = !rec.last_global_id.is_empty() && rec.last_global_id != "0";
    if !has_last_msg && rec.last_ts == 0 {
        return None;
    }
    Some(NormalizedSync2Conversation {
        thread_id,
        is_group,
        responded_by_me: rec.responded_by_me,
        last_ts: i64::try_from(rec.last_ts).unwrap_or(0),
        last_global_id: has_last_msg.then(|| rec.last_global_id.clone()),
        last_client_id: (rec.last_client_id > 0).then(|| rec.last_client_id.to_string()),
    })
}

/// Transcode Zalo CDN `.jxl` image URLs into `.jpg` equivalents (`Pl.a.transcode`).
///
/// Leaves E2EE session URLs and non-JXL URLs unchanged.
#[must_use]
pub fn transcode_zalo_image_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.contains("e2ee_session") {
        return trimmed.to_owned();
    }
    let (base, suffix) = match trimmed.find(['?', '#']) {
        Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
        None => (trimmed, ""),
    };
    let lower_base = base.to_ascii_lowercase();
    if !lower_base.ends_with(".jxl") || !base.contains("/jxl/") {
        return trimmed.to_owned();
    }
    let mut out = base.replacen("/jxl/", "/jpg/", 1);
    if out.len() >= 4 {
        let end_start = out.len() - 4;
        out.replace_range(end_start.., ".jpg");
    }
    out.push_str(suffix);
    out
}

fn read_bounded_stream<R: Read>(mut reader: R, max_bytes: usize) -> Result<Vec<u8>, Option<usize>> {
    let cap = (max_bytes as u64).saturating_add(1);
    let mut out = Vec::new();
    match reader.by_ref().take(cap).read_to_end(&mut out) {
        Ok(_) => {
            if out.len() > max_bytes {
                Err(Some(max_bytes))
            } else {
                Ok(out)
            }
        }
        Err(_) => Err(None),
    }
}

/// Auto-detect and decompress a Sync V2 payload (`zstd` / `gzip` / `zlib` / raw)
/// while enforcing a strict `max_bytes` decompressed output limit.
///
/// # Errors
/// Returns an error when a compressed stream expands beyond `max_bytes`.
pub fn try_decompress_sync_payload_with_limit(
    buf: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    match try_decompress_sync_payload_inner(buf, max_bytes)? {
        Some(decoded) => Ok(decoded),
        None => Ok(buf.to_vec()),
    }
}

/// Owned-buffer counterpart of [`try_decompress_sync_payload_with_limit`].
///
/// Moves `buf` out without cloning when no recognized compression wrapper is
/// present or when falling back to raw bytes within `max_bytes`.
///
/// # Errors
/// Returns an error when a compressed stream expands beyond `max_bytes` or an
/// uncompressed payload exceeds `max_bytes`.
pub fn try_decompress_sync_payload_owned_with_limit(
    buf: Vec<u8>,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    match try_decompress_sync_payload_inner(&buf, max_bytes)? {
        Some(decoded) => Ok(decoded),
        None => Ok(buf),
    }
}

fn try_decompress_sync_payload_inner(
    buf: &[u8],
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, String> {
    if buf.len() >= 4 && buf[0] == 0x28 && buf[1] == 0xb5 && buf[2] == 0x2f && buf[3] == 0xfd {
        if let Ok(decoder) = zstd::stream::read::Decoder::new(Cursor::new(buf)) {
            match read_bounded_stream(decoder, max_bytes) {
                Ok(decoded) => return Ok(Some(decoded)),
                Err(Some(limit)) => {
                    return Err(format!(
                        "payload sync zstd vượt quá giới hạn giải nén ({limit} bytes)"
                    ));
                }
                Err(None) => {
                    if buf.len() > max_bytes {
                        return Err(format!(
                            "payload sync vượt quá giới hạn kích thước ({max_bytes} bytes)"
                        ));
                    }
                    return Ok(None);
                }
            }
        }
        if buf.len() > max_bytes {
            return Err(format!(
                "payload sync vượt quá giới hạn kích thước ({max_bytes} bytes)"
            ));
        }
        return Ok(None);
    }
    if buf.len() >= 2 && buf[0] == 0x1f && buf[1] == 0x8b {
        match read_bounded_stream(flate2::read::GzDecoder::new(buf), max_bytes) {
            Ok(decoded) => return Ok(Some(decoded)),
            Err(Some(limit)) => {
                return Err(format!(
                    "payload sync gzip vượt quá giới hạn giải nén ({limit} bytes)"
                ));
            }
            Err(None) => {
                if buf.len() > max_bytes {
                    return Err(format!(
                        "payload sync vượt quá giới hạn kích thước ({max_bytes} bytes)"
                    ));
                }
                return Ok(None);
            }
        }
    }
    if buf.len() >= 2 && buf[0] == 0x78 {
        match read_bounded_stream(flate2::read::ZlibDecoder::new(buf), max_bytes) {
            Ok(decoded) => return Ok(Some(decoded)),
            Err(Some(limit)) => {
                return Err(format!(
                    "payload sync zlib vượt quá giới hạn giải nén ({limit} bytes)"
                ));
            }
            Err(None) => {}
        }
    }
    if buf.len() > max_bytes {
        return Err(format!(
            "payload sync vượt quá giới hạn kích thước ({max_bytes} bytes)"
        ));
    }
    Ok(None)
}

/// Auto-detect and decompress a Sync V2 payload up to [`MAX_SYNC_PAYLOAD_DECOMPRESSED_BYTES`].
///
/// Returns an empty `Vec` if the payload exceeds the 64 MiB safety limit, or returns the
/// original bytes unchanged when no compression header is recognized.
#[must_use]
pub fn decompress_sync_payload(buf: &[u8]) -> Vec<u8> {
    match try_decompress_sync_payload_with_limit(buf, MAX_SYNC_PAYLOAD_DECOMPRESSED_BYTES) {
        Ok(bytes) => bytes,
        Err(msg) => {
            crate::logger::log_error("sync_proto::decompress_sync_payload", &msg);
            Vec::new()
        }
    }
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut result = 0_u64;
    let mut shift = 0_u32;
    while *pos < buf.len() {
        let byte = buf[*pos];
        *pos += 1;
        let payload = u64::from(byte & 0x7F);
        if shift == 63 && payload > 1 {
            return Err("protobuf varint overflow".to_owned());
        }
        result |= payload << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift >= 64 {
            return Err("protobuf varint exceeds 64 bits".to_owned());
        }
    }
    Err("truncated protobuf varint".to_owned())
}

fn read_len_delimited<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a [u8], String> {
    let raw_len = read_varint(buf, pos)?;
    let len = usize::try_from(raw_len)
        .map_err(|_| "protobuf length-delimited field length overflow".to_owned())?;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| "protobuf slice end overflow".to_owned())?;
    if end > buf.len() {
        return Err(format!(
            "truncated protobuf field: need {len} bytes at offset {}, {} remaining",
            *pos,
            buf.len().saturating_sub(*pos)
        ));
    }
    let slice = &buf[*pos..end];
    *pos = end;
    Ok(slice)
}

fn read_utf8_string(buf: &[u8], pos: &mut usize) -> Result<String, String> {
    let slice = read_len_delimited(buf, pos)?;
    Ok(String::from_utf8_lossy(slice).into_owned())
}

fn skip_unknown_field(buf: &[u8], wire_type: u64, pos: &mut usize) -> Result<(), String> {
    match wire_type {
        0 => {
            let _ = read_varint(buf, pos)?;
            Ok(())
        }
        1 => {
            let end = pos
                .checked_add(8)
                .ok_or_else(|| "protobuf 64-bit skip overflow".to_owned())?;
            if end > buf.len() {
                return Err("truncated protobuf 64-bit field".to_owned());
            }
            *pos = end;
            Ok(())
        }
        2 => {
            let _ = read_len_delimited(buf, pos)?;
            Ok(())
        }
        5 => {
            let end = pos
                .checked_add(4)
                .ok_or_else(|| "protobuf 32-bit skip overflow".to_owned())?;
            if end > buf.len() {
                return Err("truncated protobuf 32-bit field".to_owned());
            }
            *pos = end;
            Ok(())
        }
        _ => Err(format!("unsupported protobuf wire type {wire_type}")),
    }
}

#[derive(Debug, Default)]
struct MessageDecodeBudget {
    messages: usize,
    attachs: usize,
    mentions: usize,
}

impl MessageDecodeBudget {
    fn push_message(&mut self) -> Result<(), String> {
        if self.messages >= MAX_MESSAGES_PER_CHUNK {
            return Err(format!(
                "sync message chunk exceeded MAX_MESSAGES_PER_CHUNK ({MAX_MESSAGES_PER_CHUNK})"
            ));
        }
        self.messages += 1;
        Ok(())
    }

    fn push_attach(&mut self, msg_attach_count: usize) -> Result<(), String> {
        if msg_attach_count >= MAX_ATTACHS_PER_MESSAGE {
            return Err(format!(
                "sync message exceeded MAX_ATTACHS_PER_MESSAGE ({MAX_ATTACHS_PER_MESSAGE})"
            ));
        }
        if self.attachs >= MAX_ATTACHS_PER_CHUNK {
            return Err(format!(
                "sync message chunk exceeded MAX_ATTACHS_PER_CHUNK ({MAX_ATTACHS_PER_CHUNK})"
            ));
        }
        self.attachs += 1;
        Ok(())
    }

    fn push_mention(&mut self, msg_mention_count: usize) -> Result<(), String> {
        if msg_mention_count >= MAX_MENTIONS_PER_MESSAGE {
            return Err(format!(
                "sync message exceeded MAX_MENTIONS_PER_MESSAGE ({MAX_MENTIONS_PER_MESSAGE})"
            ));
        }
        if self.mentions >= MAX_MENTIONS_PER_CHUNK {
            return Err(format!(
                "sync message chunk exceeded MAX_MENTIONS_PER_CHUNK ({MAX_MENTIONS_PER_CHUNK})"
            ));
        }
        self.mentions += 1;
        Ok(())
    }
}

/// Decode `Sync2.Conversation.SyncChunk` (`Ho1Y`).
///
/// # Errors
/// Returns an error if the protobuf wire framing is malformed, truncated, or exceeds [`MAX_CONVERSATIONS_PER_CHUNK`].
pub fn decode_sync2_conversation_chunk(bytes: &[u8]) -> Result<Sync2ConversationChunk, String> {
    let mut pos = 0_usize;
    let mut chunk = Sync2ConversationChunk::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 0) => {
                chunk.platform = u32::try_from(read_varint(bytes, &mut pos)?).unwrap_or(0);
            }
            (2, 2) => {
                if chunk.conversations.len() >= MAX_CONVERSATIONS_PER_CHUNK {
                    return Err(format!(
                        "sync conversation chunk exceeded MAX_CONVERSATIONS_PER_CHUNK ({MAX_CONVERSATIONS_PER_CHUNK})"
                    ));
                }
                let slice = read_len_delimited(bytes, &mut pos)?;
                chunk
                    .conversations
                    .push(decode_sync2_conversation_record(slice)?);
            }
            _ => skip_unknown_field(bytes, wire, &mut pos)?,
        }
    }
    Ok(chunk)
}

fn decode_sync2_conversation_record(bytes: &[u8]) -> Result<Sync2ConversationRecord, String> {
    let mut pos = 0_usize;
    let mut rec = Sync2ConversationRecord::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 2) => rec.conv_id = read_utf8_string(bytes, &mut pos)?,
            (2, 0) => rec.conv_type = u32::try_from(read_varint(bytes, &mut pos)?).unwrap_or(0),
            (3, 0) => rec.responded_by_me = read_varint(bytes, &mut pos)? != 0,
            (4, 0) => rec.last_ts = read_varint(bytes, &mut pos)?,
            (5, 0) => rec.last_global_id = read_varint(bytes, &mut pos)?.to_string(),
            (5, 2) => rec.last_global_id = read_utf8_string(bytes, &mut pos)?,
            (6, 0) => rec.last_client_id = read_varint(bytes, &mut pos)?,
            _ => skip_unknown_field(bytes, wire, &mut pos)?,
        }
    }
    Ok(rec)
}

/// Decode `Sync2.Message.SyncChunk` (`1y5R`).
///
/// # Errors
/// Returns an error if the protobuf wire framing is malformed, truncated, or exceeds element caps.
pub fn decode_sync2_message_chunk(bytes: &[u8]) -> Result<Sync2MessageChunk, String> {
    let mut pos = 0_usize;
    let mut chunk = Sync2MessageChunk::default();
    let mut budget = MessageDecodeBudget::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 0) => {
                chunk.platform = u32::try_from(read_varint(bytes, &mut pos)?).unwrap_or(0);
            }
            (2, 2) => {
                if chunk.partitions.len() >= MAX_PARTITIONS_PER_CHUNK {
                    return Err(format!(
                        "sync message chunk exceeded MAX_PARTITIONS_PER_CHUNK ({MAX_PARTITIONS_PER_CHUNK})"
                    ));
                }
                let slice = read_len_delimited(bytes, &mut pos)?;
                chunk
                    .partitions
                    .push(decode_sync2_partition(slice, &mut budget)?);
            }
            _ => skip_unknown_field(bytes, wire, &mut pos)?,
        }
    }
    Ok(chunk)
}

fn decode_sync2_partition(
    bytes: &[u8],
    budget: &mut MessageDecodeBudget,
) -> Result<Sync2PartitionRecord, String> {
    let mut pos = 0_usize;
    let mut part = Sync2PartitionRecord::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 2) => part.id = read_utf8_string(bytes, &mut pos)?,
            (2, 2) => {
                budget.push_message()?;
                let slice = read_len_delimited(bytes, &mut pos)?;
                part.messages.push(decode_sync2_message(slice, budget)?);
            }
            _ => skip_unknown_field(bytes, wire, &mut pos)?,
        }
    }
    Ok(part)
}

fn decode_sync2_message(
    bytes: &[u8],
    budget: &mut MessageDecodeBudget,
) -> Result<Sync2MessageRecord, String> {
    let mut pos = 0_usize;
    let mut msg = Sync2MessageRecord::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 2) => msg.sender_id = read_utf8_string(bytes, &mut pos)?,
            (2, 0) => msg.client_id = read_varint(bytes, &mut pos)?,
            (3, 0) => msg.msg_status = u32::try_from(read_varint(bytes, &mut pos)?).unwrap_or(0),
            (4, 0) => msg.msg_type = read_varint(bytes, &mut pos)? as i32,
            (5, 0) => msg.timestamp = read_varint(bytes, &mut pos)?,
            (6, 0) => msg.global_id = (read_varint(bytes, &mut pos)? as i64).to_string(),
            (6, 2) => msg.global_id = read_utf8_string(bytes, &mut pos)?,
            (7, 2) => msg.content = read_utf8_string(bytes, &mut pos)?,
            (8, 2) => {
                let slice = read_len_delimited(bytes, &mut pos)?;
                msg.meta = Some(decode_sync2_metadata(slice, budget)?);
            }
            _ => skip_unknown_field(bytes, wire, &mut pos)?,
        }
    }
    Ok(msg)
}

fn decode_sync2_metadata(
    bytes: &[u8],
    budget: &mut MessageDecodeBudget,
) -> Result<Sync2MetaData, String> {
    let mut pos = 0_usize;
    let mut meta = Sync2MetaData::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 2) => {
                budget.push_attach(meta.attachs.len())?;
                let slice = read_len_delimited(bytes, &mut pos)?;
                meta.attachs.push(decode_sync2_attach(slice)?);
            }
            (2, 2) => {
                budget.push_mention(meta.mentions.len())?;
                let slice = read_len_delimited(bytes, &mut pos)?;
                meta.mentions.push(decode_sync2_mention(slice)?);
            }
            (3, 2) => {
                let slice = read_len_delimited(bytes, &mut pos)?;
                meta.reference = Some(decode_sync2_reference(slice)?);
            }
            (4, 2) => {
                let slice = read_len_delimited(bytes, &mut pos)?;
                meta.quote = Some(decode_sync2_quote(slice)?);
            }
            (5, 2) => {
                let slice = read_len_delimited(bytes, &mut pos)?;
                meta.property = Some(decode_sync2_properties(slice)?);
            }
            (6, 0) => meta.ttl = Some(read_varint(bytes, &mut pos)?),
            _ => skip_unknown_field(bytes, wire, &mut pos)?,
        }
    }
    Ok(meta)
}

fn decode_sync2_attach(bytes: &[u8]) -> Result<Sync2Attach, String> {
    let mut pos = 0_usize;
    let mut att = Sync2Attach::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 2) => att.attach_type = Some(read_utf8_string(bytes, &mut pos)?),
            (2, 2) => att.ext_info = Some(read_utf8_string(bytes, &mut pos)?),
            (3, 2) => att.action = Some(read_utf8_string(bytes, &mut pos)?),
            (4, 2) => att.params = Some(read_utf8_string(bytes, &mut pos)?),
            (5, 2) => att.title = Some(read_utf8_string(bytes, &mut pos)?),
            (6, 2) => att.href = Some(read_utf8_string(bytes, &mut pos)?),
            (7, 2) => att.thumb = Some(read_utf8_string(bytes, &mut pos)?),
            (8, 2) => att.description = Some(read_utf8_string(bytes, &mut pos)?),
            (9, 0) => att.cat_id = Some(read_varint(bytes, &mut pos)? as i32),
            (10, 0) => att.id = Some(read_varint(bytes, &mut pos)? as i32),
            (11, 0) => att.child_number = Some(read_varint(bytes, &mut pos)? as i32),
            (12, 2) => att.remains = Some(read_utf8_string(bytes, &mut pos)?),
            (13, 2) => att.zinstant_data = Some(read_utf8_string(bytes, &mut pos)?),
            (14, 2) => att.zinstant_msg = Some(read_utf8_string(bytes, &mut pos)?),
            _ => skip_unknown_field(bytes, wire, &mut pos)?,
        }
    }
    Ok(att)
}

fn decode_sync2_mention(bytes: &[u8]) -> Result<Sync2Mention, String> {
    let mut pos = 0_usize;
    let mut mention = Sync2Mention::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 2) => mention.uid = read_utf8_string(bytes, &mut pos)?,
            (2, 0) => mention.pos = read_varint(bytes, &mut pos)? as i32,
            (3, 0) => mention.len = read_varint(bytes, &mut pos)? as i32,
            (4, 0) => mention.mention_type = read_varint(bytes, &mut pos)? as i32,
            _ => skip_unknown_field(bytes, wire, &mut pos)?,
        }
    }
    Ok(mention)
}

fn decode_sync2_reference(bytes: &[u8]) -> Result<Sync2Reference, String> {
    let mut pos = 0_usize;
    let mut reference = Sync2Reference::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 0) => reference.ref_type = read_varint(bytes, &mut pos)? as i32,
            (2, 2) => reference.data = read_utf8_string(bytes, &mut pos)?,
            _ => skip_unknown_field(bytes, wire, &mut pos)?,
        }
    }
    Ok(reference)
}

fn decode_sync2_properties(bytes: &[u8]) -> Result<Sync2Properties, String> {
    let mut pos = 0_usize;
    let mut props = Sync2Properties::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 0) => props.size = Some(read_varint(bytes, &mut pos)? as i32),
            (2, 0) => props.color = Some(read_varint(bytes, &mut pos)? as i32),
            (3, 0) => props.prop_type = Some(read_varint(bytes, &mut pos)? as i32),
            (4, 0) => props.sub_type = Some(read_varint(bytes, &mut pos)? as i32),
            (5, 2) => props.ext = Some(read_utf8_string(bytes, &mut pos)?),
            _ => skip_unknown_field(bytes, wire, &mut pos)?,
        }
    }
    Ok(props)
}

fn decode_sync2_quote(bytes: &[u8]) -> Result<Sync2Quote, String> {
    let mut pos = 0_usize;
    let mut quote = Sync2Quote::default();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match (field, wire) {
            (1, 2) => quote.attach = read_utf8_string(bytes, &mut pos)?,
            (2, 2) => quote.owner_id = read_utf8_string(bytes, &mut pos)?,
            (3, 0) => quote.ts = read_varint(bytes, &mut pos)? as i64,
            (4, 2) => quote.from_d = read_utf8_string(bytes, &mut pos)?,
            (5, 0) => quote.cli_msg_id = read_varint(bytes, &mut pos)?,
            (6, 0) => quote.global_msg_id = read_varint(bytes, &mut pos)?.to_string(),
            (6, 2) => quote.global_msg_id = read_utf8_string(bytes, &mut pos)?,
            (7, 2) => quote.msg = read_utf8_string(bytes, &mut pos)?,
            (8, 0) => quote.cli_msg_type = read_varint(bytes, &mut pos)? as i32,
            (9, 0) => quote.ttl = Some(read_varint(bytes, &mut pos)?),
            (10, 2) => quote.partial_quote = Some(read_utf8_string(bytes, &mut pos)?),
            (10, 0) => quote.partial_quote = Some(read_varint(bytes, &mut pos)?.to_string()),
            _ => skip_unknown_field(bytes, wire, &mut pos)?,
        }
    }
    Ok(quote)
}

/// Parse bare Sync V2 call duration strings like `"0:18"`, `"0:2"`, `"1:14"`, or `"1:02:03"`.
#[must_use]
pub fn parse_colon_duration_secs(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() || !s.contains(':') {
        return None;
    }
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    if !parts
        .iter()
        .all(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if parts.len() == 2 {
        let mins: u64 = parts[0].parse().ok()?;
        let secs: u64 = parts[1].parse().ok()?;
        if secs >= 60 {
            return None;
        }
        Some(mins * 60 + secs)
    } else {
        let hrs: u64 = parts[0].parse().ok()?;
        let mins: u64 = parts[1].parse().ok()?;
        let secs: u64 = parts[2].parse().ok()?;
        if mins >= 60 || secs >= 60 {
            return None;
        }
        Some(hrs * 3600 + mins * 60 + secs)
    }
}

fn parse_json_obj(raw: Option<&str>) -> Option<Map<String, Value>> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(s).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn format_highlight_msg(obj: &Map<String, Value>) -> Option<String> {
    let msg_obj = obj.get("msg")?.as_object()?;
    let base = msg_obj
        .get("vi")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            msg_obj
                .get("en")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })?;
    let mut out = base.to_string();
    if let Some(arr) = obj
        .get("highLightsV2")
        .or_else(|| obj.get("highLights"))
        .and_then(Value::as_array)
    {
        for (idx, item) in arr.iter().enumerate() {
            if let Some(dpn) = item
                .as_object()
                .and_then(|m| m.get("dpn"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                out = out.replace(&format!("%{}$s", idx + 1), dpn);
            }
        }
    }
    Some(out)
}

/// Format canonical Vietnamese call bubble text (`📞 Cuộc gọi thoại ...` / `📹 Cuộc gọi video ...`)
/// from Sync V2 or V1 call metadata.
#[must_use]
pub fn format_sync_v2_call_text(
    content: &str,
    action: Option<&str>,
    params_raw: Option<&str>,
    description: Option<&str>,
    is_outgoing: bool,
) -> (String, bool, Option<u64>) {
    let params = parse_json_obj(params_raw);
    let param_u64 = |keys: &[&str]| -> Option<u64> {
        let p = params.as_ref()?;
        for k in keys {
            if let Some(v) = p.get(*k) {
                if let Some(n) = v.as_u64() {
                    return Some(n);
                }
                if let Some(i) = v.as_i64() {
                    if let Ok(u) = u64::try_from(i) {
                        return Some(u);
                    }
                }
                if let Some(s) = v.as_str().and_then(|s| s.trim().parse::<u64>().ok()) {
                    return Some(s);
                }
            }
        }
        None
    };

    let is_video = param_u64(&["calltype", "callType"]) == Some(1)
        || description.is_some_and(|d| d.to_lowercase().contains("video"))
        || content.to_lowercase().contains("video");

    let is_caller = params
        .as_ref()
        .and_then(|p| p.get("isCaller"))
        .and_then(|v| match v {
            Value::Bool(b) => Some(*b),
            Value::Number(n) => n.as_i64().map(|i| i != 0),
            Value::String(s) => match s.trim() {
                "1" | "true" => Some(true),
                "0" | "false" => Some(false),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or(match action {
            Some("recommened.calling" | "recommended.calling") => true,
            Some("recommened.receivecall" | "recommended.receivecall") => false,
            _ => is_outgoing,
        });

    let colon_secs = parse_colon_duration_secs(content);
    let dur_secs = param_u64(&["duration", "dur"]).or(colon_secs);
    let action_missed = action.is_some_and(|a| a.contains("misscall"));
    let reason_code = param_u64(&["reason"]);

    let is_missed = action_missed
        || matches!(dur_secs, Some(0))
        || (dur_secs.is_none() && content.trim().is_empty());

    let icon = if is_video { "📹" } else { "📞" };
    let kind_lbl = if is_video {
        "Cuộc gọi video"
    } else {
        "Cuộc gọi thoại"
    };
    let dir_lbl = if is_caller { "đi" } else { "đến" };

    let text = if is_missed {
        let reason_str = match reason_code {
            Some(1) => "Người nhận đang bận",
            Some(2) => {
                if is_caller {
                    "Người nhận không nghe máy"
                } else {
                    "Bạn bị nhỡ"
                }
            }
            Some(3) => {
                if is_caller {
                    "Người nhận từ chối"
                } else {
                    "Bạn đã từ chối"
                }
            }
            _ => {
                if is_caller {
                    "Bạn đã hủy"
                } else {
                    "Bạn bị nhỡ"
                }
            }
        };
        format!("{icon} {kind_lbl} {dir_lbl} (0s) — {reason_str}")
    } else if let Some(secs) = dur_secs {
        format!("{icon} {kind_lbl} {dir_lbl} ({secs}s)")
    } else {
        format!("{icon} {kind_lbl} {dir_lbl}")
    };

    (text, is_video, dur_secs)
}

fn is_sync_v2_call_attach(att: &Sync2Attach, content: &str) -> bool {
    if let Some(act) = att.action.as_deref().map(str::trim) {
        if matches!(
            act,
            "recommened.calltime"
                | "recommened.misscall"
                | "recommened.calling"
                | "recommened.receivecall"
                | "recommended.calltime"
                | "recommended.misscall"
                | "recommended.calling"
                | "recommended.receivecall"
        ) {
            return true;
        }
    }
    if att.title.as_deref().map(str::trim) == Some("sendBubbleMessage") {
        return true;
    }
    att.description
        .as_deref()
        .is_some_and(|d| d.trim().starts_with("Cuộc gọi"))
        && (content.trim().is_empty() || parse_colon_duration_secs(content).is_some())
}

/// Convert a [`Sync2Attach`] into a JSON object matching Zalo wire attachment shapes.
#[must_use]
pub fn sync2_attach_to_json(att: &Sync2Attach) -> Value {
    let mut obj = Map::new();
    if let Some(ref t) = att.attach_type {
        if !t.is_empty() {
            obj.insert("type".into(), json!(t));
        }
    }
    if let Some(ref a) = att.action {
        if !a.is_empty() {
            obj.insert("action".into(), json!(a));
        }
    }
    if let Some(ref t) = att.title {
        if !t.is_empty() {
            obj.insert("title".into(), json!(t));
        }
    }
    if let Some(ref d) = att.description {
        if !d.is_empty() {
            obj.insert("description".into(), json!(d));
        }
    }
    if let Some(ref th) = att.thumb {
        if !th.is_empty() {
            obj.insert("thumb".into(), json!(th));
        }
    }
    if let Some(ref hr) = att.href {
        if !hr.is_empty() {
            obj.insert("href".into(), json!(hr));
        }
    }
    if let Some(ref p) = att.params {
        if !p.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(p) {
                obj.insert("params".into(), v);
            } else {
                obj.insert("params".into(), json!(p));
            }
        }
    }
    if let Some(cid) = att.cat_id {
        obj.insert("catId".into(), json!(cid));
    }
    if let Some(id) = att.id {
        obj.insert("id".into(), json!(id));
    }
    if let Some(cn) = att.child_number {
        obj.insert("childnumber".into(), json!(cn));
    }
    if let Some(ref ext) = att.ext_info {
        if !ext.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(ext) {
                if let Some(zm) = v.get("zinstant_msg") {
                    obj.insert("zinstant_msg".into(), zm.clone());
                } else {
                    obj.insert("extInfo".into(), v);
                }
            }
        }
    }
    if let Some(ref rem) = att.remains {
        if !rem.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(rem) {
                if !obj.contains_key("zinstant_msg") {
                    if let Some(zm) = v.get("zinstant_msg") {
                        obj.insert("zinstant_msg".into(), zm.clone());
                    }
                }
                obj.insert("remains".into(), v);
            } else {
                obj.insert("remains".into(), json!(rem));
            }
        }
    }
    if let Some(ref zd) = att.zinstant_data {
        if !zd.is_empty() {
            obj.insert("zinstant_data".into(), json!(zd));
        }
    }
    if let Some(ref zm) = att.zinstant_msg {
        if !zm.is_empty() {
            obj.insert("zinstant_msg".into(), json!(zm));
        }
    }
    Value::Object(obj)
}

/// Normalized server-equivalent representation of a decoded `Sync2.Message.Message`.
///
/// Matches `syncMessage2SVMessage` (`s16_sync2_message_chunks_normalize.js`) and
/// `_normalizeMessageJSON` (`s17_sync2_normalize_message_json.js`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedSync2Message {
    /// Global message ID (falling back to client ID when global ID is absent/zero).
    pub msg_id: String,
    /// Client message ID string.
    pub cli_msg_id: String,
    /// Canonical thread ID (bare `<uid>` or `<gid>`).
    pub thread_id: String,
    /// Whether this message belongs to a group conversation.
    pub is_group: bool,
    /// Normalized sender UID (`"0"` when sent by the active user).
    pub uid_from: String,
    /// Canonical `ji` wire message type (or `"chat.delete.everyone"` / `"chat.ecall"`).
    pub msg_type: String,
    /// Original protobuf `xi` `msgType` discriminant.
    pub raw_msg_type: i32,
    /// Message timestamp in milliseconds.
    pub ts: i64,
    /// Normalized message content JSON (`s16` + `s17`).
    pub content: Value,
    /// Mentions with normalized UIDs (`"-1"` preserved).
    pub mentions: Vec<Sync2Mention>,
    /// Optional quote with normalized `owner_id`.
    pub quote: Option<Sync2Quote>,
    /// Optional reference metadata.
    pub reference: Option<Sync2Reference>,
    /// Optional display properties.
    pub property: Option<Sync2Properties>,
    /// Optional TTL in milliseconds.
    pub ttl: Option<u64>,
    /// Normalized UID of the sender who deleted/undid for everyone (`highLightsV2[0].uid`).
    pub uid_sender_del: Option<String>,
}

fn opt_str_or_empty(opt: Option<&String>) -> String {
    opt.cloned().unwrap_or_default()
}

fn extract_undo_sender_del(
    att: &Sync2Attach,
    self_uid: &str,
    noise_map: &ZNoiseIdMap,
) -> Option<String> {
    let params_str = att.params.as_deref()?;
    let params_val: Value = serde_json::from_str(params_str).ok()?;
    let custom_raw = params_val.get("custom_message")?;
    let custom_val = match custom_raw {
        Value::String(s) => serde_json::from_str::<Value>(s).ok()?,
        Value::Object(_) => custom_raw.clone(),
        _ => return None,
    };
    let highlights = custom_val.get("highLightsV2")?.as_array()?;
    let uid = highlights
        .first()
        .and_then(|item| item.get("uid"))
        .and_then(|v| match v {
            Value::String(s) => Some(s.as_str()),
            _ => None,
        })
        .filter(|s| !s.is_empty())?;
    Some(normalize_sender_uid(uid, self_uid, noise_map))
}

fn normalize_photo_or_gif_content(att: Option<&Sync2Attach>) -> Value {
    let Some(a) = att else {
        return json!({
            "title": "",
            "description": "",
            "childnumber": 0,
            "action": "",
            "params": "",
            "type": "",
            "thumbUrl": "",
            "oriUrl": "",
            "hdUrl": "",
            "normalUrl": ""
        });
    };
    let mut parsed_params = parse_json_obj(a.params.as_deref()).unwrap_or_default();
    if let Some(raw_url) = parsed_params
        .get("rawUrl")
        .and_then(Value::as_str)
        .map(transcode_zalo_image_url)
    {
        parsed_params.insert("rawUrl".into(), Value::String(raw_url));
    }
    if let Some(p_href) = parsed_params
        .get("href")
        .and_then(Value::as_str)
        .map(transcode_zalo_image_url)
    {
        parsed_params.insert("href".into(), Value::String(p_href));
    }
    let normal_url = transcode_zalo_image_url(a.href.as_deref().unwrap_or(""));
    let hd_url = parsed_params
        .get("hd")
        .and_then(Value::as_str)
        .map(transcode_zalo_image_url)
        .unwrap_or_default();
    let thumb_url = transcode_zalo_image_url(a.thumb.as_deref().unwrap_or(""));
    let ori_url = if !hd_url.is_empty() {
        hd_url.clone()
    } else {
        normal_url.clone()
    };
    let params_out = if !hd_url.is_empty() {
        parsed_params.insert("hd".into(), Value::String(hd_url.clone()));
        Value::Object(parsed_params).to_string()
    } else {
        opt_str_or_empty(a.params.as_ref())
    };
    json!({
        "title": opt_str_or_empty(a.title.as_ref()),
        "description": opt_str_or_empty(a.description.as_ref()),
        "childnumber": a.child_number.unwrap_or(0),
        "action": opt_str_or_empty(a.action.as_ref()),
        "params": params_out,
        "type": opt_str_or_empty(a.attach_type.as_ref()),
        "thumbUrl": thumb_url,
        "oriUrl": ori_url,
        "hdUrl": hd_url,
        "normalUrl": normal_url
    })
}

fn normalize_file_title_with_ext(title: &str, params_raw: Option<&str>) -> String {
    if title.is_empty() {
        return String::new();
    }
    let Some(params) = parse_json_obj(params_raw) else {
        return title.to_owned();
    };
    let Some(ext) = params
        .get("fileExt")
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    else {
        return title.to_owned();
    };
    let suffix = format!(".{ext}");
    if title.to_ascii_lowercase().ends_with(&suffix) {
        title.to_owned()
    } else {
        format!("{title}{suffix}")
    }
}

/// Normalize a decoded `Sync2.Message.Message` into a [`NormalizedSync2Message`].
///
/// Implements the complete `xi` -> `ji` mapping (`s16` + `s17`), ID normalization,
/// `Webcontent` `pcItem` filtering, `Contact` `params` ID remapping, `File` `.fileExt`
/// normalization, `Undo` `highLightsV2[0].uid` extraction, and `GV-065` phantom-thread drop.
#[must_use]
pub fn normalize_sync2_message(
    rec: &Sync2MessageRecord,
    raw_partition_id: &str,
    self_uid: &str,
    noise_map: &ZNoiseIdMap,
) -> Option<NormalizedSync2Message> {
    let (thread_id, is_group) = parse_partition_conv_id(raw_partition_id, noise_map)?;
    let msg_kind = Sync2MsgType::from_i32(rec.msg_type)?;
    let mut wire_type = msg_kind.to_wire_type().to_owned();

    let valid_global =
        !rec.global_id.is_empty() && rec.global_id != "0" && !rec.global_id.starts_with('-');
    let msg_id = if valid_global {
        rec.global_id.clone()
    } else if rec.client_id > 0 {
        rec.client_id.to_string()
    } else {
        return None;
    };

    let uid_from = normalize_sender_uid(&rec.sender_id, self_uid, noise_map);
    let meta = rec.meta.as_ref();
    let first_attach = meta.and_then(|m| m.attachs.first());

    let mentions: Vec<Sync2Mention> = meta
        .map(|m| {
            m.mentions
                .iter()
                .map(|mn| Sync2Mention {
                    uid: normalize_mention_uid(&mn.uid, noise_map),
                    pos: mn.pos,
                    len: mn.len,
                    mention_type: mn.mention_type,
                })
                .collect()
        })
        .unwrap_or_default();

    let quote: Option<Sync2Quote> = meta.and_then(|m| {
        m.quote.as_ref().map(|q| {
            let mut normalized = q.clone();
            if !normalized.owner_id.is_empty() {
                normalized.owner_id = noise_map.resolve_to_local(&normalized.owner_id).to_owned();
            }
            normalized
        })
    });

    let mut uid_sender_del: Option<String> = None;

    let content = match msg_kind {
        Sync2MsgType::Text => {
            if let Some(a) = first_attach.filter(|a| a.action.as_deref() == Some("rtf")) {
                let mut obj = match sync2_attach_to_json(a) {
                    Value::Object(m) => m,
                    _ => Map::new(),
                };
                let has_title = obj
                    .get("title")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if !has_title {
                    obj.insert("title".into(), Value::String(rec.content.clone()));
                }
                Value::Object(obj)
            } else {
                Value::String(rec.content.clone())
            }
        }
        Sync2MsgType::Doodle => {
            let mut obj = first_attach
                .map(sync2_attach_to_json)
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let href = first_attach
                .and_then(|a| a.href.clone())
                .unwrap_or_default();
            obj.remove("href");
            obj.insert("oriUrl".into(), Value::String(href));
            obj.entry("childnumber".to_owned())
                .or_insert_with(|| json!(0));
            obj.entry("action".to_owned()).or_insert_with(|| json!(""));
            obj.entry("description".to_owned())
                .or_insert_with(|| json!(""));
            obj.entry("thumb".to_owned()).or_insert_with(|| json!(""));
            obj.entry("title".to_owned()).or_insert_with(|| json!(""));
            Value::Object(obj)
        }
        Sync2MsgType::Photo
        | Sync2MsgType::PhotoV2Legacy
        | Sync2MsgType::PhotoV2
        | Sync2MsgType::Gift => normalize_photo_or_gif_content(first_attach),
        Sync2MsgType::Voice => {
            let a = first_attach;
            json!({
                "childnumber": a.and_then(|x| x.child_number).unwrap_or(0),
                "action": opt_str_or_empty(a.and_then(|x| x.action.as_ref())),
                "description": opt_str_or_empty(a.and_then(|x| x.description.as_ref())),
                "params": opt_str_or_empty(a.and_then(|x| x.params.as_ref())),
                "href": opt_str_or_empty(a.and_then(|x| x.href.as_ref())),
                "thumb": opt_str_or_empty(a.and_then(|x| x.thumb.as_ref())),
                "title": opt_str_or_empty(a.and_then(|x| x.title.as_ref())),
                "type": opt_str_or_empty(a.and_then(|x| x.attach_type.as_ref()))
            })
        }
        Sync2MsgType::Sticker => first_attach
            .map(sync2_attach_to_json)
            .unwrap_or_else(|| json!({})),
        Sync2MsgType::Contact => {
            let a = first_attach;
            let action = opt_str_or_empty(a.and_then(|x| x.action.as_ref()));
            let raw_params = opt_str_or_empty(a.and_then(|x| x.params.as_ref()));
            let normalized_params = if (action == "recommened.user"
                || action == "recommened.vip"
                || action == "recommended.user"
                || action == "recommended.vip")
                && !raw_params.is_empty()
            {
                noise_map.resolve_to_local(&raw_params).to_owned()
            } else {
                raw_params
            };
            json!({
                "action": action,
                "description": opt_str_or_empty(a.and_then(|x| x.description.as_ref())),
                "thumb": opt_str_or_empty(a.and_then(|x| x.thumb.as_ref())),
                "title": opt_str_or_empty(a.and_then(|x| x.title.as_ref())),
                "href": opt_str_or_empty(a.and_then(|x| x.href.as_ref())),
                "params": normalized_params,
                "type": opt_str_or_empty(a.and_then(|x| x.attach_type.as_ref()))
            })
        }
        Sync2MsgType::Oa => {
            let list: Vec<Value> = meta
                .map(|m| m.attachs.iter().map(sync2_attach_to_json).collect())
                .unwrap_or_default();
            Value::Array(list)
        }
        Sync2MsgType::Location => {
            let a = first_attach;
            let params = parse_json_obj(a.and_then(|x| x.params.as_deref())).unwrap_or_default();
            json!({
                "action": opt_str_or_empty(a.and_then(|x| x.action.as_ref())),
                "desc": opt_str_or_empty(a.and_then(|x| x.description.as_ref())),
                "childnumber": a.and_then(|x| x.child_number).unwrap_or(0),
                "href": opt_str_or_empty(a.and_then(|x| x.href.as_ref())),
                "lat": params.get("latitude").cloned().unwrap_or(Value::Null),
                "lo": params.get("longitude").cloned().unwrap_or(Value::Null),
                "placeId": params.get("placeId").cloned().unwrap_or(Value::Null),
                "thumb": opt_str_or_empty(a.and_then(|x| x.thumb.as_ref())),
                "title": opt_str_or_empty(a.and_then(|x| x.title.as_ref())),
                "type": opt_str_or_empty(a.and_then(|x| x.attach_type.as_ref())),
                "isUserLocation": params.get("isUserLocation").cloned().unwrap_or(Value::Null),
                "sourceID": params.get("srcId").cloned().unwrap_or(Value::Null)
            })
        }
        Sync2MsgType::Video | Sync2MsgType::VideoLive => {
            let a = first_attach;
            let params = parse_json_obj(a.and_then(|x| x.params.as_deref())).unwrap_or_default();
            json!({
                "action": opt_str_or_empty(a.and_then(|x| x.action.as_ref())),
                "description": opt_str_or_empty(a.and_then(|x| x.description.as_ref())),
                "childnumber": a.and_then(|x| x.child_number).unwrap_or(0),
                "duration": params.get("duration").cloned().unwrap_or(Value::Null),
                "params": opt_str_or_empty(a.and_then(|x| x.params.as_ref())),
                "oriUrl": opt_str_or_empty(a.and_then(|x| x.href.as_ref())),
                "thumbUrl": opt_str_or_empty(a.and_then(|x| x.thumb.as_ref())),
                "title": opt_str_or_empty(a.and_then(|x| x.title.as_ref())),
                "type": opt_str_or_empty(a.and_then(|x| x.attach_type.as_ref()))
            })
        }
        Sync2MsgType::ChatInfo | Sync2MsgType::ChatDelete => first_attach
            .map(sync2_attach_to_json)
            .unwrap_or_else(|| Value::String(rec.content.clone())),
        Sync2MsgType::ECard => {
            let a = first_attach;
            let parsed_params = a
                .and_then(|x| x.params.as_deref())
                .and_then(|p| serde_json::from_str::<Value>(p).ok())
                .unwrap_or(Value::Null);
            let ecard_type = opt_str_or_empty(a.and_then(|x| x.attach_type.as_ref()));
            let version_ecard = if ecard_type == ECARD_TYPE_FRIEND_ACCEPT
                || ecard_type == ECARD_TYPE_FRIEND_ACCEPT_PASSIVE
            {
                VERSION_ECARD_NEW_FR
            } else {
                0
            };
            json!({
                "action": opt_str_or_empty(a.and_then(|x| x.action.as_ref())),
                "description": opt_str_or_empty(a.and_then(|x| x.description.as_ref())),
                "childnumber": a.and_then(|x| x.child_number).unwrap_or(0),
                "href": opt_str_or_empty(a.and_then(|x| x.href.as_ref())),
                "params": parsed_params,
                "thumb": opt_str_or_empty(a.and_then(|x| x.thumb.as_ref())),
                "title": opt_str_or_empty(a.and_then(|x| x.title.as_ref())),
                "type": ecard_type,
                "versionEcardNewFr": version_ecard
            })
        }
        Sync2MsgType::File => {
            let a = first_attach;
            let raw_title = opt_str_or_empty(a.and_then(|x| x.title.as_ref()));
            let title =
                normalize_file_title_with_ext(&raw_title, a.and_then(|x| x.params.as_deref()));
            json!({
                "childnumber": a.and_then(|x| x.child_number).unwrap_or(0),
                "action": opt_str_or_empty(a.and_then(|x| x.action.as_ref())),
                "description": opt_str_or_empty(a.and_then(|x| x.description.as_ref())),
                "thumb": opt_str_or_empty(a.and_then(|x| x.thumb.as_ref())),
                "href": opt_str_or_empty(a.and_then(|x| x.href.as_ref())),
                "params": opt_str_or_empty(a.and_then(|x| x.params.as_ref())),
                "title": title,
                "type": opt_str_or_empty(a.and_then(|x| x.attach_type.as_ref()))
            })
        }
        Sync2MsgType::Webcontent => {
            let a = first_attach?;
            let params_str = a.params.as_deref()?;
            if !params_str.contains("pcItem") {
                return None;
            }
            json!({
                "childnumber": a.child_number.unwrap_or(0),
                "action": opt_str_or_empty(a.action.as_ref()),
                "description": opt_str_or_empty(a.description.as_ref()),
                "title": opt_str_or_empty(a.title.as_ref()),
                "href": opt_str_or_empty(a.href.as_ref()),
                "thumb": opt_str_or_empty(a.thumb.as_ref()),
                "params": params_str
            })
        }
        Sync2MsgType::Poll => first_attach
            .map(sync2_attach_to_json)
            .unwrap_or_else(|| json!({})),
        Sync2MsgType::Undo => {
            if let Some(a) = first_attach {
                if let Some(del_uid) = extract_undo_sender_del(a, self_uid, noise_map) {
                    uid_sender_del = Some(del_uid);
                    wire_type = "chat.delete.everyone".to_owned();
                }
            }
            Value::String(String::new())
        }
        Sync2MsgType::WebcontentV2 => {
            let a = first_attach;
            json!({
                "zinstant_msg": opt_str_or_empty(a.and_then(|x| x.zinstant_msg.as_ref())),
                "zinstant_data": opt_str_or_empty(a.and_then(|x| x.zinstant_data.as_ref())),
                "action": opt_str_or_empty(a.and_then(|x| x.action.as_ref()))
            })
        }
    };

    Some(NormalizedSync2Message {
        msg_id,
        cli_msg_id: rec.client_id.to_string(),
        thread_id,
        is_group,
        uid_from,
        msg_type: wire_type,
        raw_msg_type: rec.msg_type,
        ts: i64::try_from(rec.timestamp).unwrap_or(0),
        content,
        mentions,
        quote,
        reference: meta.and_then(|m| m.reference.clone()),
        property: meta.and_then(|m| m.property.clone()),
        ttl: meta.and_then(|m| m.ttl),
        uid_sender_del,
    })
}

fn extract_sync_v2_oa_card(
    msg_type: i32,
    msg_type_str: &str,
    raw_content: &str,
    attaches: &[Sync2Attach],
) -> Option<OaRichCard> {
    if matches!(
        msg_type,
        2 | 3 | 4 | 6 | 10 | 18 | 19 | 20 | 22 | 23 | 25 | 26 | 31 | 33 | 36
    ) {
        return None;
    }
    let trimmed = raw_content.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(card) = extract_oa_rich_card(msg_type_str, Some(&v)) {
                return Some(card);
            }
        }
    }
    if attaches.is_empty() {
        return None;
    }
    if msg_type == 15 || attaches.len() > 1 {
        let arr = Value::Array(attaches.iter().map(sync2_attach_to_json).collect());
        if let Some(card) = extract_oa_rich_card(msg_type_str, Some(&arr)) {
            return Some(card);
        }
    }
    let single = sync2_attach_to_json(&attaches[0]);
    extract_oa_rich_card(msg_type_str, Some(&single))
}

/// Convert a decoded `Sync2.Message.Message` into a [`StoredMessage`] ready for SQLite upsert.
///
/// Drops unresolved base32 partitions (`GV-065`), invalid `Webcontent` messages lacking
/// `pcItem`, and messages with neither a valid global nor client ID.
#[must_use]
pub fn sync2_message_to_stored_message(
    rec: &Sync2MessageRecord,
    raw_partition_id: &str,
    self_uid: &str,
    my_name: &str,
    peer_thread_name: &str,
    noise_map: &ZNoiseIdMap,
) -> Option<StoredMessage> {
    let normalized = normalize_sync2_message(rec, raw_partition_id, self_uid, noise_map)?;
    let is_outgoing = normalized.uid_from == "0";
    let sender_name = if is_outgoing {
        my_name.to_owned()
    } else {
        let trimmed = peer_thread_name.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Hội thoại ")
            || trimmed.starts_with("Người dùng ")
            || trimmed.chars().all(|c| c.is_ascii_digit())
        {
            String::new()
        } else {
            trimmed.to_owned()
        }
    };
    let real_sender_id = if is_outgoing {
        if self_uid.trim().is_empty() {
            "0".to_owned()
        } else {
            self_uid.trim().to_owned()
        }
    } else if !normalized.uid_from.trim().is_empty() {
        normalized.uid_from.clone()
    } else {
        normalized.thread_id.clone()
    };

    let mut msg_type_str = normalized.msg_type.clone();
    let mut text = rec.content.clone();
    let attaches: &[Sync2Attach] = rec.meta.as_ref().map_or(&[], |m| m.attachs.as_slice());
    let first_att = attaches.first();
    let mut raw_meta = Map::new();
    let mut is_call_bubble = false;

    if let Some(att) = first_att {
        if is_sync_v2_call_attach(att, &text) {
            is_call_bubble = true;
            let (call_txt, is_video, dur_opt) = format_sync_v2_call_text(
                &text,
                att.action.as_deref(),
                att.params.as_deref(),
                att.description.as_deref(),
                is_outgoing,
            );
            text = call_txt;
            msg_type_str = "chat.ecall".to_owned();
            raw_meta.insert("call_bubble".into(), json!(true));
            raw_meta.insert("is_video".into(), json!(is_video));
            if let Some(dur) = dur_opt {
                raw_meta.insert("duration".into(), json!(dur));
            }
        } else {
            let params_obj = parse_json_obj(att.params.as_deref());
            if let Some(href) = att.href.as_deref().filter(|h| !h.is_empty()) {
                raw_meta.insert("link_url".into(), json!(href));
            }
            if let Some(title) = att
                .title
                .as_deref()
                .filter(|t| !t.is_empty() && *t != "sendBubbleMessage")
            {
                raw_meta.insert("link_title".into(), json!(title));
            }
            if let Some(thumb) = att.thumb.as_deref().filter(|t| !t.is_empty()) {
                raw_meta.insert("link_thumb".into(), json!(thumb));
            }
            if let Some(desc) = att.description.as_deref().filter(|d| !d.is_empty()) {
                raw_meta.insert("link_desc".into(), json!(desc));
            }
            if let Some(sid) = att.id {
                raw_meta.insert("stickerId".into(), json!(sid));
                if let Some(cid) = att.cat_id {
                    raw_meta.insert("cateId".into(), json!(cid));
                }
                let st_type = att
                    .attach_type
                    .as_deref()
                    .and_then(|t| t.trim().parse::<u32>().ok())
                    .unwrap_or(7);
                raw_meta.insert("type".into(), json!(st_type));
            }

            if att.action.as_deref() == Some("rtf") && text.trim().is_empty() {
                if let Some(t) = att.title.as_deref().filter(|s| !s.is_empty()) {
                    text = t.to_owned();
                }
            }

            match rec.msg_type {
                2 | 3 | 4 | 23 | 31 => {
                    raw_meta.insert("link_src".into(), json!("Hình ảnh Zalo"));
                    if let Some(ori) = normalized
                        .content
                        .get("oriUrl")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if let Some(normal) = normalized
                            .content
                            .get("normalUrl")
                            .and_then(Value::as_str)
                            .filter(|u| {
                                *u != ori
                                    && normalized
                                        .content
                                        .get("thumbUrl")
                                        .and_then(Value::as_str)
                                        .is_some_and(|th| !th.is_empty() && th != *u)
                                    && is_safe_external_image_url(u)
                            })
                        {
                            raw_meta.insert("photo_original_url".into(), json!(normal));
                        }
                        raw_meta.insert("link_url".into(), json!(ori));
                    }
                    if let Some(th) = normalized
                        .content
                        .get("thumbUrl")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        raw_meta.insert("link_thumb".into(), json!(th));
                    }
                    if let Some(group) =
                        crate::chat::MediaGroupLayout::from_content(&normalized.content)
                    {
                        if let Ok(val) = serde_json::to_value(&group) {
                            raw_meta.insert("media_group".into(), val);
                        }
                    }
                    if let Some(size) = crate::chat::photo_size_from_content(&normalized.content) {
                        raw_meta.insert("media_size".into(), json!(size));
                    }
                    if text.trim().is_empty()
                        || (text.len() > 20 && !text.contains(' ') && !text.starts_with('['))
                    {
                        text = "[Hình ảnh]".to_owned();
                    }
                }
                6 => {
                    raw_meta.insert("link_src".into(), json!("Thoại Zalo"));
                    if !raw_meta.contains_key("link_url") {
                        if let Some(m4a) = params_obj
                            .as_ref()
                            .and_then(|p| p.get("m4a").or_else(|| p.get("voice")))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            raw_meta.insert("link_url".into(), json!(m4a));
                        }
                    }
                    if let Some(dur) = params_obj.as_ref().and_then(|p| p.get("duration")) {
                        raw_meta.insert("duration".into(), dur.clone());
                    }
                    text = "[Tin nhắn thoại]".to_owned();
                }
                10 => {
                    text = match (att.cat_id, att.id) {
                        (Some(cid), Some(sid)) => format!("[^{cid},{sid}^]"),
                        _ => "[Nhãn dán]".to_owned(),
                    };
                }
                12 => {
                    let act = att.action.as_deref().unwrap_or("");
                    if matches!(
                        act,
                        "recommened.user"
                            | "recommened.vip"
                            | "recommended.user"
                            | "recommended.vip"
                    ) {
                        msg_type_str = "chat.contact".to_owned();
                        if let Some(remapped) = normalized
                            .content
                            .get("params")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            raw_meta.insert("contact_uid".into(), json!(remapped));
                        }
                        let name = att
                            .title
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .or_else(|| att.description.as_deref().filter(|s| !s.is_empty()))
                            .unwrap_or(text.trim());
                        text = if name.is_empty() {
                            "[Danh thiếp]".to_owned()
                        } else {
                            format!("[Danh thiếp] {name}")
                        };
                    } else if text.trim().is_empty() {
                        if let Some(u) = raw_meta
                            .get("link_url")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            text = u.to_owned();
                        } else if let Some(t) = raw_meta
                            .get("link_title")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            text = t.to_owned();
                        }
                    }
                }
                18 => {
                    if let Some(lat) = normalized.content.get("lat").filter(|v| !v.is_null()) {
                        raw_meta.insert("lat".into(), lat.clone());
                    }
                    if let Some(lo) = normalized.content.get("lo").filter(|v| !v.is_null()) {
                        raw_meta.insert("lo".into(), lo.clone());
                    }
                    if let Some(pid) = normalized.content.get("placeId").filter(|v| !v.is_null()) {
                        raw_meta.insert("placeId".into(), pid.clone());
                    }
                    let loc_desc = att
                        .title
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| att.description.as_deref().filter(|s| !s.is_empty()))
                        .unwrap_or(text.trim());
                    if !text.trim().starts_with("[Vị trí]") {
                        text = if loc_desc.is_empty() {
                            "[Vị trí]".to_owned()
                        } else {
                            format!("[Vị trí] {loc_desc}")
                        };
                    }
                }
                19 | 25 => {
                    raw_meta.insert("link_src".into(), json!("Video Zalo"));
                    raw_meta.insert("link_title".into(), json!("Video"));
                    if let Some(dur) = normalized.content.get("duration").filter(|v| !v.is_null()) {
                        raw_meta.insert("duration".into(), dur.clone());
                    }
                    if let Some(size) = crate::chat::video_size_from_content(&normalized.content) {
                        raw_meta.insert("media_size".into(), json!(size));
                    }
                    text = "[Video]".to_owned();
                }
                20 => {
                    if text.trim().is_empty() {
                        text = params_obj
                            .as_ref()
                            .and_then(format_highlight_msg)
                            .or_else(|| {
                                att.title
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                            })
                            .or_else(|| {
                                att.description
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                            })
                            .unwrap_or_default();
                    }
                    raw_meta.remove("link_title");
                }
                21 | 24 | 53 => {
                    if text.trim().is_empty() {
                        let preview = params_obj
                            .as_ref()
                            .and_then(|p| {
                                p.get("previewTxt")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .or_else(|| {
                                        p.get("customMsg")
                                            .and_then(Value::as_object)
                                            .and_then(format_highlight_msg)
                                    })
                            })
                            .or_else(|| {
                                att.title
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                            })
                            .or_else(|| {
                                att.description
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                            });
                        if let Some(p) = preview {
                            text = p;
                        }
                    }
                }
                22 => {
                    raw_meta.insert("link_src".into(), json!("Tập tin Zalo"));
                    let title = normalized
                        .content
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(text.trim());
                    if !title.is_empty() {
                        raw_meta.insert("link_title".into(), json!(title));
                    }
                    text = if title.is_empty() {
                        "[Tập tin]".to_owned()
                    } else if title.starts_with("[Tập tin]") {
                        title.to_owned()
                    } else {
                        format!("[Tập tin] {title}")
                    };
                }
                26 => {
                    let q = params_obj
                        .as_ref()
                        .and_then(|p| p.get("question"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| att.title.as_deref().filter(|s| !s.is_empty()))
                        .unwrap_or(text.trim());
                    text = if q.is_empty() {
                        "[Bình chọn]".to_owned()
                    } else if q.starts_with("[Bình chọn]") || q.starts_with("[Khảo sát]") {
                        q.to_owned()
                    } else {
                        format!("[Bình chọn] {q}")
                    };
                }
                36 => {
                    text = "[Tin nhắn đã thu hồi]".to_owned();
                }
                _ => {}
            }
        }
    } else {
        match rec.msg_type {
            2 | 3 | 4 | 23 | 31 if text.trim().is_empty() => text = "[Hình ảnh]".to_owned(),
            6 => text = "[Tin nhắn thoại]".to_owned(),
            10 if text.trim().is_empty() => text = "[Nhãn dán]".to_owned(),
            19 | 25 => text = "[Video]".to_owned(),
            22 if text.trim().is_empty() => text = "[Tập tin]".to_owned(),
            36 => text = "[Tin nhắn đã thu hồi]".to_owned(),
            _ => {}
        }
    }

    if msg_type_str != "chat.ecall"
        && raw_meta
            .get("link_url")
            .and_then(Value::as_str)
            .is_some_and(|u| {
                let l = u.to_ascii_lowercase();
                l.contains("video-") || l.contains(".dlmd.me") || l.ends_with(".mp4")
            })
    {
        msg_type_str = "chat.video.msg".to_owned();
        raw_meta.insert("link_src".into(), json!("Video Zalo"));
        raw_meta.insert("link_title".into(), json!("Video"));
        text = "[Video]".to_owned();
    }

    if !is_call_bubble && msg_type_str != "chat.ecall" {
        if let Some(card) =
            extract_sync_v2_oa_card(rec.msg_type, &msg_type_str, &rec.content, attaches)
        {
            if let Ok(val) = serde_json::to_value(&card) {
                raw_meta.insert("oa_card".into(), val);
            }
            let t_trim = text.trim();
            if t_trim.is_empty() || t_trim.starts_with('[') || t_trim.starts_with('{') {
                if let Some(fallback_title) = card
                    .title
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        card.items
                            .first()
                            .map(|i| i.title.as_str())
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| card.description.as_deref().filter(|s| !s.is_empty()))
                {
                    text = fallback_title.to_owned();
                }
            }
        }
    }

    if let Some(ref del_uid) = normalized.uid_sender_del {
        raw_meta.insert("uid_sender_del".into(), json!(del_uid));
    }
    if !normalized.mentions.is_empty() {
        if let Ok(val) = serde_json::to_value(&normalized.mentions) {
            raw_meta.insert("mentions".into(), val);
        }
    }
    if let Some(ref q) = normalized.quote {
        let q_id = if !q.global_msg_id.is_empty() && q.global_msg_id != "0" {
            Some(q.global_msg_id.clone())
        } else if q.cli_msg_id > 0 {
            Some(q.cli_msg_id.to_string())
        } else {
            None
        };
        if let Some(id) = q_id {
            raw_meta.insert("reply_to_id".into(), json!(id));
        }
        if !q.owner_id.is_empty() {
            raw_meta.insert("reply_to_owner".into(), json!(q.owner_id));
        }
        if !q.from_d.is_empty() {
            raw_meta.insert("reply_to_sender".into(), json!(q.from_d));
        }
        let raw_q_msg = if !q.msg.is_empty() {
            q.msg.as_str()
        } else {
            q.partial_quote.as_deref().unwrap_or("")
        };
        if let Some(clean_q) = normalize_quote_raw_msg(raw_q_msg) {
            raw_meta.insert("reply_to_text".into(), json!(clean_q));
        }
    }

    if !normalized.cli_msg_id.is_empty() && normalized.cli_msg_id != "0" {
        raw_meta.insert(
            "cli_msg_id".to_owned(),
            Value::String(normalized.cli_msg_id.clone()),
        );
    }
    let raw_json = if raw_meta.is_empty() {
        String::new()
    } else {
        Value::Object(raw_meta).to_string()
    };

    Some(StoredMessage {
        msg_id: normalized.msg_id,
        thread_id: normalized.thread_id,
        sender_id: real_sender_id,
        sender_name,
        text,
        msg_type: msg_type_str,
        ts: normalized.ts,
        is_outgoing,
        raw_json,
    })
}

/// Resolve empty or raw `reply_to_text` entries across a decoded Sync V2 partition
/// using target messages in the same partition or an optional cached [`Thread`].
pub fn backfill_sync2_partition_quotes(
    decoded: &mut [(StoredMessage, u64)],
    cached_thread: Option<&Thread>,
) {
    let mut id_to_text: HashMap<String, String> = HashMap::new();
    if let Some(th) = cached_thread {
        for m in &th.messages {
            let preview = quote_preview_text(m);
            if preview.trim().is_empty() {
                continue;
            }
            if !m.id.is_empty() && m.id != "0" {
                id_to_text.insert(m.id.clone(), preview.clone());
            }
            if !m.client_message_id.is_empty() && m.client_message_id != "0" {
                id_to_text.insert(m.client_message_id.clone(), preview.clone());
            }
        }
    }
    for (sm, cli_id) in decoded.iter() {
        if sm.text.trim().is_empty() {
            continue;
        }
        if !sm.msg_id.is_empty() && sm.msg_id != "0" {
            id_to_text.insert(sm.msg_id.clone(), sm.text.clone());
        }
        if *cli_id > 0 {
            id_to_text.insert(cli_id.to_string(), sm.text.clone());
        }
    }
    for (sm, _) in decoded.iter_mut() {
        if !sm.raw_json.contains("reply_to_id") {
            continue;
        }
        let Ok(mut val) = serde_json::from_str::<Value>(&sm.raw_json) else {
            continue;
        };
        let Some(obj) = val.as_object_mut() else {
            continue;
        };
        let existing_rtext = obj.get("reply_to_text").and_then(Value::as_str);
        if !is_missing_or_raw_quote_text(existing_rtext) {
            continue;
        }
        let Some(rid) = obj
            .get("reply_to_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty() && !s.bytes().all(|b| b == b'0'))
        else {
            continue;
        };
        if let Some(resolved) = id_to_text.get(rid) {
            obj.insert("reply_to_text".into(), json!(resolved));
            sm.raw_json = val.to_string();
        }
    }
}

/// Normalized result for a single V1 Android `ChatContent` SQLite row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct V1NormalizedMessage {
    /// Display text in Vietnamese or original message text.
    pub text: String,
    /// Canonical `ctdozlite` wire message type string.
    pub msg_type: String,
    /// Structured JSON metadata for `StoredMessage::raw_json` (empty when unused).
    pub raw_json: String,
}

fn extract_embedded_json_object(raw: &str) -> Option<Map<String, Value>> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<Value>(&raw[start..=end])
        .ok()
        .and_then(|v| v.as_object().cloned())
}

/// Normalize a V1 Android mobile backup `ChatContent` row (`MsgType`, `MsgContent`, `BinNet`).
///
/// Shared helper used by V1 backup container import (`T8`) to produce consistent `msg_type`,
/// Vietnamese placeholders, call bubbles, quote metadata, media links, and OA rich cards.
#[must_use]
pub fn normalize_v1_chat_content(
    msg_type_num: i64,
    content_opt: Option<&str>,
    bin_net_opt: Option<&[u8]>,
    is_outgoing: bool,
) -> V1NormalizedMessage {
    let mut text = content_opt.unwrap_or_default().trim().to_owned();
    let mut msg_type = i32::try_from(msg_type_num)
        .ok()
        .and_then(map_sync2_msg_type)
        .unwrap_or("webchat")
        .to_owned();
    let mut raw_meta = Map::new();

    let bin_text = bin_net_opt.map(|bn| String::from_utf8_lossy(bn).into_owned());
    let bin_json = bin_text.as_deref().and_then(extract_embedded_json_object);

    if let Some(ref bn_str) = bin_text {
        if text.is_empty() {
            if let Some(pos) = bn_str.find("maps.app.goo.gl") {
                msg_type = "chat.link".to_owned();
                let sub = &bn_str[pos..];
                let end_url = sub.find(['"', '}', '\\', ' ']).unwrap_or(sub.len());
                let url = format!("https://{}", &sub[..end_url]);
                raw_meta.insert("link_url".into(), json!(url));
                text = format!(
                    "Tôi đang trên đường tới. Bạn có thể xem tiến độ đi đường và thời gian đến của tôi trên Maps: {url}"
                );
            }
        }
    }

    if let Some(ref obj) = bin_json {
        let action = obj.get("action").and_then(Value::as_str);
        let title = obj.get("title").and_then(Value::as_str);
        let description = obj
            .get("description")
            .or_else(|| obj.get("desc"))
            .and_then(Value::as_str);
        let params_str = obj.get("params").and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Object(_) => Some(v.to_string()),
            _ => None,
        });
        let href = obj
            .get("href")
            .or_else(|| obj.get("oriUrl"))
            .or_else(|| obj.get("url"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let thumb = obj
            .get("thumb")
            .or_else(|| obj.get("thumbUrl"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());

        let is_call = action.is_some_and(|a| {
            matches!(
                a.trim(),
                "recommened.calltime"
                    | "recommened.misscall"
                    | "recommened.calling"
                    | "recommened.receivecall"
                    | "recommended.calltime"
                    | "recommended.misscall"
                    | "recommended.calling"
                    | "recommended.receivecall"
            )
        }) || title.map(str::trim) == Some("sendBubbleMessage");

        if is_call {
            let (call_txt, is_video, dur_opt) = format_sync_v2_call_text(
                &text,
                action,
                params_str.as_deref(),
                description,
                is_outgoing,
            );
            text = call_txt;
            msg_type = "chat.ecall".to_owned();
            raw_meta.insert("call_bubble".into(), json!(true));
            raw_meta.insert("is_video".into(), json!(is_video));
            if let Some(dur) = dur_opt {
                raw_meta.insert("duration".into(), json!(dur));
            }
        } else {
            if let Some(u) = href {
                let transcoded = transcode_zalo_image_url(u);
                raw_meta.insert("link_url".into(), json!(transcoded));
            }
            if let Some(th) = thumb {
                let transcoded = transcode_zalo_image_url(th);
                raw_meta.insert("link_thumb".into(), json!(transcoded));
            }
            if let Some(t) = title.filter(|s| !s.is_empty() && *s != "sendBubbleMessage") {
                let normalized_title = if msg_type_num == 22 {
                    normalize_file_title_with_ext(t, params_str.as_deref())
                } else {
                    t.to_owned()
                };
                raw_meta.insert("link_title".into(), json!(normalized_title));
            }
            if let Some(d) = description.filter(|s| !s.is_empty()) {
                raw_meta.insert("link_desc".into(), json!(d));
            }
            if let Some(dur) = obj.get("duration").filter(|v| !v.is_null()) {
                raw_meta.insert("duration".into(), dur.clone());
            } else if let Some(dur) = parse_json_obj(params_str.as_deref())
                .and_then(|p| p.get("duration").cloned())
                .filter(|v| !v.is_null())
            {
                raw_meta.insert("duration".into(), dur);
            }
            if let Some(quote_obj) = obj.get("quote").and_then(Value::as_object) {
                let valid_qid = |v: &Value| match v {
                    Value::String(s) => {
                        let t = s.trim();
                        (!t.is_empty() && !t.bytes().all(|b| b == b'0')).then(|| t.to_string())
                    }
                    Value::Number(n) if n.as_u64().is_some_and(|x| x > 0) => Some(n.to_string()),
                    _ => None,
                };
                if let Some(qid) = quote_obj
                    .get("globalMsgId")
                    .and_then(valid_qid)
                    .or_else(|| quote_obj.get("cliMsgId").and_then(valid_qid))
                {
                    raw_meta.insert("reply_to_id".into(), json!(qid));
                }
                if let Some(from_d) = quote_obj
                    .get("fromD")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    raw_meta.insert("reply_to_sender".into(), json!(from_d));
                }
                if let Some(qmsg) = quote_obj
                    .get("msg")
                    .and_then(Value::as_str)
                    .and_then(normalize_quote_raw_msg)
                {
                    raw_meta.insert("reply_to_text".into(), json!(qmsg));
                }
            }
            if let Some(card) = extract_oa_rich_card(&msg_type, Some(&Value::Object(obj.clone()))) {
                if let Ok(val) = serde_json::to_value(&card) {
                    raw_meta.insert("oa_card".into(), val);
                }
                if text.is_empty() {
                    if let Some(card_title) = card
                        .title
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| card.description.as_deref().filter(|s| !s.is_empty()))
                    {
                        text = card_title.to_owned();
                    }
                }
            }
        }
    }

    if msg_type != "chat.ecall" {
        match msg_type_num {
            2 | 3 | 4 | 23 | 31 => {
                raw_meta
                    .entry("link_src".to_owned())
                    .or_insert_with(|| json!("Hình ảnh Zalo"));
                if text.is_empty() {
                    text = "[Hình ảnh]".to_owned();
                }
            }
            6 => {
                raw_meta
                    .entry("link_src".to_owned())
                    .or_insert_with(|| json!("Thoại Zalo"));
                if text.is_empty() {
                    text = "[Tin nhắn thoại]".to_owned();
                }
            }
            10 => {
                if text.is_empty() {
                    text = "[Nhãn dán]".to_owned();
                }
            }
            12 => {
                if text.is_empty() {
                    if let Some(u) = raw_meta.get("link_url").and_then(Value::as_str) {
                        text = u.to_owned();
                    } else if let Some(t) = raw_meta.get("link_title").and_then(Value::as_str) {
                        text = t.to_owned();
                    } else {
                        msg_type = "chat.link".to_owned();
                        text = "[Liên kết]".to_owned();
                    }
                }
            }
            15 => {
                if text.is_empty() {
                    text = "[Tin nhắn OA]".to_owned();
                }
            }
            18 => {
                if text.is_empty() {
                    text = "[Vị trí]".to_owned();
                } else if !text.starts_with("[Vị trí]") {
                    text = format!("[Vị trí] {text}");
                }
            }
            19 | 25 => {
                raw_meta
                    .entry("link_src".to_owned())
                    .or_insert_with(|| json!("Video Zalo"));
                if text.is_empty() {
                    text = "[Video]".to_owned();
                }
            }
            22 => {
                raw_meta
                    .entry("link_src".to_owned())
                    .or_insert_with(|| json!("Tập tin Zalo"));
                let fname = raw_meta
                    .get("link_title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(text.as_str());
                text = if fname.is_empty() {
                    "[Tập tin]".to_owned()
                } else if fname.starts_with("[Tập tin]") {
                    fname.to_owned()
                } else {
                    format!("[Tập tin] {fname}")
                };
            }
            26 => {
                if text.is_empty() {
                    text = "[Bình chọn]".to_owned();
                } else if !text.starts_with("[Bình chọn]") && !text.starts_with("[Khảo sát]")
                {
                    text = format!("[Bình chọn] {text}");
                }
            }
            36 => {
                text = "[Tin nhắn đã thu hồi]".to_owned();
            }
            _ => {}
        }
    }

    let raw_json = if raw_meta.is_empty() {
        String::new()
    } else {
        Value::Object(raw_meta).to_string()
    };

    V1NormalizedMessage {
        text,
        msg_type,
        raw_json,
    }
}
