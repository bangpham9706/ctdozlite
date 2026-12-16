//! Chat data: friend/conversation list + last messages, all over REST.
//!
//! Notes: `re-notes/02_chat_data.md`.

use anyhow::Result;
use serde_json::{json, Value};

use crate::session::{obj, Session, COMMON_PARAMS};

/// Single sub-article or list item inside an OA or MiniApp rich card.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OaCardItem {
    #[serde(default)]
    pub is_header: bool,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Action chip or CTA button on an OA, MiniApp, ZInstant, or ECard message.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OaCardButton {
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

/// Structured rich card payload for OA (`chat.list.action`), ZInstant/MiniApp
/// (`chat.webcontent`, `chat.webcontent.v2`), ECard (`chat.ecard`), and banner OA notices.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OaRichCard {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub card_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner_thumb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<OaCardItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buttons: Vec<OaCardButton>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zinstant_html_url: Option<String>,
}

impl OaRichCard {
    /// Returns true when the card has no renderable banner, text, list items, or action buttons.
    pub fn is_empty(&self) -> bool {
        let has_banner = self
            .banner_thumb
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_title = self.title.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_desc = self
            .description
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        !has_banner
            && !has_title
            && !has_desc
            && self.items.is_empty()
            && self.buttons.is_empty()
            && self
                .zinstant_html_url
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
    }

    /// Relative completeness score used to prefer hydrated/richer cards over bare summaries.
    pub fn richness(&self) -> u8 {
        let mut score = 0u8;
        if self
            .banner_thumb
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            score += 4;
        }
        if self.title.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            score += 2;
        }
        if !self.buttons.is_empty() {
            score += 2;
        }
        if !self.items.is_empty() {
            score += 2;
        }
        if self.url.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            score += 1;
        }
        if self
            .description
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            score += 1;
        }
        if self
            .zinstant_html_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            score += 1;
        }
        score
    }

    /// True when the card carries an allowed ZInstant PC HTML URL and lacks banner/buttons/items.
    pub fn needs_zinstant_hydrate(&self) -> bool {
        self.zinstant_html_url
            .as_deref()
            .is_some_and(is_allowed_zinstant_url)
            && self.banner_thumb.is_none()
            && self.items.is_empty()
            && self.buttons.is_empty()
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ChatMessage {
    #[serde(default)]
    pub kind: crate::message_model::MessageKind,
    #[serde(default)]
    pub wire_ref: crate::message_model::WireMessageRef,
    #[serde(default)]
    pub unread_policy: crate::message_model::UnreadPolicy,
    #[serde(default)]
    pub delivery: crate::message_model::DeliveryState,
    pub id: String,
    pub sender: String,
    pub text: String,
    pub time: String,
    pub is_outgoing: bool,
    pub ts: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticker_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticker_cate_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticker_type: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_thumb: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reaction_summaries: Vec<crate::reactions::ReactionSummary>,
    #[serde(default)]
    pub reaction_snapshot: bool,
    #[serde(default)]
    pub reaction_authoritative_snapshot: bool,
    #[serde(skip)]
    pub reaction_snapshot_fresh: bool,
    #[serde(default)]
    pub reaction_snapshot_provenance: crate::reactions::ReactionSnapshotProvenance,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub reaction_versions: std::collections::BTreeMap<String, crate::reactions::ReactionVersion>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_message_id: String,
    #[serde(default)]
    pub is_pinned: bool,
    /// Group-board topic id backing a remote pin (`/api/board/topic/createv2`), needed to unpin.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub board_topic_id: String,
    #[serde(default)]
    pub is_starred: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_desc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_thumb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo_original_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_src: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<crate::location::LocationData>,
    /// Shared contact UID carried by a contact card (`chat.contact`), so a
    /// received card can be forwarded as a native card instead of plain text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_uid: Option<String>,
    /// Rich card payload for OA (`chat.list.action`), ZInstant/MiniApp (`chat.webcontent`), ECard, or banner notices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oa_card: Option<OaRichCard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_source: Option<Value>,
    /// Opaque local attachment reference for restored media, usable only by local media handlers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_media_ref: Option<String>,
    /// Local SQLite identity of a restored row, independent of its UI identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_local_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub resolved_mention_uids: std::collections::BTreeMap<String, String>,
    /// Photo album membership (`group_layout_id`); consecutive photos sharing it render as one grid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_group: Option<MediaGroupLayout>,
    /// Pixel size the sender declared for a photo (`params.width`/`height`). Lets the chat
    /// reserve the final size before the thumbnail loads, so the list does not jump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_size: Option<[u32; 2]>,
    /// Video length in milliseconds, parsed from the incoming `content.params.duration`
    /// or the outgoing ffmpeg/MP4 probe. One shape for both directions; `None` when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_duration_ms: Option<u64>,
    /// Bản dịch hiển thị dưới tin gốc (session-only, không persist).
    #[serde(skip)]
    pub translation: Option<String>,
    /// Tin đã qua sửa (recall + gửi lại). Lịch sử các bản cũ nằm ở SQLite
    /// bảng `message_edits`; RAM chỉ giữ cờ để vẽ nhãn "(đã sửa)".
    #[serde(default)]
    pub edited: bool,
}

/// Return `true` when `text` is a recall, delete, or vanish tombstone placeholder
/// that must never expose structured or parsed location metadata.
pub fn is_location_tombstone_text(text: &str) -> bool {
    matches!(
        text.trim(),
        "[Tin nhắn đã thu hồi]"
            | "[Tin nhắn đã bị xóa]"
            | "[Tin nhắn đã tự xóa]"
            | VANISH_EXPIRED_TEXT
    )
}

impl ChatMessage {
    /// Resolve geographic location metadata from either the structured `location`
    /// field or a conservative fallback parse of `text` / `link_url`.
    ///
    /// Recalled, deleted, and vanished tombstone messages always return `None`.
    pub fn resolved_location(&self) -> Option<crate::location::LocationData> {
        if is_location_tombstone_text(&self.text)
            || (self.is_outgoing && self.text.trim().starts_with("[Đã thu hồi]"))
        {
            return None;
        }
        if let Some(ref loc) = self.location {
            if crate::location::is_valid_coords(loc.lat, loc.lon) {
                return Some(loc.clone());
            }
        }
        crate::location::extract_location_from_text(&self.text).or_else(|| {
            self.link_url
                .as_deref()
                .and_then(crate::location::extract_location_from_text)
        })
    }

    pub(crate) fn storage_message_id(&self) -> &str {
        self.backup_local_id.as_deref().unwrap_or(&self.id)
    }

    pub(crate) fn is_restored(&self) -> bool {
        self.backup_local_id.is_some() || self.id.starts_with("backup:")
    }

    /// Return the message ID used for server actions.
    ///
    /// # Errors
    /// Returns an error when a restored message has no original server ID.
    pub fn action_message_id(&self) -> Result<String> {
        if self.is_restored() {
            return server_message_id(self)
                .ok_or_else(|| anyhow::anyhow!("Thiếu mã gốc của tin nhắn sao lưu"));
        }
        Ok(self.id.clone())
    }

    pub(crate) fn allows_media_restore(&self) -> bool {
        let text = self.text.trim();
        !is_vanished_message(self)
            && !(self.is_outgoing
                && (text == "[Tin nhắn đã thu hồi]" || text.starts_with("[Đã thu hồi]")))
    }

    pub fn merge_message_metadata(&mut self, incoming: &Self) -> bool {
        let allows_media = self.allows_media_restore();
        let previous_mentions = self.resolved_mention_uids.clone();
        self.resolved_mention_uids
            .extend(incoming.resolved_mention_uids.clone());
        let before = (
            self.kind,
            self.wire_ref.clone(),
            self.unread_policy.clone(),
            self.delivery,
            self.history_source.clone(),
            self.location.clone(),
        );
        if allows_media && incoming.kind != crate::message_model::MessageKind::Unknown {
            self.kind = incoming.kind;
        }
        // A system notice's text is built by the parser (e.g. poll votes); a stale label
        // such as "[Hình ảnh]" saved by an older build must not survive the merge.
        let notice_text_changed = allows_media
            && incoming.kind == crate::message_model::MessageKind::System
            && !incoming.text.is_empty()
            && self.text != incoming.text;
        if notice_text_changed {
            self.text = incoming.text.clone();
        }
        if !incoming.wire_ref.fields.is_empty() {
            let mut fields = self.wire_ref.fields.clone();
            fields.extend(incoming.wire_ref.fields.clone());
            self.wire_ref = crate::message_model::WireMessageRef::from_raw(&Value::Object(
                fields.into_iter().collect(),
            ));
            if incoming.unread_policy.params_ext_present {
                self.unread_policy = incoming.unread_policy.clone();
            }
        }
        if incoming.history_source.is_some() {
            self.history_source = incoming.history_source.clone();
        }
        if !is_location_tombstone_text(&self.text) {
            match (&mut self.location, &incoming.location) {
                (None, Some(inc)) => {
                    self.location = Some(inc.clone());
                }
                (Some(cur), Some(inc)) => {
                    if cur.label.is_none() && inc.label.is_some() {
                        cur.label = inc.label.clone();
                    }
                    if cur.address.is_none() && inc.address.is_some() {
                        cur.address = inc.address.clone();
                    }
                    if cur.thumb_url.is_none() && inc.thumb_url.is_some() {
                        cur.thumb_url = inc.thumb_url.clone();
                    }
                    if cur.map_url.is_none() && inc.map_url.is_some() {
                        cur.map_url = inc.map_url.clone();
                    }
                    if inc.is_live {
                        cur.is_live = true;
                    }
                }
                _ => {}
            }
        }
        let gained_media_group =
            allows_media && self.media_group.is_none() && incoming.media_group.is_some();
        if gained_media_group {
            self.media_group = incoming.media_group.clone();
        }
        let cur_oa_richness = self.oa_card.as_ref().map_or(0, OaRichCard::richness);
        let gained_oa_card = allows_media
            && incoming
            .oa_card
            .as_ref()
            .is_some_and(|c| c.richness() > cur_oa_richness);
        if gained_oa_card {
            self.oa_card = incoming.oa_card.clone();
        }
        let gained_media_size = allows_media && self.media_size.is_none() && incoming.media_size.is_some();
        if gained_media_size {
            self.media_size = incoming.media_size;
        }
        let gained_media_duration = allows_media
            && self.media_duration_ms.is_none()
            && incoming.media_duration_ms.is_some();
        if gained_media_duration {
            self.media_duration_ms = incoming.media_duration_ms;
        }
        let gained_contact_uid =
            self.contact_uid.is_none() && incoming.contact_uid.is_some();
        if gained_contact_uid {
            self.contact_uid = incoming.contact_uid.clone();
        }
        self.delivery = self.delivery.merge(incoming.delivery);
        gained_contact_uid
            || gained_media_group
            || notice_text_changed
            || gained_oa_card
            || gained_media_size
            || gained_media_duration
            || previous_mentions != self.resolved_mention_uids
            || before
                != (
                    self.kind,
                    self.wire_ref.clone(),
                    self.unread_policy.clone(),
                    self.delivery,
                    self.history_source.clone(),
                    self.location.clone(),
                )
    }

    /// Returns a renderable `OaRichCard`: either the explicit `oa_card`, or a synthesized
    /// `"banner"` card for cached OA notifications that carry `link_thumb` + `link_title`/`link_desc`
    /// without a `link_url`. Returns `None` for empty cards or legacy call bubbles.
    pub fn effective_oa_card(&self) -> Option<OaRichCard> {
        let mut best: Option<OaRichCard> = self.oa_card.clone().filter(|c| !c.is_empty());
        let needs_wire_upgrade = best.as_ref().is_none_or(|c| {
            c.banner_thumb.is_none()
                && c.zinstant_html_url.is_none()
                && c.items.is_empty()
                && c.buttons.is_empty()
        });
        if needs_wire_upgrade
            && (best.is_some()
                || matches!(
                    self.kind,
                    crate::message_model::MessageKind::WebContent
                        | crate::message_model::MessageKind::Action
                ))
        {
            if let Some(content_val) = self.wire_ref.fields.get("content") {
                let mt = self
                    .wire_ref
                    .original_type
                    .as_ref()
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("chat.webcontent");
                if let Some(extracted) = extract_oa_rich_card(mt, Some(content_val)) {
                    let cur = best.as_ref().map_or(0, OaRichCard::richness);
                    if extracted.richness() > cur {
                        best = Some(extracted);
                    }
                }
            }
        }
        if let Some(card) = best {
            return Some(card);
        }
        if matches!(
            self.kind,
            crate::message_model::MessageKind::Sticker
                | crate::message_model::MessageKind::Photo
                | crate::message_model::MessageKind::Video
                | crate::message_model::MessageKind::Voice
                | crate::message_model::MessageKind::File
                | crate::message_model::MessageKind::Recall
                | crate::message_model::MessageKind::Delete
                | crate::message_model::MessageKind::System
        ) {
            return None;
        }
        if self.link_title.as_deref() == Some("sendBubbleMessage") {
            return None;
        }
        if self.link_url.as_deref().is_some_and(|u| !u.trim().is_empty()) {
            return None;
        }
        let banner_thumb = self
            .link_thumb
            .as_deref()
            .map(str::trim)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .map(str::to_string)?;
        let title = self
            .link_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let description = self
            .link_desc
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if title.is_none() && description.is_none() {
            return None;
        }
        Some(OaRichCard {
            card_type: "banner".to_string(),
            banner_thumb: Some(banner_thumb),
            title,
            description,
            url: None,
            source_label: self
                .link_src
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            items: Vec::new(),
            buttons: Vec::new(),
            zinstant_html_url: None,
        })
    }

    /// Keep aggregate counts and event replay cursors across cache/network merges.
    pub fn merge_reaction_metadata(&mut self, incoming: &Self) -> bool {
        let before_total = crate::reactions::total_count(&self.reaction_summaries);
        let changed = self.merge_reaction_metadata_inner(incoming);
        crate::reactions::trace_count_change(
            &format!(
                "merge_reaction_metadata incoming_total={} incoming_snapshot={} incoming_authoritative={} incoming_versions={}",
                crate::reactions::total_count(&incoming.reaction_summaries),
                incoming.reaction_snapshot,
                incoming.reaction_authoritative_snapshot,
                incoming.reaction_versions.len()
            ),
            &self.id,
            before_total,
            crate::reactions::total_count(&self.reaction_summaries),
        );
        changed
    }

    fn merge_reaction_metadata_inner(&mut self, incoming: &Self) -> bool {
        let model_changed = self.merge_message_metadata(incoming);
        let previous_provenance = self.reaction_snapshot_provenance.clone();
        let before = (
            self.reaction_summaries.clone(),
            self.reactions.clone(),
            self.client_message_id.clone(),
            self.reaction_snapshot,
            self.reaction_authoritative_snapshot,
            self.reaction_versions.clone(),
        );
        if self.client_message_id.is_empty() {
            self.client_message_id = incoming.client_message_id.clone();
        }
        let accept_snapshot = incoming.reaction_authoritative_snapshot
            && (incoming.reaction_snapshot_fresh || !self.reaction_authoritative_snapshot)
            && self.reaction_snapshot_provenance.accepts_snapshot(
                &incoming.reaction_snapshot_provenance,
                &self.reaction_versions,
                incoming.reaction_snapshot_fresh,
            );

        if accept_snapshot {
            self.reaction_snapshot_provenance = incoming.reaction_snapshot_provenance.clone();
            self.reaction_summaries = incoming.reaction_summaries.clone();
            self.reaction_authoritative_snapshot = true;
            self.reaction_snapshot = true;
            for (user, version) in &mut self.reaction_versions {
                version.covered_events.append(&mut version.events);
                version.baseline = incoming
                    .reaction_summaries
                    .iter()
                    .filter_map(|s| Some((s.r_type?, *s.reactor_counts.get(user)?)))
                    .collect();
                version.ledger_initialized = true;
                version.snapshot_baseline = true;
            }
            for (user, incoming_version) in &incoming.reaction_versions {
                let covered = self
                    .reaction_versions
                    .get(user)
                    .map(|v| v.covered_events.clone())
                    .unwrap_or_default();
                let mut version = incoming_version.clone();
                version.covered_events.extend(covered);
                if incoming.reaction_snapshot_fresh {
                    version.covered_events.append(&mut version.events);
                    version.baseline = incoming
                        .reaction_summaries
                        .iter()
                        .filter_map(|s| Some((s.r_type?, *s.reactor_counts.get(user)?)))
                        .collect();
                    version.ledger_initialized = true;
                    version.snapshot_baseline = true;
                }
                self.reaction_versions.insert(user.clone(), version);
            }
        }
        if !self.reaction_authoritative_snapshot
            && !incoming.reaction_authoritative_snapshot
            && (incoming.reaction_snapshot || !incoming.reaction_summaries.is_empty())
            && self.reaction_versions.is_empty()
        {
            self.reaction_summaries = incoming.reaction_summaries.clone();
            self.reactions = crate::reactions::legacy_emojis(&self.reaction_summaries);
            self.reaction_snapshot = incoming.reaction_snapshot;
        }
        if !self.reaction_authoritative_snapshot
            && !incoming.reaction_authoritative_snapshot
            && !self.reaction_versions.is_empty()
            && (incoming.reaction_snapshot || !incoming.reaction_summaries.is_empty())
        {
            crate::reactions::merge_untracked_snapshot(
                &mut self.reaction_summaries,
                &incoming.reaction_summaries,
                &self.reaction_versions,
                incoming.reaction_snapshot && incoming.reaction_versions.is_empty(),
            );
        }
        for (user, version) in &incoming.reaction_versions {
            if accept_snapshot {
                continue;
            }
            if !self.reaction_versions.contains_key(user) {
                if self.reaction_authoritative_snapshot {
                    for event in &version.events {
                        if event.r_type >= -1 {
                            self.apply_reaction(event);
                        }
                    }
                    continue;
                }
                self.reaction_versions.insert(user.clone(), version.clone());
                if version.ledger_initialized {
                    version.rebuild(&mut self.reaction_summaries, user);
                }
            } else {
                for event in &version.events {
                    if event.r_type >= -1 {
                        self.apply_reaction(event);
                    }
                }
            }
        }
        if !self.reaction_summaries.is_empty()
            || incoming.reaction_snapshot
            || !incoming.reaction_versions.is_empty()
        {
            self.reactions = crate::reactions::legacy_emojis(&self.reaction_summaries);
        } else if self.reactions.is_empty()
            && self.reaction_versions.is_empty()
            && !self.reaction_snapshot
        {
            self.reactions = incoming.reactions.clone();
        }
        model_changed
            || previous_provenance != self.reaction_snapshot_provenance
            || before
                != (
                    self.reaction_summaries.clone(),
                    self.reactions.clone(),
                    self.client_message_id.clone(),
                    self.reaction_snapshot,
                    self.reaction_authoritative_snapshot,
                    self.reaction_versions.clone(),
                )
    }

    pub fn apply_reaction(&mut self, event: &crate::reactions::ReactionEvent) -> bool {
        let before_total = crate::reactions::total_count(&self.reaction_summaries);
        let changed = self.apply_reaction_inner(event);
        crate::reactions::trace_count_change(
            &format!(
                "apply_reaction event={} sender={}",
                event.event_id, event.sender_id
            ),
            &self.id,
            before_total,
            crate::reactions::total_count(&self.reaction_summaries),
        );
        changed
    }

    fn apply_reaction_inner(&mut self, event: &crate::reactions::ReactionEvent) -> bool {
        if event.sender_id.is_empty() || event.r_type < -1 {
            return false;
        }
        if self.reaction_summaries.is_empty() && !self.reactions.is_empty() {
            self.reaction_summaries =
                crate::reactions::parse_reactions(&json!({"reactions":self.reactions}));
        }
        let changed = self
            .reaction_versions
            .entry(event.sender_id.clone())
            .or_default()
            .record(
                &mut self.reaction_summaries,
                event,
                self.reaction_authoritative_snapshot,
            );
        self.reactions = crate::reactions::legacy_emojis(&self.reaction_summaries);
        self.reaction_snapshot = true;
        changed
    }

    /// Repair cached media metadata without changing captions or signed URL bytes.
    pub fn hydrate_media_metadata(&mut self) -> bool {
        if self.text == "[Tin nhắn đã thu hồi]" {
            return false;
        }
        let before = (
            self.link_url.clone(),
            self.link_thumb.clone(),
            self.link_src.clone(),
        );
        let source_kind = self.history_source.as_ref().and_then(|source| {
            let kind = source
                .get("msgType")
                .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()));
            match kind {
                Some(2) | Some(11) => Some("Hình ảnh Zalo"),
                Some(3) => Some("Thoại Zalo"),
                Some(4) | Some(13) => Some("Sticker Zalo"),
                Some(18) => Some("Video Zalo"),
                Some(19) => Some("Tập tin Zalo"),
                _ => None,
            }
        });
        if let Some(source) = &self.history_source {
            if let Some(attachment) = source
                .get("meta")
                .and_then(|m| m.get("attachsList"))
                .and_then(Value::as_array)
                .and_then(|a| a.first())
            {
                let (url, _, _, thumb, _) = extract_link_info(attachment);
                if self.link_url.is_none() {
                    self.link_url = url;
                }
                if self.link_thumb.is_none() {
                    self.link_thumb = thumb;
                }
            }
        }
        let label_kind = match self.text.trim() {
            "[Photo]" | "[Hình ảnh]" => Some("Hình ảnh Zalo"),
            "[Video]" => Some("Video Zalo"),
            _ => None,
        };
        if let Some(kind) = source_kind.or(label_kind) {
            self.link_src = Some(kind.into());
            if kind == "Hình ảnh Zalo" && self.link_thumb.is_none() {
                self.link_thumb = self.link_url.clone();
            }
        }
        before
            != (
                self.link_url.clone(),
                self.link_thumb.clone(),
                self.link_src.clone(),
            )
    }

    /// Compute the static PNG URL for a Zalo sticker (`compact-app-pc.b7bec208c4c8f73e09f8.js:7739583` & `18589292`).
    pub fn sticker_image_url(&self) -> Option<String> {
        let sid = self.sticker_id?;
        if sid == 0 {
            return None;
        }
        if self.sticker_cate_id == Some(0) && (1..=30).contains(&sid) {
            Some(format!(
                "https://stc-chat.zdn.vn/images/stickers/default/thumb/{sid}.png"
            ))
        } else {
            Some(format!(
                "https://api.zaloapp.com/api/emoticon/sticker/webpc?eid={sid}&size=130"
            ))
        }
    }

    pub fn sticker_cache_key(&self) -> Option<String> {
        let sid = self.sticker_id?;
        if sid == 0 {
            return None;
        }
        let cid = self.sticker_cate_id.unwrap_or(0);
        Some(format!("stk_{cid}_{sid}"))
    }
}

/// Sửa tin đã gửi: Zalo không có endpoint edit-in-place nên ctdozlite
/// recall tin cũ + gửi tin mới. Hạn chế PHẢI nói rõ với user: phía bên kia
/// thấy "tin bị thu hồi" + một tin mới, không phải edit liền mạch như Telegram.
/// Giới hạn 15 phút kể từ `msg.ts` (ms) — giống Zalo Web thu hồi có giới hạn thời gian.
pub const EDIT_WINDOW_SECS: i64 = 15 * 60;

/// `true` khi tin của mình, là text thuần (không sticker/link/file/quote),
/// chưa thu hồi, và còn trong 15 phút.
pub fn can_edit_message(msg: &ChatMessage, now_ms: i64) -> bool {
    if !msg.is_outgoing {
        return false;
    }
    if msg.sticker_id.is_some() {
        return false;
    }
    if msg.link_url.as_deref().is_some_and(|u| !u.is_empty()) {
        return false;
    }
    if msg.reply_to_id.is_some() {
        return false;
    }
    let text = msg.text.trim();
    if text.is_empty()
        || text == "[Tin nhắn đã thu hồi]"
        || text.starts_with("[Đã thu hồi]")
        || text == VANISH_EXPIRED_TEXT
    {
        return false;
    }
    if msg.ts <= 0 {
        return false;
    }
    let age_ms = now_ms.saturating_sub(msg.ts);
    age_ms >= 0 && age_ms <= EDIT_WINDOW_SECS * 1000
}

/// Assumed recall window for the UI gate only (24 hours, in seconds).
///
/// ASSUMED, not verified protocol fact. In-tree copy disagrees about the
/// limit: the [`EDIT_WINDOW_SECS`] note above likens recall to a 15-minute
/// window, the recall menu entry used to accept any outgoing message
/// regardless of age, and Zalo's own help text is quoted as both 1 hour and
/// 24 hours. The server stays the ultimate gate: a rejected recall is
/// explained in Vietnamese, a too-long UI gate only costs one rejected
/// request, while a too-short one would hide recalls the server accepts.
pub const RECALL_WINDOW_SECS: i64 = 24 * 60 * 60;

/// `true` when recalling `msg` for everyone may be offered in the UI.
///
/// Mirrors [`can_edit_message`]'s outgoing, not-already-recalled, positive
/// timestamp and age-window guards, but not its text-only restrictions:
/// stickers, links, quotes and files are recallable and the existing menu
/// already offered them.
pub fn can_recall_message(msg: &ChatMessage, now_ms: i64) -> bool {
    if !msg.is_outgoing {
        return false;
    }
    let text = msg.text.trim();
    if text == "[Tin nhắn đã thu hồi]"
        || text.starts_with("[Đã thu hồi]")
        || text == VANISH_EXPIRED_TEXT
    {
        return false;
    }
    if msg.ts <= 0 {
        return false;
    }
    let age_ms = now_ms.saturating_sub(msg.ts);
    (0..=RECALL_WINDOW_SECS * 1000).contains(&age_ms)
}


/// Tin nhắn tự xoá (disappearing messages) — client-side local-only.
// Tham chiếu hành vi Zalo PC (`MSG_VANISH`, TTL picker, `expireOn` cột TTLItem):
// - Chế độ theo hội thoại: bật/tắt + 1 thời gian chung cho mọi tin trong thread.
// - Durations theo config server `chat_privacy_ttl_durations` của Zalo PC:
//   `[36e5, 864e5, 7*864e5, 14*864e5]` = 1 giờ / 1 ngày / 7 ngày / 14 ngày.
// - Zalo thật: server giữ `ttl`/`expireOn` nên phía bên kia vẫn thấy tin hết hạn
//   (khi server xoá). ctdozlite KHÔNG tìm thấy endpoint/cmd nào để gửi TTL lên
//   server trong bundle PC nên chỉ tự ẩn phía mình, phía bên kia vẫn thấy tin.
// Thời điểm bắt đầu (`started_at_sec`, epoch giây) là lúc bật chế độ; mọi tin có
// `ts` (ms, chuẩn hoá về ms) >= `started_at_sec * 1000` đều chịu chế độ tự xoá và
/// hết hạn sau `duration_sec`. Tin cũ hơn lúc bật không bị ảnh hưởng.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct VanishSetting {
    /// Thời gian tự xoá chung của thread, tính bằng giây. `0` = tắt.
    pub duration_sec: i64,
    /// Epoch giây lúc bật chế độ (mốc tính tin nào chịu tự xoá).
    pub started_at_sec: i64,
}

/// Các mốc thời gian Zalo cho phép, theo `chat_privacy_ttl_durations` trong bundle PC.
pub const VANISH_DURATIONS: [(i64, &str); 4] = [
    (3600, "1 giờ"),
    (86_400, "1 ngày"),
    (604_800, "7 ngày"),
    (1_209_600, "14 ngày"),
];

/// Text thay thế khi tin hết hạn — khớp `STR_VANISH_MSG` của Zalo PC.
pub const VANISH_EXPIRED_TEXT: &str = "[Tin nhắn đã biến mất]";

impl VanishSetting {
    pub fn enabled(&self) -> bool {
        self.duration_sec > 0
    }

    /// Tin có timestamp `msg_ts_ms` (đã chuẩn hoá ms) có chịu chế độ tự xoá không.
    pub fn covers(&self, msg_ts_ms: i64) -> bool {
        self.enabled() && msg_ts_ms >= self.started_at_sec.saturating_mul(1000)
    }

    /// Epoch ms lúc tin `msg_ts_ms` hết hạn. `None` khi tắt hoặc tin ngoài chế độ.
    pub fn expire_at_ms(&self, msg_ts_ms: i64) -> Option<i64> {
        if !self.covers(msg_ts_ms) {
            return None;
        }
        Some(msg_ts_ms.saturating_add(self.duration_sec.saturating_mul(1000)))
    }

    /// Số ms còn lại tới khi tin hết hạn tại `now_ms`. `None` khi đã hết hạn / ngoài chế độ.
    pub fn remaining_ms(&self, msg_ts_ms: i64, now_ms: i64) -> Option<i64> {
        self.expire_at_ms(msg_ts_ms)
            .map(|exp| exp.saturating_sub(now_ms))
            .filter(|&r| r > 0)
    }

    /// Tin đã hết hạn tại `now_ms` chưa.
    pub fn is_expired(&self, msg_ts_ms: i64, now_ms: i64) -> bool {
        match self.expire_at_ms(msg_ts_ms) {
            Some(exp) => now_ms >= exp,
            None => false,
        }
    }
}

/// Đọc cấu hình vanish của thread. `None` = tắt.
pub fn vanish_of(thread: &Thread) -> Option<&VanishSetting> {
    thread.vanish.as_ref().filter(|v| v.enabled())
}

/// Đặt chế độ tự xoá cho thread. `duration_sec <= 0` = tắt.
/// Trả về `true` khi cấu hình thực sự đổi.
pub fn set_thread_vanish(thread: &mut Thread, duration_sec: i64, now_sec: i64) -> bool {
    if duration_sec <= 0 {
        let changed = thread.vanish.as_ref().is_some_and(|v| v.enabled());
        thread.vanish = None;
        return changed;
    }
    let changed = thread
        .vanish
        .as_ref()
        .map(|v| (v.duration_sec, v.started_at_sec))
        != Some((duration_sec, now_sec));
    thread.vanish = Some(VanishSetting {
        duration_sec,
        started_at_sec: now_sec,
    });
    changed
}

/// Tin có đang hiển thị dưới dạng đã biến mất không.
pub fn is_vanished_message(msg: &ChatMessage) -> bool {
    msg.text.trim() == VANISH_EXPIRED_TEXT
}

/// Lật tin sang trạng thái đã biến mất: text thành `[Tin nhắn đã biến mất]`,
/// vô hiệu media/link (xoá thumb/url/desc/sticker) để không mở lại được.
/// Giữ `id`/`ts`/`sender` để merge/dedup/history không vỡ.
pub fn apply_vanish_expiry(msg: &mut ChatMessage) -> bool {
    if is_vanished_message(msg) {
        msg.location = None;
        return false;
    }
    msg.text = VANISH_EXPIRED_TEXT.to_string();
    msg.kind = crate::message_model::MessageKind::Text;
    msg.translation = None;
    msg.link_url = None;
    msg.link_title = None;
    msg.link_desc = None;
    msg.link_thumb = None;
    msg.photo_original_url = None;
    msg.backup_media_ref = None;
    msg.link_src = None;
    msg.sticker_id = None;
    msg.sticker_cate_id = None;
    msg.sticker_type = None;
    msg.oa_card = None;
    msg.media_group = None;
    msg.media_size = None;
    msg.location = None;
    true
}

/// Quét 1 thread, lật mọi tin đã hết hạn tại `now_ms`.
/// Trả về id các tin vừa lật (để persist + báo GUI).
pub fn sweep_thread_vanish(thread: &mut Thread, now_ms: i64) -> Vec<String> {
    let Some(v) = vanish_of(thread) else {
        return Vec::new();
    };
    let duration_ms = v.duration_sec.saturating_mul(1000);
    let start_ms = v.started_at_sec.saturating_mul(1000);
    let mut expired = Vec::new();
    for m in thread.messages.iter_mut() {
        if is_vanished_message(m) {
            continue;
        }
        let ts = crate::clock::normalize_ts_ms(m.ts);
        if ts < start_ms {
            continue;
        }
        if now_ms.saturating_sub(ts) >= duration_ms {
            apply_vanish_expiry(m);
            expired.push(m.id.clone());
        }
    }
    expired
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Thread {
    #[serde(default)]
    pub presentation: SidebarPresentation,
    pub id: String,
    pub name: String,
    pub preview: String,
    pub time: String,
    pub avatar: Option<String>,
    pub is_group: bool,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub unread: crate::unread::UnreadState,
    /// Chế độ tin nhắn tự xoá của thread (`None` = tắt). Persist SQLite + cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vanish: Option<VanishSetting>,
}

/// Durable sidebar metadata, including metadata-only startup snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SidebarPresentation {
    /// Whether the current user is restricted from posting in this group.
    pub posting_restricted: Option<bool>,
    pub members: Vec<SidebarMember>,
    /// Server totalMember only; never inferred from message senders or avatar samples.
    pub member_count: Option<u64>,
    pub last_message_ts: i64,
    pub last_message_id: String,
    pub last_sender: String,
    pub last_sender_id: String,
    pub last_outgoing: bool,
    pub pinned: bool,
    pub muted: bool,
    pub hidden: bool,
    pub contact_name: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_oa: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_friend: Option<bool>,
}

/// One row of a group/chat member list.
///
/// `name` is the display name resolved by existing parsers (`displayName` ->
/// `zaloName` -> `name`). No nickname payload key is observed in any existing
/// parser, so there is no nickname field and the UI falls back to the display
/// name.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SidebarMember {
    pub id: String,
    pub name: String,
    pub avatar: Option<String>,
    #[serde(default)]
    pub role: String,
}

/// Server-reported group member total (`totalMember`), accepting a number or a
/// numeric string. This is the only source allowed for member counts; a loaded
/// member page or `members.len()` is never a substitute.
fn server_total_members(info: &Value) -> Option<u64> {
    info.get("totalMember")
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarFontStyle {
    Regular,
    Semibold,
}

/// Apply `newest` to `presentation` exactly as [`Thread::refresh_sidebar_presentation`] does.
///
/// Kept free-standing so summary-only thread copies (which hold no messages) can still
/// refresh their presentation from the newest message of the source thread by reference.
fn refresh_sidebar_presentation_from(
    presentation: &mut SidebarPresentation,
    newest: Option<&ChatMessage>,
) {
    if let Some(message) = newest {
        let ts = crate::clock::normalize_ts_ms(message.ts);
        if ts >= crate::clock::normalize_ts_ms(presentation.last_message_ts) {
            let sender_id = sidebar_sender_id(message)
                .or_else(|| {
                    (message.id == presentation.last_message_id
                        && ts == crate::clock::normalize_ts_ms(presentation.last_message_ts))
                    .then(|| presentation.last_sender_id.clone())
                })
                .unwrap_or_default();
            let keep_resolved = message.id == presentation.last_message_id
                && ts == crate::clock::normalize_ts_ms(presentation.last_message_ts)
                && sender_id == presentation.last_sender_id
                && !presentation.last_sender.is_empty()
                && !presentation
                    .last_sender
                    .bytes()
                    .all(|b| b.is_ascii_digit())
                && message.sender.bytes().all(|b| b.is_ascii_digit());
            presentation.last_message_ts = message.ts;
            presentation.last_message_id = message.id.clone();
            if !keep_resolved {
                presentation.last_sender = message.sender.clone();
            }
            presentation.last_sender_id = sender_id;
            presentation.last_outgoing = message.is_outgoing;
        }
    }
}

impl Thread {
    pub fn sidebar_font_style(&self) -> SidebarFontStyle {
        if self.unread.has_badge() {
            SidebarFontStyle::Semibold
        } else {
            SidebarFontStyle::Regular
        }
    }

    pub fn refresh_sidebar_presentation(&mut self) {
        let newest = self
            .messages
            .iter()
            .max_by_key(|m| crate::clock::normalize_ts_ms(m.ts));
        refresh_sidebar_presentation_from(&mut self.presentation, newest);
    }

    pub fn sidebar_preview(&self) -> String {
        let latest = self
            .messages
            .iter()
            .max_by_key(|m| crate::clock::normalize_ts_ms(m.ts))
            .filter(|m| {
                crate::clock::normalize_ts_ms(m.ts)
                    > crate::clock::normalize_ts_ms(self.presentation.last_message_ts)
                    || self.presentation.last_sender.is_empty()
            });
        let (sender, outgoing) = latest
            .map(|m| (m.sender.as_str(), m.is_outgoing))
            .unwrap_or((
                &self.presentation.last_sender,
                self.presentation.last_outgoing,
            ));
        let sender = self
            .presentation
            .members
            .iter()
            .find(|member| member.id == sender && !member.name.trim().is_empty())
            .map(|member| member.name.as_str())
            .unwrap_or(sender);
        let text = self.preview.replace('\n', " ");
        if text.is_empty() {
            return text;
        }
        if outgoing {
            if text.starts_with("Bạn: ") {
                text
            } else {
                format!("Bạn: {text}")
            }
        } else if self.is_group
            && !sender.trim().is_empty()
            && !sender.trim().chars().all(|c| c.is_ascii_digit())
        {
            let prefix = format!("{}: ", sender.trim());
            if text.starts_with(&prefix) {
                text
            } else {
                format!("{prefix}{text}")
            }
        } else {
            text
        }
    }

    pub fn sidebar_activity_ts(&self) -> i64 {
        self.messages
            .iter()
            .map(|m| crate::clock::normalize_ts_ms(m.ts))
            .chain(std::iter::once(crate::clock::normalize_ts_ms(
                self.presentation.last_message_ts,
            )))
            .max()
            .unwrap_or(0)
    }

    pub fn sidebar_timestamp(&self, now_ms: i64) -> String {
        let ts = self.sidebar_activity_ts();
        if ts > 0 {
            crate::clock::sidebar_time_at(ts, now_ms)
        } else {
            self.time.clone()
        }
    }

    /// Parse only group roster metadata observed in the original getmg-v2 consumer.
    pub fn apply_group_sidebar_metadata(&mut self, info: &Value) {
        if let Some(count) = server_total_members(info) {
            self.presentation.member_count = Some(count);
        }
        let mut ids = Vec::new();
        if let Some(list) = info.get("memVerList").and_then(Value::as_array) {
            for item in list.iter().filter_map(Value::as_str) {
                let id = item.split('_').next().unwrap_or_default();
                if !id.is_empty() && !ids.iter().any(|s| s == id) {
                    ids.push(id.to_owned());
                }
            }
        } else if let Some(map) = info.get("memberVerMap").and_then(Value::as_object) {
            ids.extend(map.keys().cloned());
        }
        let mut leaders = Vec::new();
        if let Some(creator) = pick_str(info, &["creatorId"]) {
            leaders.push(creator);
        }
        if let Some(admins) = info.get("adminIds").and_then(Value::as_array) {
            leaders.extend(admins.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        let mut ordered = Vec::new();
        for id in leaders.into_iter().chain(ids.iter().cloned()) {
            if ids.contains(&id) && !ordered.contains(&id) {
                ordered.push(id);
            }
        }
        ids = ordered;
        let top = info.get("topMember").and_then(Value::as_array);
        if let Some(top) = top {
            for profile in top {
                if let Some(id) = pick_str(profile, &["id", "userId", "uid"]) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        if !ids.is_empty() {
            let previous = std::mem::take(&mut self.presentation.members);
            self.presentation.members =
                ids.into_iter()
                    .map(|id| {
                        let profile = top.and_then(|list| {
                            list.iter().find(|p| {
                                pick_str(p, &["id", "userId", "uid"]).as_ref() == Some(&id)
                            })
                        });
                        let mut member = previous.iter().find(|m| m.id == id).cloned().unwrap_or(
                            SidebarMember {
                                id,
                                ..Default::default()
                            },
                        );
                        if let Some(profile) = profile {
                            if let Some(name) =
                                pick_str(profile, &["displayName", "zaloName", "name"])
                            {
                                member.name = name;
                            }
                            if let Some(avatar) = pick_str(profile, &["avatar", "avt"]) {
                                member.avatar = Some(avatar);
                            }
                        }
                        member
                    })
                    .collect();
        }
    }
}

pub fn sidebar_sender_id(message: &ChatMessage) -> Option<String> {
    let raw = message.wire_ref.sender.as_ref().or_else(|| {
        message
            .history_source
            .as_ref()
            .and_then(|v| v.get("senderId"))
    })?;
    let id = match raw {
        Value::String(v) => v.clone(),
        Value::Number(v) if v.is_u64() => v.to_string(),
        _ => return None,
    };
    (!id.is_empty() && id != "0" && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

/// Return `true` if a thread name is empty or a generic placeholder (`"Người dùng ..."`, `"Nhóm ..."`, `"Hội thoại ..."`).
pub fn is_generic_thread_name(name: &str) -> bool {
    let t = name.trim();
    t.is_empty()
        || t.starts_with("Người dùng ")
        || t.starts_with("Nhóm ")
        || t.starts_with("Hội thoại ")
        || t.chars().all(|c| c.is_ascii_digit())
}

/// Return `true` if `name` is empty or a generated placeholder for `thread_id`
/// (`"Người dùng {id}"`, `"Nhóm {id}"`, `"Hội thoại {id}"`, or bare `{id}`), while preserving genuine
/// contact/group aliases like `"123"` or `"Nhóm học"` (#126).
pub fn is_placeholder_thread_name(name: &str, thread_id: &str) -> bool {
    let t = name.trim();
    if t.is_empty() {
        return true;
    }
    let tid = thread_id.trim();
    let clean_tid = tid
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G');
    if !tid.is_empty() && (t == tid || (!clean_tid.is_empty() && t == clean_tid)) {
        return true;
    }
    for prefix in ["Người dùng ", "Nhóm "] {
        if let Some(rest) = t.strip_prefix(prefix).map(str::trim) {
            return rest.is_empty()
                || (!tid.is_empty() && (rest == tid || rest == clean_tid))
                || rest.chars().all(|c| c.is_ascii_digit());
        }
    }
    if let Some(rest) = t.strip_prefix("Hội thoại ").map(str::trim) {
        let looks_like_id_code = (6..=20).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
        return rest.is_empty()
            || rest.chars().all(|c| c.is_ascii_digit())
            || looks_like_id_code
            || (!tid.is_empty()
                && (tid.eq_ignore_ascii_case(rest)
                    || tid
                        .to_ascii_lowercase()
                        .starts_with(&rest.to_ascii_lowercase())
                    || clean_tid
                        .to_ascii_lowercase()
                        .starts_with(&rest.to_ascii_lowercase())));
    }
    false
}

/// Extract the stable avatar filename (e.g. `"00000000000000000000000000000001.jpg"`) from a Zalo CDN URL.
pub fn avatar_file_key(avatar: Option<&str>) -> Option<String> {
    let url = avatar?.trim();
    if url.is_empty() {
        return None;
    }
    let path = url.split('?').next()?;
    let fname = path.rsplit('/').next()?.trim();
    if fname.len() >= 12
        && (fname.ends_with(".jpg") || fname.ends_with(".png") || fname.ends_with(".webp"))
    {
        Some(fname.to_ascii_lowercase())
    } else {
        None
    }
}

/// Extract the `?time=...` expiry timestamp from a Zalo avatar URL so newer session avatars win.
pub fn avatar_url_time(avatar: Option<&str>) -> i64 {
    let Some(url) = avatar else {
        return 0;
    };
    let mut max_ts = 0i64;
    for seg in url.split(';') {
        let Some(query) = seg.split('?').nth(1) else {
            continue;
        };
        for pair in query.split('&') {
            if let Some(val) = pair.strip_prefix("time=") {
                let digits: String = val.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(ts) = digits.parse::<i64>() {
                    if ts > max_ts {
                        max_ts = ts;
                    }
                }
            }
        }
    }
    max_ts
}

/// `true` when `incoming` names the same avatar file as `cached` but carries a newer
/// `?time=` query token, so pixels cached under that shared file key may be stale.
pub fn avatar_url_is_fresher(cached: Option<&str>, incoming: Option<&str>) -> bool {
    let Some(inc) = incoming.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(cur) = cached.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    normalize_avatar_signature(cur) == normalize_avatar_signature(inc)
        && avatar_url_time(Some(inc)) > avatar_url_time(Some(cur))
}

/// Count how many real `http(s)://` image URLs (excluding `/default`) an avatar string contains.
pub fn avatar_http_url_count(avatar: Option<&str>) -> usize {
    let Some(raw) = avatar.map(str::trim).filter(|s| !s.is_empty()) else {
        return 0;
    };
    if let Some(rest) = raw.strip_prefix("multi:") {
        rest.split(';')
            .filter_map(|seg| seg.split_once('|').map(|(_, u)| u.trim()))
            .filter(|u| {
                (u.starts_with("http://") || u.starts_with("https://")) && !u.ends_with("/default")
            })
            .count()
    } else if (raw.starts_with("http://") || raw.starts_with("https://"))
        && !raw.ends_with("/default")
    {
        1
    } else {
        0
    }
}

/// Normalize an avatar string by extracting stable image filenames (`avatar_file_key`) so `s120`
/// vs `s160` CDN subdomains and rotating `?key=...&time=...` tokens compare equal.
fn normalize_avatar_signature(avatar: &str) -> String {
    let raw = avatar.trim();
    if let Some(rest) = raw.strip_prefix("multi:") {
        let mut out = String::from("multi:");
        for (idx, seg) in rest.split(';').enumerate() {
            if idx > 0 {
                out.push(';');
            }
            if let Some((name, url)) = seg.split_once('|') {
                let u_trim = url.trim();
                let file_key = avatar_file_key(Some(u_trim))
                    .unwrap_or_else(|| u_trim.split('?').next().unwrap_or("").to_string());
                out.push_str(name.trim());
                out.push('|');
                out.push_str(&file_key);
            } else {
                out.push_str(seg.trim());
            }
        }
        out
    } else {
        avatar_file_key(Some(raw))
            .unwrap_or_else(|| raw.split('?').next().unwrap_or(raw).to_string())
    }
}

/// Decide whether `incoming` should replace `current` avatar without downgrading a rich
/// `multi:` composite avatar (with member photo URLs) or flipping between `s120` and `s160` URLs.
pub fn should_replace_avatar(current: Option<&str>, incoming: Option<&str>) -> bool {
    let Some(inc) = incoming.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(cur) = current.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let cur_urls = avatar_http_url_count(Some(cur));
    let inc_urls = avatar_http_url_count(Some(inc));
    if inc_urls < cur_urls {
        return false;
    }
    if inc_urls > cur_urls {
        return true;
    }
    if cur.starts_with("multi:") && inc.starts_with("multi:") && cur_urls > 0 {
        return false;
    }
    if normalize_avatar_signature(cur) == normalize_avatar_signature(inc) {
        return avatar_url_is_fresher(Some(cur), Some(inc));
    }
    avatar_url_time(Some(inc)) > avatar_url_time(Some(cur))
}

/// Return `true` if two `Thread` entries represent the same underlying contact or group,
/// even if Zalo issued a new session-scoped `userId` after a QR re-login.
///
/// Two threads with distinct non-empty IDs are NEVER treated as the same contact solely
/// because their display names match (#63 — multiple Zalo contacts/groups frequently share
/// the same display name). Across different IDs, only the singleton "Cloud của tôi" thread
/// or contacts sharing the same non-default CDN avatar hash (`avatar_file_key`) and name match.
pub fn threads_represent_same_contact(a: &Thread, b: &Thread) -> bool {
    if !a.id.is_empty() && a.id == b.id {
        return true;
    }
    if a.is_group != b.is_group {
        return false;
    }
    if a.is_group {
        let ca = canonical_group_id(&a.id);
        let cb = canonical_group_id(&b.id);
        if !ca.is_empty() && ca == cb {
            return true;
        }
    }
    if !a.is_group && a.name.contains("Cloud của tôi") && b.name.contains("Cloud của tôi") {
        return true;
    }
    if let (Some(ka), Some(kb)) = (
        avatar_file_key(a.avatar.as_deref()),
        avatar_file_key(b.avatar.as_deref()),
    ) {
        if !ka.contains("default") && ka == kb {
            return is_generic_thread_name(&a.name)
                || is_generic_thread_name(&b.name)
                || a.name.trim() == b.name.trim();
        }
        return false;
    }
    false
}

fn wire_identity(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) if !value.trim().is_empty() && value != "0" => Some(value.clone()),
        Value::Number(value) => value.as_u64().filter(|id| *id > 0).map(|id| id.to_string()),
        _ => None,
    }
}

fn wire_sender(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        Value::Number(value) => value.as_u64().map(|id| id.to_string()),
        _ => None,
    }
}

fn server_message_id(message: &ChatMessage) -> Option<String> {
    let wire_server = wire_identity(message.wire_ref.server_id.as_ref());
    let client_id = client_message_id(message);
    if message.id.starts_with("out_")
        || message.id.starts_with("local_")
        || message.is_restored()
        || message.id.is_empty()
        || client_id.as_deref() == Some(message.id.as_str())
    {
        wire_server
    } else {
        wire_identity(Some(&Value::String(message.id.clone())))
    }
}

fn client_message_id(message: &ChatMessage) -> Option<String> {
    let wire = wire_identity(message.wire_ref.client_id.as_ref());
    if message.client_message_id.trim().is_empty() || message.client_message_id == "0" {
        wire
    } else if wire
        .as_ref()
        .is_some_and(|id| id != &message.client_message_id)
    {
        None
    } else {
        Some(message.client_message_id.clone())
    }
}

#[derive(Default)]
struct MessageIdentityIndex {
    rows: std::collections::HashMap<(u8, String), std::collections::HashSet<usize>>,
}

impl MessageIdentityIndex {
    fn keys(message: &ChatMessage) -> Vec<(u8, String)> {
        let mut keys = Vec::with_capacity(3);
        if let Some(id) = server_message_id(message) {
            keys.push((0, id));
        } else if message.id.starts_with("out_") {
            keys.push((1, message.id.clone()));
        }
        if !message.id.starts_with("out_") {
            if let Some(id) = wire_identity(Some(&Value::String(message.id.clone()))) {
                // Old caches only retain this ID; it may have come from cliMsgId.
                keys.push((3, id));
            }
        }
        if let Some(id) = client_message_id(message) {
            keys.push((2, id));
        }
        keys
    }

    fn insert(&mut self, message: &ChatMessage, index: usize) {
        for key in Self::keys(message) {
            self.rows.entry(key).or_default().insert(index);
        }
    }

    fn remove(&mut self, message: &ChatMessage, index: usize) {
        for key in Self::keys(message) {
            if let Some(rows) = self.rows.get_mut(&key) {
                rows.remove(&index);
            }
        }
    }

    fn find(&self, messages: &[ChatMessage], incoming: &ChatMessage) -> Option<usize> {
        self.find_in_thread(messages, incoming, true)
    }

    fn find_in_thread(
        &self,
        messages: &[ChatMessage],
        incoming: &ChatMessage,
        same_thread: bool,
    ) -> Option<usize> {
        for key in Self::keys(incoming) {
            let Some(rows) = self.rows.get(&key).filter(|rows| !rows.is_empty()) else {
                continue;
            };
            // A colliding identity is not evidence for selecting any particular row.
            if rows.len() != 1 {
                return None;
            }
            let index = *rows.iter().next()?;
            let existing = &messages[index];
            if existing.is_outgoing != incoming.is_outgoing {
                return None;
            }
            let involves_backup = existing.is_restored() || incoming.is_restored();
            if involves_backup
                && matches!(
                    (
                        wire_identity(existing.wire_ref.server_id.as_ref()),
                        wire_identity(incoming.wire_ref.server_id.as_ref())
                    ),
                    (Some(a), Some(b)) if a != b
                )
            {
                return None;
            }
            if let (Some(a), Some(b)) = (
                wire_sender(existing.wire_ref.sender.as_ref()),
                wire_sender(incoming.wire_ref.sender.as_ref()),
            ) {
                if a != b && !(existing.is_outgoing && (a == "0" || b == "0")) {
                    return None;
                }
            }
            let is_recall = incoming.text.trim() == "[Tin nhắn đã thu hồi]"
                || existing.text.trim() == "[Tin nhắn đã thu hồi]"
                || incoming.text.starts_with("[Đã thu hồi]")
                || existing.text.starts_with("[Đã thu hồi]");
            if key.0 != 2 {
                if key.0 == 3 && !is_recall {
                    if let (Some(a), Some(b)) = (
                        wire_identity(existing.wire_ref.server_id.as_ref()),
                        wire_identity(incoming.wire_ref.server_id.as_ref()),
                    ) {
                        if a != b {
                            return None;
                        }
                    }
                }
                return Some(index);
            }
            let existing_server = server_message_id(existing);
            let incoming_server = server_message_id(incoming);
            if involves_backup {
                if matches!((&existing_server, &incoming_server), (Some(a), Some(b)) if a != b) {
                    return None;
                }
                let sender_a = wire_sender(existing.wire_ref.sender.as_ref())
                    .unwrap_or_else(|| existing.sender.clone());
                let sender_b = wire_sender(incoming.wire_ref.sender.as_ref())
                    .unwrap_or_else(|| incoming.sender.clone());
                let matching_senders = !sender_a.is_empty()
                    && !sender_b.is_empty()
                    && (sender_a == sender_b
                        || (existing.is_outgoing && (sender_a == "0" || sender_b == "0")));
                if same_thread
                    && matching_senders
                    && (existing_server.is_none() || incoming_server.is_none())
                {
                    return Some(index);
                }
                return None;
            }
            if is_recall {
                return Some(index);
            }
            // Client-only packets can replay before a server ID is known. A client
            // reference never collapses two distinct pending or server messages.
            let existing_local = existing.id.starts_with("out_") && existing_server.is_none();
            let incoming_local = incoming.id.starts_with("out_") && incoming_server.is_none();
            let client_only_replay = existing_server.is_none()
                && incoming_server.is_none()
                && (existing.id.is_empty() || incoming.id.is_empty());
            return (client_only_replay
                || (existing.is_outgoing
                    && ((existing_local && incoming_server.is_some())
                        || (incoming_local && existing_server.is_some()))))
            .then_some(index);
        }
        None
    }
}

pub(crate) fn apply_recall_merge(existing: &mut ChatMessage, incoming_text: &str) {
    let inc_trim = incoming_text.trim();
    let ex_trim = existing.text.trim();
    if existing.is_outgoing
        && (inc_trim == "[Tin nhắn đã thu hồi]"
            || inc_trim.starts_with("[Đã thu hồi]")
            || ex_trim == "[Tin nhắn đã thu hồi]"
            || ex_trim.starts_with("[Đã thu hồi]"))
    {
        existing.text = "[Tin nhắn đã thu hồi]".to_string();
        existing.kind = crate::message_model::MessageKind::Text;
        existing.link_url = None;
        existing.link_thumb = None;
        existing.photo_original_url = None;
        existing.backup_media_ref = None;
        existing.link_title = None;
        existing.link_desc = None;
        existing.link_src = None;
        existing.sticker_id = None;
        existing.sticker_cate_id = None;
        existing.sticker_type = None;
        existing.oa_card = None;
        existing.media_group = None;
        existing.location = None;
        return;
    }
    if inc_trim == "[Tin nhắn đã thu hồi]" {
        if ex_trim.is_empty() || ex_trim == "[Tin nhắn đã thu hồi]" {
            existing.text = "[Tin nhắn đã thu hồi]".to_string();
        } else if !ex_trim.starts_with("[Đã thu hồi]") {
            existing.text = format!("[Đã thu hồi] {}", existing.text);
        }
    } else if inc_trim.starts_with("[Đã thu hồi]") {
        let inc_body = inc_trim.strip_prefix("[Đã thu hồi]").unwrap_or("").trim();
        if ex_trim == "[Tin nhắn đã thu hồi]" || ex_trim.is_empty() {
            if !inc_body.is_empty() {
                existing.text = incoming_text.to_string();
            } else if ex_trim.is_empty() {
                existing.text = "[Tin nhắn đã thu hồi]".to_string();
            }
        } else if !ex_trim.starts_with("[Đã thu hồi]") {
            if !inc_body.is_empty() && ex_trim.is_empty() {
                existing.text = incoming_text.to_string();
            } else {
                existing.text = format!("[Đã thu hồi] {}", existing.text);
            }
        }
    } else if ex_trim == "[Tin nhắn đã thu hồi]" && !inc_trim.is_empty() {
        existing.text = format!("[Đã thu hồi] {incoming_text}");
    }
}

/// `true` when an outgoing message is an unacknowledged local send (optimistic
/// bubble or a failed one).
///
/// Such messages live in RAM only and are stripped from every persistence
/// snapshot: this slice is UX on the existing send flow, not a durable outbox,
/// so a restart must not resurrect them as saved failed sends.
pub fn is_unacked_local_send(msg: &ChatMessage) -> bool {
    msg.is_outgoing
        && matches!(
            msg.delivery,
            crate::message_model::DeliveryState::Pending
                | crate::message_model::DeliveryState::Failed
        )
}

/// Index of the Pending outgoing bubble a failure report belongs to.
///
/// Failure events carry no client id, so the oldest Pending bubble with the
/// same payload wins; empty text means an empty-bodied send (sticker).
pub fn pending_send_index(thread: &Thread, text: &str) -> Option<usize> {
    thread.messages.iter().position(|m| {
        m.is_outgoing
            && m.delivery == crate::message_model::DeliveryState::Pending
            && if text.trim().is_empty() {
                m.sticker_id.is_some()
            } else {
                m.text == text
            }
    })
}

/// Give the oldest matching Pending bubble the identity of an incoming
/// acknowledgement.
///
/// A send path that minted its own client id (remote daemon, special sticker
/// path) still reconciles onto the bubble instead of leaving it Pending
/// forever and rendering a duplicate. Returns `false` when the ack already has
/// an identity match in the thread and the normal merge should handle it.
pub fn adopt_pending_send_ack(thread: &mut Thread, ack: &ChatMessage) -> bool {
    if !ack.is_outgoing {
        return false;
    }
    if !ack.client_message_id.is_empty()
        && thread
            .messages
            .iter()
            .any(|m| m.client_message_id == ack.client_message_id)
    {
        return false;
    }
    if !ack.id.is_empty() && thread.messages.iter().any(|m| m.id == ack.id) {
        return false;
    }
    let same_payload = |m: &ChatMessage| {
        m.is_outgoing
            && m.delivery == crate::message_model::DeliveryState::Pending
            && match ack.sticker_id {
                Some(sid) => m.sticker_id == Some(sid),
                None => m.sticker_id.is_none() && m.text == ack.text,
            }
    };
    let Some(bubble) = thread.messages.iter_mut().find(|m| same_payload(m)) else {
        return false;
    };
    bubble.id = ack.id.clone();
    bubble.client_message_id = ack.client_message_id.clone();
    bubble.delivery = ack.delivery;
    true
}

#[cfg(test)]
mod send_state_tests {
    use super::*;
    use crate::message_model::DeliveryState;

    fn msg(text: &str, delivery: DeliveryState, ts: i64) -> ChatMessage {
        ChatMessage {
            id: "out_1".into(),
            text: text.into(),
            is_outgoing: true,
            delivery,
            ts,
            ..Default::default()
        }
    }

    #[test]
    fn recall_gate_mirrors_edit_window_guards() {
        let now = 1_000_000_000_000;
        assert!(can_recall_message(&msg("xin chào", DeliveryState::ServerAccepted, now), now));
        assert!(can_recall_message(
            &msg("x", DeliveryState::ServerAccepted, now - RECALL_WINDOW_SECS * 1000),
            now
        ));
        assert!(!can_recall_message(
            &msg("x", DeliveryState::ServerAccepted, now - RECALL_WINDOW_SECS * 1000 - 1),
            now
        ));
        assert!(!can_recall_message(&msg("x", DeliveryState::ServerAccepted, 0), now));
        assert!(!can_recall_message(&msg("x", DeliveryState::ServerAccepted, now + 5), now));
        assert!(!can_recall_message(&msg("[Tin nhắn đã thu hồi]", DeliveryState::ServerAccepted, now), now));
        assert!(!can_recall_message(&msg("[Đã thu hồi] cũ", DeliveryState::ServerAccepted, now), now));
        let mut incoming = msg("x", DeliveryState::ServerAccepted, now);
        incoming.is_outgoing = false;
        assert!(!can_recall_message(&incoming, now));
        let mut sticker = msg("", DeliveryState::ServerAccepted, now);
        sticker.sticker_id = Some(7);
        assert!(can_recall_message(&sticker, now));
    }

    #[test]
    fn reserved_send_id_is_taken_once_by_matching_send() {
        let id = 987_654_321_000;
        reserve_send_client_id("thread-a", &send_reservation_key_text("chào"), id);
        assert_eq!(take_send_client_id("thread-b", &send_reservation_key_text("chào")), None);
        assert_eq!(take_send_client_id("thread-a", &send_reservation_key_text("khác")), None);
        assert_eq!(take_send_client_id("thread-a", &send_reservation_key_text("chào")), Some(id));
        assert_eq!(take_send_client_id("thread-a", &send_reservation_key_text("chào")), None);
    }

    #[test]
    fn contact_forward_params_direct_shape_is_exact() {
        let params = build_native_contact_forward_params(
            "200002",
            false,
            1_700_000_000_001,
            "imei-test",
            "300003",
        );
        assert_eq!(
            params,
            json!({
                "toId": "200002",
                "imei": "imei-test",
                "msgType": 6,
                "clientId": "1700000000001",
                "msgInfo": "{\"contactUid\":\"300003\"}",
            })
        );
        let obj = params.as_object().expect("params object");
        assert!(!obj.contains_key("ttl"));
        assert!(!obj.contains_key("zsource"));
        assert!(!obj.contains_key("grid"));
        assert!(!obj.contains_key("visibility"));
    }

    #[test]
    fn contact_forward_params_group_shape_is_exact() {
        let params = build_native_contact_forward_params(
            "100",
            true,
            1_700_000_000_002,
            "imei-test",
            "300003",
        );
        assert_eq!(
            params,
            json!({
                "grid": "100",
                "visibility": 0,
                "msgType": 6,
                "clientId": "1700000000002",
                "msgInfo": "{\"contactUid\":\"300003\"}",
            })
        );
        let obj = params.as_object().expect("params object");
        assert!(!obj.contains_key("imei"));
        assert!(!obj.contains_key("toId"));
        assert!(!obj.contains_key("ttl"));
        assert!(!obj.contains_key("zsource"));
        let msg_info = obj
            .get("msgInfo")
            .and_then(Value::as_str)
            .expect("msgInfo string");
        assert_eq!(msg_info, "{\"contactUid\":\"300003\"}");
        assert!(!msg_info.contains("title"));
        assert!(!msg_info.contains("thumb"));
        assert!(!msg_info.contains("phone"));
        assert!(!msg_info.contains("qrCodeUrl"));
    }

    #[test]
    fn legacy_contact_echo_parses_kind_text_and_uid() {
        let echo = json!({
            "msgId": "9001",
            "cliMsgId": "1700000000100",
            "msgType": 6,
            "uidFrom": "200002",
            "dName": "Bob",
            "ts": 1_733_200_000_000_i64,
            "content": {
                "action": "recommened.user",
                "params": "300003",
                "title": "Nguyễn Văn An",
                "description": "",
                "thumb": "",
                "href": ""
            }
        });
        let parsed = parse_chat_message(&echo).expect("contact echo parses");
        assert_eq!(parsed.kind, crate::message_model::MessageKind::Contact);
        assert_eq!(parsed.contact_uid.as_deref(), Some("300003"));
        assert_eq!(parsed.text, "[Danh thiếp] Nguyễn Văn An");
    }

    #[test]
    fn legacy_vip_contact_echo_parses_json_params_uid() {
        let echo = json!({
            "msgId": "9002",
            "cliMsgId": "1700000000101",
            "msgType": "chat.contact",
            "uidFrom": "200002",
            "dName": "Bob",
            "ts": 1_733_200_000_001_i64,
            "content": {
                "action": "recommended.vip",
                "params": "{\"contactUid\":\"300004\"}",
                "title": "Trần Thị Bình",
                "description": "",
                "thumb": "",
                "href": ""
            }
        });
        let parsed = parse_chat_message(&echo).expect("vip contact echo parses");
        assert_eq!(parsed.kind, crate::message_model::MessageKind::Contact);
        assert_eq!(parsed.contact_uid.as_deref(), Some("300004"));
        assert_eq!(parsed.text, "[Danh thiếp] Trần Thị Bình");
    }

    #[test]
    fn resolve_send_client_id_honors_carried_id_and_falls_back() {
        let carried = 987_654_321_111u64;
        assert_eq!(
            resolve_send_client_id(&carried.to_string(), "thread-a", "text:x"),
            carried
        );
        let reserved = 987_654_321_222u64;
        reserve_send_client_id("thread-a", &send_reservation_key_text("chào"), reserved);
        assert_eq!(
            resolve_send_client_id("", "thread-a", &send_reservation_key_text("chào")),
            reserved
        );
        assert_ne!(resolve_send_client_id("not-a-number", "thread-a", "text:y"), 0);
        assert_ne!(resolve_send_client_id("0", "thread-a", "text:y"), 0);
    }

    #[test]
    fn resolve_send_client_id_carried_consumes_matching_reservation() {
        let id = 987_654_321_333u64;
        let key = send_reservation_key_text("chào consumed");
        reserve_send_client_id("thread-consumes", &key, id);
        assert_eq!(
            resolve_send_client_id(&id.to_string(), "thread-consumes", &key),
            id
        );
        assert_eq!(take_send_client_id("thread-consumes", &key), None);
        let fresh = resolve_send_client_id("", "thread-consumes", &key);
        assert_ne!(fresh, id);
        assert_ne!(fresh, 0);
    }

    #[test]
    fn pending_bubble_matches_failure_and_ack() {
        let mut thread = Thread::default();
        thread.messages.push(msg("gửi lỗi", DeliveryState::Pending, 10));
        thread.messages.push(msg("đã gửi", DeliveryState::ServerAccepted, 20));
        assert_eq!(pending_send_index(&thread, "gửi lỗi"), Some(0));
        assert_eq!(pending_send_index(&thread, "đã gửi"), None);
        assert!(is_unacked_local_send(&thread.messages[0]));
        assert!(!is_unacked_local_send(&thread.messages[1]));
        let ack = ChatMessage {
            id: "srv-9".into(),
            client_message_id: "42".into(),
            text: "gửi lỗi".into(),
            is_outgoing: true,
            delivery: DeliveryState::ServerAccepted,
            ..Default::default()
        };
        assert!(adopt_pending_send_ack(&mut thread, &ack));
        assert_eq!(thread.messages[0].id, "srv-9");
        assert_eq!(thread.messages[0].delivery, DeliveryState::ServerAccepted);
        assert!(!adopt_pending_send_ack(&mut thread, &ack));
    }
}

/// Merge a local send acknowledgement without replacing an existing server clock.
pub(crate) fn merge_sent_message(thread: &mut Thread, mut message: ChatMessage) {
    if message.is_outgoing
        && matches!(
            message.delivery,
            crate::message_model::DeliveryState::Unknown
                | crate::message_model::DeliveryState::DeliveryUnknown
                | crate::message_model::DeliveryState::Pending
        )
    {
        message.delivery = crate::message_model::DeliveryState::ServerAccepted;
    }
    let matched = {
        let mut identities = MessageIdentityIndex::default();
        for (row, existing) in thread.messages.iter().enumerate() {
            identities.insert(existing, row);
        }
        identities.find(&thread.messages, &message)
    };
    if matched.is_none() {
        adopt_pending_send_ack(thread, &message);
    }
    if matched.is_some_and(|row| server_message_id(&thread.messages[row]).is_some()) {
        // The acknowledgement receipt time is not the server's message timestamp.
        message.ts = 0;
        message.time.clear();
    }
    merge_thread_into(
        thread,
        Thread {
            messages: vec![message],
            ..Default::default()
        },
        false,
    );
}

/// Update `target.name` from an incoming thread/friend entry, giving precedence to
/// contact aliases (`is_contact_name == true`) and preventing non-contact or placeholder
/// names from overwriting contact aliases or real names (#125, #126).
pub fn adopt_thread_name(target: &mut Thread, name: String, is_contact_name: bool) {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return;
    }
    if is_contact_name {
        target.name = name;
        target.presentation.contact_name = true;
        return;
    }
    if target.presentation.contact_name {
        return;
    }
    if !is_placeholder_thread_name(trimmed, &target.id)
        && (is_placeholder_thread_name(&target.name, &target.id)
            || (is_generic_thread_name(&target.name) && !is_generic_thread_name(trimmed)))
    {
        target.name = name;
    }
}

/// Adopt a profile-fetched name onto a thread: a local contact alias always wins, a generic
/// name never downgrades a real one, but a genuine rename replaces the stored name.
pub fn adopt_profile_thread_name(target: &mut Thread, name: &str) {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || target.presentation.contact_name
        || is_placeholder_thread_name(trimmed, &target.id)
        || target.name.trim() == trimmed
    {
        return;
    }
    if is_placeholder_thread_name(&target.name, &target.id) || !is_generic_thread_name(trimmed) {
        target.name = trimmed.to_string();
    }
}

/// Merge `incoming` thread into `target`. When `incoming_id_is_authoritative` is `true`,
/// `target.id` is migrated to `incoming.id` so actions (chat/VoIP call) always target the active session's `userId`.
pub fn merge_thread_into(
    target: &mut Thread,
    incoming: Thread,
    incoming_id_is_authoritative: bool,
) {
    let same_thread = !target.id.is_empty() && target.id == incoming.id;
    if incoming.presentation.posting_restricted.is_some() {
        target.presentation.posting_restricted = incoming.presentation.posting_restricted;
    }
    if incoming_id_is_authoritative && !incoming.id.is_empty() && incoming.id != "0" {
        target.id = incoming.id;
    }
    adopt_thread_name(target, incoming.name, incoming.presentation.contact_name);
    if should_replace_avatar(target.avatar.as_deref(), incoming.avatar.as_deref()) {
        target.avatar = incoming.avatar;
    }
    target.is_group = target.is_group || incoming.is_group;
    // Vanish là local-only: payload sync/poll không mang policy. Nếu thread
    // RAM chưa có mà incoming có (vd. hydrate từ DB), nhận lấy; không bao giờ
    // để merge history ghi đè/xoá policy đang bật trong RAM (#376).
    if target.vanish.as_ref().is_none_or(|v| !v.enabled())
        && incoming.vanish.as_ref().is_some_and(|v| v.enabled())
    {
        target.vanish = incoming.vanish.clone();
    }
    target.presentation.pinned = target.presentation.pinned || incoming.presentation.pinned;
    target.presentation.muted = target.presentation.muted || incoming.presentation.muted;
    target.presentation.hidden = target.presentation.hidden || incoming.presentation.hidden;
    if target.presentation.is_oa != Some(true) && incoming.presentation.is_oa.is_some() {
        target.presentation.is_oa = incoming.presentation.is_oa;
    }
    if incoming.presentation.is_friend.is_some() {
        target.presentation.is_friend = incoming.presentation.is_friend;
    }
    target.unread.merge_metadata(&incoming.unread);
    if let Some(ref point) = incoming.unread.last_seen_id {
        target.unread.advance_seen(point);
    }

    // Repeated text and timestamps are not identities. Keep ambiguous keys instead of
    // choosing the first candidate, especially when multiple pending sends collide.
    let mut identities = MessageIdentityIndex::default();
    for (index, message) in target.messages.iter().enumerate() {
        identities.insert(message, index);
    }

    for msg in incoming.messages {
        if msg.text == "sendBubbleMessage" {
            continue;
        }
        let found = identities.find_in_thread(&target.messages, &msg, same_thread);
        if let Some(idx) = found {
            let existing_msg = &mut target.messages[idx];
            identities.remove(existing_msg, idx);
            existing_msg.merge_reaction_metadata(&msg);
            if existing_msg.delivery == crate::message_model::DeliveryState::Failed
                && msg.is_outgoing
                && server_message_id(&msg).is_some()
            {
                existing_msg.delivery = crate::message_model::DeliveryState::ServerAccepted;
            }
            existing_msg.delivery = existing_msg.delivery.merge(msg.delivery);
            merge_reply_metadata(existing_msg, &msg);
            if msg.is_restored() && !existing_msg.is_restored() {
                existing_msg.backup_local_id = Some(msg.storage_message_id().to_owned());
            }
            if !msg.is_restored()
                && existing_msg.id.starts_with("out_")
                && !msg.id.is_empty()
                && !msg.id.starts_with("out_")
            {
                existing_msg.id = msg.id.clone();
            }
            let is_undo_msg = msg.text.trim() == "[Tin nhắn đã thu hồi]";
            if msg.ts > 0 && existing_msg.ts != msg.ts && (!is_undo_msg || existing_msg.ts == 0) {
                existing_msg.ts = msg.ts;
                existing_msg.time = msg.time;
            }
            if !is_vanished_message(existing_msg) {
                apply_recall_merge(existing_msg, &msg.text);
            }
            if existing_msg.allows_media_restore() {
                // Anti-recall: Retain sticker, link_url, link_thumb so user can still view recalled photos & media!
                if existing_msg.sticker_id.is_none() && msg.sticker_id.is_some() {
                    existing_msg.sticker_id = msg.sticker_id;
                    existing_msg.sticker_cate_id = msg.sticker_cate_id;
                    existing_msg.sticker_type = msg.sticker_type;
                }
                if existing_msg.backup_media_ref.is_none() {
                    existing_msg.backup_media_ref = msg.backup_media_ref.clone();
                }
                if existing_msg.link_url.is_none() && msg.link_url.is_some() {
                    existing_msg.link_url = msg.link_url;
                    existing_msg.link_title = msg.link_title;
                    existing_msg.link_desc = msg.link_desc;
                    existing_msg.link_thumb = msg.link_thumb;
                    existing_msg.link_src = msg.link_src;
                    if !msg.text.is_empty()
                        && !existing_msg.text.starts_with("[Đã thu hồi]")
                        && existing_msg.text.trim() != "[Tin nhắn đã thu hồi]"
                    {
                        existing_msg.text = msg.text;
                    }
                } else if existing_msg.link_url.is_none()
                    && msg.link_url.is_none()
                    && existing_msg.link_thumb.is_none()
                    && msg.link_thumb.is_some()
                {
                    existing_msg.link_thumb = msg.link_thumb;
                    if existing_msg.link_title.is_none() {
                        existing_msg.link_title = msg.link_title;
                    }
                    if existing_msg.link_desc.is_none() {
                        existing_msg.link_desc = msg.link_desc;
                    }
                    if existing_msg.link_src.is_none() {
                        existing_msg.link_src = msg.link_src;
                    }
                }
                let cur_oa_richness = existing_msg
                    .oa_card
                    .as_ref()
                    .map_or(0, OaRichCard::richness);
                if msg
                    .oa_card
                    .as_ref()
                    .is_some_and(|c| c.richness() > cur_oa_richness)
                {
                    existing_msg.oa_card = msg.oa_card;
                }
                if existing_msg.media_size.is_none() && msg.media_size.is_some() {
                    existing_msg.media_size = msg.media_size;
                }
                if existing_msg.media_duration_ms.is_none() && msg.media_duration_ms.is_some() {
                    existing_msg.media_duration_ms = msg.media_duration_ms;
                }
                if existing_msg.media_group.is_none() && msg.media_group.is_some() {
                    existing_msg.media_group = msg.media_group;
                }
                if existing_msg.kind == crate::message_model::MessageKind::Text
                    && msg.kind != crate::message_model::MessageKind::Text
                    && msg.kind != crate::message_model::MessageKind::Recall
                {
                    existing_msg.kind = msg.kind;
                }
            }
            if existing_msg.location.is_none() && msg.location.is_some() {
                existing_msg.location = msg.location;
                existing_msg.kind = crate::message_model::MessageKind::Location;
            }
            if existing_msg.history_source.is_none() && msg.history_source.is_some() {
                existing_msg.history_source = msg.history_source;
            }
            if existing_msg.reactions.is_empty() && !msg.reactions.is_empty() {
                existing_msg.reactions = msg.reactions;
            }
            existing_msg.is_pinned = existing_msg.is_pinned || msg.is_pinned;
            existing_msg.is_starred = existing_msg.is_starred || msg.is_starred;
            identities.insert(existing_msg, idx);
        } else {
            let idx = target.messages.len();
            identities.insert(&msg, idx);
            target.messages.push(msg);
        }
    }

    target.messages.retain(|m| m.text != "sendBubbleMessage");
    target.messages.sort_by_key(|m| m.ts);

    let mut latest_incoming_ts = 0i64;
    for m in target.messages.iter() {
        if !m.is_outgoing && m.ts > latest_incoming_ts {
            latest_incoming_ts = m.ts;
        }
    }
    if latest_incoming_ts > 0 {
        for m in target.messages.iter_mut() {
            if m.is_outgoing
                && m.delivery != crate::message_model::DeliveryState::Failed
                && m.ts > 0
                && m.ts <= latest_incoming_ts
            {
                m.delivery = crate::message_model::DeliveryState::Read;
            }
        }
    }

    repair_thread_quote_replies(&mut target.messages);
    if let Some(newest) = target.messages.last() {
        if !newest.text.is_empty() {
            target.preview = newest.text.replace('\n', " ");
            target.time = newest.time.clone();
        }
    } else if !incoming.preview.is_empty() && target.preview.is_empty() {
        target.preview = incoming.preview;
        if !incoming.time.is_empty() {
            target.time = incoming.time;
        }
    } else if target.time.is_empty() && !incoming.time.is_empty() {
        target.time = incoming.time;
    }
}

/// Hashed identity key of one thread for the linear dedupe index.
///
/// Every key is a superset of one match path in [`threads_represent_same_contact`],
/// so a lookup can only return candidates that the full predicate then confirms.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
enum DedupeKey {
    Id(String),
    Cloud,
    Avatar(bool, String),
}

impl DedupeKey {
    /// Keys a thread is registered under and looked up by: current id, the
    /// singleton "Cloud của tôi" contact, and the stable avatar filename.
    fn for_thread(t: &Thread) -> Vec<Self> {
        let mut keys = Vec::with_capacity(3);
        if !t.id.is_empty() {
            keys.push(Self::Id(t.id.clone()));
        }
        if !t.is_group && t.name.contains("Cloud của tôi") {
            keys.push(Self::Cloud);
        }
        if let Some(k) = avatar_file_key(t.avatar.as_deref()) {
            if !k.contains("default") {
                keys.push(Self::Avatar(t.is_group, k));
            }
        }
        keys
    }
}

/// True when `t`'s id is authoritative, counting the `g<gid>` wire form of group ids.
fn is_authoritative(auth: &std::collections::HashSet<String>, t: &Thread) -> bool {
    auth.contains(&t.id) || (t.is_group && auth.contains(&group_wire_id(&t.id)))
}

/// Same decision as the former linear `find` closure in [`deduplicate_threads`].
fn dedupe_entry_matches(
    existing: &Thread,
    incoming: &Thread,
    authoritative_ids: Option<&std::collections::HashSet<String>>,
) -> bool {
    if existing.id == incoming.id {
        return true;
    }
    if let Some(auth) = authoritative_ids {
        if is_authoritative(auth, existing) && is_authoritative(auth, incoming) {
            return false;
        }
    }
    threads_represent_same_contact(existing, incoming)
}

/// Deduplicate `threads` in-place, merging entries that represent the same contact/group
/// (by `id`, avatar hash, or non-generic display name) and preserving the authoritative/newer `id`.
///
/// Single pass with a keyed index: the first already-merged entry that matches wins,
/// exactly as the former linear scan did, but without rescanning every merged entry.
///
/// Worst case is O(N·C), where C is the largest candidate set for one key: when
/// every thread shares a key (same display name, no avatar) each one probes every
/// merged entry. Bucketing by the full match predicate would bound that, but the
/// predicate depends on merge-time state (authoritative ids, avatar timestamps)
/// that changes after every merge, so buckets would go stale and could change
/// which entry wins. The honest bound stays until a semantics-preserving index
/// exists.
pub fn deduplicate_threads(
    threads: &mut Vec<Thread>,
    authoritative_ids: Option<&std::collections::HashSet<String>>,
) {
    let mut merged: Vec<Thread> = Vec::with_capacity(threads.len());
    let mut keys_by_index: Vec<Vec<DedupeKey>> = Vec::with_capacity(threads.len());
    let mut index: std::collections::HashMap<DedupeKey, std::collections::BTreeSet<usize>> =
        std::collections::HashMap::new();
    for mut t in threads.drain(..) {
        if t.id.is_empty() || t.id == "0" {
            continue;
        }
        if t.is_group {
            let cid = canonical_group_id(&t.id);
            if cid.is_empty() {
                continue;
            }
            t.id = cid;
        }
        t.messages.retain(|m| m.text != "sendBubbleMessage");
        if let Some(newest) = t.messages.last() {
            if !newest.text.is_empty() && (t.preview.is_empty() || t.preview == "sendBubbleMessage")
            {
                t.preview = newest.text.replace('\n', " ");
                t.time = newest.time.clone();
            }
        }
        let lookup = DedupeKey::for_thread(&t);
        let mut candidates: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        for key in &lookup {
            if let Some(indices) = index.get(key) {
                candidates.extend(indices.iter().copied());
            }
        }
        let found = candidates
            .into_iter()
            .find(|&idx| dedupe_entry_matches(&merged[idx], &t, authoritative_ids));
        if let Some(idx) = found {
            let incoming_auth = if let Some(auth) = authoritative_ids {
                is_authoritative(auth, &t) && !is_authoritative(auth, &merged[idx])
            } else {
                // In cache order, later entries or entries with newer avatar URL timestamps come from newer sessions
                let t_time = avatar_url_time(t.avatar.as_deref());
                let e_time = avatar_url_time(merged[idx].avatar.as_deref());
                if t_time != e_time {
                    t_time > e_time
                } else {
                    true
                }
            };
            merge_thread_into(&mut merged[idx], t, incoming_auth);
            for key in std::mem::take(&mut keys_by_index[idx]) {
                let now_empty = if let Some(indices) = index.get_mut(&key) {
                    indices.remove(&idx);
                    indices.is_empty()
                } else {
                    false
                };
                if now_empty {
                    index.remove(&key);
                }
            }
            let fresh_keys = DedupeKey::for_thread(&merged[idx]);
            for key in &fresh_keys {
                index.entry(key.clone()).or_default().insert(idx);
            }
            keys_by_index[idx] = fresh_keys;
        } else {
            let idx = merged.len();
            for key in &lookup {
                index.entry(key.clone()).or_default().insert(idx);
            }
            keys_by_index.push(lookup);
            merged.push(t);
        }
    }
    let cloud_msg_ids: std::collections::HashSet<String> = merged
        .iter()
        .filter(|t| t.name.contains("Cloud của tôi"))
        .flat_map(|t| t.messages.iter())
        .filter_map(|m| {
            if !m.id.is_empty() && !m.id.starts_with("out_") && !m.id.starts_with("local_") {
                Some(m.id.clone())
            } else {
                None
            }
        })
        .collect();
    if !cloud_msg_ids.is_empty() {
        for t in merged.iter_mut() {
            if !t.name.contains("Cloud của tôi") {
                let before = t.messages.len();
                t.messages.retain(|m| !cloud_msg_ids.contains(&m.id));
                if t.messages.len() != before {
                    if let Some(newest) = t.messages.last() {
                        t.preview = newest.text.replace('\n', " ");
                        t.time = newest.time.clone();
                    } else {
                        t.preview.clear();
                        t.time.clear();
                    }
                }
            }
        }
    }
    for t in merged.iter_mut() {
        repair_thread_quote_replies(&mut t.messages);
    }
    *threads = merged;
}

fn active_uin_from_session() -> Option<String> {
    crate::session_vault::read_session_uin(std::path::Path::new("session.json"))
}

fn active_uin_resolved() -> Option<String> {
    let mem_uin = crate::account_manager::active_uin();
    if crate::account_manager::is_safe_uin(&mem_uin) {
        return Some(mem_uin);
    }
    active_uin_from_session().filter(|u| crate::account_manager::is_safe_uin(u))
}

static ACCOUNT_STORAGE_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

std::thread_local! {
    static ACCOUNT_STORAGE_LOCK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct AccountStorageLockGuard {
    _mutex_guard: Option<std::sync::MutexGuard<'static, ()>>,
}

impl Drop for AccountStorageLockGuard {
    fn drop(&mut self) {
        ACCOUNT_STORAGE_LOCK_DEPTH.with(|depth| {
            depth.set(depth.get().saturating_sub(1));
        });
    }
}

/// Serialize SQLite and per-account thread summary cache writes on the current process.
pub fn with_account_storage_lock<T>(f: impl FnOnce() -> T) -> T {
    let already_held = ACCOUNT_STORAGE_LOCK_DEPTH.with(|depth| depth.get() > 0);
    let _mutex_guard = if already_held {
        None
    } else {
        Some(
            ACCOUNT_STORAGE_LOCK
                .get_or_init(|| std::sync::Mutex::new(()))
                .lock()
                .unwrap_or_else(|err| err.into_inner()),
        )
    };
    ACCOUNT_STORAGE_LOCK_DEPTH.with(|depth| depth.set(depth.get().saturating_add(1)));
    let _guard = AccountStorageLockGuard { _mutex_guard };
    f()
}

/// Opt-in startup phase tracing (`CTDOZLITE_STARTUP_TRACE=1`).
///
/// Emits one stable, machine-greppable stderr line per phase:
/// `[startup-trace] phase=<name> ms=<millis>`, where `ms` is the time since
/// [`init_from_env`] ran at process start (a milestone timestamp, so the four
/// lines form a comparable startup timeline). Nothing is emitted when the
/// flag is off; every phase boundary costs one cached bool check.
pub mod startup_trace {
    use std::sync::OnceLock;
    use std::time::Instant;

    /// One startup milestone, in emission order.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Phase {
        SessionLoad,
        Ingest,
        Hydrate,
        FirstFrame,
    }

    impl Phase {
        /// Every phase the trace knows, in emission order.
        pub const ALL: [Phase; 4] = [
            Phase::SessionLoad,
            Phase::Ingest,
            Phase::Hydrate,
            Phase::FirstFrame,
        ];

        /// Stable machine-readable phase name used in trace lines.
        pub fn name(self) -> &'static str {
            match self {
                Phase::SessionLoad => "session_load",
                Phase::Ingest => "ingest",
                Phase::Hydrate => "hydrate",
                Phase::FirstFrame => "first_frame",
            }
        }
    }

    /// Prefix shared by every startup trace line.
    pub const PREFIX: &str = "[startup-trace]";

    /// The exact trace line for `phase` reached after `ms` milliseconds.
    pub fn format_line(phase: Phase, ms: u128) -> String {
        let name = phase.name();
        format!("{PREFIX} phase={name} ms={ms}")
    }

    /// Whether a `CTDOZLITE_STARTUP_TRACE` value enables the trace; only `1` does.
    pub fn parse_enabled(value: Option<&str>) -> bool {
        matches!(value, Some("1"))
    }

    static ENABLED: OnceLock<bool> = OnceLock::new();
    static STARTED: OnceLock<Instant> = OnceLock::new();

    fn read_flag() -> bool {
        parse_enabled(std::env::var("CTDOZLITE_STARTUP_TRACE").ok().as_deref())
    }

    /// Parse the env flag once at startup; later reads reuse the cached value.
    pub fn init_from_env() -> bool {
        let _ = STARTED.set(Instant::now());
        *ENABLED.get_or_init(read_flag)
    }

    /// The cached flag (`false` unless [`init_from_env`] ran or the env var is set).
    pub fn enabled() -> bool {
        *ENABLED.get_or_init(read_flag)
    }

    /// Record `phase` on the startup timeline; a no-op when the trace is off.
    pub fn mark(phase: Phase) {
        if !enabled() {
            return;
        }
        let started = *STARTED.get_or_init(Instant::now);
        eprintln!("{}", format_line(phase, started.elapsed().as_millis()));
    }
}

#[cfg(test)]
mod startup_trace_tests {
    use super::startup_trace::{format_line, parse_enabled, Phase};

    #[test]
    fn startup_trace_lines_are_stable_for_every_phase() {
        let expected = [
            (
                Phase::SessionLoad,
                "[startup-trace] phase=session_load ms=7",
            ),
            (Phase::Ingest, "[startup-trace] phase=ingest ms=7"),
            (Phase::Hydrate, "[startup-trace] phase=hydrate ms=7"),
            (Phase::FirstFrame, "[startup-trace] phase=first_frame ms=7"),
        ];
        for (phase, line) in expected {
            assert_eq!(format_line(phase, 7), line);
        }
        let names: Vec<&str> = Phase::ALL.iter().map(|phase| phase.name()).collect();
        assert_eq!(names, ["session_load", "ingest", "hydrate", "first_frame"]);
    }

    #[test]
    fn startup_trace_flag_accepts_only_one() {
        assert!(!parse_enabled(None));
        assert!(!parse_enabled(Some("")));
        assert!(!parse_enabled(Some("0")));
        assert!(!parse_enabled(Some("true")));
        assert!(parse_enabled(Some("1")));
    }
}
static SNAPSHOT_NOTICES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
const SNAPSHOT_NOTICE_CAP: usize = 8;

fn push_snapshot_notice(message: String) {
    if let Ok(mut notices) = SNAPSHOT_NOTICES.lock() {
        if notices.len() >= SNAPSHOT_NOTICE_CAP {
            notices.remove(0);
        }
        notices.push(message);
    }
}

/// Drain queued quarantine notices so the GUI can toast them (or the TUI print them).
pub fn take_snapshot_notices() -> Vec<String> {
    SNAPSHOT_NOTICES
        .lock()
        .map(|mut notices| std::mem::take(&mut *notices))
        .unwrap_or_default()
}

/// Preserve a corrupt snapshot under `<name>.corrupt-<unix_ts>` instead of deleting it.
///
/// The original bytes stay untouched, an existing quarantine file is never
/// overwritten (a numeric suffix is added on collision), and the source path is
/// gone afterwards so startup can continue without it.
pub fn quarantine_corrupt_snapshot(path: &std::path::Path) -> Option<std::path::PathBuf> {
    quarantine_corrupt_snapshot_at(path, crate::login::unix_now())
}

fn quarantine_corrupt_snapshot_at(
    path: &std::path::Path,
    unix_ts: i64,
) -> Option<std::path::PathBuf> {
    let file_name = path.file_name()?.to_string_lossy().to_string();
    let finish = |target: std::path::PathBuf| -> Option<std::path::PathBuf> {
        crate::logger::log_error(
            "chat::quarantine_snapshot",
            &format!("corrupt snapshot preserved at {}", target.display()),
        );
        push_snapshot_notice(format!(
            "Bản lưu hội thoại bị hỏng đã được giữ lại tại {}",
            target.display()
        ));
        Some(target)
    };
    for attempt in 0..1000u32 {
        let candidate = if attempt == 0 {
            format!("{file_name}.corrupt-{unix_ts}")
        } else {
            format!("{file_name}.corrupt-{unix_ts}-{attempt}")
        };
        let target = path.with_file_name(candidate);
        // Hard link, not rename: link() fails atomically with AlreadyExists, so a
        // quarantine created by another process between check and move can never
        // be overwritten (rename replaces the destination on Unix).
        match std::fs::hard_link(path, &target) {
            Ok(()) => {
                let _ = std::fs::remove_file(path);
                return finish(target);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => {
                // Filesystem without hard links: the per-process suffix makes
                // the rename target unique among live processes.
                let target = path.with_file_name(format!(
                    "{file_name}.corrupt-{unix_ts}-{}-{attempt}",
                    std::process::id()
                ));
                if target.symlink_metadata().is_ok() {
                    continue;
                }
                match std::fs::rename(path, &target) {
                    Ok(()) => return finish(target),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
                    Err(err) => {
                        crate::logger::log_error("chat::quarantine_snapshot", &err.to_string());
                        return None;
                    }
                }
            }
        }
    }
    None
}

/// Parse a thread snapshot; a corrupt file is quarantined and treated as absent
/// so startup falls back to SQLite instead of failing.
fn parse_thread_snapshot_or_quarantine(
    path: &std::path::Path,
    text: &str,
) -> Option<Vec<Thread>> {
    match serde_json::from_str::<Vec<Thread>>(text) {
        Ok(threads) => Some(threads),
        Err(err) => {
            crate::logger::log_error(
                "chat::load_threads_cache",
                &format!("snapshot parse failed: {err}"),
            );
            quarantine_corrupt_snapshot(path);
            None
        }
    }
}

/// Ingest one startup snapshot source; a corrupt source is quarantined and
/// reported as absent instead of aborting startup. Returns the restored
/// summaries together with the number of carried messages.
///
/// Only parse/deserialization failures (and a corrupt database) quarantine the
/// file. A store error such as busy, I/O or disk-full keeps the pending file so
/// the next startup retries the import instead of losing the snapshot.
fn ingest_snapshot_or_quarantine(
    store: &mut crate::store::MessageStore,
    source: &std::path::Path,
) -> anyhow::Result<Option<(Vec<Thread>, usize)>> {
    match std::fs::File::open(source) {
        Ok(file) => match store.ingest_startup_snapshot_counted(file) {
            Ok(ingested) => Ok(Some(ingested)),
            Err(err) => {
                crate::logger::log_error(
                    "chat::load_gui_thread_summaries",
                    &err.to_string(),
                );
                if err.is_corrupt_source() && quarantine_corrupt_snapshot(source).is_some() {
                    return Ok(None);
                }
                // Store errors keep the file for the next startup; a quarantine
                // that could not rename is reported to the caller as well.
                Err(err.into())
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn has_saved_account_snapshots() -> bool {
    let Ok(entries) = std::fs::read_dir("accounts") else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
}

/// Load locally cached conversations scoped strictly to `uin` (`accounts/<uin>_threads.json`),
/// falling back to legacy `threads_cache.json` ONLY when no saved account snapshots exist yet.
pub fn load_threads_cache_for(uin: &str) -> Vec<Thread> {
    if crate::account_manager::is_safe_uin(uin) {
        return with_account_storage_lock(|| {
            let acc_path = crate::account_manager::threads_snapshot_path(uin);
            if let Ok(text) = std::fs::read_to_string(&acc_path) {
                if let Some(mut threads) =
                    parse_thread_snapshot_or_quarantine(std::path::Path::new(&acc_path), &text)
                {
                    deduplicate_threads(&mut threads, None);
                    repair_poll_notices(&mut threads);
                    prune_invalid_placeholder_threads(&mut threads);
                    return threads;
                }
            }
            Vec::new()
        });
    }
    if has_saved_account_snapshots() {
        return Vec::new();
    }
    if std::path::Path::new("session.json").exists() {
        if let Ok(text) = std::fs::read_to_string("threads_cache.json") {
            if let Some(mut threads) = parse_thread_snapshot_or_quarantine(
                std::path::Path::new("threads_cache.json"),
                &text,
            ) {
                deduplicate_threads(&mut threads, None);
                repair_poll_notices(&mut threads);
                prune_invalid_placeholder_threads(&mut threads);
                return threads;
            }
        }
    }
    Vec::new()
}

/// Restore the GUI sidebar and durably import any history still stored only in the snapshot.
pub fn load_gui_thread_summaries(uin: &str, cloud_id: &str) -> anyhow::Result<Vec<Thread>> {
    if !crate::account_manager::is_safe_uin(uin) {
        return Ok(Vec::new());
    }

    with_account_storage_lock(|| {
        let db_path = crate::store::db_path_for_account(uin);
        let mut store = crate::store::MessageStore::open(&db_path)?;
        store.ensure_storage_owner(uin)?;
        let snapshot = crate::account_manager::threads_snapshot_path(uin);
        let pending = crate::account_manager::pending_threads_snapshot_path(uin);
        if !pending.exists() {
            match std::fs::rename(&snapshot, &pending) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }

        let mut summaries = Vec::new();
        let mut has_pending = false;
        let mut pending_messages = 0usize;
        for (source, importing) in [(&pending, true), (&snapshot, false)] {
            if let Some((threads, carried_messages)) = ingest_snapshot_or_quarantine(&mut store, source)? {
                summaries.extend(threads);
                has_pending |= importing;
                if importing {
                    pending_messages = carried_messages;
                }
            }
        }
        startup_trace::mark(startup_trace::Phase::Ingest);

        store.hydrate_gui_thread_summaries(&mut summaries, cloud_id)?;
        startup_trace::mark(startup_trace::Phase::Hydrate);
        prune_invalid_placeholder_threads(&mut summaries);
        if has_pending {
            commit_startup_snapshot(&snapshot, &pending, &summaries, pending_messages)?;
        }
        Ok(summaries)
    })
}

/// Finish a pending startup import.
///
/// The snapshot is rewritten only when the pending file actually carried
/// messages; a metadata-only pending import leaves the snapshot bytes and
/// mtime untouched. When the pending file carried nothing and no snapshot
/// exists (startup renamed the only copy to the pending path), it is renamed
/// back instead of deleted, so the user's thread list is never lost. The
/// pending marker is cleared either way once the import committed, since the
/// SQLite store already holds every imported thread.
fn commit_startup_snapshot(
    snapshot: &std::path::Path,
    pending: &std::path::Path,
    summaries: &[Thread],
    pending_messages: usize,
) -> anyhow::Result<()> {
    if pending_messages > 0 {
        let compact = serde_json::to_vec(summaries)?;
        crate::data_dir::write_private_atomic(snapshot, &compact)?;
    } else if !snapshot.exists() {
        match std::fs::rename(pending, snapshot) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    std::fs::remove_file(pending)?;
    Ok(())
}

#[cfg(test)]
mod startup_snapshot_tests {
    use super::*;

    fn temp_snapshot_dir(tag: &str) -> std::path::PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ctdozlite_startup_snapshot_{tag}_{}_{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fixed_mtime(path: &std::path::Path, at: std::time::SystemTime) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(at).unwrap();
    }

    fn summary(id: &str) -> Thread {
        Thread {
            id: id.into(),
            name: format!("Thread {id}"),
            ..Default::default()
        }
    }

    #[test]
    fn startup_snapshot_rewrite_is_skipped_without_pending_messages() {
        let dir = temp_snapshot_dir("skip");
        let snapshot = dir.join("100_threads.json");
        let pending = dir.join("100_threads.startup-migration");
        let original = b"[{\"id\":\"old\"}]".to_vec();
        std::fs::write(&snapshot, &original).unwrap();
        let untouched =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        fixed_mtime(&snapshot, untouched);
        let summaries = vec![summary("new")];

        for _ in 0..2 {
            std::fs::write(&pending, b"[]").unwrap();
            commit_startup_snapshot(&snapshot, &pending, &summaries, 0).unwrap();
            assert_eq!(std::fs::read(&snapshot).unwrap(), original);
            assert_eq!(
                std::fs::metadata(&snapshot).unwrap().modified().unwrap(),
                untouched
            );
            assert!(!pending.exists());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The startup path renames the only snapshot to the pending name; when the
    /// pending import carried no messages the rename must be undone, not the
    /// file deleted.
    #[test]
    fn startup_snapshot_without_pending_messages_is_renamed_back() {
        let dir = temp_snapshot_dir("rename_back");
        let snapshot = dir.join("100_threads.json");
        let pending = dir.join("100_threads.startup-migration");
        let original = b"[{\"id\":\"kept\"}]".to_vec();
        std::fs::write(&pending, &original).unwrap();
        assert!(!snapshot.exists());
        let summaries = vec![summary("new")];

        commit_startup_snapshot(&snapshot, &pending, &summaries, 0).unwrap();

        assert!(!pending.exists());
        assert_eq!(std::fs::read(&snapshot).unwrap(), original);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn startup_snapshot_rewrite_commits_pending_messages() {
        let dir = temp_snapshot_dir("commit");
        let snapshot = dir.join("100_threads.json");
        let pending = dir.join("100_threads.startup-migration");
        std::fs::write(&snapshot, b"[]").unwrap();
        std::fs::write(&pending, b"[{\"id\":\"old\"}]").unwrap();
        let summaries = vec![summary("one"), summary("two")];

        commit_startup_snapshot(&snapshot, &pending, &summaries, 3).unwrap();
        assert_eq!(
            std::fs::read(&snapshot).unwrap(),
            serde_json::to_vec(&summaries).unwrap()
        );
        assert!(!pending.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// Notice text for a `group.poll` event, from the localized template Zalo sends in
/// `content.params.msg.vi` (`%1$s` = member name, `%2$s` = poll question). Without a
/// template it falls back to a generic Vietnamese line. `None` if params are unreadable.
pub(crate) fn poll_notice_text(content: &Value, actor: &str) -> Option<String> {
    let parse_json = |v: &Value| -> Option<Value> {
        match v {
            Value::String(s) if s.trim_start().starts_with('{') => serde_json::from_str(s).ok(),
            Value::Object(_) => Some(v.clone()),
            _ => None,
        }
    };
    let params = parse_json(content)?.get("params").and_then(parse_json)?;
    let name = params
        .get("dName")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(actor)
        .trim();
    let name = if name.is_empty() {
        "Thành viên"
    } else {
        name
    };
    let question = params
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let template = params
        .get("msg")
        .and_then(|m| m.get("vi"))
        .and_then(Value::as_str)
        .filter(|t| t.contains("%1$s"));
    Some(match template {
        Some(t) => t.replace("%1$s", name).replace("%2$s", question),
        None if question.is_empty() => format!("{name} đã cập nhật một cuộc bình chọn"),
        None => format!("{name} đã cập nhật cuộc bình chọn: {question}"),
    })
}

/// Cached threads saved before poll events were parsed hold them as "[Hình ảnh]" text.
/// Rebuild the notice from the raw wire content kept in `wire_ref`.
pub(crate) fn repair_poll_notices(threads: &mut [Thread]) {
    for msg in threads.iter_mut().flat_map(|t| t.messages.iter_mut()) {
        let is_poll =
            msg.wire_ref.original_type.as_ref().and_then(Value::as_str) == Some("group.poll");
        if !is_poll {
            continue;
        }
        let actor = msg
            .wire_ref
            .fields
            .get("dName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(notice) = msg
            .wire_ref
            .fields
            .get("content")
            .and_then(|c| poll_notice_text(c, &actor))
        {
            msg.text = notice;
            msg.kind = crate::message_model::MessageKind::System;
        }
    }
}

/// Load locally cached conversations and message history scoped to active account.
pub fn load_threads_cache() -> Vec<Thread> {
    if let Some(uin) = active_uin_resolved() {
        return load_threads_cache_for(&uin);
    }
    if std::path::Path::new("session.json").exists() {
        return load_threads_cache_for("");
    }
    Vec::new()
}

/// Persist summary-only thread-list metadata strictly to `accounts/<uin>_threads.json` when `uin` is valid.
pub fn save_threads_cache_for(uin: &str, threads: &[Thread]) {
    if !crate::account_manager::is_safe_uin(uin) {
        return;
    }
    let slim: Vec<Thread> = threads
        .iter()
        .filter(|t| !t.id.trim().is_empty() && t.id.trim() != "0")
        .map(|t| {
            let newest = t
                .messages
                .iter()
                .max_by_key(|m| crate::clock::normalize_ts_ms(m.ts));
            // Copy only the summary metadata: cloning the whole thread would deep-clone
            // every message just to clear them again below.
            let mut summary = Thread {
                presentation: t.presentation.clone(),
                id: t.id.clone(),
                name: t.name.clone(),
                preview: t.preview.clone(),
                time: t.time.clone(),
                avatar: t.avatar.clone(),
                is_group: t.is_group,
                messages: Vec::new(),
                unread: t.unread.clone(),
                vanish: t.vanish.clone(),
            };
            refresh_sidebar_presentation_from(&mut summary.presentation, newest);
            if let Some(newest) = newest {
                if summary.preview.trim().is_empty() && !newest.text.trim().is_empty() {
                    summary.preview =
                        resolve_thread_preview_source(&newest.text, Some(newest)).replace('\n', " ");
                }
                if summary.time.trim().is_empty() && !newest.time.trim().is_empty() {
                    summary.time = newest.time.clone();
                }
            }
            summary
        })
        .collect();
    with_account_storage_lock(|| {
        if let Ok(text) = serde_json::to_string(&slim) {
            let _ = std::fs::create_dir_all("accounts");
            let path = crate::account_manager::threads_snapshot_path(uin);
            let _ = crate::data_dir::write_private_atomic(&path, text.as_bytes());
        }
    });
}

/// Atomically persist account threads and messages to SQLite, then write the summary-only JSON cache.
pub fn persist_account_threads_and_summary(
    uin: &str,
    threads: &[Thread],
    with_user_state: bool,
) -> anyhow::Result<usize> {
    if !crate::account_manager::is_safe_uin(uin) {
        anyhow::bail!("từ chối lưu dữ liệu khi thiếu UIN hợp lệ");
    }
    with_account_storage_lock(|| {
        let db_path = crate::store::db_path_for_account(uin);
        let mut store = crate::store::MessageStore::open(&db_path)?;
        store.ensure_storage_owner(uin)?;
        let written = if with_user_state {
            crate::store::persist_threads(&mut store, threads)?
        } else {
            crate::store::persist_received_messages(&mut store, threads)?
        };
        save_threads_cache_for(uin, threads);
        Ok(written)
    })
}

/// Snapshot of the thread list for the active account (`accounts/<uin>_threads.json`).
pub fn save_threads_cache(threads: &[Thread]) {
    let uin = active_uin_resolved().unwrap_or_default();
    save_threads_cache_for(&uin, threads);
}

/// `/api/social/friend/getfriends` — the friend list.
///
/// Uses `s.domains.friend` (defaulting to `tt-friend-wpa.chat.zalo.me`), falling back
/// to `s.domains.profile` only if `domains.friend` is empty.
pub async fn get_friends(s: &Session) -> Result<Vec<Thread>> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = obj(&[
        ("incInvalid", json!(1)),
        ("page", json!(1)),
        ("count", json!(20000)),
        ("avatar_size", json!(160)),
        ("actiontime", json!(0)),
        ("imei", json!(s.imei)),
    ]);
    let params = match s.encoded_params(&body) {
        Ok(p) => format!("params={p}"),
        Err(e) => {
            crate::logger::log_error("chat::get_friends::encoded_params", &e.to_string());
            eprintln!("! get_friends: no session key for encoded_params ({e}), falling back to plain_params");
            Session::plain_params(&body)
        }
    };
    let path_and_query = format!(
        "/api/social/friend/getfriends?{}{}",
        COMMON_PARAMS,
        if params.is_empty() {
            String::new()
        } else {
            format!("&{params}")
        }
    );
    let raw = s
        .get_endpoint("friend", &path_and_query)
        .await
        .map_err(|e| e.context("không tải được danh sách bạn bè"))?;
    let resp = s.maybe_decrypt(raw, s.session_key_bytes()).await;
    let data_root = resp.get("data").unwrap_or(&resp);
    let mut threads: Vec<Thread> = match data_root {
        Value::Array(items) => items.iter().filter_map(parse_thread).collect(),
        Value::Object(o) if o.contains_key("friends") => o["friends"]
            .as_array()
            .map(|a| a.iter().filter_map(parse_thread).collect())
            .unwrap_or_default(),
        Value::Object(o) if o.get("data").and_then(Value::as_array).is_some() => o["data"]
            .as_array()
            .map(|a| a.iter().filter_map(parse_thread).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    for t in &mut threads {
        if !t.is_group {
            t.presentation.is_friend = Some(true);
        }
    }

    if let Some(li) = &s.login {
        if !li.send2me_id.is_empty() && !threads.iter().any(|t| t.id == li.send2me_id) {
            threads.insert(
                0,
                Thread {
                    presentation: SidebarPresentation {
                        is_friend: Some(false),
                        ..Default::default()
                    },
                    unread: Default::default(),
                    id: li.send2me_id.clone(),
                    name: "Cloud của tôi (Lưu trữ)".into(),
                    preview: "".into(),
                    time: crate::ui::clock(),
                    avatar: None,
                    is_group: false,
                    messages: Vec::new(),
                    vanish: None,
                },
            );
        }
    }

    // Hydrate with locally persisted history from SQLite scoped to this account
    let uin = s.login.as_ref().map(|l| l.uin.as_str()).unwrap_or_default();
    let db_path = crate::store::db_path_for_account(uin);
    crate::store::load_history_into_threads(
        &db_path,
        &mut threads,
        crate::store::MessageStore::PRELOAD_MSGS,
    );

    // Merge user groups (`getlg/v4` + `getmg-v2`) into threads list, upgrading any placeholder group names
    if let Ok(mut groups) = get_groups(s).await {
        let mut positions: std::collections::HashMap<String, usize> =
            std::collections::HashMap::with_capacity(threads.len());
        for (idx, thread) in threads.iter().enumerate() {
            positions.entry(thread.id.clone()).or_insert(idx);
        }
        for g in groups.drain(..) {
            if let Some(&idx) = positions.get(&g.id) {
                merge_thread_into(&mut threads[idx], g, true);
            } else {
                positions.insert(g.id.clone(), threads.len());
                threads.push(g);
            }
        }
    }

    resolve_thread_names(s, &mut threads).await;

    Ok(threads)
}

/// Fetch the roster membership ids through the existing roster calls.
///
/// `get_friends` already merges the joined-group list into its result, so one
/// call yields both legs: non-group threads classified as friends and
/// `is_group` threads as joined groups. Returns `(friends, groups)`.
pub async fn fetch_roster_ids(
    s: &Session,
) -> Result<(
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
)> {
    let threads = get_friends(s).await?;
    let mut friends = std::collections::HashSet::new();
    let mut groups = std::collections::HashSet::new();
    for t in &threads {
        if t.id.is_empty() {
            continue;
        }
        if t.is_group {
            groups.insert(t.id.clone());
        } else if t.presentation.is_friend == Some(true) {
            friends.insert(t.id.clone());
        }
    }
    Ok((friends, groups))
}

/// Membership delta between a cached roster id set and a fetched one: `(added, removed)`.
///
/// Only membership ids are compared, never names or avatars - profile freshness
/// belongs to the profile loop. An empty fetch is indistinguishable from a failed
/// or partial fetch, so it proposes no removals and can never wipe the cached roster.
pub fn roster_membership_delta(
    cached: &std::collections::HashSet<String>,
    fetched: &std::collections::HashSet<String>,
) -> (Vec<String>, Vec<String>) {
    if fetched.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut added: Vec<String> = fetched.difference(cached).cloned().collect();
    let mut removed: Vec<String> = cached.difference(fetched).cloned().collect();
    added.sort();
    removed.sort();
    (added, removed)
}

/// Detect Official Account / System account status from Zalo wire profile (`type >= 1` or object `oaInfo`).
pub fn profile_is_oa(v: &Value) -> Option<bool> {
    if let Some(ty) = v.get("type").and_then(|val| match val {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }) {
        return Some(ty >= 1);
    }
    if v.get("oaInfo").is_some_and(Value::is_object) {
        return Some(true);
    }
    None
}

fn parse_thread(v: &Value) -> Option<Thread> {
    let id = pick_str(
        v,
        &["userId", "uid", "id", "friendId", "globalId", "groupId"],
    )?;
    let picked_name = pick_str(v, &["displayName", "zaloName", "display_name", "name"])
        .or_else(|| {
            v.get("profile_displayName")
                .or_else(|| v.get("profile").and_then(|p| p.get("displayName")))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|s| !s.trim().is_empty());
    let contact_name = picked_name.is_some();
    let name = picked_name.unwrap_or_else(|| id.clone());
    let avatar = pick_str(v, &["avatar", "avt", "profile_avatar"]);
    let is_group = is_group_flag(v);
    let is_oa = if !is_group { profile_is_oa(v) } else { None };
    let time = v
        .get("lastActionTime")
        .and_then(|val| match val {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.parse::<i64>().ok(),
            _ => None,
        })
        .map(crate::clock::message_time)
        .unwrap_or_default();

    Some(Thread {
        presentation: SidebarPresentation {
            contact_name,
            is_oa,
            ..Default::default()
        },
        unread: Default::default(),
        id,
        name,
        preview: String::new(),
        time,
        avatar,
        is_group,
        messages: Vec::new(),
        vanish: None,
    })
}

pub(crate) fn pick_str(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        match v.get(*k) {
            Some(Value::String(s)) if !s.trim().is_empty() => return Some(s.clone()),
            Some(Value::Number(n)) => return Some(n.to_string()),
            _ => {}
        }
    }
    None
}

/// Allocate a millisecond-shaped request ID once per send, including simultaneous sends.
pub(crate) fn next_client_message_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST_ID: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let previous = LAST_ID
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
            Some(now.max(last.saturating_add(1)))
        })
        .unwrap_or_else(|last| last);
    now.max(previous.saturating_add(1))
}

/// A client id the GUI reserved for an optimistic send bubble.
struct ReservedSendId {
    thread_id: String,
    payload_key: String,
    id: u64,
    reserved_at: std::time::Instant,
}

/// How long a reservation may wait for its send command before it is ignored.
const RESERVED_SEND_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// Upper bound on live reservations; the oldest entry is pruned past it.
const RESERVED_SEND_CAP: usize = 32;

static RESERVED_SEND_IDS: std::sync::Mutex<Vec<ReservedSendId>> =
    std::sync::Mutex::new(Vec::new());

/// Reservation key for a text or quote send.
pub(crate) fn send_reservation_key_text(text: &str) -> String {
    format!("text:{}", text.trim())
}

/// Reservation key for a sticker send.
pub(crate) fn send_reservation_key_sticker(sticker_id: u64, cate_id: u64) -> String {
    format!("sticker:{cate_id}:{sticker_id}")
}

/// Reservation key for a contact-card send.
pub(crate) fn send_reservation_key_contact(contact_uid: &str) -> String {
    format!("contact:{}", contact_uid.trim())
}
/// Reservation key for a GIF send, matching by Giphy id when present and by
/// the original media URL otherwise (forwarded GIFs carry no Giphy id here).
pub(crate) fn send_reservation_key_gif(gif_id: &str, href: &str) -> String {
    if gif_id.trim().is_empty() {
        format!("gif:{href}")
    } else {
        format!("gif:{gif_id}")
    }
}

/// Reserve `id` for the next matching send, so its wire `cliMsgId` equals the
/// optimistic bubble's id and a late acknowledgement dedupes onto that bubble.
///
/// The preferred path is a carried `client_message_id` on the send command
/// itself (see [`resolve_send_client_id`]), which also crosses IPC in remote
/// mode. This reservation is the standalone fallback for senders that carry
/// no id: the worker's send handlers take it by matching
/// `(thread_id, payload_key)`. Best effort by design: a reservation expires
/// after [`RESERVED_SEND_TTL`] and an identical payload sent concurrently
/// can consume it first. In-memory only, never persisted; in remote mode
/// the daemon is another process and cannot see it, so remote senders must
/// carry the id explicitly.
pub(crate) fn reserve_send_client_id(thread_id: &str, payload_key: &str, id: u64) {
    let Ok(mut reserved) = RESERVED_SEND_IDS.lock() else {
        return;
    };
    let now = std::time::Instant::now();
    reserved.retain(|r| r.reserved_at.elapsed() < RESERVED_SEND_TTL && r.id != id);
    if reserved.len() >= RESERVED_SEND_CAP {
        reserved.remove(0);
    }
    reserved.push(ReservedSendId {
        thread_id: thread_id.to_string(),
        payload_key: payload_key.to_string(),
        id,
        reserved_at: now,
    });
}

/// Resolve the `cliMsgId` for one text or quote send.
///
/// A non-empty `carried` id (the optimistic bubble's id, transported on the
/// command itself) wins verbatim and skips the reservation-or-mint fallback,
/// so a retry reuses the bubble's original id unchanged — including across
/// IPC, where the daemon-side worker cannot see this process's reservations.
/// An empty or unparseable carried id keeps the standalone behaviour: take
/// a matching reservation, otherwise mint a fresh id. Honouring a carried id
/// also removes its matching reservation, so a later empty-carried send of
/// the same payload cannot reuse that id.
pub(crate) fn resolve_send_client_id(
    carried: &str,
    thread_id: &str,
    payload_key: &str,
) -> u64 {
    if let Some(id) = carried
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|id| *id != 0)
    {
        remove_send_client_id(thread_id, payload_key, id);
        return id;
    }
    take_send_client_id(thread_id, payload_key).unwrap_or_else(next_client_message_id)
}

/// Take the oldest live reservation for this send, if the GUI made one.
pub(crate) fn take_send_client_id(thread_id: &str, payload_key: &str) -> Option<u64> {
    let mut reserved = RESERVED_SEND_IDS.lock().ok()?;
    let pos = reserved.iter().position(|r| {
        r.thread_id == thread_id
            && r.payload_key == payload_key
            && r.reserved_at.elapsed() < RESERVED_SEND_TTL
    })?;
    Some(reserved.remove(pos).id)
}

/// Remove the reservation exactly matching `(thread_id, payload_key, id)`.
pub(crate) fn remove_send_client_id(thread_id: &str, payload_key: &str, id: u64) {
    let Ok(mut reserved) = RESERVED_SEND_IDS.lock() else {
        return;
    };
    reserved.retain(|r| {
        !(r.thread_id == thread_id && r.payload_key == payload_key && r.id == id)
    });
}

/// Convert inline Markdown (`**bold**`, `__underline__`, `~~strikethrough~~`, `*italic*`) and
/// line-prefix styles (`## `, `- `, `1. `) into Zalo PC's native `(clean_text, Option<textProperties>)`
/// format (`{"styles":[{"start":N,"len":M,"st":"b,i,u,s,f_18,lst_1,lst_2"}],"ver":0}` in `compact-app-pc.js`).
pub fn extract_zalo_rtf_text_properties(raw: &str) -> (String, Option<String>) {
    let mut out_text = String::with_capacity(raw.len());
    let mut styles: Vec<Value> = Vec::new();

    let lines: Vec<&str> = raw.split('\n').collect();
    for (line_idx, raw_line) in lines.iter().enumerate() {
        if line_idx > 0 {
            out_text.push('\n');
        }
        let mut line = *raw_line;
        let mut line_tags: Vec<&'static str> = Vec::new();
        if let Some(rest) = line.strip_prefix("### ") {
            line = rest;
            line_tags.push("b");
            line_tags.push("f_16");
        } else if let Some(rest) = line.strip_prefix("## ") {
            line = rest;
            line_tags.push("b");
            line_tags.push("f_18");
        } else if let Some(rest) = line.strip_prefix("# ") {
            line = rest;
            line_tags.push("b");
            line_tags.push("f_18");
        } else if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            line = rest;
            line_tags.push("lst_1");
        } else if let Some(rest) = line.strip_prefix("1. ") {
            line = rest;
            line_tags.push("lst_2");
        }

        let line_start_u16 = out_text.encode_utf16().count();
        let mut rest = line;
        while !rest.is_empty() {
            let mut matched_span = false;
            for (delim, st_tag) in [("`", ""), ("**", "b"), ("__", "u"), ("~~", "s"), ("*", "i")] {
                if rest.starts_with(delim) {
                    let dlen = delim.len();
                    let after = &rest[dlen..];
                    if let Some(end_pos) = after.find(delim) {
                        let inner = &after[..end_pos];
                        if !inner.is_empty() && !inner.contains('\n') {
                            let span_start = out_text.encode_utf16().count();
                            let span_len = inner.encode_utf16().count();
                            out_text.push_str(inner);
                            if !st_tag.is_empty() && span_len > 0 {
                                styles.push(json!({
                                    "start": span_start,
                                    "len": span_len,
                                    "st": st_tag,
                                }));
                            }
                            rest = &after[end_pos + dlen..];
                            matched_span = true;
                            break;
                        }
                    }
                }
            }
            if matched_span {
                continue;
            }
            let mut chars = rest.chars();
            if let Some(ch) = chars.next() {
                out_text.push(ch);
                rest = chars.as_str();
            } else {
                break;
            }
        }
        let line_len_u16 = out_text
            .encode_utf16()
            .count()
            .saturating_sub(line_start_u16);
        if !line_tags.is_empty() && line_len_u16 > 0 {
            styles.push(json!({
                "start": line_start_u16,
                "len": line_len_u16,
                "st": line_tags.join(","),
            }));
        }
    }

    if styles.is_empty() {
        (raw.to_string(), None)
    } else {
        let prop_str = json!({
            "styles": styles,
            "ver": 0,
        })
        .to_string();
        (out_text, Some(prop_str))
    }
}

/// Reconstruct Markdown markers from Zalo's incoming `rtf` object (`{"action":"rtf","title":...,"params":"{\"styles\":[...]}"}`)
/// so incoming rich-text messages sent from official Zalo PC / Mobile render with bold, underline, strikethrough, and lists.
fn format_incoming_zalo_rtf(title: &str, params_str: &str) -> String {
    let Ok(p_val) = serde_json::from_str::<Value>(params_str.trim()) else {
        return title.to_string();
    };
    let Some(styles) = p_val.get("styles").and_then(Value::as_array) else {
        return title.to_string();
    };
    if styles.is_empty() {
        return title.to_string();
    }
    let u16_units: Vec<u16> = title.encode_utf16().collect();
    let mut spans: Vec<(usize, usize, String)> = styles
        .iter()
        .filter_map(|s| {
            let start = s.get("start")?.as_u64()? as usize;
            let len = s.get("len")?.as_u64()? as usize;
            let st = s.get("st")?.as_str()?.to_string();
            if len > 0 && start + len <= u16_units.len() {
                Some((start, start + len, st))
            } else {
                None
            }
        })
        .collect();
    if spans.is_empty() {
        return title.to_string();
    }
    spans.sort_by_key(|x| x.0);
    let mut out = String::with_capacity(title.len() + spans.len() * 4);
    let mut cursor = 0usize;
    for (s, e, st) in spans {
        if s < cursor {
            continue;
        }
        if s > cursor {
            out.push_str(&String::from_utf16_lossy(&u16_units[cursor..s]));
        }
        let seg = String::from_utf16_lossy(&u16_units[s..e]);
        let tags: Vec<&str> = st.split(',').collect();
        let is_bold = tags.contains(&"b") || tags.iter().any(|t| t.starts_with("f_"));
        let is_italic = tags.contains(&"i");
        let is_under = tags.contains(&"u");
        let is_strike = tags.contains(&"s");
        let mut wrapped = seg;
        if is_italic && !is_bold {
            wrapped = format!("*{wrapped}*");
        }
        if is_bold {
            wrapped = format!("**{wrapped}**");
        }
        if is_under {
            wrapped = format!("__{wrapped}__");
        }
        if is_strike {
            wrapped = format!("~~{wrapped}~~");
        }
        out.push_str(&wrapped);
        cursor = e;
    }
    if cursor < u16_units.len() {
        out.push_str(&String::from_utf16_lossy(&u16_units[cursor..]));
    }
    out
}

/// Send a 1-1 text message: `POST {domains.chat}/api/message/sms?{common}`
pub async fn send_message(s: &Session, to_id: &str, text: &str) -> Result<Value> {
    send_message_with_client_id(s, to_id, text, next_client_message_id()).await
}

/// Preserve the request client ID for reconciliation with a later server echo.
pub(crate) async fn send_message_with_client_id(
    s: &Session,
    to_id: &str,
    text: &str,
    now: u64,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let (clean_text, text_props_opt) = extract_zalo_rtf_text_properties(text);
    let mut body = obj(&[
        ("toid", json!(to_id)),
        ("message", json!(clean_text)),
        ("clientId", json!(now)),
        ("imei", json!(s.imei)),
    ]);
    if let (Some(tp), Some(map)) = (text_props_opt, body.as_object_mut()) {
        map.insert("textProperties".into(), json!(tp));
    }
    let params = s.encoded_params(&body)?;

    let host = if s.domains.chat.contains("-msg-chat.")
        || s.domains.chat.contains("tt-chat2-wpa")
        || s.domains.chat.is_empty()
    {
        "https://tt-chat3-wpa.api.zaloapp.com"
    } else {
        &s.domains.chat
    };

    let url = format!("{host}/api/message/sms?{}", COMMON_PARAMS);
    let form = format!("params={params}");
    let resp = s.post_form(&url, form).await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = resp.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = resp
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(crate::session::SessionError::new(code, msg).into());
        }
    }
    Ok(resp)
}

/// Send a group text message: `POST {domains.group}/api/group/sendmsg?{common}`
pub async fn send_group_message(s: &Session, grid: &str, text: &str) -> Result<Value> {
    send_group_message_with_client_id(s, grid, text, next_client_message_id()).await
}

/// Preserve the request client ID for reconciliation with a later server echo.
pub(crate) async fn send_group_message_with_client_id(
    s: &Session,
    grid: &str,
    text: &str,
    now: u64,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let clean_grid = grid
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G');
    let (clean_text, text_props_opt) = extract_zalo_rtf_text_properties(text);
    let mut body = obj(&[
        ("grid", json!(clean_grid)),
        ("message", json!(clean_text)),
        ("clientId", json!(now)),
        ("imei", json!(s.imei)),
        ("visibility", json!(0)),
    ]);
    if let (Some(tp), Some(map)) = (text_props_opt, body.as_object_mut()) {
        map.insert("textProperties".into(), json!(tp));
    }
    let params = s.encoded_params(&body)?;
    let url = format!(
        "{}/api/group/sendmsg?{}",
        s.domains.group,
        COMMON_PARAMS
    );
    let form = format!("params={params}");
    let resp = s.post_form(&url, form).await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = resp.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = resp
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(crate::session::SessionError::new(code, msg).into());
        }
    }
    Ok(resp)
}

/// Format a byte count into a human-readable size string (e.g. `"1.4 MB"`, `"320 KB"`).
pub fn format_file_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Compute the lowercase hex MD5 checksum of a file on disk by streaming in 64 KiB chunks.
pub fn md5_hex_file(path: &std::path::Path) -> std::io::Result<String> {
    use md5::{Digest, Md5};
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut h = Md5::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let out = h.finalize();
    Ok(out.iter().fold(String::with_capacity(32), |mut acc, b| {
        use std::fmt::Write;
        let _ = write!(acc, "{b:02x}");
        acc
    }))
}

/// Read up to `max_len` bytes from `file` into `buf`, looping across short reads until
/// either `max_len` bytes are collected or EOF is reached.
pub fn read_file_chunk(
    file: &mut std::fs::File,
    buf: &mut Vec<u8>,
    max_len: usize,
) -> std::io::Result<usize> {
    use std::io::Read;

    buf.clear();
    if buf.capacity() < max_len {
        buf.reserve(max_len - buf.capacity());
    }
    buf.resize(max_len, 0);
    let mut total = 0usize;
    while total < max_len {
        let n = file.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    buf.truncate(total);
    Ok(total)
}

/// How long `send_attachment` waits for the `file_done` control event of an async file upload.
pub(crate) const FILE_DONE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
/// How long an unclaimed `file_done` event is kept for a waiter that registers late.
const FILE_DONE_EARLY_TTL: std::time::Duration = std::time::Duration::from_secs(120);

/// Async file uploads waiting for their `act_type: "file_done"` control event, keyed by `fileId`.
///
/// `asyncfile/upload` only returns a `fileId`; Zalo pushes the final `fileUrl` later over the
/// WebSocket (`cmd 601`) or `lp_control`, and `asyncfile/msg` is rejected without it.
#[derive(Default)]
struct FileDoneRegistry {
    waiters: std::collections::HashMap<String, tokio::sync::oneshot::Sender<String>>,
    /// Events that arrived before their waiter registered (`fileId` -> (`fileUrl`, received at)).
    early: std::collections::HashMap<String, (String, std::time::Instant)>,
}

static FILE_DONE_REGISTRY: std::sync::LazyLock<std::sync::Mutex<FileDoneRegistry>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(FileDoneRegistry::default()));

/// Set once any control-event consumer (WebSocket or `lp_control` poll) feeds `file_done` events,
/// so front-ends without one (TUI) skip the wait instead of stalling for `FILE_DONE_TIMEOUT`.
static FILE_DONE_LISTENER_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn file_id_key(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Parse `act_type: "file_done"` items (`{fileId, data: {url}}`) into `(fileId, fileUrl)` pairs.
pub fn extract_file_done_controls(data_node: &Value) -> Vec<(String, String)> {
    let mut candidates: Vec<&Value> = Vec::new();
    if let Some(arr) = data_node.get("controls").and_then(Value::as_array) {
        candidates.extend(arr.iter());
    } else if let Some(arr) = data_node.as_array() {
        for item in arr {
            if let Some(sub) = item.get("controls").and_then(Value::as_array) {
                candidates.extend(sub.iter());
            } else {
                candidates.push(item);
            }
        }
    } else {
        candidates.push(data_node);
    }

    let mut out = Vec::new();
    for item in candidates {
        let c = item.get("content").unwrap_or(item);
        if c.get("act_type").and_then(Value::as_str) != Some("file_done") {
            continue;
        }
        let raw_data = c.get("data").unwrap_or(&Value::Null);
        let parsed_data: Value;
        let d = if let Some(s) = raw_data.as_str() {
            parsed_data = serde_json::from_str::<Value>(s).unwrap_or(Value::Null);
            &parsed_data
        } else {
            raw_data
        };
        let Some(file_id) = c
            .get("fileId")
            .or_else(|| d.get("fileId"))
            .and_then(file_id_key)
        else {
            continue;
        };
        let Some(url) = pick_str(d, &["url", "fileUrl"]) else {
            continue;
        };
        out.push((file_id, url));
    }
    out
}

/// Resolve pending async file uploads from a decrypted control payload (WebSocket `cmd 601` or
/// `lp_control`). Unclaimed events are kept briefly for uploads whose waiter registers late.
pub fn dispatch_file_done_controls(data_node: &Value) {
    FILE_DONE_LISTENER_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
    let events = extract_file_done_controls(data_node);
    if events.is_empty() {
        return;
    }
    let Ok(mut reg) = FILE_DONE_REGISTRY.lock() else {
        crate::logger::log_error("chat::file_done", "registry mutex poisoned");
        return;
    };
    reg.early
        .retain(|_, (_, at)| at.elapsed() < FILE_DONE_EARLY_TTL);
    for (file_id, url) in events {
        match reg.waiters.remove(&file_id) {
            Some(tx) => {
                let _ = tx.send(url);
            }
            None => {
                reg.early.insert(file_id, (url, std::time::Instant::now()));
            }
        }
    }
}

fn register_file_done_waiter(file_id: &str) -> tokio::sync::oneshot::Receiver<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    match FILE_DONE_REGISTRY.lock() {
        Ok(mut reg) => match reg.early.remove(file_id) {
            Some((url, _)) => {
                let _ = tx.send(url);
            }
            None => {
                reg.waiters.insert(file_id.to_string(), tx);
            }
        },
        // Dropping `tx` makes the receiver resolve immediately with an error.
        Err(_) => crate::logger::log_error("chat::file_done", "registry mutex poisoned"),
    }
    rx
}

/// Wait up to `timeout` for the `file_done` event of `file_id`; `None` on timeout.
async fn wait_for_file_done(file_id: &str, timeout: std::time::Duration) -> Option<String> {
    let rx = register_file_done_waiter(file_id);
    let res = tokio::time::timeout(timeout, rx).await;
    if let Ok(mut reg) = FILE_DONE_REGISTRY.lock() {
        reg.waiters.remove(file_id);
    }
    res.ok().and_then(Result::ok)
}

/// Upload and send a photo, video, or general file attachment to a 1-1 or group conversation.
///
/// Implements Zalo PC 26.10.11's two-stage chunked upload (`photo_original/upload` -> `photo_original/send`
/// for images; `asyncfile/upload` -> `asyncfile/msg` for videos/files) with automatic fallback to
/// single-shot `message/photo` (`11152`) and `message/sharefile_full` (`11146`).
pub async fn send_attachment(
    s: &Session,
    to_id: &str,
    is_group: bool,
    file_path: &std::path::Path,
    caption: &str,
) -> Result<(Value, ChatMessage)> {
    send_attachment_ext(s, to_id, is_group, file_path, caption, true).await
}

/// [`send_attachment`] preserving the request client ID for reconciliation
/// with a later server echo, mirroring [`send_sticker_with_client_id`].
///
/// # Errors
/// Same as [`send_attachment`].
pub async fn send_attachment_with_client_id(
    s: &Session,
    to_id: &str,
    is_group: bool,
    file_path: &std::path::Path,
    caption: &str,
    client_id: u64,
) -> Result<(Value, ChatMessage)> {
    send_attachment_in_layout_with_client_id(
        s,
        to_id,
        is_group,
        file_path,
        caption,
        true,
        None,
        None,
        Some(client_id),
    )
    .await
}

/// How one queued attachment is sent: the composer's per-item override or the
/// extension-based default.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SendKind {
    /// Classify by file extension, as the send path always did.
    #[default]
    Auto,
    /// Upload through the photo path.
    Photo,
    /// Upload through the file/document path, never as a video.
    File,
    /// Upload through the video path.
    Video,
}

/// One queued attachment travelling from the composer to the send path.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SendAttachmentItem {
    /// Composer-local id for this send; the progress seam keys on it.
    pub id: u64,
    /// File to upload, already recompressed when the composer asked for it.
    pub path: std::path::PathBuf,
    /// Send-kind override chosen on the pending tile.
    pub kind: SendKind,
}

/// Per-chunk upload progress seam.
///
/// The chat-loop workstream owns the upload progress loop, cancellation and send
/// preflight; the send path only reports acknowledged chunk bytes here so that work
/// can attach without reshaping the send signatures again.
pub trait UploadProgress: Send + Sync {
    /// Bytes of `item_id` acknowledged by the server after a chunk upload.
    fn on_chunk(&self, item_id: u64, uploaded: u64, total: u64);

    /// Chunk-level progress with exact chunk counts.
    ///
    /// The default keeps byte-only implementations working; a queue that shows
    /// per-chunk state overrides it to receive the counts.
    fn on_chunk_detailed(&self, item_id: u64, progress: UploadChunkProgress) {
        self.on_chunk(item_id, progress.done_bytes, progress.total_bytes);
    }

    /// Whether the upload queue asked this send to stop.
    ///
    /// The send path checks it at chunk boundaries only, never mid-request.
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Album ("group layout") membership for one photo in a multi-photo send.
///
/// Field names follow zca-js `sendMessage.ts` (Zalo Web); see
/// `re-notes/38_photo_album_group_layout.md`. Every photo of one album shares `id`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MediaGroupLayout {
    /// Shared album identifier; zca-js uses the send-time Unix milliseconds.
    pub id: String,
    /// Zero-based position of this photo inside the album.
    pub index: u32,
    /// Number of photos in the album.
    pub total: u32,
}

/// Parse `params` from a message `content`; both may arrive as an object or a JSON string.
fn content_params(content: &Value) -> Option<Value> {
    let parse_json = |v: &Value| -> Option<Value> {
        match v {
            Value::String(s) if s.trim_start().starts_with('{') => serde_json::from_str(s).ok(),
            Value::Object(_) => Some(v.clone()),
            _ => None,
        }
    };
    let content = parse_json(content)?;
    content.get("params").and_then(parse_json)
}

/// Read a photo's declared pixel size from `content.params` (`width`, `height`), as numbers
/// or numeric strings. Returns `None` unless both are positive.
pub fn photo_size_from_content(content: &Value) -> Option<[u32; 2]> {
    params_size(content, "width", "height")
}

/// Read a video's declared pixel size from `content.params` (`video_width`, `video_height`,
/// the fields Zalo's web client reads for `MSG_VIDEO`).
pub fn video_size_from_content(content: &Value) -> Option<[u32; 2]> {
    params_size(content, "video_width", "video_height")
}

/// Read a video's declared length from message content (`duration`/`dur`, milliseconds -
/// the unit Zalo's web client and our own video forward params use). Accepts both shapes seen
/// in the tree: `content.params.duration` on the live wire and a top-level `content.duration`
/// from Sync V2 normalization. Returns `None` unless positive.
pub fn video_duration_ms_from_content(content: &Value) -> Option<u64> {
    let pick = |v: &Value| -> Option<u64> {
        v.as_u64()
            .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
            .or_else(|| v.as_f64().map(|f| f.round() as u64))
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    };
    let params = content_params(content);
    let root = parse_embedded_json(content);
    params
        .as_ref()
        .and_then(|p| p.get("duration").or_else(|| p.get("dur")).and_then(pick))
        .or_else(|| {
            root.as_ref()
                .and_then(|r| r.get("duration").or_else(|| r.get("dur")))
                .and_then(pick)
        })
        .filter(|&n| n > 0)
}

fn params_size(content: &Value, width_key: &str, height_key: &str) -> Option<[u32; 2]> {
    let params = content_params(content)?;
    let dim = |key: &str| -> Option<u32> {
        let v = params.get(key)?;
        let n = v
            .as_u64()
            .or_else(|| v.as_f64().map(|f| f.round() as u64))
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))?;
        u32::try_from(n).ok().filter(|&n| n > 0)
    };
    Some([dim(width_key)?, dim(height_key)?])
}

impl MediaGroupLayout {
    /// Build the layout for photo `index` of `total`, all sharing `id`.
    pub fn new(id: impl Into<String>, index: u32, total: u32) -> Self {
        Self {
            id: id.into(),
            index,
            total,
        }
    }

    /// Read album membership from an incoming photo's `content` (object or JSON string), whose
    /// `params` carries `group_layout_id`, `is_group_layout` and `id_in_group`. Returns `None`
    /// for photos sent on their own.
    pub fn from_content(content: &Value) -> Option<Self> {
        let params = content_params(content)?;
        let as_u64 = |key_snake: &str, key_camel: &str| -> Option<u64> {
            let v = params.get(key_snake).or_else(|| params.get(key_camel))?;
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                .or_else(|| v.as_bool().map(u64::from))
        };
        if as_u64("is_group_layout", "isGroupLayout").unwrap_or(0) == 0 {
            return None;
        }
        let id = pick_str(&params, &["group_layout_id", "groupLayoutId"])
            .or_else(|| as_u64("group_layout_id", "groupLayoutId").map(|n| n.to_string()))
            .filter(|s| !s.is_empty() && s != "0")?;
        let index = as_u64("id_in_group", "idInGroup").unwrap_or(0) as u32;
        let total = as_u64("total_item_in_group", "totalItemInGroup").unwrap_or(0) as u32;
        Some(Self { id, index, total })
    }

    /// Insert the album fields into a `photo_original/send` params object.
    pub fn apply_to(&self, params: &mut serde_json::Map<String, Value>) {
        params.insert("groupLayoutId".into(), json!(self.id));
        params.insert("isGroupLayout".into(), json!(1));
        params.insert("idInGroup".into(), json!(self.index));
        params.insert("totalItemInGroup".into(), json!(self.total));
        params.insert(
            "extMsgProp".into(),
            json!(json!({ "groupMediaMsg": { "groupLayoutId": self.id } }).to_string()),
        );
    }
}

pub(crate) fn probe_mp4_metadata(bytes: &[u8]) -> Option<(u64, u32, u32)> {
    fn read_be_u32(b: &[u8], off: usize) -> Option<u32> {
        let s = b.get(off..off + 4)?;
        Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn read_be_u64(b: &[u8], off: usize) -> Option<u64> {
        let s = b.get(off..off + 8)?;
        Some(u64::from_be_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
    fn iter_boxes(buf: &[u8], mut f: impl FnMut([u8; 4], &[u8])) {
        let mut pos = 0usize;
        while pos + 8 <= buf.len() {
            let Some(size32) = read_be_u32(buf, pos) else {
                break;
            };
            let fourcc = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
            let (hdr, total) = if size32 == 1 {
                let Some(ext) = read_be_u64(buf, pos + 8) else {
                    break;
                };
                (16usize, usize::try_from(ext).unwrap_or(buf.len() - pos))
            } else if size32 == 0 {
                (8usize, buf.len() - pos)
            } else {
                (8usize, size32 as usize)
            };
            if total < hdr {
                break;
            }
            let end = pos.saturating_add(total).min(buf.len());
            if let Some(payload) = buf.get(pos + hdr..end) {
                f(fourcc, payload);
            }
            if end <= pos {
                break;
            }
            pos = end;
        }
    }

    let mut duration_ms = 0u64;
    let mut width = 0u32;
    let mut height = 0u32;
    iter_boxes(bytes, |fourcc, payload| {
        if &fourcc == b"moov" {
            iter_boxes(payload, |sub_id, sub_payload| {
                if &sub_id == b"mvhd" && !sub_payload.is_empty() {
                    let ver = sub_payload[0];
                    if ver == 0 {
                        if let (Some(ts), Some(dur)) =
                            (read_be_u32(sub_payload, 12), read_be_u32(sub_payload, 16))
                        {
                            if ts > 0 {
                                duration_ms = (dur as u64).saturating_mul(1000) / ts as u64;
                            }
                        }
                    } else if ver == 1 {
                        if let (Some(ts), Some(dur)) =
                            (read_be_u32(sub_payload, 20), read_be_u64(sub_payload, 24))
                        {
                            if ts > 0 {
                                duration_ms = dur.saturating_mul(1000) / ts as u64;
                            }
                        }
                    }
                } else if &sub_id == b"trak" && width == 0 && height == 0 {
                    iter_boxes(sub_payload, |trak_id, trak_payload| {
                        if &trak_id == b"tkhd" && !trak_payload.is_empty() && width == 0 {
                            let ver = trak_payload[0];
                            let off = if ver == 0 { 76 } else { 88 };
                            if let (Some(w_fx), Some(h_fx)) = (
                                read_be_u32(trak_payload, off),
                                read_be_u32(trak_payload, off + 4),
                            ) {
                                let w = w_fx >> 16;
                                let h = h_fx >> 16;
                                if w > 0 && h > 0 {
                                    width = w;
                                    height = h;
                                }
                            }
                        }
                    });
                }
            });
        }
    });

    if width > 0 && height > 0 || duration_ms > 0 {
        Some((duration_ms, width, height))
    } else {
        None
    }
}

/// Scan top-level MP4 boxes on disk without reading huge `mdat` payloads into RAM,
/// loading only the `moov` box (bounded at 8 MiB) for metadata parsing.
fn probe_mp4_metadata_from_file(path: &std::path::Path) -> Option<(u64, u32, u32)> {
    use std::io::{Read, Seek, SeekFrom};

    const MAX_MOOV_BYTES: u64 = 8 * 1024 * 1024;
    let mut file = std::fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let mut pos = 0u64;
    let mut header = [0u8; 8];
    let mut ext_hdr = [0u8; 8];

    while pos.saturating_add(8) <= file_len {
        file.seek(SeekFrom::Start(pos)).ok()?;
        file.read_exact(&mut header).ok()?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let fourcc = [header[4], header[5], header[6], header[7]];
        let (hdr_len, total_len) = if size32 == 1 {
            if pos.saturating_add(16) > file_len {
                break;
            }
            file.read_exact(&mut ext_hdr).ok()?;
            (16u64, u64::from_be_bytes(ext_hdr))
        } else if size32 == 0 {
            (8u64, file_len.saturating_sub(pos))
        } else {
            (8u64, size32 as u64)
        };
        if total_len < hdr_len {
            break;
        }
        let end = pos.saturating_add(total_len).min(file_len);
        let box_len = end.saturating_sub(pos);
        if &fourcc == b"moov" && box_len <= MAX_MOOV_BYTES {
            file.seek(SeekFrom::Start(pos)).ok()?;
            let mut moov_buf = vec![0u8; box_len as usize];
            file.read_exact(&mut moov_buf).ok()?;
            return probe_mp4_metadata(&moov_buf);
        }
        if end <= pos {
            break;
        }
        pos = end;
    }
    None
}

pub(crate) fn probe_video_metadata(path: &std::path::Path) -> (u64, u32, u32) {
    if let Some((dur, w, h)) = probe_mp4_metadata_from_file(path) {
        return (
            dur,
            if w > 0 { w } else { 1280 },
            if h > 0 { h } else { 720 },
        );
    }
    let mut cmd = std::process::Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
    ])
    .arg(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    if let Ok(out) = cmd.output() {
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            let mut nums = txt.lines().filter_map(|l| l.trim().parse::<f64>().ok());
            let w = nums.next().map(|v| v as u32).unwrap_or(0);
            let h = nums.next().map(|v| v as u32).unwrap_or(0);
            let dur = nums.next().map(|v| (v * 1000.0).max(0.0) as u64).unwrap_or(0);
            if w > 0 || h > 0 || dur > 0 {
                return (
                    dur,
                    if w > 0 { w } else { 1280 },
                    if h > 0 { h } else { 720 },
                );
            }
        }
    }
    (0, 1280, 720)
}

fn generate_video_thumbnail_jpeg(
    video_path: &std::path::Path,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    for ss in ["00:00:00.5", "0"] {
        let mut cmd = std::process::Command::new("ffmpeg");
        cmd.args(["-y", "-ss", ss, "-i"])
            .arg(video_path)
            .args([
                "-vframes",
                "1",
                "-vf",
                "scale=640:-2",
                "-f",
                "image2",
                "-vcodec",
                "mjpeg",
                "-q:v",
                "4",
                "pipe:1",
            ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        if let Ok(out) = cmd.output() {
            if out.status.success() && !out.stdout.is_empty() {
                return Some(out.stdout);
            }
        }
    }

    let (tw, th) = if height > width { (270u32, 480u32) } else { (480u32, 270u32) };
    let mut img = image::RgbImage::from_pixel(tw, th, image::Rgb([24, 30, 42]));
    let cx = (tw / 2) as i32;
    let cy = (th / 2) as i32;
    let half_h = 26i32;
    for dy in -half_h..=half_h {
        let span = ((half_h - dy.abs()) * 42) / half_h.max(1);
        for dx in -12..=(-12 + span) {
            let px = cx + dx;
            let py = cy + dy;
            if px >= 0 && px < tw as i32 && py >= 0 && py < th as i32 {
                img.put_pixel(px as u32, py as u32, image::Rgb([238, 242, 248]));
            }
        }
    }
    let mut buf = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Jpeg)
        .ok()?;
    Some(buf)
}

async fn upload_video_thumbnail(
    s: &Session,
    file_host: &str,
    clean_target: &str,
    is_group: bool,
    target_type: u8,
    client_id: u64,
    jpeg_bytes: &[u8],
) -> Option<String> {
    let upload_ep = if is_group {
        "/api/group/photo_original/upload"
    } else {
        "/api/message/photo_original/upload"
    };
    let mut m = serde_json::Map::new();
    m.insert("totalChunk".into(), json!(1));
    m.insert("fileName".into(), json!("video_thumb.jpg"));
    m.insert("clientId".into(), json!(client_id.saturating_add(1)));
    m.insert("totalSize".into(), json!(jpeg_bytes.len() as u64));
    m.insert("imei".into(), json!(s.imei));
    m.insert("isE2EE".into(), json!(0));
    m.insert("jxl".into(), json!(0));
    m.insert("chunkId".into(), json!(1));
    if is_group {
        m.insert("grid".into(), json!(clean_target));
    } else {
        m.insert("toid".into(), json!(clean_target));
    }
    let params = s.encoded_params(&Value::Object(m)).ok()?;
    let url = format!(
        "{file_host}{upload_ep}?{}&params={params}&type={target_type}",
        COMMON_PARAMS
    );
    let up_raw = s
        .post_multipart(&url, "chunkContent", "video_thumb.jpg", "image/jpeg", jpeg_bytes)
        .await
        .ok()?;
    let dec = s.maybe_decrypt(up_raw, s.session_key_bytes()).await;
    let data_node = dec.get("data").unwrap_or(&dec);
    pick_str(data_node, &["normalUrl", "thumbUrl", "hdUrl", "oriUrl", "url"])
}

pub(crate) fn build_native_video_forward_params(
    clean_target: &str,
    is_group: bool,
    client_id: u64,
    imei: &str,
    video_url: &str,
    thumb_url: &str,
    duration_ms: u64,
    width: u32,
    height: u32,
    file_size: u64,
    caption: &str,
) -> Value {
    let msg_info = json!({
        "videoUrl": video_url,
        "thumbUrl": thumb_url,
        "duration": duration_ms,
        "width": width,
        "height": height,
        "fileSize": file_size,
        "properties": {
            "color": -1,
            "size": -1,
            "type": 1003,
            "subType": 0,
            "ext": {
                "sSrcType": -1,
                "sSrcStr": "",
                "msg_warning_type": 0
            }
        },
        "title": caption.trim(),
    });
    let mut params = serde_json::Map::new();
    if is_group {
        params.insert("grid".into(), json!(clean_target));
        params.insert("visibility".into(), json!(0));
    } else {
        params.insert("toId".into(), json!(clean_target));
    }
    params.insert("clientId".into(), json!(client_id.to_string()));
    params.insert("ttl".into(), json!(0));
    params.insert("zsource".into(), json!(704));
    params.insert("msgType".into(), json!(5));
    params.insert("msgInfo".into(), json!(msg_info.to_string()));
    params.insert("imei".into(), json!(imei));
    Value::Object(params)
}

/// Forward-core parameters for a native contact card (`msgType` 6): the server
/// derives the card echo from `contactUid` alone, so no `ttl`/`zsource` and no
/// title/thumb/href ride along. The 1-1 shape carries `imei`; the group shape
/// carries `grid` + `visibility` instead.
pub(crate) fn build_native_contact_forward_params(
    clean_target: &str,
    is_group: bool,
    client_id: u64,
    imei: &str,
    contact_uid: &str,
) -> Value {
    let msg_info = json!({
        "contactUid": contact_uid.trim(),
    });
    let mut params = serde_json::Map::new();
    if is_group {
        params.insert("grid".into(), json!(clean_target));
        params.insert("visibility".into(), json!(0));
    } else {
        params.insert("toId".into(), json!(clean_target));
        params.insert("imei".into(), json!(imei));
    }
    params.insert("msgType".into(), json!(6));
    params.insert("clientId".into(), json!(client_id.to_string()));
    params.insert("msgInfo".into(), json!(msg_info.to_string()));
    Value::Object(params)
}

/// [`send_attachment`] with an explicit HD flag and no album membership.
pub async fn send_attachment_ext(
    s: &Session,
    to_id: &str,
    is_group: bool,
    file_path: &std::path::Path,
    caption: &str,
    is_original_hd: bool,
) -> Result<(Value, ChatMessage)> {
    send_attachment_in_layout(s, to_id, is_group, file_path, caption, is_original_hd, None, None)
        .await
}

/// Chunk-level progress of one attachment upload, reported after every uploaded chunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadChunkProgress {
    pub done_chunks: u64,
    pub total_chunks: u64,
    pub done_bytes: u64,
    pub total_bytes: u64,
}

/// Cancellation and progress hooks threaded through one attachment upload.
///
/// The cancel flag is shared with the GUI upload queue: the UI only flips the
/// [`AtomicBool`](std::sync::atomic::AtomicBool), while the upload loop checks it
/// between chunks (never mid-request), so a cancelled send stops at a chunk
/// boundary and already-uploaded chunks are not resent.
#[derive(Clone)]
pub struct UploadMonitor {
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    progress: std::sync::Arc<dyn Fn(UploadChunkProgress) + Send + Sync>,
}

impl UploadMonitor {
    /// Build a monitor over a shared cancel flag and a progress callback.
    pub fn new(
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
        progress: impl Fn(UploadChunkProgress) + Send + Sync + 'static,
    ) -> Self {
        Self {
            cancel,
            progress: std::sync::Arc::new(progress),
        }
    }

    /// Whether the upload queue asked this send to stop.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Report one finished chunk to the queue.
    pub fn report(&self, progress: UploadChunkProgress) {
        (self.progress)(progress);
    }

    /// Stop at the next chunk boundary when the queue cancelled this send.
    ///
    /// # Errors
    /// Returns [`UploadCancelled`] when the cancel flag is set.
    pub fn check_cancel(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(UploadCancelled.into())
        } else {
            Ok(())
        }
    }
}

impl UploadProgress for UploadMonitor {
    fn on_chunk(&self, _item_id: u64, uploaded: u64, total: u64) {
        // Byte-only fallback: the panel's fraction falls back to bytes when
        // the chunk counts are unknown.
        self.report(UploadChunkProgress {
            done_chunks: 0,
            total_chunks: 0,
            done_bytes: uploaded,
            total_bytes: total,
        });
    }

    fn on_chunk_detailed(&self, _item_id: u64, progress: UploadChunkProgress) {
        self.report(progress);
    }

    fn is_cancelled(&self) -> bool {
        UploadMonitor::is_cancelled(self)
    }
}

/// Marker error for an attachment upload stopped by the queue's cancel token.
#[derive(Clone, Copy, Debug, Default)]
pub struct UploadCancelled;

impl std::fmt::Display for UploadCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "đã hủy tải lên")
    }
}

impl std::error::Error for UploadCancelled {}

/// Cancel check for the optional progress seam, so the upload loops stay readable.
fn check_upload_cancel(progress: Option<&dyn UploadProgress>) -> Result<()> {
    match progress {
        Some(p) if p.is_cancelled() => Err(UploadCancelled.into()),
        _ => Ok(()),
    }
}

/// Photo extensions the `photo_original` endpoint accepts without conversion.
const NATIVE_PHOTO_EXTS: [&str; 6] = ["png", "jpg", "jpeg", "webp", "gif", "bmp"];

/// A temporary JPEG prepared for one photo send; the file is deleted on drop.
struct PreparedPhotoUpload {
    path: std::path::PathBuf,
    ext: String,
}

impl Drop for PreparedPhotoUpload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// How the photo upload path may use an image file.
enum PhotoUploadPrep {
    /// Upload the original file unchanged.
    Original,
    /// Upload a temporary JPEG instead (converted or rotated; the original is untouched).
    Prepared(PreparedPhotoUpload),
    /// No uploadable JPEG could be produced: send the file as a document instead.
    Unusable,
}

/// Above this size an EXIF-rotated JPEG is sent unrotated rather than decoded into memory.
const MAX_EXIF_ROTATE_BYTES: u64 = 96 * 1024 * 1024;

/// Prepare an image for the photo endpoint on a blocking thread: JPEGs carrying an EXIF
/// orientation are rotated upright and formats the endpoint cannot take (HEIC/AVIF/JXL/TIFF...)
/// are transcoded to JPEG through the system ffmpeg. Never lets raw non-JPEG bytes reach the
/// photo path: without ffmpeg the caller falls back to the document path.
async fn prepare_photo_upload(path: &std::path::Path, ext: &str) -> PhotoUploadPrep {
    let path = path.to_path_buf();
    let ext = ext.to_string();
    tokio::task::spawn_blocking(move || prepare_photo_upload_blocking(&path, &ext))
        .await
        .unwrap_or(PhotoUploadPrep::Unusable)
}

fn prepare_photo_upload_blocking(path: &std::path::Path, ext: &str) -> PhotoUploadPrep {
    let is_jpeg = matches!(ext, "jpg" | "jpeg");
    let native = NATIVE_PHOTO_EXTS.contains(&ext);
    let orientation = if is_jpeg {
        jpeg_exif_orientation_from_file(path)
    } else {
        None
    };
    if native && (!is_jpeg || orientation.unwrap_or(1) <= 1) {
        return PhotoUploadPrep::Original;
    }
    let jpeg_bytes = if is_jpeg {
        match orientation.filter(|o| (2..=8).contains(o)) {
            Some(o) => match rotate_photo_upright(path, o) {
                Some(bytes) => Some(bytes),
                None => return PhotoUploadPrep::Original,
            },
            None => None,
        }
    } else {
        transcode_photo_to_jpeg(path)
    };
    let Some(jpeg_bytes) = jpeg_bytes else {
        return PhotoUploadPrep::Unusable;
    };
    let Some(temp_path) = photo_temp_path() else {
        return PhotoUploadPrep::Unusable;
    };
    if std::fs::write(&temp_path, &jpeg_bytes).is_err() {
        let _ = std::fs::remove_file(&temp_path);
        return PhotoUploadPrep::Unusable;
    }
    PhotoUploadPrep::Prepared(PreparedPhotoUpload {
        path: temp_path,
        ext: "jpg".to_string(),
    })
}

/// Unique temp path for a prepared photo under `<media cache>/tmp`.
fn photo_temp_path() -> Option<std::path::PathBuf> {
    static PHOTO_TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = crate::account_manager::ensure_media_cache_dir().join("tmp");
    std::fs::create_dir_all(&dir).ok()?;
    let seq = PHOTO_TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Some(dir.join(format!("send_photo_{}_{seq}.jpg", std::process::id())))
}

/// Transcode one image to JPEG bytes with the system ffmpeg, bounded in time and size.
fn transcode_photo_to_jpeg(input: &std::path::Path) -> Option<Vec<u8>> {
    if !crate::media::is_ffmpeg_available() {
        return None;
    }
    let mut cmd = crate::media::ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(input)
        .args([
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-q:v",
            "2",
            "pipe:1",
        ]);
    crate::media::run_bounded_pipe_command(
        &mut cmd,
        None,
        std::time::Duration::from_secs(20),
        32 * 1024 * 1024,
    )
}

/// Decode a JPEG, apply its EXIF orientation and re-encode it at high quality.
fn rotate_photo_upright(path: &std::path::Path, orientation: u16) -> Option<Vec<u8>> {
    if std::fs::metadata(path).ok()?.len() > MAX_EXIF_ROTATE_BYTES {
        return None;
    }
    let img = image::open(path).ok()?;
    let upright = apply_exif_orientation(img, orientation);
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
    encoder.encode_image(&upright).ok()?;
    Some(out)
}

/// Map EXIF orientation 1-8 to the matching rotate/mirror composition.
fn apply_exif_orientation(img: image::DynamicImage, orientation: u16) -> image::DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate90().flipv(),
        8 => img.rotate270(),
        _ => img,
    }
}

/// Read at most the EXIF scan window (256 KiB) from the file before parsing orientation.
fn jpeg_exif_orientation_from_file(path: &std::path::Path) -> Option<u16> {
    use std::io::Read;
    const EXIF_SCAN_BYTES: usize = 256 * 1024;
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = vec![0u8; EXIF_SCAN_BYTES];
    let read = file.read(&mut head).ok()?;
    head.truncate(read);
    jpeg_exif_orientation(&head)
}

/// Minimal read-only EXIF orientation parse: walk JPEG APP segments to APP1 `Exif`, then read
/// IFD0 tag 0x0112 from the TIFF header. Returns `None` when absent or malformed.
fn jpeg_exif_orientation(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 4 <= bytes.len() {
        if bytes[i] != 0xFF {
            return None;
        }
        let marker = bytes[i + 1];
        i += 2;
        match marker {
            0xD8 | 0x01 | 0xD0..=0xD7 => continue,
            0xDA | 0xD9 => return None,
            _ => {}
        }
        let len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if len < 2 || i + len > bytes.len() {
            return None;
        }
        let segment = &bytes[i + 2..i + len];
        if marker == 0xE1 {
            if let Some(tiff) = segment.strip_prefix(b"Exif\0\0") {
                if let Some(o) = tiff_ifd0_orientation(tiff) {
                    return Some(o);
                }
            }
        }
        i += len;
    }
    None
}

/// Read IFD0 tag 0x0112 (orientation) from a TIFF/EXIF block, honouring both byte orders.
fn tiff_ifd0_orientation(tiff: &[u8]) -> Option<u16> {
    let little = match tiff.get(0..4)? {
        [b'I', b'I', 0x2A, 0x00] => true,
        [b'M', b'M', 0x00, 0x2A] => false,
        _ => return None,
    };
    let rd16 = |off: usize| -> Option<u16> {
        let s = tiff.get(off..off + 2)?;
        Some(if little {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    };
    let rd32 = |off: usize| -> Option<u32> {
        let s = tiff.get(off..off + 4)?;
        Some(if little {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };
    let ifd0 = rd32(4)? as usize;
    let count = rd16(ifd0)? as usize;
    for entry in 0..count {
        let base = ifd0.checked_add(2)?.checked_add(entry.checked_mul(12)?)?;
        if rd16(base)? == 0x0112 {
            return rd16(base + 8);
        }
    }
    None
}

/// Upload and send one attachment; when `layout` is set and the file is a photo sent via
/// `photo_original/send`, it joins that album. Videos, files and the single-shot photo
/// fallback ignore `layout`. `monitor`, when set, receives per-chunk progress and can
/// cancel the upload between chunks.///
/// # Errors
/// Returns an error when not logged in, the file is unreadable or empty, the upload was
/// cancelled ([`UploadCancelled`]), or every upload and send path fails.
#[allow(clippy::too_many_arguments)]
pub async fn send_attachment_in_layout(
    s: &Session,
    to_id: &str,
    is_group: bool,
    file_path: &std::path::Path,
    caption: &str,
    is_original_hd: bool,
    layout: Option<&MediaGroupLayout>,
    monitor: Option<&UploadMonitor>,
) -> Result<(Value, ChatMessage)> {
    send_attachment_in_layout_with_client_id(
        s,
        to_id,
        is_group,
        file_path,
        caption,
        is_original_hd,
        layout,
        monitor,
        None,
    )
    .await
}

/// [`send_attachment_in_layout`] with an optional preserved client ID: when
/// `client_id_override` is set it is used verbatim instead of minting a fresh
/// ID inside [`send_attachment_item_with_client_id`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_attachment_in_layout_with_client_id(
    s: &Session,
    to_id: &str,
    is_group: bool,
    file_path: &std::path::Path,
    caption: &str,
    is_original_hd: bool,
    layout: Option<&MediaGroupLayout>,
    monitor: Option<&UploadMonitor>,
    client_id_override: Option<u64>,
) -> Result<(Value, ChatMessage)> {
    let item = SendAttachmentItem {
        id: 0,
        path: file_path.to_path_buf(),
        kind: SendKind::Auto,
    };
    send_attachment_item_with_client_id(
        s,
        to_id,
        is_group,
        &item,
        caption,
        is_original_hd,
        layout,
        monitor.map(|m| m as &dyn UploadProgress),
        client_id_override,
    )
    .await
}

/// Resolve `(photo_branch, video_branch)` for a send-kind override and a lowercased
/// extension. [`SendKind::Auto`] keeps the historical extension split.
fn resolve_send_branch(kind: SendKind, ext: &str) -> (bool, bool) {
    let family = attachment_family(ext);
    match kind {
        SendKind::Auto => (
            family == AttachmentFamily::Image,
            family == AttachmentFamily::Video,
        ),
        SendKind::Photo => (true, false),
        SendKind::File => (false, false),
        SendKind::Video => (false, true),
    }
}

/// Send one queued attachment with its send-kind override and progress seam.
///
/// # Errors
/// Same as [`send_attachment_in_layout`].
#[allow(clippy::too_many_arguments)]
pub async fn send_attachment_item(
    s: &Session,
    to_id: &str,
    is_group: bool,
    item: &SendAttachmentItem,
    caption: &str,
    is_original_hd: bool,
    layout: Option<&MediaGroupLayout>,
    progress: Option<&dyn UploadProgress>,
) -> Result<(Value, ChatMessage)> {
    send_attachment_item_with_client_id(
        s,
        to_id,
        is_group,
        item,
        caption,
        is_original_hd,
        layout,
        progress,
        None,
    )
    .await
}

/// [`send_attachment_item`] with an optional preserved client ID: when
/// `client_id_override` is set it replaces the freshly minted ID, so upload
/// chunks, the send params and the returned message all carry the caller's
/// ID and reconcile with the later server echo.
#[allow(clippy::too_many_arguments)]
async fn send_attachment_item_with_client_id(
    s: &Session,
    to_id: &str,
    is_group: bool,
    item: &SendAttachmentItem,
    caption: &str,
    is_original_hd: bool,
    layout: Option<&MediaGroupLayout>,
    progress: Option<&dyn UploadProgress>,
    client_id_override: Option<u64>,
) -> Result<(Value, ChatMessage)> {
    let file_path = item.path.as_path();
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let file_name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("attachment.bin")
        .to_string();
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let (mut is_image, is_video) = resolve_send_branch(item.kind, &ext);
    let mut photo_source = file_path.to_path_buf();
    let mut photo_ext = ext.clone();
    let mut prepared_photo: Option<PreparedPhotoUpload> = None;
    if is_image {
        match prepare_photo_upload(file_path, &ext).await {
            PhotoUploadPrep::Original => {}
            PhotoUploadPrep::Prepared(prepared) => {
                photo_source = prepared.path.clone();
                photo_ext = prepared.ext.clone();
                prepared_photo = Some(prepared);
            }
            PhotoUploadPrep::Unusable => {
                is_image = false;
            }
        }
    }
    let upload_name = if prepared_photo.is_some() {
        let stem = file_path
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or("photo");
        format!("{stem}.jpg")
    } else {
        file_name.clone()
    };
    let mut upload_file = std::fs::File::open(&photo_source)?;
    let total_size = upload_file.metadata()?.len();
    if total_size == 0 {
        anyhow::bail!("Tập tin rỗng (0 byte)");
    }

    let file_host = if s.domains.file.is_empty() {
        "https://tt-files-wpa.zaloapp.com"
    } else {
        s.domains.file.trim_end_matches('/')
    };
    let clean_target = if is_group {
        to_id
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G')
    } else {
        to_id
    };
    let client_id = client_id_override.unwrap_or_else(next_client_message_id);
    let chunk_size: usize = 1_048_576;
    let total_chunks = total_size.div_ceil(chunk_size as u64).max(1);
    let mut uploaded: u64 = 0;
    let target_type = if is_group { 11 } else { 2 };

    if is_image {
        let (width, height) = image::image_dimensions(&photo_source).unwrap_or((800, 600));
        let mime = match photo_ext.as_str() {
            "png" => "image/png",
            "webp" => "image/webp",
            "gif" => "image/gif",
            "bmp" => "image/bmp",
            _ => "image/jpeg",
        };
        let upload_ep = if is_group {
            "/api/group/photo_original/upload"
        } else {
            "/api/message/photo_original/upload"
        };

        let mut last_up_dec = Value::Null;
        let mut chunk_buf = Vec::new();
        for chunk_id in 1..=total_chunks {
            check_upload_cancel(progress)?;
            let read_len = read_file_chunk(&mut upload_file, &mut chunk_buf, chunk_size)?;
            if read_len == 0 {
                break;
            }
            let mut m = serde_json::Map::new();
            m.insert("totalChunk".into(), json!(total_chunks));
            m.insert("fileName".into(), json!(upload_name));
            m.insert("clientId".into(), json!(client_id));
            m.insert("totalSize".into(), json!(total_size));
            m.insert("imei".into(), json!(s.imei));
            m.insert("isE2EE".into(), json!(0));
            m.insert("jxl".into(), json!(0));
            m.insert("chunkId".into(), json!(chunk_id));
            if is_group {
                m.insert("grid".into(), json!(clean_target));
            } else {
                m.insert("toid".into(), json!(clean_target));
            }
            let params = s.encoded_params(&Value::Object(m))?;
            let url = format!(
                "{file_host}{upload_ep}?{}&params={params}&type={target_type}",
                COMMON_PARAMS
            );
            let up_raw = s
                .post_multipart(&url, "chunkContent", &upload_name, mime, &chunk_buf)
                .await?;
            last_up_dec = s.maybe_decrypt(up_raw, s.session_key_bytes()).await;
            uploaded += read_len as u64;
            if let Some(hook) = progress {
                hook.on_chunk_detailed(
                    item.id,
                    UploadChunkProgress {
                        done_chunks: chunk_id,
                        total_chunks,
                        done_bytes: uploaded,
                        total_bytes: total_size,
                    },
                );
            }
        }
        check_upload_cancel(progress)?;

        let data_node = last_up_dec.get("data").unwrap_or(&last_up_dec);
        let photo_id = pick_str(data_node, &["photoId", "clientFileId"]);
        let normal_url =
            pick_str(data_node, &["normalUrl", "hdUrl", "oriUrl", "url"]).unwrap_or_default();
        let hd_url = pick_str(data_node, &["hdUrl", "normalUrl", "oriUrl"])
            .unwrap_or_else(|| normal_url.clone());
        let ori_url = pick_str(data_node, &["oriUrl", "hdUrl", "normalUrl"])
            .unwrap_or_else(|| normal_url.clone());
        let thumb_url = pick_str(data_node, &["thumbUrl", "normalUrl", "hdUrl"])
            .unwrap_or_else(|| normal_url.clone());

        // Only `photo_original/send` carries album fields; the single-shot fallback does not.
        let mut joined_album = false;
        let send_resp = if let Some(pid) = photo_id.filter(|_| !normal_url.is_empty()) {
            let send_ep = if is_group {
                "/api/group/photo_original/send"
            } else {
                "/api/message/photo_original/send"
            };
            let pid_val = pid
                .parse::<u64>()
                .map(|n| json!(n))
                .unwrap_or_else(|_| json!(pid));
            let mut send_obj = serde_json::Map::new();
            send_obj.insert("photoId".into(), pid_val);
            send_obj.insert("clientId".into(), json!(client_id));
            send_obj.insert("desc".into(), json!(caption));
            send_obj.insert("width".into(), json!(width));
            send_obj.insert("height".into(), json!(height));
            send_obj.insert("rawUrl".into(), json!(normal_url));
            send_obj.insert("hdUrl".into(), json!(hd_url));
            send_obj.insert("thumbUrl".into(), json!(thumb_url));
            send_obj.insert(
                "oriUrl".into(),
                json!(if is_original_hd {
                    &ori_url
                } else {
                    &normal_url
                }),
            );
            send_obj.insert("normalUrl".into(), json!(normal_url));
            send_obj.insert(
                "hdSize".into(),
                json!(if is_original_hd { total_size } else { 0 }),
            );
            send_obj.insert("isHD".into(), json!(if is_original_hd { 1 } else { 0 }));
            send_obj.insert("hd".into(), json!(if is_original_hd { 1 } else { 0 }));
            send_obj.insert(
                "isOriginal".into(),
                json!(if is_original_hd { 1 } else { 0 }),
            );
            send_obj.insert("zsource".into(), json!(-1));
            send_obj.insert("jcp".into(), json!("{\"convertible\":true}"));
            send_obj.insert("imei".into(), json!(s.imei));
            if let Some(layout) = layout {
                layout.apply_to(&mut send_obj);
                joined_album = true;
            }
            if is_group {
                send_obj.insert("grid".into(), json!(clean_target));
                send_obj.insert("visibility".into(), json!(0));
            } else {
                send_obj.insert("toid".into(), json!(clean_target));
            }
            let params = s.encoded_params(&Value::Object(send_obj))?;
            let url = format!("{file_host}{send_ep}?{}", COMMON_PARAMS);
            let r = s.post_form(&url, format!("params={params}")).await?;
            s.maybe_decrypt(r, s.session_key_bytes()).await
        } else {
            // Fallback: single-shot `/api/message/photo` or `/api/group/sendpt`
            let single_ep = if is_group {
                "/api/group/sendpt"
            } else {
                "/api/message/photo"
            };
            let mut body_obj = serde_json::Map::new();
            body_obj.insert("clientId".into(), json!(client_id));
            body_obj.insert("desc".into(), json!(caption));
            body_obj.insert("width".into(), json!(width));
            body_obj.insert("height".into(), json!(height));
            body_obj.insert("imei".into(), json!(s.imei));
            if is_group {
                body_obj.insert("grid".into(), json!(clean_target));
                body_obj.insert("visibility".into(), json!(0));
            } else {
                body_obj.insert("toid".into(), json!(clean_target));
            }
            let params = s.encoded_params(&Value::Object(body_obj))?;
            let url = format!(
                "{file_host}{single_ep}?{}&params={params}&type={target_type}",
                COMMON_PARAMS
            );
            let fallback_bytes = std::fs::read(&photo_source)?;
            let r = s
                .post_multipart(&url, "fileContent", &upload_name, mime, &fallback_bytes)
                .await?;
            s.maybe_decrypt(r, s.session_key_bytes()).await
        };

        if let Some(code) = send_resp.get("error_code").and_then(Value::as_i64) {
            if code != 0 {
                let msg = send_resp
                    .get("error_message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                return Err(crate::session::SessionError::new(code, msg).into());
            }
        }

        let final_thumb = if !thumb_url.is_empty() {
            thumb_url
        } else {
            format!("local://{}", file_path.display())
        };
        let final_url = if is_original_hd && !ori_url.is_empty() {
            ori_url
        } else if !hd_url.is_empty() {
            hd_url
        } else if !normal_url.is_empty() {
            normal_url
        } else {
            file_path.display().to_string()
        };
        // Pre-populate `<media cache>/thumb_<md5>.png` with the local image bytes so the GUI
        // renders the sent photo immediately without an extra network round-trip.
        let cache_key = format!("thumb_{}", crate::crypto::md5_hex(&final_thumb));
        // Best effort: a failed cache write only costs one thumbnail re-download.
        let _ = std::fs::copy(
            &photo_source,
            crate::account_manager::ensure_media_cache_dir().join(format!("{cache_key}.png")),
        );

        let msg_id = send_resp
            .get("data")
            .and_then(|d| pick_str(d, &["msgId"]))
            .unwrap_or_else(|| format!("out_{client_id}"));
        let now_str = crate::ui::clock();
        let display_text = if !caption.trim().is_empty() {
            caption.trim().to_string()
        } else {
            "[Hình ảnh]".to_string()
        };
        let clean_title = if file_name.starts_with("clipboard_")
            || file_name.starts_with("msedge_")
            || file_name.starts_with("ctdozlite_")
        {
            format!(
                "Hình ảnh ({width}×{height} · {})",
                format_file_size(total_size)
            )
        } else {
            format!(
                "{file_name} ({width}×{height} · {})",
                format_file_size(total_size)
            )
        };
        let cm = ChatMessage {
            id: msg_id,
            client_message_id: client_id.to_string(),
            sender: "Tôi".into(),
            text: display_text.clone(),
            time: now_str,
            is_outgoing: true,
            ts: client_id as i64,
            delivery: crate::message_model::DeliveryState::ServerAccepted,
            link_url: Some(final_url),
            link_title: Some(clean_title),
            link_desc: if caption.trim().is_empty() {
                None
            } else {
                Some(caption.trim().to_string())
            },
            link_thumb: Some(final_thumb),
            link_src: Some("Hình ảnh Zalo".into()),
            media_group: layout.filter(|_| joined_album).cloned(),
            media_size: Some([width, height]).filter(|&[w, h]| w > 0 && h > 0),
            ..Default::default()
        };
        return Ok((send_resp, cm));
    }

    // Video / Audio / Document / Archive upload (`asyncfile/upload` -> `asyncfile/msg`)
    // Zalo server processes the uploaded file asynchronously and emits a WebSocket notification
    // (`cmd = 601`, `subCmd = 0`, `act_type = "file_done"`) containing the CDN fileUrl.
    // That fileUrl is mandatory for `/api/message/asyncfile/msg` (or `/api/group/asyncfile/msg`).
    let mime = match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "txt" | "md" | "log" => "text/plain",
        _ => "application/octet-stream",
    };
    let checksum = md5_hex_file(file_path)?;
    let upload_ep = if is_group {
        "/api/group/asyncfile/upload"
    } else {
        "/api/message/asyncfile/upload"
    };

    let mut last_up_dec = Value::Null;
    let mut chunk_buf = Vec::new();
    for chunk_id in 1..=total_chunks {
        check_upload_cancel(progress)?;
        let read_len = read_file_chunk(&mut upload_file, &mut chunk_buf, chunk_size)?;
        if read_len == 0 {
            break;
        }
        let mut m = serde_json::Map::new();
        m.insert("totalChunk".into(), json!(total_chunks));
        m.insert("fileName".into(), json!(file_name));
        m.insert("clientId".into(), json!(client_id));
        m.insert("totalSize".into(), json!(total_size));
        m.insert("imei".into(), json!(s.imei));
        m.insert("isE2EE".into(), json!(0));
        m.insert("chunkId".into(), json!(chunk_id));
        if is_group {
            m.insert("grid".into(), json!(clean_target));
        } else {
            m.insert("toid".into(), json!(clean_target));
        }
        let params = s.encoded_params(&Value::Object(m))?;
        let url = format!(
            "{file_host}{upload_ep}?{}&params={params}&type={target_type}",
            COMMON_PARAMS
        );
        let up_raw = s
            .post_multipart(&url, "chunkContent", &file_name, mime, &chunk_buf)
            .await
            .map_err(|e| anyhow::anyhow!("tải lên phần {chunk_id}/{total_chunks} thất bại: {e}"))?;
        last_up_dec = s.maybe_decrypt(up_raw, s.session_key_bytes()).await;
        if let Some(code) = last_up_dec.get("error_code").and_then(Value::as_i64) {
            if code != 0 {
                let msg = last_up_dec
                    .get("error_message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                return Err(crate::session::SessionError::new(code, msg).into());
            }
        }
        uploaded += read_len as u64;
        if let Some(hook) = progress {
            hook.on_chunk_detailed(
                item.id,
                UploadChunkProgress {
                    done_chunks: chunk_id,
                    total_chunks,
                    done_bytes: uploaded,
                    total_bytes: total_size,
                },
            );
        }
    }
    check_upload_cancel(progress)?;

    let data_node = last_up_dec.get("data").unwrap_or(&last_up_dec);
    let file_id = pick_str(data_node, &["fileId", "clientFileId"]).filter(|id| id != "-1");
    let client_file_id = data_node
        .get("clientFileId")
        .cloned()
        .unwrap_or_else(|| json!(client_id));
    let mut file_url = pick_str(data_node, &["fileUrl", "url", "normalUrl"]).unwrap_or_default();
    if file_url.is_empty() && FILE_DONE_LISTENER_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
        if let Some(fid) = file_id.as_deref() {
            match wait_for_file_done(fid, FILE_DONE_TIMEOUT).await {
                Some(url) => file_url = url,
                None => crate::logger::log_error(
                    "chat::send_attachment",
                    &format!("no file_done event for fileId {fid} within {FILE_DONE_TIMEOUT:?}"),
                ),
            }
        }
    }

    let mut sent_video_meta: (u64, u32, u32) = (0, 0, 0);
    if is_video && !file_url.is_empty() {
        let (duration_ms, vid_w, vid_h) = probe_video_metadata(file_path);
        sent_video_meta = (duration_ms, vid_w, vid_h);
        let thumb_url = match generate_video_thumbnail_jpeg(file_path, vid_w, vid_h) {
            Some(jpeg) => upload_video_thumbnail(
                s,
                file_host,
                clean_target,
                is_group,
                target_type,
                client_id,
                &jpeg,
            )
            .await
            .unwrap_or_default(),
            None => String::new(),
        };
        let fwd_ep = if is_group {
            "/api/group/forward"
        } else {
            "/api/message/forward"
        };
        let fwd_params = build_native_video_forward_params(
            clean_target,
            is_group,
            client_id,
            &s.imei,
            &file_url,
            &thumb_url,
            duration_ms,
            vid_w,
            vid_h,
            total_size,
            caption,
        );
        if let Ok(enc) = s.encoded_params(&fwd_params) {
            let fwd_url = format!("{file_host}{fwd_ep}?{}", COMMON_PARAMS);
            match s.post_form(&fwd_url, format!("params={enc}")).await {
                Ok(raw) => {
                    let fwd_resp = s.maybe_decrypt(raw, s.session_key_bytes()).await;
                    let code = fwd_resp
                        .get("error_code")
                        .and_then(Value::as_i64)
                        .unwrap_or(-1);
                    if code == 0 {
                        let msg_id = fwd_resp
                            .get("data")
                            .and_then(|d| pick_str(d, &["msgId"]))
                            .unwrap_or_else(|| format!("out_{client_id}"));
                        let display_text = if !caption.trim().is_empty() {
                            caption.trim().to_string()
                        } else {
                            format!("[Video] {file_name}")
                        };
                        let cm = ChatMessage {
                            id: msg_id,
                            client_message_id: client_id.to_string(),
                            sender: "Tôi".into(),
                            text: display_text,
                            time: crate::ui::clock(),
                            is_outgoing: true,
                            ts: client_id as i64,
                            delivery: crate::message_model::DeliveryState::ServerAccepted,
                            kind: crate::message_model::MessageKind::Video,
                            link_url: Some(file_url),
                            link_thumb: (!thumb_url.is_empty()).then_some(thumb_url),
                            link_title: Some(file_name.clone()),
                            link_desc: (!caption.trim().is_empty())
                                .then(|| caption.trim().to_string()),
                            link_src: Some("Video Zalo".into()),
                            media_size: Some([vid_w, vid_h]).filter(|&[w, h]| w > 0 && h > 0),
                            media_duration_ms: Some(duration_ms).filter(|&d| d > 0),
                            ..Default::default()
                        };
                        return Ok((fwd_resp, cm));
                    }
                    crate::logger::log_error(
                        "chat::send_video_forward",
                        &format!("forward returned error_code={code}: {fwd_resp:?}"),
                    );
                }
                Err(e) => {
                    crate::logger::log_error(
                        "chat::send_video_forward",
                        &format!("forward request failed: {e}"),
                    );
                }
            }
        }
    }

    let send_resp = if let Some(fid) = file_id {
        let msg_ep = if is_group {
            "/api/group/asyncfile/msg"
        } else {
            "/api/message/asyncfile/msg"
        };
        let mut msg_obj = serde_json::Map::new();
        msg_obj.insert("fileId".into(), json!(fid));
        msg_obj.insert("checksum".into(), json!(checksum));
        msg_obj.insert("checksumSha".into(), json!(""));
        msg_obj.insert("extention".into(), json!(ext));
        msg_obj.insert("extension".into(), json!(ext));
        msg_obj.insert("totalSize".into(), json!(total_size));
        msg_obj.insert("fileName".into(), json!(file_name));
        msg_obj.insert("clientId".into(), client_file_id);
        msg_obj.insert("fType".into(), json!(if is_video { 2 } else { 1 }));
        msg_obj.insert("fileCount".into(), json!(0));
        msg_obj.insert("fdata".into(), json!("{}"));
        if is_group {
            msg_obj.insert("grid".into(), json!(clean_target));
        } else {
            msg_obj.insert("toid".into(), json!(clean_target));
        }
        msg_obj.insert("fileUrl".into(), json!(file_url));
        msg_obj.insert("zsource".into(), json!(-1));
        msg_obj.insert("ttl".into(), json!(0));

        let params = s.encoded_params(&Value::Object(msg_obj))?;
        let url = format!("{file_host}{msg_ep}?{}", COMMON_PARAMS);
        let r = s.post_form(&url, format!("params={params}")).await?;
        s.maybe_decrypt(r, s.session_key_bytes()).await
    } else {
        json!({ "error_code": -1, "error_message": "Không nhận được fileId từ máy chủ Zalo" })
    };

    if send_resp
        .get("error_code")
        .and_then(Value::as_i64)
        .unwrap_or(-1)
        != 0
    {
        eprintln!("[send_attachment] asyncfile/msg failed: {send_resp:?}");
    }

    if let Some(code) = send_resp.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = send_resp
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(crate::session::SessionError::new(code, msg).into());
        }
    }

    let final_url = if !file_url.is_empty() {
        file_url
    } else {
        send_resp
            .get("data")
            .and_then(|d| pick_str(d, &["fileUrl", "url", "href"]))
            .unwrap_or_default()
    };
    let msg_id = send_resp
        .get("data")
        .and_then(|d| pick_str(d, &["msgId"]))
        .unwrap_or_else(|| format!("out_{client_id}"));
    let kind_label = if is_video { "Video" } else { "Tập tin" };
    let display_text = if !caption.trim().is_empty() {
        caption.trim().to_string()
    } else {
        format!("[{kind_label}] {file_name}")
    };
    let cm = ChatMessage {
        id: msg_id,
        client_message_id: client_id.to_string(),
        sender: "Tôi".into(),
        text: display_text,
        time: crate::ui::clock(),
        is_outgoing: true,
        ts: client_id as i64,
        delivery: crate::message_model::DeliveryState::ServerAccepted,
        kind: if is_video {
            crate::message_model::MessageKind::Video
        } else {
            crate::message_model::MessageKind::File
        },
        link_url: if final_url.is_empty() {
            None
        } else {
            Some(final_url)
        },
        link_title: Some(file_name),
        link_desc: if caption.trim().is_empty() {
            None
        } else {
            Some(caption.trim().to_string())
        },
        link_src: Some(format!("{kind_label} Zalo")),
        media_duration_ms: Some(sent_video_meta.0).filter(|&d| d > 0),
        ..Default::default()
    };
    Ok((send_resp, cm))
}
/// Gửi tin nhắn thoại thu sẵn (`Zalo PC 26.11.10`: `sendVoice` — 1-1 `POST
/// `{file}/api/message/voicemp3` (cmd 11148), nhóm `POST {file}/api/group/sendmp3`
/// (cmd 11169); multipart field `fileContent` + `params={toid|grid, clientId-string}`).
///
/// Lựa chọn format: **M4A/AAC** (ffmpeg) — đúng chuẩn voice Zalo (bundle map
/// `MSG_VOICE → aac`). Thực nghiệm: gửi MP3 thì server tạo message nhưng không
/// gắn URL voice, bên nhận chỉ thấy chữ "[Tin nhắn thoại]".
pub async fn send_voice_message(
    s: &Session,
    to_id: &str,
    is_group: bool,
    voice_path: &std::path::Path,
    mime: &str,
    duration_secs: u64,
) -> Result<(Value, ChatMessage)> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let voice_bytes = std::fs::read(voice_path)?;
    if voice_bytes.is_empty() {
        anyhow::bail!("File ghi âm rỗng (0 byte)");
    }
    let file_name = voice_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("voice.aac")
        .to_string();
    let file_host = if s.domains.file.is_empty() {
        "https://tt-files-wpa.zaloapp.com"
    } else {
        s.domains.file.trim_end_matches('/')
    };
    let clean_target = if is_group {
        to_id
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G')
    } else {
        to_id
    };
    // Zalo PC truyền `clientId` là string trong params của `sendVoice`.
    // Endpoint mới (cmd 12060/12063): voicemp3/sendmp3 cũ đã 404 mọi host.
    let client_id = next_client_message_id();
    // Zalo yêu cầu fileType cho voice: "amr" nếu tên file chứa .amr, else "aac".
    let file_type = if file_name.to_ascii_lowercase().contains(".amr") {
        "amr"
    } else {
        "aac"
    };
    let (upload_ep, target_type, params_obj) = if is_group {
        let m = obj(&[
            ("grid", json!(clean_target)),
            ("clientId", json!(client_id.to_string())),
            ("fileName", json!(file_name.clone())),
            ("fileSize", json!(voice_bytes.len() as u64)),
            ("totalSize", json!(voice_bytes.len() as u64)),
            ("totalChunk", json!(1)),
            ("chunkId", json!(1)),
            ("duration", json!(duration_secs)),
            ("fileType", json!(file_type)),
            ("imei", json!(s.imei.clone())),
            ("isE2EE", json!(0)),
        ]);
        ("/api/group/voice/upload", 11, m)
    } else {
        let m = obj(&[
            ("toid", json!(clean_target)),
            ("clientId", json!(client_id.to_string())),
            ("fileName", json!(file_name.clone())),
            ("fileSize", json!(voice_bytes.len() as u64)),
            ("totalSize", json!(voice_bytes.len() as u64)),
            ("totalChunk", json!(1)),
            ("chunkId", json!(1)),
            ("duration", json!(duration_secs)),
            ("fileType", json!(file_type)),
            ("imei", json!(s.imei.clone())),
            ("isE2EE", json!(0)),
        ]);
        ("/api/message/voice/upload", 2, m)
    };
    let params = s.encoded_params(&params_obj)?;
    let url = format!(
        "{file_host}{upload_ep}?{}&params={params}&type={target_type}",
        COMMON_PARAMS
    );
    let up_raw = s
        .post_multipart(&url, "chunkContent", &file_name, mime, &voice_bytes)
        .await
        .map_err(|e| anyhow::anyhow!("tải lên tin nhắn thoại thất bại: {e}"))?;
    let mut send_resp = s.maybe_decrypt(up_raw, s.session_key_bytes()).await;
    // Async upload chỉ trả fileId; fileUrl tới sau qua WS file_done (như attachment).
    // Chờ event rồi nhét URL vào response để parse ra message đầy đủ.
    let need_url = send_resp
        .get("data")
        .and_then(|d| pick_str(d, &["fileUrl", "url", "normalUrl", "href"]))
        .unwrap_or_default()
        .is_empty();
    if need_url && FILE_DONE_LISTENER_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
        let fid = send_resp
            .get("data")
            .and_then(|d| pick_str(d, &["fileId"]).filter(|id| id != "-1"))
            .unwrap_or_default();
        if !fid.is_empty() {
            if let Some(url) = wait_for_file_done(&fid, FILE_DONE_TIMEOUT).await {
                if let Some(obj) = send_resp.get_mut("data").and_then(Value::as_object_mut) {
                    obj.insert("fileUrl".into(), Value::String(url));
                }
            } else {
                crate::logger::log_error(
                    "chat::send_voice",
                    &format!("no file_done event for fileId {fid} within {FILE_DONE_TIMEOUT:?}"),
                );
            }
        }
    }
    let cm = parse_voice_send_response(&send_resp, client_id, duration_secs)?;
    Ok((send_resp, cm))
}

/// Parse envelope `sendVoice`/`sendmp3`: success giữ voice URL, error_code
/// tài liệu hoá trả Err (để test fixture không cần network, #2503).
pub fn parse_voice_send_response(
    send_resp: &Value,
    client_id: u64,
    duration_secs: u64,
) -> Result<ChatMessage> {
    if let Some(code) = send_resp.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = send_resp
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(crate::session::SessionError::new(code, msg).into());
        }
    }
    let data_node = send_resp.get("data").unwrap_or(send_resp);
    let file_url =
        pick_str(data_node, &["fileUrl", "url", "normalUrl", "href"]).unwrap_or_default();
    let msg_id = pick_str(data_node, &["msgId"]).unwrap_or_else(|| format!("out_{client_id}"));
    let mm = duration_secs / 60;
    let ss = duration_secs % 60;
    Ok(ChatMessage {
        id: msg_id,
        client_message_id: client_id.to_string(),
        sender: "Tôi".into(),
        text: "[Tin nhắn thoại]".into(),
        time: crate::ui::clock(),
        is_outgoing: true,
        ts: client_id as i64,
        delivery: crate::message_model::DeliveryState::ServerAccepted,
        kind: crate::message_model::MessageKind::Voice,
        link_url: if file_url.is_empty() {
            None
        } else {
            Some(file_url)
        },
        link_title: Some(format!("Tin nhắn thoại ({mm:02}:{ss:02})")),
        link_desc: None,
        link_src: Some("Thoại Zalo".into()),
        ..Default::default()
    })
}
/// Đoán ngôn ngữ nguồn để dịch (target mặc định vi). Trả None khi text đã
/// đúng ngôn ngữ đích hoặc quá ngắn/không có chữ → không cần dịch.
pub fn guess_translate_source(text: &str) -> Option<&'static str> {
    translate_source_for_target(text, "vi")
}

/// So sánh mã ngôn ngữ user nhập (case/space-insensitive, rỗng = vi).
fn lang_is(code: &str, want: &str) -> bool {
    let t = code.trim();
    if want == "vi" {
        return t.is_empty() || t.eq_ignore_ascii_case("vi");
    }
    t.eq_ignore_ascii_case(want)
}

/// Đoán ngôn ngữ nguồn cho target cụ thể. "Tự động" vẫn là heuristic chữ
/// viết — MyMemory autodetect không đáng tin (fr→vi cho ra EN) nên Latin
/// ngoài en (es/fr/…) cần user chọn nguồn thủ công ở menu Dịch.
pub fn translate_source_for_target(text: &str, target: &str) -> Option<&'static str> {
    let mut latin = 0u32;
    let mut vi_mark = 0u32;
    let mut cjk = 0u32;
    let mut kana = 0u32;
    let mut hangul = 0u32;
    let mut cyrillic = 0u32;
    for ch in text.chars() {
        match ch {
            // Dấu tiếng Việt (đ, ă, â, ê, ô, ơ, ư + nguyên âm dấu, cả HOA).
            'đ' | 'Đ' | 'ă' | 'Ă' | 'â' | 'Â' | 'ê' | 'Ê' | 'ô' | 'Ô' | 'ơ' | 'Ơ' | 'ư' | 'Ư'
            | 'á' | 'à' | 'ả' | 'ã' | 'ạ' | 'ắ' | 'ằ' | 'ẳ' | 'ẵ' | 'ặ' | 'ấ' | 'ầ' | 'ẩ' | 'ẫ'
            | 'ậ' | 'é' | 'è' | 'ẻ' | 'ẽ' | 'ẹ' | 'ế' | 'ề' | 'ể' | 'ễ' | 'ệ' | 'í' | 'ì' | 'ỉ'
            | 'ĩ' | 'ị' | 'ó' | 'ò' | 'ỏ' | 'õ' | 'ọ' | 'ố' | 'ồ' | 'ổ' | 'ỗ' | 'ộ' | 'ớ' | 'ờ'
            | 'ở' | 'ỡ' | 'ợ' | 'ú' | 'ù' | 'ủ' | 'ũ' | 'ụ' | 'ứ' | 'ừ' | 'ử' | 'ữ' | 'ự' | 'ý'
            | 'ỳ' | 'ỷ' | 'ỹ' | 'ỵ' | 'Á' | 'À' | 'Ả' | 'Ã' | 'Ạ' | 'Ắ' | 'Ằ' | 'Ẳ' | 'Ẵ' | 'Ặ'
            | 'Ấ' | 'Ầ' | 'Ẩ' | 'Ẫ' | 'Ậ' | 'É' | 'È' | 'Ẻ' | 'Ẽ' | 'Ẹ' | 'Ế' | 'Ề' | 'Ể' | 'Ễ'
            | 'Ệ' | 'Í' | 'Ì' | 'Ỉ' | 'Ĩ' | 'Ị' | 'Ó' | 'Ò' | 'Ỏ' | 'Õ' | 'Ọ' | 'Ố' | 'Ồ' | 'Ổ'
            | 'Ỗ' | 'Ộ' | 'Ớ' | 'Ờ' | 'Ở' | 'Ỡ' | 'Ợ' | 'Ú' | 'Ù' | 'Ủ' | 'Ũ' | 'Ụ' | 'Ứ' | 'Ừ'
            | 'Ử' | 'Ữ' | 'Ự' | 'Ý' | 'Ỳ' | 'Ỷ' | 'Ỹ' | 'Ỵ' => vi_mark += 1,
            'a'..='z' | 'A'..='Z' => latin += 1,
            '\u{3040}'..='\u{30ff}' => kana += 1,
            '\u{4e00}'..='\u{9fff}' => cjk += 1,
            '\u{ac00}'..='\u{d7af}' => hangul += 1,
            '\u{0400}'..='\u{04ff}' => cyrillic += 1,
            _ => {}
        }
    }
    // Dấu lẻ tẻ kiểu "café" chưa đủ kết luận là Việt: cần ≥2 dấu, hoặc
    // đúng 1 dấu mà chữ Latin rất ngắn; còn lại coi như Latin → dịch tiếp.
    let is_vietnamese = vi_mark >= 2 || (vi_mark == 1 && latin <= 3);
    if is_vietnamese {
        if lang_is(target, "vi") {
            return None; // Đã đúng ngôn ngữ đích.
        }
        return Some("vi");
    }
    // Ưu tiên script phi-Latin (rõ ràng nhất).
    if kana > 0 {
        return if lang_is(target, "ja") {
            None
        } else {
            Some("ja")
        };
    }
    if hangul > 0 {
        return if lang_is(target, "ko") {
            None
        } else {
            Some("ko")
        };
    }
    if cyrillic > cjk && cyrillic > latin {
        return if lang_is(target, "ru") {
            None
        } else {
            Some("ru")
        };
    }
    if cjk > 0 {
        return if lang_is(target, "zh") {
            None
        } else {
            Some("zh")
        };
    }
    if latin >= 3 {
        return if lang_is(target, "en") {
            None
        } else {
            Some("en")
        };
    }
    None
}
/// Key ổn định cho 1 request dịch (thread + msg id).
pub fn translate_request_key(thread_id: &str, msg_id: &str) -> String {
    format!("{thread_id}\u{1f}{msg_id}")
}

/// Lỗi dịch đã phân loại để GUI toast thân thiện.
#[derive(Debug, PartialEq)]
pub enum TranslateError {
    Quota,
    Empty,
    Rejected(String),
}

impl std::fmt::Display for TranslateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Quota => write!(f, "Hết quota dịch miễn phí trong ngày, thử lại mai"),
            Self::Empty => write!(f, "Không dịch được (server trả rỗng)"),
            Self::Rejected(s) => write!(f, "{s}"),
        }
    }
}

/// Parse JSON MyMemory thuần (không mạng) để test offline được.
/// Chấp nhận responseStatus số hoặc chuỗi; 403 + diagnostic trong
/// translatedText (vd "PLEASE SELECT TWO DISTINCT LANGUAGES",
/// "INVALID EMAIL") phải bị từ chối, không hiện như bản dịch.
pub fn parse_mymemory_response(resp: &Value, sent: &str) -> Result<String, TranslateError> {
    // Quota trước: 429 bản thân đã là status lỗi, không lẫn với Rejected.
    let quota_out = resp
        .get("quotaFinished")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status_429 = matches!(
        resp.get("responseStatus"),
        Some(Value::String(s)) if s.trim() == "429"
    ) || matches!(resp.get("responseStatus"), Some(Value::Number(n)) if n.as_i64() == Some(429));
    if quota_out || status_429 {
        return Err(TranslateError::Quota);
    }
    let status_ok = match resp.get("responseStatus") {
        Some(Value::Number(n)) => n.as_i64() == Some(200),
        Some(Value::String(s)) => s.trim() == "200",
        _ => false,
    };
    if !status_ok {
        let detail = resp
            .get("responseDetails")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if detail.is_empty() {
            return Err(TranslateError::Rejected(
                "Dịch thất bại (mã lỗi không rõ)".into(),
            ));
        }
        return Err(TranslateError::Rejected(format!(
            "Dịch thất bại ({detail})"
        )));
    }
    let out = resp
        .get("responseData")
        .and_then(|d| d.get("translatedText"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    // Diagnostic MyMemory nhét vào translatedText dù status 200 (vd khi
    // langpair trùng nhau "en|en" → "PLEASE SELECT TWO DISTINCT LANGUAGES").
    let upper = out.to_ascii_uppercase();
    let is_diagnostic = out.is_empty()
        || out == sent
        || upper.contains("PLEASE SELECT TWO DISTINCT LANGUAGES")
        || upper.contains("INVALID EMAIL")
        || upper.contains("QUERY LENGTH LIMIT EXCEEDED")
        || upper.contains("NO QUERY SPECIFIED")
        || upper.contains("MYMEMORY WARNING");
    if is_diagnostic {
        return Err(TranslateError::Empty);
    }
    Ok(out)
}

/// Dịch text qua MyMemory API miễn phí (không key, ~5000 từ/ngày/IP).
/// Trả Err thân thiện khi quota hết/mạng lỗi để GUI toast.
pub async fn translate_via_mymemory(
    http: &reqwest::Client,
    text: &str,
    source: &str,
    target: &str,
) -> Result<String> {
    let text = text.trim();
    if text.is_empty() {
        anyhow::bail!("Tin nhắn trống, không có gì để dịch");
    }
    // MyMemory giới hạn ~500 ký tự/query (q>500 hay 413) → chỉ dịch 450 ký tự
    // đầu và đánh dấu "[dịch 1 phần]" để user biết phần còn lại bị bỏ.
    let truncated = text.chars().count() > 450;
    let short: String = text.chars().take(450).collect();
    let http_resp = http
        .get("https://api.mymemory.translated.net/get")
        .query(&[
            ("q", short.as_str()),
            ("langpair", &format!("{source}|{target}")),
        ])
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Không gọi được dịch vụ dịch ({e})"))?
        .error_for_status()
        .map_err(|e| anyhow::anyhow!("Dịch vụ dịch lỗi HTTP ({e})"))?;
    let resp: Value = http_resp
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("Dịch vụ dịch trả về không hợp lệ ({e})"))?;
    let out = parse_mymemory_response(&resp, &short).map_err(|e| anyhow::anyhow!("{e}"))?;
    if truncated {
        Ok(format!("{out}\n[dịch 1 phần]"))
    } else {
        Ok(out)
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct LinkMetadata {
    pub url: String,
    pub title: String,
    pub desc: String,
    pub thumb: String,
    pub src: String,
}

/// Extract the first `https://` or `http://` URL from a message text string.
pub fn extract_first_url(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let pos = trimmed
        .find("https://")
        .or_else(|| trimmed.find("http://"))?;
    let after = &trimmed[pos..];
    let end = after.find(char::is_whitespace).unwrap_or(after.len());
    let url = after[..end].trim_end_matches(|c: char| matches!(c, ')' | ']' | ',' | ';'));
    if url.len() >= 10 {
        Some(url.to_string())
    } else {
        None
    }
}

fn unescape_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
}

fn extract_meta_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    for pat in [
        format!("{attr_name}=\""),
        format!("{attr_name}='"),
        format!("{attr_name} = \""),
    ] {
        if let Some(idx) = lower.find(&pat) {
            let quote_char = pat.chars().last().unwrap_or('"');
            let rest = &tag[idx + pat.len()..];
            if let Some(end) = rest.find(quote_char) {
                let val = unescape_html_entities(&rest[..end]);
                if !val.is_empty() {
                    return Some(val);
                }
            }
        }
    }
    None
}

/// Redirect-target predicate for sender-controlled preview scrapes: every hop
/// must itself pass the same public-host gate as the initial URL.
fn sender_fetch_redirect_allowed(url: &reqwest::Url) -> bool {
    is_safe_external_image_url(url.as_str())
}

/// True when a DNS answer set is non-empty and every address is public
/// according to the shared MCP download predicate
/// ([`crate::api_mcp::tools::is_forbidden_ssrf_ip`]). Any single non-global
/// answer — loopback, private, link-local, CGNAT, documentation, ULA, or a
/// mapped/embedded spelling of one — denies the whole set.
fn resolved_addrs_all_public(addrs: &[std::net::IpAddr]) -> bool {
    !addrs.is_empty()
        && addrs
            .iter()
            .all(|ip| !crate::api_mcp::tools::is_forbidden_ssrf_ip(*ip))
}

/// Pure decision for one sender-fetch hop: the URL must pass the lexical
/// public-host gate and every supplied address must be public. Split from
/// the async resolver so the decision is testable over fake address sets.
fn sender_fetch_hop_allowed(url: &reqwest::Url, addrs: &[std::net::IpAddr]) -> bool {
    sender_fetch_redirect_allowed(url) && resolved_addrs_all_public(addrs)
}

/// Async gate for one sender-fetch hop: the lexical gate, then — for DNS
/// names — resolution where every answer must be public per
/// [`sender_fetch_hop_allowed`], mirroring the MCP download path
/// (`download_bytes_ssrf_safe`). IP-literal hosts skip resolution because
/// the lexical gate already judged the literal itself; any resolution
/// failure or timeout denies (fail closed).
async fn sender_url_hop_allowed(parsed: &reqwest::Url) -> bool {
    if !is_safe_external_image_url(parsed.as_str()) {
        return false;
    }
    let Some(host_raw) = parsed.host_str() else {
        return false;
    };
    let host = host_raw
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_string();
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return sender_fetch_hop_allowed(parsed, &[ip]);
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    let addrs: Vec<std::net::IpAddr> = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    {
        Ok(Ok(iter)) => iter.map(|addr| addr.ip()).collect(),
        _ => return false,
    };
    sender_fetch_hop_allowed(parsed, &addrs)
}

/// Resolve the parsed host of `raw_url` and require the lexical gate plus,
/// for DNS names, every DNS answer to be a public address. Any parse,
/// resolution, or timeout failure denies (fail closed).
pub(crate) async fn external_host_resolves_public(raw_url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw_url.trim()) else {
        return false;
    };
    sender_url_hop_allowed(&parsed).await
}

/// How a manual sender fetch failed, split so callers keep their existing
/// failure handling (silent skip, permanent-failure flag, or error text).
#[derive(Debug)]
pub(crate) enum SenderFetchError {
    /// A hop failed the lexical or DNS gate, the redirect chain was
    /// malformed or exceeded the hop cap, or the URL did not parse.
    Blocked,
    /// The per-request timeout elapsed.
    TimedOut,
    /// Any other transport error, preserved for caller formatting.
    Transport(reqwest::Error),
}

/// Maximum redirect hops followed by [`fetch_sender_url_manual_redirects`].
const SENDER_FETCH_MAX_REDIRECTS: usize = 5;

/// Fetch `raw_url` following redirects manually, re-validating every hop.
///
/// `client` must be built with `reqwest::redirect::Policy::none()` (see the
/// manual-redirect builders in `session.rs`); with an auto-redirect client
/// reqwest would follow intermediate hops before this loop could gate them.
/// Each hop — the initial URL included — must pass the lexical gate and,
/// for DNS names, resolve only to public addresses ([`sender_url_hop_allowed`]);
/// a `301`/`302`/`303`/`307`/`308` response is followed via its `Location`
/// header (relative targets resolved against the current URL) up to
/// [`SENDER_FETCH_MAX_REDIRECTS`] hops, and any other response is returned
/// for the caller to status-check and read bounded, as before. `timeout`
/// applies per hop. Residual: validation precedes connection with no IP
/// pinning, so a racing DNS swap between gate and connect is accepted on
/// the same terms as the scrape and MCP paths.
pub(crate) async fn fetch_sender_url_manual_redirects(
    client: &reqwest::Client,
    raw_url: &str,
    timeout: std::time::Duration,
    headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
) -> Result<reqwest::Response, SenderFetchError> {
    let mut current = match reqwest::Url::parse(raw_url.trim()) {
        Ok(url) => url,
        Err(_) => return Err(SenderFetchError::Blocked),
    };
    for hop in 0..=SENDER_FETCH_MAX_REDIRECTS {
        if !sender_url_hop_allowed(&current).await {
            return Err(SenderFetchError::Blocked);
        }
        let mut request = client.get(current.clone()).timeout(timeout);
        for (name, value) in headers {
            request = request.header(name.clone(), value.clone());
        }
        let response = request.send().await.map_err(|err| {
            if err.is_timeout() {
                SenderFetchError::TimedOut
            } else if err.is_redirect() {
                SenderFetchError::Blocked
            } else {
                SenderFetchError::Transport(err)
            }
        })?;
        if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        if hop >= SENDER_FETCH_MAX_REDIRECTS {
            return Err(SenderFetchError::Blocked);
        }
        let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
            return Err(SenderFetchError::Blocked);
        };
        let Ok(location) = location.to_str() else {
            return Err(SenderFetchError::Blocked);
        };
        current = match current.join(location) {
            Ok(url) => url,
            Err(_) => return Err(SenderFetchError::Blocked),
        };
    }
    Err(SenderFetchError::Blocked)
}

/// Byte cap for a link-preview scrape. OpenGraph tags live in the document
/// head, so reading a bounded prefix (twice the shared HTML limit) keeps the
/// old first-128KiB parse window while never buffering a whole page.
const LINK_PREVIEW_MAX_BYTES: usize = 2 * crate::media_resources::HTML_LIMIT;

/// Scrape OpenGraph / Twitter Card / HTML `<meta>` tags directly from a webpage URL.
///
/// Sender-controlled URLs that fail [`is_safe_external_image_url`] are skipped
/// silently; non-literal hosts must additionally resolve through DNS to
/// public addresses only (any non-global answer, or a resolution failure,
/// denies the fetch); redirects to URLs failing the lexical gate are not
/// followed; and at most [`LINK_PREVIEW_MAX_BYTES`] of the body are read.
///
/// Residual: redirect hops re-run only the synchronous lexical gate inside
/// reqwest's redirect policy, which cannot await DNS, so a redirect to a
/// public *name* that resolves to a private address is not re-validated
/// here. The initial URL's DNS gate above is the load-bearing check, and the
/// same validate-then-connect DNS gap (no IP pinning) is accepted on the MCP
/// download path.
pub async fn scrape_opengraph_metadata(url: &str) -> Option<LinkMetadata> {
    if !is_safe_external_image_url(url) {
        return None;
    }
    if !external_host_resolves_public(url).await {
        return None;
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(3800))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() > 5 || !sender_fetch_redirect_allowed(attempt.url()) {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .build()
        .ok()?;
    let resp = client
        .get(url)
        .header(
            "User-Agent",
            "Mozilla/5.0 (compatible; Discordbot/2.0; +https://discordapp.com)",
        )
        .header("Accept-Language", "vi-VN,vi;q=0.9,en-US;q=0.8")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = crate::media_resources::read_bounded_response_prefix(resp, LINK_PREVIEW_MAX_BYTES)
        .await
        .ok()?;
    Some(parse_opengraph_html(&String::from_utf8_lossy(&bytes), url))
}

/// Parse OpenGraph / Twitter Card / HTML `<meta>` tags out of already-read HTML.
fn parse_opengraph_html(html: &str, url: &str) -> LinkMetadata {
    let mut og_title = String::new();
    let mut og_desc = String::new();
    let mut og_thumb = String::new();
    let mut og_site = String::new();

    let mut cursor = html;
    while let Some(start) = cursor.find('<') {
        let after = &cursor[start..];
        let Some(end) = after.find('>') else {
            break;
        };
        let tag = &after[..=end];
        cursor = &after[end + 1..];

        if tag
            .get(1..5)
            .map_or(false, |s| s.eq_ignore_ascii_case("meta"))
        {
            let key = extract_meta_attr(tag, "property")
                .or_else(|| extract_meta_attr(tag, "name"))
                .unwrap_or_default()
                .to_ascii_lowercase();
            let Some(content) = extract_meta_attr(tag, "content") else {
                continue;
            };
            match key.as_str() {
                "og:title" | "twitter:title" | "lark:url:video_title" if og_title.is_empty() => {
                    og_title = content;
                }
                "og:description" | "twitter:description" | "description" if og_desc.is_empty() => {
                    og_desc = content;
                }
                "og:image" | "twitter:image" | "lark:url:video_cover_image_url"
                    if og_thumb.is_empty()
                        && content.starts_with("http")
                        && is_safe_external_image_url(&content) =>
                {
                    og_thumb = content;
                }
                "og:site_name" if og_site.is_empty() => {
                    og_site = content;
                }
                _ => {}
            }
        } else if og_title.is_empty()
            && tag
                .get(1..6)
                .map_or(false, |s| s.eq_ignore_ascii_case("title"))
        {
            if let Some(close) = cursor.find("</") {
                let raw_t = unescape_html_entities(&cursor[..close]);
                if !raw_t.is_empty() {
                    og_title = raw_t;
                }
            }
        }
    }

    let domain = url
        .split("://")
        .nth(1)
        .and_then(|r| r.split('/').next())
        .unwrap_or("Liên kết")
        .to_string();
    LinkMetadata {
        url: url.to_string(),
        title: og_title,
        desc: og_desc,
        thumb: og_thumb,
        src: if !og_site.is_empty() { og_site } else { domain },
    }
}

fn is_placeholder_zalo_thumb(thumb: &str) -> bool {
    thumb.is_empty()
        || thumb.contains("feed_thumb_link")
        || thumb.contains("im_parselink")
        || thumb.contains("aHR0cHM6Ly9yZXMtemFsby56YWRuLnZuL3VwbG9hZC9tZWRpYS8yMDE5LzEwLzE1L2ZlZWRfdGh1bWJfbGlua19fMV9fMTU3MTEzMzEyMjc3OF85Mzc4MC5wbmc=")
}

/// Parse rich link metadata (`title`, `desc`, `thumb`, `src`) via Zalo's `/api/message/parselink`
/// (`cmd 11285`) combined with direct OpenGraph HTML scraping fallback.
pub async fn parse_link_metadata(s: &Session, raw_url: &str) -> Result<LinkMetadata> {
    let url = raw_url.trim().to_string();
    let domain = url
        .split("://")
        .nth(1)
        .and_then(|r| r.split('/').next())
        .unwrap_or("Liên kết")
        .to_string();
    let mut meta = LinkMetadata {
        url: url.clone(),
        title: String::new(),
        desc: String::new(),
        thumb: String::new(),
        src: domain.clone(),
    };

    if s.login.is_some() {
        let file_host = if s.domains.file.is_empty() {
            "https://tt-files-wpa.chat.zalo.me"
        } else {
            s.domains.file.trim_end_matches('/')
        };
        let body = obj(&[
            ("link", json!(url)),
            ("version", json!(1)),
            ("imei", json!(s.imei)),
        ]);
        if let Ok(params) = s.encoded_params(&body) {
            let parse_url = format!(
                "{file_host}/api/message/parselink?{}&params={params}",
                COMMON_PARAMS
            );
            if let Ok(resp) = s.get(&parse_url).await {
                let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
                let d = dec
                    .get("data")
                    .and_then(|x| x.get("data").or(Some(x)))
                    .unwrap_or(&dec);
                if let Some(t) = d.get("title").and_then(Value::as_str).map(str::trim) {
                    if !t.is_empty() && t != url {
                        meta.title = t.to_string();
                    }
                }
                if let Some(ds) = d.get("desc").and_then(Value::as_str).map(str::trim) {
                    if !ds.is_empty() && ds != url {
                        meta.desc = ds.to_string();
                    }
                }
                if let Some(th) = d.get("thumb").and_then(Value::as_str).map(str::trim) {
                    if !is_placeholder_zalo_thumb(th) {
                        meta.thumb = th.to_string();
                    }
                }
                if let Some(sr) = d.get("src").and_then(Value::as_str).map(str::trim) {
                    if !sr.is_empty() {
                        meta.src = sr.to_string();
                    }
                }
            }
        }
    }

    if meta.title.is_empty() || meta.thumb.is_empty() || meta.desc.is_empty() {
        if let Some(og) = scrape_opengraph_metadata(&url).await {
            if meta.title.is_empty() && !og.title.is_empty() {
                meta.title = og.title;
            }
            if meta.desc.is_empty() && !og.desc.is_empty() {
                meta.desc = og.desc;
            }
            if meta.thumb.is_empty() && !og.thumb.is_empty() {
                meta.thumb = og.thumb;
            }
            if (meta.src.is_empty() || meta.src == domain) && !og.src.is_empty() {
                meta.src = og.src;
            }
        }
    }

    if meta.title.is_empty() {
        meta.title = domain;
    }
    Ok(meta)
}

/// Send a rich link message (`sendLinkMessage` @ `compact-app-pc.js:14319196`):
/// - 1-1 (`cmd 11286`): `POST {domains.chat}/api/message/link?{common}`
/// - Group (`cmd 11193`): `POST {domains.group}/api/group/sendlink?{common}`
pub async fn send_link_message(
    s: &Session,
    to_id: &str,
    text: &str,
    meta: &LinkMetadata,
    is_group: bool,
) -> Result<Value> {
    send_link_message_with_client_id(s, to_id, text, meta, is_group, next_client_message_id()).await
}

/// Preserve the request client ID for reconciliation with a later server echo.
pub async fn send_link_message_with_client_id(
    s: &Session,
    to_id: &str,
    text: &str,
    meta: &LinkMetadata,
    is_group: bool,
    now: u64,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let msg_str = if text.trim().is_empty() {
        meta.url.as_str()
    } else {
        text.trim()
    };
    let title_str = if meta.title.trim().is_empty() {
        meta.url.as_str()
    } else {
        meta.title.trim()
    };
    let media_json = json!({
        "type": 0,
        "count": 0,
        "mediaTitle": "",
        "artist": "",
        "streamUrl": "",
        "stream_icon": ""
    })
    .to_string();

    let res: Result<Value> = async {
        if is_group {
            let clean_grid = to_id
                .trim_start_matches("group_")
                .trim_start_matches('g')
                .trim_start_matches('G');
            let body = obj(&[
                ("grid", json!(clean_grid)),
                ("msg", json!(msg_str)),
                ("href", json!(meta.url)),
                ("src", json!(meta.src)),
                ("title", json!(title_str)),
                ("desc", json!(meta.desc)),
                ("thumb", json!(meta.thumb)),
                ("type", json!(0)),
                ("media", json!(media_json)),
                ("clientId", json!(now)),
                ("mentionInfo", json!("[]")),
                ("language", json!("vi")),
                ("ttl", json!(0)),
                ("imei", json!(s.imei)),
            ]);
            let params = s.encoded_params(&body)?;
            let url = format!(
                "{}/api/group/sendlink?{}",
                s.domains.group,
                COMMON_PARAMS
            );
            let resp = s.post_form(&url, format!("params={params}")).await?;
            let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
            if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
                if code != 0 {
                    anyhow::bail!("sendlink group error {code}");
                }
            }
            Ok(dec)
        } else {
            let host = if s.domains.chat.contains("-msg-chat.")
                || s.domains.chat.contains("tt-chat2-wpa")
                || s.domains.chat.is_empty()
            {
                "https://tt-chat3-wpa.api.zaloapp.com"
            } else {
                &s.domains.chat
            };
            let body = obj(&[
                ("toId", json!(to_id)),
                ("msg", json!(msg_str)),
                ("href", json!(meta.url)),
                ("src", json!(meta.src)),
                ("title", json!(title_str)),
                ("desc", json!(meta.desc)),
                ("thumb", json!(meta.thumb)),
                ("type", json!(0)),
                ("media", json!(media_json)),
                ("clientId", json!(now)),
                ("mentionInfo", json!("")),
                ("language", json!("vi")),
                ("ttl", json!(0)),
                ("imei", json!(s.imei)),
            ]);
            let params = s.encoded_params(&body)?;
            let url = format!("{host}/api/message/link?{}", COMMON_PARAMS);
            let resp = s.post_form(&url, format!("params={params}")).await?;
            let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
            if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
                if code != 0 {
                    anyhow::bail!("sendlink error {code}");
                }
            }
            Ok(dec)
        }
    }
    .await;

    match res {
        Ok(v) => Ok(v),
        Err(err) => {
            crate::logger::log_error(
                "chat::send_link_message",
                &format!("sendlink failed ({err:?}), falling back to text message with URL"),
            );
            let fallback_text = if msg_str.contains(meta.url.as_str()) {
                msg_str.to_string()
            } else if msg_str.is_empty() {
                meta.url.clone()
            } else {
                format!("{msg_str}\n{}", meta.url)
            };
            if is_group {
                send_group_message_with_client_id(s, to_id, &fallback_text, now).await
            } else {
                send_message_with_client_id(s, to_id, &fallback_text, now).await
            }
        }
    }
}

/// Send a sticker (`sendSticker` in `compact-app-pc.b7bec208c4c8f73e09f8.js:14325410`):
/// - 1-1 (`cmd 11154`): `POST {domains.chat}/api/message/sticker?{common}`
/// - Group (`cmd 11165`): `POST {domains.group}/api/group/sticker?{common}`
pub async fn send_sticker(
    s: &Session,
    to_id: &str,
    sticker_id: u64,
    cate_id: u64,
    sticker_type: u32,
    is_group: bool,
) -> Result<Value> {
    send_sticker_with_client_id(
        s,
        to_id,
        sticker_id,
        cate_id,
        sticker_type,
        is_group,
        next_client_message_id(),
    )
    .await
}

/// Preserve the request client ID for reconciliation with a later server echo.
pub(crate) async fn send_sticker_with_client_id(
    s: &Session,
    to_id: &str,
    sticker_id: u64,
    cate_id: u64,
    sticker_type: u32,
    is_group: bool,
    now: u64,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }

    let url = if is_group {
        let clean_grid = to_id
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G');
        let body = obj(&[
            ("grid", json!(clean_grid)),
            ("stickerId", json!(sticker_id)),
            ("cateId", json!(cate_id)),
            ("type", json!(sticker_type)),
            ("clientId", json!(now)),
            ("imei", json!(s.imei)),
            ("zsource", json!(101)),
        ]);
        let params = s.encoded_params(&body)?;
        let url = format!(
            "{}/api/group/sticker?{}",
            s.domains.group,
            COMMON_PARAMS
        );
        let form = format!("params={params}");
        let resp = s.post_form(&url, form).await?;
        let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
        if let Some(code) = resp.get("error_code").and_then(Value::as_i64) {
            if code != 0 {
                let msg = resp
                    .get("error_message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                return Err(crate::session::SessionError::new(code, msg).into());
            }
        }
        return Ok(resp);
    } else {
        let host = if s.domains.chat.contains("-msg-chat.")
            || s.domains.chat.contains("tt-chat2-wpa")
            || s.domains.chat.is_empty()
        {
            "https://tt-chat3-wpa.api.zaloapp.com"
        } else {
            &s.domains.chat
        };
        format!("{host}/api/message/sticker?{}", COMMON_PARAMS)
    };

    let body = obj(&[
        ("toid", json!(to_id)),
        ("stickerId", json!(sticker_id)),
        ("cateId", json!(cate_id)),
        ("type", json!(sticker_type)),
        ("clientId", json!(now)),
        ("imei", json!(s.imei)),
        ("zsource", json!(101)),
    ]);
    let params = s.encoded_params(&body)?;
    let form = format!("params={params}");
    let resp = s.post_form(&url, form).await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = resp.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = resp
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(crate::session::SessionError::new(code, msg).into());
        }
    }
    Ok(resp)
}

/// Send a native contact card through the forward core (`msgType` 6), preserving
/// the request client ID for reconciliation with a later server echo.
///
/// # Errors
/// Fails when logged out, when `contact_uid` is empty, on transport errors, or
/// when the server rejects the forward with a non-zero `error_code`.
pub(crate) async fn send_contact_card_with_client_id(
    s: &Session,
    to_id: &str,
    contact_uid: &str,
    is_group: bool,
    now: u64,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let contact_uid = contact_uid.trim();
    if contact_uid.is_empty() {
        anyhow::bail!("Thiếu mã người dùng của danh thiếp");
    }
    let file_host = if s.domains.file.is_empty() {
        "https://tt-files-wpa.zaloapp.com"
    } else {
        s.domains.file.trim_end_matches('/')
    };
    let clean_target = if is_group {
        to_id
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G')
    } else {
        to_id
    };
    let fwd_ep = if is_group {
        "/api/group/forward"
    } else {
        "/api/message/forward"
    };
    let fwd_params = build_native_contact_forward_params(
        clean_target,
        is_group,
        now,
        &s.imei,
        contact_uid,
    );
    let enc = s.encoded_params(&fwd_params)?;
    let fwd_url = format!("{file_host}{fwd_ep}?{}", COMMON_PARAMS);
    let resp = s.post_form(&fwd_url, format!("params={enc}")).await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = resp.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = resp
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(crate::session::SessionError::new(code, msg).into());
        }
    }
    Ok(resp)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StickerPackInfo {
    pub id: u64,
    pub name: String,
    pub total_image: u32,
    pub icon_url: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StickerItem {
    pub sticker_id: u64,
    pub cate_id: u64,
    pub sticker_type: u32,
    pub label: String,
}

/// One GIF entry from the Zalo sticker host's Giphy proxy (`/api/message/giphy/*`).
///
/// `thumb` is the `normal.url` rendition used as the send payload's thumb and
/// the picker preview fallback; `href` is the `original.url` rendition sent as
/// the message media URL. `id` is the Giphy id (empty for a forwarded GIF,
/// whose `ChatMessage` carries no Giphy id); `preview_url` and `hd_url` are
/// the optional `preview.url` / `hd.url` renditions.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GifItem {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub thumb: String,
    #[serde(default)]
    pub href: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hd_url: Option<String>,
}

/// Build the exact JSON payload for a GIF send (`POST /api/message/gif` for
/// 1-1, `POST /api/group/gif` for groups; params travel in the query string).
///
/// Pure so the wire shape is unit-testable without a session. `clientId` is
/// the decimal string form per the captured official payload; keep this the
/// single place to switch it to a number if a later manual dump proves
/// numeric. The `contentId` key is omitted entirely when the GIF has no id.
pub fn build_gif_send_params(
    target_id: &str,
    is_group: bool,
    gif: &GifItem,
    client_id: u64,
) -> Value {
    let mut fields = vec![
        ("thumb", json!(gif.thumb)),
        ("width", json!(gif.width)),
        ("height", json!(gif.height)),
        ("msg", json!("")),
        ("type", json!(0)),
        ("href", json!(gif.href)),
    ];
    if !gif.id.trim().is_empty() {
        fields.push(("contentId", json!(gif.id)));
    }
    fields.push(("src", json!(1)));
    fields.push(("ttl", json!(0)));
    if is_group {
        let clean_grid = target_id
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G');
        fields.push(("grid", json!(clean_grid)));
        fields.push(("visibility", json!(0)));
    } else {
        fields.push(("toid", json!(target_id)));
    }
    fields.push(("clientId", json!(client_id.to_string())));
    obj(&fields)
}

/// Send a GIF picked from the Giphy tray: params in the URL query, empty body.
///
/// Mirrors [`send_sticker_with_client_id`] transport, decryption and
/// `error_code` handling, adapted to the GIF endpoints: 1-1 goes to the file
/// host (`/api/message/gif`), groups to the group host (`/api/group/gif`).
pub(crate) async fn send_gif_with_client_id(
    s: &Session,
    to_id: &str,
    gif: &GifItem,
    is_group: bool,
    now: u64,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = build_gif_send_params(to_id, is_group, gif, now);
    let params = s.encoded_params(&body)?;
    let url = if is_group {
        format!(
            "{}/api/group/gif?{}&params={params}",
            s.domains.group.trim_end_matches('/'),
            COMMON_PARAMS
        )
    } else {
        let file_host = if s.domains.file.is_empty() {
            "https://tt-files-wpa.zaloapp.com"
        } else {
            s.domains.file.trim_end_matches('/')
        };
        format!("{file_host}/api/message/gif?{}&params={params}", COMMON_PARAMS)
    };
    let resp = s.post_form(&url, String::new()).await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = resp.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = resp
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err(crate::session::SessionError::new(code, msg).into());
        }
    }
    Ok(resp)
}

/// Parse a Giphy search/trending response into GIF items.
///
/// Accepts every proven envelope nesting after decryption: `data_list`,
/// `data.data_list` and `data.data.data_list` (plus a bare top-level array).
/// Items lacking an id or a `normal.url` are dropped; a missing
/// `original.url` falls back to the normal rendition.
pub fn parse_gif_list(resp: &Value) -> Vec<GifItem> {
    let arr = resp
        .get("data_list")
        .and_then(Value::as_array)
        .or_else(|| {
            resp.get("data")
                .and_then(|d| d.get("data_list"))
                .and_then(Value::as_array)
        })
        .or_else(|| {
            resp.get("data")
                .and_then(|d| d.get("data"))
                .and_then(|d| d.get("data_list"))
                .and_then(Value::as_array)
        })
        .or_else(|| resp.as_array())
        .cloned()
        .unwrap_or_default();
    let rendition_url = |item: &Value, key: &str| -> Option<String> {
        item.get(key)
            .and_then(|r| r.get("url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string)
    };
    let mut items = Vec::with_capacity(arr.len());
    for item in &arr {
        let id = match item.get("id") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        if id.is_empty() {
            continue;
        }
        let Some(normal_url) = rendition_url(item, "normal") else {
            continue;
        };
        let original = item.get("original");
        let href = rendition_url(item, "original").unwrap_or_else(|| normal_url.clone());
        let dimension = |key: &str| -> u32 {
            original
                .and_then(|o| o.get(key))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32
        };
        items.push(GifItem {
            id,
            thumb: normal_url,
            href,
            width: dimension("width"),
            height: dimension("height"),
            preview_url: rendition_url(item, "preview"),
            hd_url: rendition_url(item, "hd"),
        });
    }
    items
}

/// Sticker host for the Giphy proxy endpoints, with the same fallback the
/// sticker catalog/search paths use when the service map has no entry.
fn gif_sticker_host(s: &Session) -> String {
    if s.domains.sticker.is_empty() {
        "https://tt-sticker-wpa.chat.zalo.me".to_string()
    } else {
        s.domains.sticker.trim_end_matches('/').to_string()
    }
}

/// Page size for Giphy search/trending requests, matching the sticker
/// picker's grid page.
const GIF_PAGE_LIMIT: u32 = 24;

/// Search GIFs by keyword through the Zalo sticker host's Giphy proxy
/// (`GET /api/message/giphy/search`), params encoded in the query string.
pub async fn search_gifs_keyword(
    s: &Session,
    keyword: &str,
    offset: u32,
) -> Result<Vec<GifItem>> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let params = s.encoded_params(&json!({
        "keyword": keyword,
        "offset": offset,
        "limit": GIF_PAGE_LIMIT,
    }))?;
    let url = format!(
        "{}/api/message/giphy/search?{}&params={params}",
        gif_sticker_host(s),
        COMMON_PARAMS
    );
    let resp = s.get(&url).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    Ok(parse_gif_list(&dec))
}

/// Fetch one trending GIF page through the Zalo sticker host's Giphy proxy
/// (`GET /api/message/giphy/trending`), params encoded in the query string.
pub async fn fetch_gif_trending(s: &Session, offset: u32) -> Result<Vec<GifItem>> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let params = s.encoded_params(&json!({
        "offset": offset,
        "limit": GIF_PAGE_LIMIT,
        "imei": s.imei,
    }))?;
    let url = format!(
        "{}/api/message/giphy/trending?{}&params={params}",
        gif_sticker_host(s),
        COMMON_PARAMS
    );
    let resp = s.get(&url).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    Ok(parse_gif_list(&dec))
}

/// Fetch the complete Zalo Sticker Store catalog (`getStickerCatsV2` -> `getAllCate` in `compact-app-pc.js:14288962`).
///
/// Returns ~390 official Zalo sticker packs sorted by newest/featured first and caches them to
/// `store_packs.json` in the active account's media cache.
pub async fn fetch_sticker_store_packs(s: &Session) -> Result<Vec<StickerPackInfo>> {
    let cache_dir = crate::account_manager::ensure_media_cache_dir();
    let cache_path = cache_dir.join("store_packs.json");
    if let Ok(raw_cache) = std::fs::read_to_string(&cache_path) {
        if let Ok(cached) = serde_json::from_str::<Vec<StickerPackInfo>>(&raw_cache) {
            if cached.len() >= 20 {
                return Ok(cached);
            }
        }
    }

    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let sticker_host = if s.domains.sticker.is_empty() {
        "https://tt-sticker-wpa.chat.zalo.me"
    } else {
        s.domains.sticker.trim_end_matches('/')
    };
    let key = s.session_key_bytes();
    if key.is_empty() {
        anyhow::bail!("thiếu session key để tải kho nhãn dán");
    }
    let enc_empty = crate::crypto::encode_aes(key, "")?;
    let mut encoded_param = String::with_capacity(enc_empty.len() + 16);
    for b in enc_empty.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded_param.push(b as char);
            }
            _ => {
                use std::fmt::Write;
                let _ = write!(encoded_param, "%{b:02X}");
            }
        }
    }

    let list_url = format!(
        "{sticker_host}/api/message/sticker/category/list/v2?{}&params={encoded_param}",
        COMMON_PARAMS
    );
    let resp = s.get(&list_url).await?;
    let dec = s.maybe_decrypt(resp, key).await;
    let data = dec.get("data").unwrap_or(&dec);

    let ex_ids: std::collections::HashSet<u64> = data
        .get("exCateIds")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();

    let data_url = data
        .get("dataUrl")
        .and_then(Value::as_str)
        .unwrap_or("https://zalo-api.zadn.vn/api/emoticon/pcweb/getAllCate")
        .replace("http://", "https://");

    let cdn_resp = s.http.get(&data_url).send().await?;
    let raw_bytes = cdn_resp.bytes().await?;
    let json_text = if raw_bytes.len() >= 2 && raw_bytes[0] == 0x1f && raw_bytes[1] == 0x8b {
        use std::io::Read;
        let mut gz = flate2::read::GzDecoder::new(&raw_bytes[..]);
        let mut out = String::new();
        gz.read_to_string(&mut out)?;
        out
    } else {
        String::from_utf8_lossy(&raw_bytes).into_owned()
    };

    let arr: Vec<Value> = serde_json::from_str(&json_text)?;
    let mut packs = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(id) = item.get("id").and_then(Value::as_u64) else {
            continue;
        };
        if id == 0 || ex_ids.contains(&id) {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() || name.to_lowercase().contains("test") {
            continue;
        }
        let total_image = item.get("totalImage").and_then(Value::as_u64).unwrap_or(16) as u32;
        let icon_url = item
            .get("iconUrl")
            .or_else(|| item.get("thumbImg"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace("http://", "https://");
        packs.push(StickerPackInfo {
            id,
            name,
            total_image,
            icon_url,
        });
    }

    // Sort newest packs first (`id` descending) so modern Zalo packs appear at the top of the store
    packs.sort_by(|a, b| b.id.cmp(&a.id));
    if let Ok(txt) = serde_json::to_string(&packs) {
        let _ = std::fs::write(&cache_path, txt);
    }
    Ok(packs)
}

/// Fetch all stickers belonging to a specific category (`getStickerCategoryDetail` — `cmd 11284`).
pub async fn fetch_sticker_pack_items(
    s: &Session,
    cate_id: u64,
    pack_name: &str,
) -> Result<Vec<StickerItem>> {
    if cate_id == 0 {
        return Ok((1..=30)
            .map(|id| StickerItem {
                sticker_id: id,
                cate_id: 0,
                sticker_type: 7,
                label: format!("Củ hành #{id}"),
            })
            .collect());
    }

    let cache_dir = crate::account_manager::ensure_media_cache_dir();
    let cache_path = cache_dir.join(format!("pack_{cate_id}.json"));
    if let Ok(raw_cache) = std::fs::read_to_string(&cache_path) {
        if let Ok(cached) = serde_json::from_str::<Vec<StickerItem>>(&raw_cache) {
            if !cached.is_empty() {
                return Ok(cached);
            }
        }
    }

    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let sticker_host = if s.domains.sticker.is_empty() {
        "https://tt-sticker-wpa.chat.zalo.me"
    } else {
        s.domains.sticker.trim_end_matches('/')
    };
    let params = s.encoded_params(&json!({ "cid": cate_id.to_string() }))?;
    let url = format!(
        "{sticker_host}/api/message/sticker/category/sticker_detail?{}&params={params}",
        COMMON_PARAMS
    );
    let resp = s.get(&url).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    let arr = dec
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| dec.as_array())
        .cloned()
        .unwrap_or_default();

    let mut items = Vec::with_capacity(arr.len());
    for (idx, it) in arr.iter().enumerate() {
        let Some(sid) = it
            .get("id")
            .or_else(|| it.get("stickerId"))
            .and_then(Value::as_u64)
        else {
            continue;
        };
        let cid = it.get("cateId").and_then(Value::as_u64).unwrap_or(cate_id);
        let stype = it.get("type").and_then(Value::as_u64).unwrap_or(7) as u32;
        items.push(StickerItem {
            sticker_id: sid,
            cate_id: cid,
            sticker_type: stype,
            label: format!("{pack_name} #{}", idx + 1),
        });
    }

    if !items.is_empty() {
        if let Ok(txt) = serde_json::to_string(&items) {
            let _ = std::fs::write(&cache_path, txt);
        }
    }
    Ok(items)
}

/// Normalize a sticker keyword by converting non-breaking spaces (`\u{a0}`), collapsing
/// consecutive whitespace to a single ASCII space, and converting to lowercase.
pub fn normalize_sticker_keyword(s: &str) -> String {
    s.replace('\u{a0}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Strip Vietnamese diacritics to lowercase ASCII (`simpleStripVietnamese` in `compact-app-pc.js:12955017`).
pub fn strip_vn_for_sticker_kw(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for raw in s.chars() {
        for c in raw.to_lowercase() {
            let mapped = match c {
                'à' | 'á' | 'ạ' | 'ả' | 'ã' | 'â' | 'ầ' | 'ấ' | 'ậ' | 'ẩ' | 'ẫ' | 'ă' | 'ằ'
                | 'ắ' | 'ặ' | 'ẳ' | 'ẵ' => 'a',
                'è' | 'é' | 'ẹ' | 'ẻ' | 'ẽ' | 'ê' | 'ề' | 'ế' | 'ệ' | 'ể' | 'ễ' => {
                    'e'
                }
                'ì' | 'í' | 'ị' | 'ỉ' | 'ĩ' => 'i',
                'ò' | 'ó' | 'ọ' | 'ỏ' | 'õ' | 'ô' | 'ồ' | 'ố' | 'ộ' | 'ổ' | 'ỗ' | 'ơ' | 'ờ'
                | 'ớ' | 'ợ' | 'ở' | 'ỡ' => 'o',
                'ù' | 'ú' | 'ụ' | 'ủ' | 'ũ' | 'ư' | 'ừ' | 'ứ' | 'ự' | 'ử' | 'ữ' => {
                    'u'
                }
                'ỳ' | 'ý' | 'ỵ' | 'ỷ' | 'ỹ' => 'y',
                'đ' => 'd',
                '\u{a0}' => ' ',
                other => other,
            };
            out.push(mapped);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Map common unaccented Vietnamese keywords, English terms, or chat slang to the accented
/// Vietnamese form indexed by Zalo's `/api/message/sticker/suggest/stickers` (`cmd 11741`) and
/// `/api/message/sticker/search` (`cmd 11747`) endpoints.
pub fn canonical_accented_vn_for_sticker(stripped: &str) -> Option<&'static str> {
    match stripped {
        "nho" | "nho em" | "nho anh" | "nho qua" | "miss" | "miss u" | "miss you" => Some("nhớ"),
        "khoc" | "huhu" | "huhuhu" | "hic" | "cry" => Some("khóc"),
        "buon" | "buon qua" | "sad" | "tui than" => Some("buồn"),
        "vui" | "vui ve" | "vui qua" | "happy" => Some("vui"),
        "cuoi" | "mac cuoi" | "buon cuoi" => Some("cười"),
        "yeu" | "iu" | "yeu em" | "yeu anh" | "iu em" | "iu anh" | "love" | "love u"
        | "love you" | "tha tim" | "tim" => Some("yêu"),
        "thuong" | "thuong em" | "thuong anh" | "thuong qua" => Some("thương"),
        "gian" | "gian doi" | "doi hon" | "tuc" | "buc" | "buc minh" | "cay" | "angry" => {
            Some("giận")
        }
        "met" | "met qua" | "met moi" | "duoi" | "duoi qua" | "tired" => Some("mệt"),
        "doi" | "doi bung" | "doi qua" | "hungry" => Some("đói"),
        "an" | "an com" | "di an" => Some("ăn cơm"),
        "ca phe" | "cf" | "cafe" | "coffee" => Some("cà phê"),
        "tra sua" | "trasua" => Some("trà sữa"),
        "nhau" | "di nhau" | "bia" | "dzoo" | "dzo" => Some("nhậu"),
        "ngu" | "di ngu" | "buon ngu" | "ngu ngon" | "ngu ngon nhe" | "ngu ngon nha"
        | "good night" | "goodnight" | "gn" | "g9" => Some("ngủ"),
        "chao" | "xin chao" | "chao ban" | "chao anh" | "chao chi" | "chao em" | "he lo"
        | "helo" => Some("xin chào"),
        "cam on" | "cam on ban" | "cam on anh" | "cam on chi" | "cam on em" | "cam on nhieu"
        | "thank" | "thanks" | "thank you" | "tks" | "tkss" | "thank kiu" => Some("cảm ơn"),
        "xin loi" | "xin loi nha" | "xin loi nhe" | "sorry" | "sr" | "so ry" => Some("xin lỗi"),
        "tam biet" | "tam biet nhe" | "bye" | "byebye" | "good bye" | "goodbye" | "bibi" | "pp" => {
            Some("tạm biệt")
        }
        "chuc mung" | "happy birthday" | "hpbd" | "sinh nhat" | "cmsn" => Some("chúc mừng"),
        "tet" | "chuc mung nam moi" | "nam moi" => Some("tết"),
        "co len" | "co gang" | "fighting" => Some("cố lên"),
        "tuyet" | "tuyet voi" | "xuat sac" | "dinh" | "dinh qua" | "chuan" | "duoc" => {
            Some("tuyệt vời")
        }
        "ngai" | "ngai qua" | "ngai nhi" | "xau ho" => Some("ngại"),
        "so" | "so qua" | "scared" => Some("sợ"),
        "lanh" | "lanh qua" | "lanh khong" | "ret" | "ret qua" => Some("lạnh"),
        "nong" | "nong qua" | "nong buc" => Some("nóng"),
        "tien" | "luong" => Some("tiền"),
        "het tien" | "ngheo" | "ngheo qua" | "vi rong" => Some("hết tiền"),
        "quy" | "lay" | "xin" | "van xin" => Some("lạy"),
        "ban" | "ban qua" | "busy" => Some("bận"),
        "chan" | "chan qua" | "chan doi" | "boring" => Some("chán"),
        "cho" | "cho chut" | "cho xiu" | "doi chut" | "doi xiu" | "wait" => Some("chờ chút"),
        "di choi" | "choi" | "dao pho" => Some("đi chơi"),
        "di lam" | "lam viec" | "deadline" | "code" => Some("làm"),
        "hong" | "hong chuyen" | "ngac nhien" => Some("ngạc nhiên"),
        _ => None,
    }
}

/// Build the deduplicated list of query variants (accented + unaccented + canonical synonym)
/// to maximize recall across both Zalo Sticker Suggest (`cmd 11741`) and Search (`cmd 11747`).
pub fn canonical_vn_sticker_queries(keyword: &str) -> Vec<String> {
    let norm = normalize_sticker_keyword(keyword);
    if norm.is_empty() {
        return Vec::new();
    }
    let stripped = strip_vn_for_sticker_kw(&norm);
    let mut queries = vec![norm.clone()];
    if !stripped.is_empty() && stripped != norm && !queries.contains(&stripped) {
        queries.push(stripped.clone());
    }
    if let Some(accented) = canonical_accented_vn_for_sticker(&stripped) {
        let acc_s = accented.to_string();
        if !queries.contains(&acc_s) {
            queries.push(acc_s.clone());
        }
        let acc_stripped = strip_vn_for_sticker_kw(&acc_s);
        if !acc_stripped.is_empty() && !queries.contains(&acc_stripped) {
            queries.push(acc_stripped);
        }
    }
    queries.truncate(4);
    queries
}

/// Fetch official Zalo contextual sticker trigger keywords (`getStickerListKeyWords` — `cmd 11740`).
/// Includes both normalized accented/raw forms and ASCII-folded forms so typing accented or
/// unaccented Vietnamese triggers suggestions reliably.
pub async fn fetch_sticker_suggest_keywords(s: &Session) -> Result<Vec<String>> {
    let cache_dir = crate::account_manager::ensure_media_cache_dir();
    let cache_path = cache_dir.join("suggest_keywords_v2.json");
    if let Ok(raw_cache) = std::fs::read_to_string(&cache_path) {
        if let Ok(cached) = serde_json::from_str::<Vec<String>>(&raw_cache) {
            if cached.len() >= 100 {
                return Ok(cached);
            }
        }
    }
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let sticker_host = if s.domains.sticker.is_empty() {
        "https://tt-sticker-wpa.chat.zalo.me"
    } else {
        s.domains.sticker.trim_end_matches('/')
    };
    let params = s.encoded_params(&json!({ "imei": s.imei }))?;
    let url = format!(
        "{sticker_host}/api/message/sticker/suggest/keywords?{}&params={params}",
        COMMON_PARAMS
    );
    let resp = match s.get(&url).await {
        Ok(r) => r,
        Err(_) => {
            let fallback_url = format!(
                "https://tt-sticker-wpa.zaloapp.com/api/message/sticker/suggest/keywords?{}&params={params}",
                COMMON_PARAMS
            );
            s.get(&fallback_url).await?
        }
    };
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    let mut seen = std::collections::HashSet::new();
    let mut kws: Vec<String> = Vec::new();
    if let Some(arr) = dec
        .get("data")
        .or(Some(&dec))
        .and_then(|d| d.get("keywords"))
        .and_then(Value::as_array)
    {
        for raw_v in arr {
            let Some(raw_str) = raw_v.as_str() else {
                continue;
            };
            let norm = normalize_sticker_keyword(raw_str);
            if norm.is_empty() || norm.starts_with("zkwd_") {
                continue;
            }
            if seen.insert(norm.clone()) {
                kws.push(norm.clone());
            }
            let stripped = strip_vn_for_sticker_kw(&norm);
            if !stripped.is_empty() && seen.insert(stripped.clone()) {
                kws.push(stripped);
            }
        }
    }
    if !kws.is_empty() {
        if let Ok(txt) = serde_json::to_string(&kws) {
            let _ = std::fs::write(&cache_path, txt);
        }
    }
    Ok(kws)
}

async fn query_sticker_endpoints_once(
    s: &Session,
    sticker_host: &str,
    queries: &[String],
) -> Vec<(u64, u64, u32, u8)> {
    let mut futs = Vec::with_capacity(queries.len() * 2);
    for (q_idx, q) in queries.iter().enumerate() {
        // 1) Contextual suggest endpoint (`getStickerSuggestion` — `cmd 11741`)
        let sugg_body = obj(&[
            ("keyword", json!(q)),
            ("gif", json!(1)),
            ("guggy", json!(0)),
            ("imei", json!(s.imei)),
        ]);
        if let Ok(params) = s.encoded_params(&sugg_body) {
            let url = format!(
                "{sticker_host}/api/message/sticker/suggest/stickers?{}&params={params}",
                COMMON_PARAMS
            );
            let is_primary = q_idx == 0;
            futs.push(async move {
                let Ok(resp) = s.get(&url).await else {
                    return Vec::new();
                };
                let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
                let arr = dec
                    .get("data")
                    .or(Some(&dec))
                    .and_then(|d| d.get("sugg_sticker"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut items = Vec::with_capacity(arr.len());
                for it in arr {
                    let Some(sid) = it
                        .get("sticker_id")
                        .or_else(|| it.get("id"))
                        .and_then(Value::as_u64)
                    else {
                        continue;
                    };
                    let cid = it
                        .get("cate_id")
                        .or_else(|| it.get("cateId"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let stype = it.get("type").and_then(Value::as_u64).unwrap_or(7) as u32;
                    items.push((cid, sid, stype, if is_primary { 3u8 } else { 2u8 }));
                }
                items
            });
        }
    }

    let mut search_futs = Vec::with_capacity(queries.len());
    for (q_idx, q) in queries.iter().enumerate() {
        // 2) Full sticker tag search endpoint (`searchSticker` — `cmd 11747`)
        let search_body = obj(&[
            ("keyword", json!(q)),
            ("limit", json!(30)),
            ("srcType", json!(0)),
            ("imei", json!(s.imei)),
        ]);
        if let Ok(params) = s.encoded_params(&search_body) {
            let url = format!(
                "{sticker_host}/api/message/sticker/search?{}&params={params}",
                COMMON_PARAMS
            );
            let is_primary = q_idx == 0;
            search_futs.push(async move {
                let Ok(resp) = s.get(&url).await else {
                    return Vec::new();
                };
                let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
                let arr = dec
                    .get("data")
                    .and_then(Value::as_array)
                    .or_else(|| dec.as_array())
                    .cloned()
                    .unwrap_or_default();
                let mut items = Vec::with_capacity(arr.len());
                for it in arr {
                    let Some(sid) = it
                        .get("sticker_id")
                        .or_else(|| it.get("id"))
                        .and_then(Value::as_u64)
                    else {
                        continue;
                    };
                    let cid = it
                        .get("cate_id")
                        .or_else(|| it.get("cateId"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let stype = it.get("type").and_then(Value::as_u64).unwrap_or(7) as u32;
                    items.push((cid, sid, stype, if is_primary { 3u8 } else { 2u8 }));
                }
                items
            });
        }
    }

    let (sugg_batches, search_batches) = tokio::join!(
        futures_util::future::join_all(futs),
        futures_util::future::join_all(search_futs)
    );

    // Merge and boost stickers that matched across multiple endpoints/queries
    let mut score_map: std::collections::HashMap<u64, (u64, u32, u8)> =
        std::collections::HashMap::new();
    for batch in sugg_batches.into_iter().chain(search_batches.into_iter()) {
        for (cid, sid, stype, weight) in batch {
            score_map
                .entry(sid)
                .and_modify(|e| {
                    e.2 = e.2.saturating_add(weight);
                    if e.0 == 0 && cid > 0 {
                        e.0 = cid;
                    }
                })
                .or_insert((cid, stype, weight));
        }
    }

    score_map
        .into_iter()
        .map(|(sid, (cid, stype, score))| (cid, sid, stype, score))
        .collect()
}

/// Search Zalo stickers by Vietnamese, English, or emoji keyword by querying both
/// `/api/message/sticker/suggest/stickers` (`cmd 11741`) and `/api/message/sticker/search` (`cmd 11747`)
/// concurrently across accented and unaccented Vietnamese variants.
pub async fn search_stickers_by_keyword(s: &Session, keyword: &str) -> Result<Vec<StickerItem>> {
    let kw = normalize_sticker_keyword(keyword);
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    let cache_dir = crate::account_manager::ensure_media_cache_dir();
    let cache_path = cache_dir.join(format!("suggest_v2_{}.json", crate::crypto::md5_hex(&kw)));
    if let Ok(raw_cache) = std::fs::read_to_string(&cache_path) {
        if let Ok(cached) = serde_json::from_str::<Vec<StickerItem>>(&raw_cache) {
            if !cached.is_empty() {
                return Ok(cached);
            }
        }
    }
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let sticker_host = if s.domains.sticker.is_empty() {
        "https://tt-sticker-wpa.chat.zalo.me"
    } else {
        s.domains.sticker.trim_end_matches('/')
    };

    let queries = canonical_vn_sticker_queries(&kw);
    let mut raw_items = query_sticker_endpoints_once(s, sticker_host, &queries).await;

    // If a multi-word sentence/phrase (e.g. "anh ơi đi chơi", "hôm nay mệt quá") had no direct match,
    // automatically fallback to its trailing 2-word phrase (`tail2`) or trailing word (`last_word`).
    if raw_items.is_empty() {
        let words: Vec<&str> = kw.split_whitespace().collect();
        if words.len() >= 2 && words.len() <= 5 {
            let mut fallback_phrases = Vec::new();
            if words.len() >= 3 {
                fallback_phrases.push(format!(
                    "{} {}",
                    words[words.len() - 2],
                    words[words.len() - 1]
                ));
            }
            let last_w = words[words.len() - 1];
            if last_w.chars().count() >= 2 {
                fallback_phrases.push(last_w.to_string());
            }
            for fb in fallback_phrases {
                let fb_queries = canonical_vn_sticker_queries(&fb);
                raw_items = query_sticker_endpoints_once(s, sticker_host, &fb_queries).await;
                if !raw_items.is_empty() {
                    break;
                }
            }
        }
    }

    // Prioritize modern illustrated Zalo character packs (`cate_id` descending, matching Zalo PC's
    /// `pointCate` ranking) and exclude legacy round-emoji/photo-meme packs when character packs exist.
    const LEGACY_NON_CHAR_PACKS: &[u64] = &[
        0, 50, 10788, 11190, 11984, 11998, 12002, 12003, 12024, 12658,
    ];
    let has_modern_char = raw_items
        .iter()
        .any(|(cid, _, _, _)| *cid >= 10000 && !LEGACY_NON_CHAR_PACKS.contains(cid));
    if has_modern_char {
        raw_items.retain(|(cid, _, _, _)| *cid >= 10000 && !LEGACY_NON_CHAR_PACKS.contains(cid));
    }
    // Sort by relevance score first (matched in both search + suggest), then newest pack (`cate_id` desc)
    raw_items.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| b.0.cmp(&a.0)));

    // Keep at most 2 stickers from the same pack in the first pass so suggestions show diverse characters,
    // then fill up to 24 items if needed for Sticker Picker search grids.
    let mut pack_counts: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
    let mut out = Vec::with_capacity(24);
    let mut deferred = Vec::new();
    for &(cid, sid, stype, _) in &raw_items {
        let cnt = pack_counts.entry(cid).or_insert(0);
        if *cnt >= 2 {
            deferred.push((cid, sid, stype));
            continue;
        }
        *cnt += 1;
        let idx = out.len() + 1;
        out.push(StickerItem {
            sticker_id: sid,
            cate_id: cid,
            sticker_type: stype,
            label: format!("{kw} #{idx}"),
        });
        if out.len() >= 24 {
            break;
        }
    }
    for (cid, sid, stype) in deferred {
        if out.len() >= 24 {
            break;
        }
        let idx = out.len() + 1;
        out.push(StickerItem {
            sticker_id: sid,
            cate_id: cid,
            sticker_type: stype,
            label: format!("{kw} #{idx}"),
        });
    }

    if !out.is_empty() {
        if let Ok(txt) = serde_json::to_string(&out) {
            let _ = std::fs::write(&cache_path, txt);
        }
    }
    Ok(out)
}

/// Send a quote/reply message (`sendQuoteMessage` / `sendGroupQuoteMessage` in `compact-app-pc.b7bec208c4c8f73e09f8.js:14317494`):
/// - 1-1 (`cmd 11771`): `POST {domains.chat}/api/message/quote?{common}`
/// - Group (`cmd 11197`): `POST {domains.group}/api/group/quote?{common}`
/// Automatically falls back to `send_message` / `send_group_message` if the quoted message lacks a server ID.
pub async fn send_quote_message(
    s: &Session,
    to_id: &str,
    text: &str,
    quoted: &ChatMessage,
    is_group: bool,
) -> Result<Value> {
    send_quote_message_with_client_id(s, to_id, text, quoted, is_group, next_client_message_id())
        .await
}

/// Wire identity of a quoted message, as the quote endpoints expect it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuoteTarget {
    /// `qmsgOwner`: uid of the quoted message's sender.
    pub owner: String,
    /// `qmsgId`: server `msgId`.
    pub msg_id: Option<String>,
    /// `qmsgCliId`: sender's `cliMsgId`.
    pub cli_msg_id: Option<String>,
}

/// Resolve `qmsgOwner` / `qmsgId` / `qmsgCliId` from wire identity.
///
/// `ChatMessage::sender` is a display name for many group rows, and `ChatMessage::id`
/// may hold the `cliMsgId` (`35_exact_message_identity.md`), so neither is used directly.
pub(crate) fn quote_target(
    quoted: &ChatMessage,
    my_uid: &str,
    to_id: &str,
    is_group: bool,
) -> QuoteTarget {
    let owner = if quoted.is_outgoing {
        my_uid.to_string()
    } else if let Some(uid) = sidebar_sender_id(quoted) {
        uid
    } else if !quoted.sender.is_empty() && quoted.sender.bytes().all(|b| b.is_ascii_digit()) {
        quoted.sender.clone()
    } else if !is_group {
        to_id.to_string()
    } else {
        "0".to_string()
    };
    QuoteTarget {
        owner,
        msg_id: server_message_id(quoted),
        cli_msg_id: client_message_id(quoted),
    }
}

fn is_video_url_like(url: &str) -> bool {
    let l = url.trim().to_ascii_lowercase();
    (l.starts_with("http://") || l.starts_with("https://"))
        && (l.ends_with(".mp4")
            || l.ends_with(".mov")
            || l.ends_with(".webm")
            || l.ends_with(".mkv")
            || l.ends_with(".avi")
            || l.contains("/video/")
            || l.contains("videomedia")
            || l.contains("video-")
            || l.contains("video.")
            || l.contains(".dlmd.me"))
}

fn is_image_filename_only(s: &str) -> bool {
    let l = s.trim().to_ascii_lowercase();
    let ext = l.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    attachment_family(ext) == AttachmentFamily::Image
}

fn is_raw_json_literal(s: &str) -> bool {
    let t = s.trim();
    ((t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']')))
        && serde_json::from_str::<Value>(t).is_ok()
}

fn clean_quote_text_candidate(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t == "sendBubbleMessage" || is_raw_json_literal(t) {
        return None;
    }
    Some(t.to_string())
}

fn clean_media_quote_caption(
    raw: Option<&str>,
    reject_image_filenames: bool,
    extra_skip: &[&str],
) -> Option<String> {
    let t = clean_quote_text_candidate(raw?)?;
    if t.starts_with("http://") || t.starts_with("https://") {
        return None;
    }
    if t.len() > 20 && !t.contains(' ') && !t.contains('.') {
        return None;
    }
    if extra_skip.iter().any(|s| t.eq_ignore_ascii_case(s)) {
        return None;
    }
    if reject_image_filenames && is_image_filename_only(&t) {
        return None;
    }
    Some(t)
}

fn format_media_quote_label(
    prefix: &str,
    alt_prefix: Option<&str>,
    caption: Option<String>,
) -> String {
    let Some(cap) = caption else {
        return prefix.to_string();
    };
    let c = cap.trim();
    if c.is_empty() || c == prefix || alt_prefix.is_some_and(|a| c == a) {
        return prefix.to_string();
    }
    if c.starts_with(prefix) && c[prefix.len()..].starts_with(char::is_whitespace) {
        let rest = c[prefix.len()..].trim();
        return if rest.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix} {rest}")
        };
    }
    if let Some(alt) = alt_prefix {
        if c.starts_with(alt) && c[alt.len()..].starts_with(char::is_whitespace) {
            let rest = c[alt.len()..].trim();
            return if rest.is_empty() {
                prefix.to_string()
            } else {
                format!("{prefix} {rest}")
            };
        }
    }
    format!("{prefix} {c}")
}

/// Returns `true` when `reply_to_text` is absent, blank, or carries unparsed wire JSON / CDN URLs.
pub(crate) fn is_missing_or_raw_quote_text(text: Option<&str>) -> bool {
    match text.map(str::trim) {
        None | Some("") => true,
        Some(t) => {
            is_raw_json_literal(t)
                || t == "sendBubbleMessage"
                || is_direct_image_url(t)
                || is_video_url_like(t)
        }
    }
}

/// Canonical display summary for a `ChatMessage` when it is quoted in a reply.
pub(crate) fn quote_preview_text(quoted: &ChatMessage) -> String {
    let raw_text = quoted
        .text
        .strip_prefix("[Đã thu hồi] ")
        .unwrap_or(&quoted.text)
        .trim();

    if quoted.sticker_id.is_some()
        || quoted.kind == crate::message_model::MessageKind::Sticker
        || raw_text == "[Nhãn dán]"
    {
        return "[Nhãn dán]".to_string();
    }
    if quoted.kind == crate::message_model::MessageKind::Voice
        || quoted.link_src.as_deref() == Some("Thoại Zalo")
        || raw_text == "[Tin nhắn thoại]"
    {
        return "[Tin nhắn thoại]".to_string();
    }
    if quoted.kind == crate::message_model::MessageKind::Video
        || quoted.link_src.as_deref() == Some("Video Zalo")
        || raw_text == "[Video]"
        || raw_text.starts_with("[Video] ")
        || quoted.link_url.as_deref().is_some_and(is_video_url_like)
    {
        let cap = clean_media_quote_caption(Some(raw_text), false, &["Video", "[Tập tin]"])
            .filter(|s| !s.starts_with("[Tập tin]"))
            .or_else(|| clean_media_quote_caption(quoted.link_desc.as_deref(), false, &["Video"]));
        return format_media_quote_label("[Video]", None, cap);
    }
    let is_photo_like = quoted.kind == crate::message_model::MessageKind::Photo
        || quoted.kind == crate::message_model::MessageKind::Gif
        || quoted.link_src.as_deref() == Some("Hình ảnh Zalo")
        || raw_text == "[Hình ảnh]"
        || raw_text.starts_with("[Hình ảnh] ")
        || raw_text == "[Photo]"
        || raw_text.starts_with("[Photo] ")
        || (!matches!(
            quoted.kind,
            crate::message_model::MessageKind::Link
                | crate::message_model::MessageKind::File
                | crate::message_model::MessageKind::Action
                | crate::message_model::MessageKind::WebContent
        ) && (quoted
            .link_url
            .as_deref()
            .is_some_and(is_zalo_photo_cdn_url)
            || quoted
                .link_thumb
                .as_deref()
                .is_some_and(is_zalo_photo_cdn_url)));
    if is_photo_like {
        let cap = clean_media_quote_caption(Some(raw_text), false, &["Hình ảnh", "Photo"])
            .or_else(|| {
                clean_media_quote_caption(
                    quoted.link_desc.as_deref(),
                    true,
                    &["Hình ảnh", "Photo"],
                )
            });
        return format_media_quote_label("[Hình ảnh]", Some("[Photo]"), cap);
    }
    if quoted.kind == crate::message_model::MessageKind::File
        || quoted.link_src.as_deref() == Some("Tập tin Zalo")
        || raw_text == "[Tập tin]"
        || raw_text.starts_with("[Tập tin] ")
    {
        if raw_text.starts_with("[Tập tin] ") && !raw_text.to_ascii_lowercase().contains("renewmedia")
        {
            return raw_text.to_string();
        }
        let has_file_meta = quoted.link_title.is_some() || quoted.link_url.is_some();
        if has_file_meta {
            let resolved = resolve_attachment_file_name(
                quoted.link_title.as_deref(),
                raw_text,
                quoted.link_url.as_deref().unwrap_or_default(),
            );
            if resolved != "tap_tin_zalo" {
                return format!("[Tập tin] {resolved}");
            }
        }
        return "[Tập tin]".to_string();
    }
    if is_raw_json_literal(raw_text) {
        return normalize_quote_raw_msg(raw_text).unwrap_or_default();
    }
    quoted.text.clone()
}

fn normalize_quote_type(q: &Value) -> String {
    let raw = q
        .get("cliMsgType")
        .or_else(|| q.get("msgType"))
        .or_else(|| q.get("type"));
    let numeric = raw.and_then(|v| match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    });
    if let Some(code) = numeric {
        return match code {
            1 => "chat.text",
            2 | 11 | 32 => "chat.photo",
            3 | 31 => "chat.voice",
            4 | 13 | 36 | 401..=404 => "chat.sticker",
            5 | 37 => "chat.doodle",
            6 | 38 => "chat.contact",
            7 | 23 | 49 => "chat.gif",
            17 | 24 | 43 => "chat.location",
            18 | 44 => "chat.video",
            19 | 46 => "chat.file",
            20 | 45 => "chat.undo",
            -27 => "chat.deleted",
            -28 => "chat.vanish",
            21 | 52 | 53 => "chat.webcontent",
            25 => "chat.ecard",
            26 => "group.poll",
            40 => "chat.link",
            _ => "",
        }
        .to_string();
    }
    raw.and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

fn quote_attach_str<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|k| obj.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
}

fn quote_has_voice_params(v: &Value) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    if obj.get("m4a").is_some() || obj.get("voice").is_some() || obj.get("waveform").is_some() {
        return true;
    }
    obj.get("params")
        .and_then(parse_embedded_json)
        .and_then(|p| p.as_object().cloned())
        .is_some_and(|p| {
            p.get("m4a").is_some() || p.get("voice").is_some() || p.get("waveform").is_some()
        })
}

fn quote_has_file_params(v: &Value, link_url: Option<&str>) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    if obj.get("fileName").is_some()
        || obj.get("fileExt").is_some()
        || obj.get("fileSize").is_some()
        || link_url.is_some_and(|u| u.to_ascii_lowercase().contains("/renewmedia"))
    {
        return true;
    }
    obj.get("params")
        .and_then(parse_embedded_json)
        .and_then(|p| p.as_object().cloned())
        .is_some_and(|p| {
            p.get("fileName").is_some() || p.get("fileExt").is_some() || p.get("fileSize").is_some()
        })
}

/// Normalize a raw quote text field (`q.msg`) when it may hold empty whitespace, JSON, or CDN URLs.
pub(crate) fn normalize_quote_raw_msg(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t == "sendBubbleMessage" {
        return None;
    }
    if is_raw_json_literal(t) {
        let parsed = serde_json::from_str::<Value>(t).ok()?;
        let synthetic = json!({ "attach": parsed });
        return resolve_quote_text(&synthetic);
    }
    if is_direct_image_url(t) {
        return Some("[Hình ảnh]".to_string());
    }
    if is_video_url_like(t) {
        return Some("[Video]".to_string());
    }
    Some(t.to_string())
}

fn resolve_quote_text(q: &Value) -> Option<String> {
    let q_type = normalize_quote_type(q);
    let attach_val = q.get("attach").and_then(parse_embedded_json);
    let raw_msg_val = q
        .get("msg")
        .or_else(|| q.get("message"))
        .or_else(|| q.get("content"));
    let raw_msg_json = raw_msg_val.and_then(|v| {
        if v.is_object() || v.is_array() {
            Some(v.clone())
        } else {
            parse_embedded_json(v)
        }
    });
    let raw_msg_str = raw_msg_val
        .and_then(Value::as_str)
        .and_then(clean_quote_text_candidate);

    let meta_val = attach_val.as_ref().or(raw_msg_json.as_ref());
    let meta_obj = meta_val.and_then(Value::as_object);
    let (link_url, _link_title, link_desc, link_thumb, link_src) = meta_val
        .map(extract_link_info)
        .unwrap_or((None, None, None, None, None));

    let attach_action = meta_obj
        .and_then(|o| quote_attach_str(o, &["action"]))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let attach_title_raw = meta_obj.and_then(|o| quote_attach_str(o, &["fileName", "name", "title"]));
    let attach_desc_raw = link_desc
        .as_deref()
        .or_else(|| meta_obj.and_then(|o| quote_attach_str(o, &["description", "caption", "desc"])));

    if matches!(q_type.as_str(), "chat.undo" | "undo") {
        return Some("[Tin nhắn đã thu hồi]".to_string());
    }
    if q_type == "chat.deleted" {
        return Some("[Tin nhắn đã bị xóa]".to_string());
    }
    if q_type == "chat.vanish" {
        return Some("[Tin nhắn đã tự xóa]".to_string());
    }

    let is_sticker_quote = matches!(q_type.as_str(), "chat.sticker" | "sticker")
        || meta_val.and_then(extract_sticker_info).is_some()
        || attach_action == "recommened.stickerset"
        || raw_msg_str
            .as_deref()
            .is_some_and(|s| s.contains("ami_fat_cat_"))
        || (q_type == "chat.doodle"
            && link_url.is_none()
            && link_thumb.is_none()
            && raw_msg_str.is_none());
    if is_sticker_quote {
        return Some("[Nhãn dán]".to_string());
    }

    let is_voice_quote = matches!(q_type.as_str(), "chat.voice" | "voice")
        || link_src.as_deref() == Some("Thoại Zalo")
        || meta_val.is_some_and(quote_has_voice_params);
    if is_voice_quote {
        return Some("[Tin nhắn thoại]".to_string());
    }

    let is_video_quote = matches!(
        q_type.as_str(),
        "chat.video" | "video" | "chat.video.msg" | "chat.video.live.msg"
    ) || link_src.as_deref() == Some("Video Zalo")
        || meta_obj.is_some_and(|o| {
            o.get("videoUrl").is_some()
                || o.get("video_width").is_some()
                || o.get("video_height").is_some()
        })
        || link_url.as_deref().is_some_and(is_video_url_like)
        || raw_msg_str.as_deref().is_some_and(is_video_url_like);
    if is_video_quote {
        let cap = clean_media_quote_caption(raw_msg_str.as_deref(), false, &["Video"])
            .or_else(|| clean_media_quote_caption(attach_desc_raw, false, &["Video"]))
            .or_else(|| clean_media_quote_caption(attach_title_raw, true, &["Video"]));
        return Some(format_media_quote_label("[Video]", None, cap));
    }

    let is_contact_or_call = matches!(q_type.as_str(), "chat.contact" | "contact");
    if is_contact_or_call {
        if attach_action == "recommened.link" {
            let fallback = clean_quote_text_candidate(
                raw_msg_str
                    .as_deref()
                    .or(attach_title_raw)
                    .or(attach_desc_raw)
                    .or(link_url.as_deref())
                    .unwrap_or_default(),
            );
            return Some(fallback.unwrap_or_else(|| "[Liên kết]".to_string()));
        }
        if attach_action == "recommened.misscall" {
            return Some("[Cuộc gọi nhỡ]".to_string());
        }
        if attach_action.starts_with("recommened.calling")
            || attach_action.starts_with("recommened.receivecall")
            || attach_action.starts_with("recommened.calltime")
        {
            return Some("[Cuộc gọi]".to_string());
        }
        let detail = clean_media_quote_caption(raw_msg_str.as_deref(), false, &["Danh thiếp"])
            .or_else(|| clean_media_quote_caption(attach_title_raw, false, &["Danh thiếp"]))
            .or_else(|| clean_media_quote_caption(attach_desc_raw, false, &["Danh thiếp"]));
        return Some(format_media_quote_label("[Danh thiếp]", None, detail));
    }

    let is_location_quote = matches!(
        q_type.as_str(),
        "chat.location" | "chat.location.new" | "location"
    );
    if is_location_quote {
        let detail = clean_media_quote_caption(raw_msg_str.as_deref(), false, &["Vị trí"])
            .or_else(|| clean_media_quote_caption(attach_title_raw, false, &["Vị trí"]))
            .or_else(|| clean_media_quote_caption(attach_desc_raw, false, &["Vị trí"]));
        return Some(format_media_quote_label("[Vị trí]", None, detail));
    }

    let is_file_quote = matches!(q_type.as_str(), "chat.file" | "file" | "share.file")
        || link_src.as_deref() == Some("Tập tin Zalo")
        || (!matches!(
            q_type.as_str(),
            "chat.photo" | "photo" | "chat.doodle" | "doodle" | "chat.gif" | "gif"
        ) && meta_val.is_some_and(|v| quote_has_file_params(v, link_url.as_deref())));
    if is_file_quote {
        if let Some(msg) = raw_msg_str.as_deref() {
            if msg.starts_with("[Tập tin]") && !msg.to_ascii_lowercase().contains("renewmedia") {
                return Some(msg.to_string());
            }
        }
        let title_for_file = meta_obj.and_then(|o| quote_attach_str(o, &["fileName", "name", "title"]));
        let owned_param_name = meta_obj
            .and_then(|o| o.get("params"))
            .and_then(parse_embedded_json)
            .and_then(|p| {
                p.get("fileName")
                    .or_else(|| p.get("mediaTitle"))
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
        let effective_title = title_for_file.or(owned_param_name.as_deref());
        if effective_title.is_some() || link_url.is_some() {
            let resolved = resolve_attachment_file_name(
                effective_title,
                raw_msg_str.as_deref().unwrap_or_default(),
                link_url.as_deref().unwrap_or_default(),
            );
            if resolved != "tap_tin_zalo" {
                return Some(format!("[Tập tin] {resolved}"));
            }
        }
        if let Some(msg) = raw_msg_str.as_deref().filter(|m| {
            !m.starts_with("http://")
                && !m.starts_with("https://")
                && !m.to_ascii_lowercase().contains("renewmedia")
        }) {
            return Some(format!("[Tập tin] {msg}"));
        }
        return Some("[Tập tin]".to_string());
    }

    let is_link_quote = matches!(
        q_type.as_str(),
        "chat.link" | "link" | "chat.recommended" | "share.link"
    ) || attach_action == "recommened.link";
    if is_link_quote {
        return raw_msg_str
            .or_else(|| attach_title_raw.map(str::to_string))
            .or_else(|| attach_desc_raw.map(str::to_string))
            .or(link_url)
            .or_else(|| Some("[Liên kết]".to_string()));
    }

    let is_oa_or_poll = matches!(
        q_type.as_str(),
        "chat.webcontent"
            | "chat.webcontent.v2"
            | "chat.ecard"
            | "chat.list.action"
            | "group.poll"
    );
    if is_oa_or_poll {
        if let Some(msg) = raw_msg_str {
            return Some(msg);
        }
        if let Some(card) = extract_oa_rich_card(&q_type, meta_val) {
            if let Some(t) = card
                .title
                .or(card.description)
                .or_else(|| card.items.into_iter().find(|it| !it.title.is_empty()).map(|it| it.title))
            {
                return Some(t);
            }
        }
        if let Some(extracted) = meta_val.and_then(extract_content_text) {
            if let Some(clean) = clean_quote_text_candidate(&extracted) {
                return Some(clean);
            }
        }
        return Some(if q_type == "group.poll" {
            "[Bình chọn]".to_string()
        } else {
            "[Tin nhắn]".to_string()
        });
    }

    let has_photo_media_url = link_src.as_deref() == Some("Hình ảnh Zalo")
        || link_url.as_deref().is_some_and(is_zalo_photo_cdn_url)
        || link_thumb.as_deref().is_some_and(is_zalo_photo_cdn_url)
        || raw_msg_str.as_deref().is_some_and(is_zalo_photo_cdn_url)
        || (q_type.is_empty()
            && raw_msg_str.is_none()
            && attach_title_raw.is_none()
            && (link_url.is_some() || link_thumb.is_some()));
    let is_photo_quote = matches!(
        q_type.as_str(),
        "chat.photo" | "photo" | "chat.doodle" | "doodle" | "chat.gif" | "gif"
    ) || has_photo_media_url;
    if is_photo_quote {
        let cap = clean_media_quote_caption(raw_msg_str.as_deref(), false, &["Hình ảnh", "Photo"])
            .or_else(|| {
                clean_media_quote_caption(attach_desc_raw, true, &["Hình ảnh", "Photo"])
            })
            .or_else(|| {
                clean_media_quote_caption(attach_title_raw, true, &["Hình ảnh", "Photo"])
            });
        return Some(format_media_quote_label("[Hình ảnh]", Some("[Photo]"), cap));
    }

    if let Some(o) = meta_obj {
        if o.get("action").and_then(Value::as_str) == Some("rtf") {
            if let Some(title) = o.get("title").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(params_s) = o.get("params").and_then(Value::as_str) {
                    let formatted = format_incoming_zalo_rtf(title, params_s);
                    if !formatted.trim().is_empty() {
                        return Some(formatted);
                    }
                }
                return Some(title.to_string());
            }
        }
    }

    if let Some(msg) = raw_msg_str {
        return Some(msg);
    }

    if let Some(mv) = meta_val {
        if let Some(extracted) = extract_content_text(mv) {
            return normalize_quote_raw_msg(&extracted);
        }
    }

    None
}

/// Extract `(reply_to_id, reply_to_sender, reply_to_text)` from a Zalo `quote` payload.
pub(crate) fn extract_quote_reply_fields(
    q: &Value,
) -> (Option<String>, Option<String>, Option<String>) {
    let parsed = if q.is_object() {
        None
    } else {
        parse_embedded_json(q)
    };
    let q_obj = parsed.as_ref().unwrap_or(q);
    if !q_obj.is_object() {
        return (None, None, None);
    }
    let q_id = ["cliMsgId", "globalMsgId", "msgId"]
        .iter()
        .find_map(|key| wire_identity(q_obj.get(*key)))
        .or_else(|| pick_str(q_obj, &["cliMsgId", "globalMsgId", "msgId"]));
    let q_sender = pick_str(q_obj, &["fromD", "dName", "ownerId", "fromUid", "uidFrom"]);
    let q_text = resolve_quote_text(q_obj);
    (q_id, q_sender, q_text)
}

/// Extract an optional thumbnail image URL and `is_video` flag from a Zalo `quote` payload.
pub(crate) fn extract_quote_thumb_url(q: &Value) -> Option<(String, bool)> {
    let parsed = if q.is_object() {
        None
    } else {
        parse_embedded_json(q)
    };
    let q_obj = parsed.as_ref().unwrap_or(q);
    if !q_obj.is_object() {
        return None;
    }
    let q_type = normalize_quote_type(q_obj);
    if matches!(
        q_type.as_str(),
        "chat.undo" | "undo" | "chat.deleted" | "chat.vanish" | "chat.sticker" | "sticker"
            | "chat.voice" | "voice" | "chat.file" | "file" | "share.file"
    ) {
        return None;
    }
    let attach_val = q_obj.get("attach").and_then(parse_embedded_json).or_else(|| {
        q_obj
            .get("msg")
            .or_else(|| q_obj.get("content"))
            .and_then(|v| {
                if v.is_object() || v.is_array() {
                    Some(v.clone())
                } else {
                    parse_embedded_json(v)
                }
            })
    })?;
    if extract_sticker_info(&attach_val).is_some() || quote_has_voice_params(&attach_val) {
        return None;
    }
    let (link_url, _title, _desc, link_thumb, link_src) = extract_link_info(&attach_val);
    let is_video = matches!(
        q_type.as_str(),
        "chat.video" | "video" | "chat.video.msg" | "chat.video.live.msg"
    ) || link_src.as_deref() == Some("Video Zalo")
        || attach_val.as_object().is_some_and(|o| {
            o.get("videoUrl").is_some()
                || o.get("video_width").is_some()
                || o.get("video_height").is_some()
        })
        || link_url.as_deref().is_some_and(is_video_url_like);
    let is_link_like = matches!(
        q_type.as_str(),
        "chat.link" | "link" | "chat.recommended" | "share.link" | "chat.contact" | "contact"
    );
    let candidate = if is_video || is_link_like {
        link_thumb
    } else {
        link_thumb.or_else(|| {
            link_url.filter(|u| {
                !is_video_url_like(u)
                    && (matches!(
                        q_type.as_str(),
                        "chat.photo" | "photo" | "chat.doodle" | "doodle" | "chat.gif" | "gif"
                    ) || is_zalo_photo_cdn_url(u))
            })
        })
    }?;
    if !is_safe_external_image_url(&candidate)
        || candidate.to_ascii_lowercase().contains("/renewmedia")
        || is_video_url_like(&candidate)
    {
        return None;
    }
    Some((candidate, is_video))
}

fn merge_reply_metadata(existing: &mut ChatMessage, incoming: &ChatMessage) {
    if existing.reply_to_id.is_none() && incoming.reply_to_id.is_some() {
        existing.reply_to_id = incoming.reply_to_id.clone();
    }
    if existing.reply_to_sender.is_none() && incoming.reply_to_sender.is_some() {
        existing.reply_to_sender = incoming.reply_to_sender.clone();
    }
    if existing.reply_to_thumb.is_none() && incoming.reply_to_thumb.is_some() {
        existing.reply_to_thumb = incoming.reply_to_thumb.clone();
    }
    if is_missing_or_raw_quote_text(existing.reply_to_text.as_deref())
        && !is_missing_or_raw_quote_text(incoming.reply_to_text.as_deref())
    {
        if existing.reply_to_id.is_none() || incoming.reply_to_id.is_some() {
            existing.reply_to_id = incoming.reply_to_id.clone().or_else(|| existing.reply_to_id.clone());
        }
        if existing.reply_to_sender.is_none() || incoming.reply_to_sender.is_some() {
            existing.reply_to_sender = incoming
                .reply_to_sender
                .clone()
                .or_else(|| existing.reply_to_sender.clone());
        }
        existing.reply_to_text = incoming.reply_to_text.clone();
    }
    if existing.wire_ref.fields.get("quote").is_none() {
        if let Some(q) = incoming.wire_ref.fields.get("quote") {
            existing.wire_ref.fields.insert("quote".into(), q.clone());
        }
    }
}

/// Repair missing, blank, or unparsed quote previews on loaded thread messages from wire metadata
/// and from matching target messages within the loaded conversation.
pub(crate) fn repair_thread_quote_replies(messages: &mut [ChatMessage]) {
    for msg in messages.iter_mut() {
        if msg
            .reply_to_text
            .as_deref()
            .is_some_and(|t| t.trim().is_empty())
        {
            msg.reply_to_text = None;
        }
        if is_missing_or_raw_quote_text(msg.reply_to_text.as_deref()) {
            let wire_q = msg
                .wire_ref
                .fields
                .get("quote")
                .or_else(|| msg.history_source.as_ref().and_then(|v| v.pointer("/meta/quote")));
            if let Some(q) = wire_q {
                let (q_id, q_sender, q_text) = extract_quote_reply_fields(q);
                if msg.reply_to_id.is_none() {
                    msg.reply_to_id = q_id;
                }
                if msg.reply_to_sender.is_none() {
                    msg.reply_to_sender = q_sender;
                }
                if let Some(txt) = q_text {
                    msg.reply_to_text = Some(txt);
                }
            } else if let Some(raw) = msg.reply_to_text.as_deref() {
                msg.reply_to_text = normalize_quote_raw_msg(raw);
            }
        }
    }

    let len = messages.len();
    let mut backfills: Vec<(usize, String)> = Vec::new();
    for idx in 0..len {
        if !is_missing_or_raw_quote_text(messages[idx].reply_to_text.as_deref()) {
            continue;
        }
        let Some(ref rid) = messages[idx].reply_to_id else {
            continue;
        };
        if let Some(target_idx) = crate::message_navigation::unique_reference_index(messages, rid) {
            if target_idx != idx {
                let preview = quote_preview_text(&messages[target_idx]);
                if !preview.trim().is_empty() {
                    backfills.push((idx, preview));
                }
            }
        }
    }
    for (idx, preview) in backfills {
        messages[idx].reply_to_text = Some(preview);
    }
}

/// Preserve the request client ID for reconciliation with a later server echo.
pub(crate) async fn send_quote_message_with_client_id(
    s: &Session,
    to_id: &str,
    text: &str,
    quoted: &ChatMessage,
    is_group: bool,
    now: u64,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }

    let my_uid = s
        .login
        .as_ref()
        .map(|l| l.uin.clone())
        .unwrap_or_else(|| "0".into());

    let target = quote_target(quoted, &my_uid, to_id, is_group);
    let qmsg_owner = target.owner.as_str();
    let qmsg_id_num = target
        .msg_id
        .as_deref()
        .and_then(|id| id.parse::<u64>().ok())
        .unwrap_or(0);
    let qmsg_cli_id = target
        .cli_msg_id
        .as_deref()
        .and_then(|id| id.parse::<u64>().ok())
        .unwrap_or(qmsg_id_num);
    let qmsg_ts = if quoted.ts > 0 {
        quoted.ts as u64
    } else {
        now.saturating_sub(1000)
    };

    let qmsg_text = quote_preview_text(quoted);

    let quote_res: Result<Value> = async {
        if quoted.id.starts_with("local_") || qmsg_id_num == 0 {
            anyhow::bail!("quoted message has no server id");
        }
        if is_group {
            let clean_grid = to_id
                .trim_start_matches("group_")
                .trim_start_matches('g')
                .trim_start_matches('G');
            let (clean_text, text_props_opt) = extract_zalo_rtf_text_properties(text);
            let mut body = obj(&[
                ("grid", json!(clean_grid)),
                ("message", json!(clean_text)),
                ("clientId", json!(now)),
                ("language", json!("vi")),
                ("qmsgOwner", json!(qmsg_owner)),
                ("qmsgId", json!(qmsg_id_num)),
                ("qmsgCliId", json!(qmsg_cli_id)),
                ("qmsgType", json!(1)),
                ("qmsg", json!(qmsg_text)),
                ("qmsgTs", json!(qmsg_ts)),
                ("visibility", json!(0)),
                ("ttl", json!(0)),
                ("imei", json!(s.imei)),
                ("zsource", json!(101)),
            ]);
            if let (Some(tp), Some(map)) = (text_props_opt, body.as_object_mut()) {
                map.insert("textProperties".into(), json!(tp));
            }
            let params = s.encoded_params(&body)?;
            let url = format!("{}/api/group/quote?{}", s.domains.group, COMMON_PARAMS);
            let resp = s.post_form(&url, format!("params={params}")).await?;
            let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
            if let Some(code) = resp.get("error_code").and_then(Value::as_i64) {
                if code != 0 {
                    anyhow::bail!(
                        "quote error {code}: {}",
                        resp.get("error_message")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    );
                }
            }
            Ok(resp)
        } else {
            let host = if s.domains.chat.contains("-msg-chat.")
                || s.domains.chat.contains("tt-chat2-wpa")
                || s.domains.chat.is_empty()
            {
                "https://tt-chat3-wpa.api.zaloapp.com"
            } else {
                &s.domains.chat
            };
            let (clean_text, text_props_opt) = extract_zalo_rtf_text_properties(text);
            let mut body = obj(&[
                ("toid", json!(to_id)),
                ("message", json!(clean_text)),
                ("clientId", json!(now)),
                ("qmsgOwner", json!(qmsg_owner)),
                ("qmsgId", json!(qmsg_id_num)),
                ("qmsgCliId", json!(qmsg_cli_id)),
                ("qmsgType", json!(1)),
                ("qmsgTs", json!(qmsg_ts)),
                ("qmsg", json!(qmsg_text)),
                ("imei", json!(s.imei)),
                ("ttl", json!(0)),
                ("zsource", json!(101)),
            ]);
            if let (Some(tp), Some(map)) = (text_props_opt, body.as_object_mut()) {
                map.insert("textProperties".into(), json!(tp));
            }
            let params = s.encoded_params(&body)?;
            let url = format!("{host}/api/message/quote?{}", COMMON_PARAMS);
            let resp = s.post_form(&url, format!("params={params}")).await?;
            let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
            if let Some(code) = resp.get("error_code").and_then(Value::as_i64) {
                if code != 0 {
                    anyhow::bail!(
                        "quote error {code}: {}",
                        resp.get("error_message")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    );
                }
            }
            Ok(resp)
        }
    }
    .await;

    match quote_res {
        Ok(r) => Ok(r),
        Err(err) => {
            // The plain message still goes out, but the reply link is lost; leave a trace.
            crate::logger::log_error(
                "chat::send_quote",
                &format!("quote failed, sending without reply link: {err}"),
            );
            if is_group {
                send_group_message_with_client_id(s, to_id, text, now).await
            } else {
                send_message_with_client_id(s, to_id, text, now).await
            }
        }
    }
}

/// Forward a message or sticker to another conversation (`forwardMultiMessage` @ `compact-app-pc.js:14323900`).
pub async fn forward_message(
    s: &Session,
    target_id: &str,
    target_is_group: bool,
    msg: &ChatMessage,
) -> Result<Value> {
    forward_message_with_client_id(s, target_id, target_is_group, msg, next_client_message_id())
        .await
}

/// Filter thread candidates for forwarding by search keyword matching name or ID case-insensitively.
pub fn filter_forward_candidates<'a>(threads: &'a [Thread], query: &str) -> Vec<&'a Thread> {
    let q = query.trim().to_lowercase();
    threads
        .iter()
        .filter(|t| {
            if q.is_empty() {
                true
            } else {
                t.name.to_lowercase().contains(&q) || t.id.to_lowercase().contains(&q)
            }
        })
        .collect()
}

/// Resolve the forwarded payload text for a message.
///
/// For stickers, sticker ID takes precedence in dispatch.
/// For media messages (image/photo, file, web content/links) where `link_url` is present,
/// this ensures the media URL is preserved and forwarded rather than the placeholder
/// label string (e.g. `"[Hình ảnh]"` or `"[Photo]"` or `"[Tập tin]"`).
pub fn forward_content_for_message(msg: &ChatMessage) -> String {
    let raw_text = if let Some(stripped) = msg.text.strip_prefix("[Đã thu hồi] ") {
        stripped
    } else {
        &msg.text
    };

    if let Some(url) = msg.link_url.as_ref().filter(|u| !u.trim().is_empty()) {
        let trimmed = raw_text.trim();
        if trimmed.is_empty()
            || trimmed == "[Hình ảnh]"
            || trimmed == "[Photo]"
            || trimmed == "[Tập tin]"
            || trimmed == "[File]"
            || trimmed == "[Nhãn dán]"
            || trimmed == "[Chia sẻ]"
            || trimmed == "[Video]"
            || trimmed == "[Tin nhắn]"
        {
            url.clone()
        } else if let Some(caption) = trimmed
            .strip_prefix("[Hình ảnh] ")
            .or_else(|| trimmed.strip_prefix("[Photo] "))
        {
            if caption.trim().is_empty() {
                url.clone()
            } else if caption.contains(url) {
                caption.trim().to_string()
            } else {
                format!("{}\n{}", caption.trim(), url)
            }
        } else if let Some(caption) = trimmed
            .strip_prefix("[Tập tin] ")
            .or_else(|| trimmed.strip_prefix("[File] "))
        {
            if caption.trim().is_empty() {
                url.clone()
            } else if caption.contains(url) {
                caption.trim().to_string()
            } else {
                format!("{}\n{}", caption.trim(), url)
            }
        } else if !trimmed.contains(url) {
            format!("{trimmed}\n{url}")
        } else {
            trimmed.to_string()
        }
    } else {
        raw_text.to_string()
    }
}

/// Byte cap for re-downloading one photo to forward it as an attachment:
/// twice the shared preview limit ([`crate::media_resources::PREVIEW_LIMIT`]),
/// matching the full-resolution bound used for `hd_` image fetches.
pub(crate) const FORWARD_PHOTO_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Image extension for a forwarded photo temp file, taken from the URL path
/// when it names a known image type and defaulting to `jpg` otherwise, so
/// the attachment sender classifies the temp file by its real image type.
fn forward_photo_temp_extension(photo_url: &str) -> &'static str {
    let path = photo_url
        .split('?')
        .next()
        .unwrap_or(photo_url)
        .to_ascii_lowercase();
    if path.ends_with(".png") {
        "png"
    } else if path.ends_with(".webp") {
        "webp"
    } else if path.ends_with(".gif") {
        "gif"
    } else if path.ends_with(".bmp") {
        "bmp"
    } else {
        "jpg"
    }
}

/// Private temp path for one forwarded photo inside the app cache directory:
/// an unpredictable CSPRNG component replaces the former predictable
/// millisecond ID in the shared system temp directory.
fn forward_photo_temp_path(
    cache_dir: &std::path::Path,
    random_hex: &str,
    extension: &str,
) -> std::path::PathBuf {
    cache_dir.join(format!("zalo_fwd_{random_hex}.{extension}"))
}

/// 128 bits of OS CSPRNG entropy rendered as lowercase hex.
fn forward_photo_random_hex() -> Result<String> {
    let mut entropy = [0u8; 16];
    getrandom::fill(&mut entropy)
        .map_err(|e| anyhow::anyhow!("Không tạo được dữ liệu ngẫu nhiên: {e}"))?;
    let mut hex = String::with_capacity(32);
    for byte in entropy {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Write downloaded photo bytes to a fresh private file in `cache_dir` and
/// return its committed path; the caller removes the file after the send.
///
/// The file is created through [`crate::media_resources::AtomicPrivateFile`],
/// so the partial file is exclusive (`create_new`, mode `0600` on Unix) and
/// is removed when uncommitted, while the committed file keeps those
/// permissions until the caller deletes it on every exit path.
///
/// # Errors
/// Returns an error when no fresh private file can be created or written.
fn write_forward_photo_temp(
    cache_dir: &std::path::Path,
    photo_url: &str,
    bytes: &[u8],
) -> Result<std::path::PathBuf> {
    let extension = forward_photo_temp_extension(photo_url);
    let mut last_error: Option<String> = None;
    for _ in 0..8 {
        let random_hex = forward_photo_random_hex()?;
        let destination = forward_photo_temp_path(cache_dir, &random_hex, extension);
        let mut file = match crate::media_resources::AtomicPrivateFile::create(
            &destination,
            &random_hex,
        ) {
            Ok(file) => file,
            Err(error) => {
                last_error = Some(error.to_string());
                continue;
            }
        };
        file.write_all(bytes)
            .map_err(|error| anyhow::anyhow!("Không ghi được ảnh chuyển tiếp: {error}"))?;
        file.commit()
            .map_err(|error| anyhow::anyhow!("Không ghi được ảnh chuyển tiếp: {error}"))?;
        return Ok(destination);
    }
    Err(anyhow::anyhow!(
        "Không tạo được tệp tạm chuyển tiếp: {}",
        last_error.unwrap_or_else(|| "unknown".to_string())
    ))
}

/// Download one photo to forward it through the session's manual-redirect
/// image client (session cookie jar and proxy preserved, so authenticated
/// CDN fetches keep working; every hop is re-validated lexically and by
/// DNS) and the shared bounded response reader, which requires a success
/// status and enforces [`FORWARD_PHOTO_MAX_BYTES`]. The forward dispatch
/// reaches this helper for trusted CDN URLs and for explicit photo
/// messages whose URL path carries an image extension alike, so an unsafe
/// explicit-photo URL hard-fails here instead of downgrading to a text
/// forward, while extensionless photo view-links still forward as text.
///
/// # Errors
/// Returns an error when the URL is unsafe, the client cannot be built, the
/// transfer fails, the status is not successful, or the body is empty or
/// over the cap.
async fn fetch_forward_photo_bytes(s: &Session, photo_url: &str) -> Result<Vec<u8>> {
    if !is_safe_external_image_url(photo_url) {
        anyhow::bail!("Liên kết ảnh chuyển tiếp không an toàn");
    }
    let client =
        crate::session::build_manual_redirect_image_client(&s.jar, s.proxy_url.as_deref())
            .map_err(|e| anyhow::anyhow!("Không tạo được client tải ảnh chuyển tiếp: {e}"))?;
    let response = match fetch_sender_url_manual_redirects(
        &client,
        photo_url,
        std::time::Duration::from_secs(35),
        &[],
    )
    .await
    {
        Ok(resp) => resp,
        Err(SenderFetchError::Blocked) => {
            anyhow::bail!("Liên kết ảnh chuyển tiếp không an toàn");
        }
        Err(SenderFetchError::TimedOut) => {
            anyhow::bail!("Không tải được ảnh chuyển tiếp: hết thời gian chờ");
        }
        Err(SenderFetchError::Transport(e)) => {
            anyhow::bail!("Không tải được ảnh chuyển tiếp: {e}");
        }
    };
    let bytes = crate::media_resources::read_bounded_response(response, FORWARD_PHOTO_MAX_BYTES)
        .await
        .map_err(|e| anyhow::anyhow!("Không tải được ảnh chuyển tiếp: {e}"))?;
    if bytes.is_empty() {
        anyhow::bail!("Ảnh chuyển tiếp trống");
    }
    Ok(bytes)
}

/// Preserve the request client ID for reconciliation with a later server echo.
pub async fn forward_message_with_client_id(
    s: &Session,
    target_id: &str,
    target_is_group: bool,
    msg: &ChatMessage,
    now: u64,
) -> Result<Value> {
    if let Some(sid) = msg.sticker_id {
        if sid > 0 {
            let cid = msg.sticker_cate_id.unwrap_or(0);
            let stype = msg.sticker_type.unwrap_or(7);
            return send_sticker_with_client_id(
                s,
                target_id,
                sid,
                cid,
                stype,
                target_is_group,
                now,
            )
            .await;
        }
    }
    if msg.kind == crate::message_model::MessageKind::Contact {
        if let Some(uid) = msg
            .contact_uid
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            return send_contact_card_with_client_id(s, target_id, uid, target_is_group, now)
                .await;
        }
    }

    if msg.kind == crate::message_model::MessageKind::Gif {
        if let Some(href) = msg
            .link_url
            .as_deref()
            .filter(|u| !u.trim().is_empty())
        {
            let [width, height] = msg.media_size.unwrap_or([0, 0]);
            let gif = GifItem {
                thumb: msg
                    .link_thumb
                    .clone()
                    .filter(|u| !u.trim().is_empty())
                    .unwrap_or_else(|| href.to_string()),
                href: href.to_string(),
                width,
                height,
                ..Default::default()
            };
            return send_gif_with_client_id(s, target_id, &gif, target_is_group, now).await;
        }
    }
    // Clean text if message was previously marked as recalled
    let clean_text = if let Some(stripped) = msg.text.strip_prefix("[Đã thu hồi] ") {
        stripped
    } else {
        &msg.text
    };

    // Prioritize rich-link card forwarding before photo CDN downloads
    let is_rich_link = (msg.kind == crate::message_model::MessageKind::Link
        || msg.kind == crate::message_model::MessageKind::WebContent)
        && msg.link_url.is_some()
        && (msg.link_title.is_some() || msg.link_thumb.is_some() || msg.link_desc.is_some());

    if is_rich_link {
        let url = msg.link_url.as_deref().unwrap_or_default();
        let meta = LinkMetadata {
            url: url.to_string(),
            title: msg.link_title.clone().unwrap_or_default(),
            desc: msg.link_desc.clone().unwrap_or_default(),
            thumb: msg.link_thumb.clone().unwrap_or_default(),
            src: msg.link_src.clone().unwrap_or_default(),
        };
        let text = if clean_text.trim().is_empty()
            || clean_text == "[Chia sẻ]"
            || clean_text == "[Tin nhắn]"
        {
            url
        } else {
            clean_text.trim()
        };
        if let Ok(resp) =
            send_link_message_with_client_id(s, target_id, text, &meta, target_is_group, now).await
        {
            return Ok(resp);
        }
    }

    let is_explicit_photo = msg.kind == crate::message_model::MessageKind::Photo
        || msg.link_src.as_deref() == Some("Hình ảnh Zalo")
        || clean_text == "[Hình ảnh]"
        || clean_text.starts_with("[Hình ảnh] ");
    if let Some(photo_url) = msg.link_url.as_deref().filter(|u| {
        is_zalo_photo_cdn_url(u) || (is_explicit_photo && url_path_looks_like_image(u))
    }) {
        let bytes = fetch_forward_photo_bytes(s, photo_url).await?;
        let uin = s
            .login
            .as_ref()
            .map(|login| login.uin.clone())
            .unwrap_or_default();
        let cache_dir = crate::storage_manager::cache_dir_for(&uin);
        std::fs::create_dir_all(&cache_dir)
            .map_err(|e| anyhow::anyhow!("Không tạo được thư mục tạm chuyển tiếp: {e}"))?;
        let temp_path = write_forward_photo_temp(&cache_dir, photo_url, &bytes)?;
        let caption = if clean_text == "[Hình ảnh]" {
            ""
        } else {
            clean_text
        };
        let res = send_attachment_with_client_id(
            s,
            target_id,
            target_is_group,
            &temp_path,
            caption,
            now,
        )
        .await;
        let _ = std::fs::remove_file(&temp_path);
        let (resp_v, _) = res?;
        return Ok(resp_v);
    }

    let forward_text = forward_content_for_message(msg);
    if target_is_group {
        send_group_message_with_client_id(s, target_id, &forward_text, now).await
    } else {
        send_message_with_client_id(s, target_id, &forward_text, now).await
    }
}

#[cfg(test)]
mod forward_photo_temp_tests {
    use super::*;

    #[test]
    fn temp_path_stays_inside_cache_dir_with_unpredictable_component() {
        let cache_dir = std::path::Path::new("/app-cache/media-cache-entry");
        let random_hex = "0123456789abcdef0123456789abcdef";
        let path = forward_photo_temp_path(cache_dir, random_hex, "jpg");
        assert_eq!(path.parent(), Some(cache_dir));
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("zalo_fwd_0123456789abcdef0123456789abcdef.jpg")
        );
        assert!(!path.starts_with(std::env::temp_dir()));
        let other = forward_photo_temp_path(
            cache_dir,
            "fedcba9876543210fedcba9876543210",
            "jpg",
        );
        assert_ne!(path, other);
    }

    #[test]
    fn temp_extension_follows_url_path_and_defaults_to_jpg() {
        assert_eq!(
            forward_photo_temp_extension("https://cdn.example.invalid/a/b.PNG?w=1"),
            "png"
        );
        assert_eq!(
            forward_photo_temp_extension("https://cdn.example.invalid/a/b.webp"),
            "webp"
        );
        assert_eq!(
            forward_photo_temp_extension("https://cdn.example.invalid/a/b.gif"),
            "gif"
        );
        assert_eq!(
            forward_photo_temp_extension("https://cdn.example.invalid/a/b.bmp"),
            "bmp"
        );
        assert_eq!(
            forward_photo_temp_extension("https://cdn.example.invalid/a/b.jpeg"),
            "jpg"
        );
        assert_eq!(
            forward_photo_temp_extension("https://zdn.example.invalid/photo-stal/x"),
            "jpg"
        );
    }

    #[test]
    fn random_hex_has_expected_shape_and_varies() {
        let first = forward_photo_random_hex().expect("CSPRNG hex");
        let second = forward_photo_random_hex().expect("CSPRNG hex");
        for value in [&first, &second] {
            assert_eq!(value.len(), 32);
            assert!(value.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        }
        assert_ne!(first, second);
    }

    #[test]
    fn forward_photo_cap_is_twice_the_preview_limit() {
        assert_eq!(
            FORWARD_PHOTO_MAX_BYTES,
            2 * crate::media_resources::PREVIEW_LIMIT
        );
    }

    #[test]
    fn write_forward_photo_temp_creates_private_committed_file() {
        let dir = std::env::temp_dir().join(format!(
            "ctdozlite_fwd_photo_test_{}",
            forward_photo_random_hex().expect("CSPRNG hex")
        ));
        std::fs::create_dir_all(&dir).expect("create test cache dir");
        let written = write_forward_photo_temp(
            &dir,
            "https://cdn.example.invalid/photo.png",
            b"photo-bytes",
        )
        .expect("write private temp photo");
        assert_eq!(written.parent(), Some(dir.as_path()));
        assert_eq!(written.extension().and_then(|e| e.to_str()), Some("png"));
        assert_eq!(
            std::fs::read(&written).expect("read temp photo"),
            b"photo-bytes".to_vec()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&written)
                .expect("temp photo metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let second = write_forward_photo_temp(
            &dir,
            "https://cdn.example.invalid/photo.png",
            b"photo-bytes",
        )
        .expect("write second private temp photo");
        assert_ne!(written, second);
        let _ = std::fs::remove_file(&written);
        let _ = std::fs::remove_file(&second);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Convert Zalo reaction icon code to visual emoji.
pub fn icon_to_emoji(icon: &str) -> &'static str {
    match icon {
        "/-strong" => "👍",
        "/-heart" => "❤️",
        ":>" => "😆",
        ":o" => "😮",
        ":-((" | ":-(( " => "😢",
        ":-h" => "😠",
        _ => "❤️",
    }
}

/// Replace Zalo `/-code` emoticon tokens in message text with emoji for display
/// (e.g. the quick "like" button sends the text `/-strong`). Only whole whitespace-separated
/// tokens with a known code are replaced; unknown codes and all other text stay as typed.
pub fn text_emoticons_to_emoji(text: &str) -> std::borrow::Cow<'_, str> {
    fn emoji_for(token: &str) -> Option<&'static str> {
        Some(match token {
            "/-strong" => "👍",
            "/-weak" => "👎",
            "/-heart" => "❤️",
            "/-break" => "💔",
            "/-ok" => "👌",
            "/-v" => "✌️",
            "/-rose" => "🌹",
            _ => return None,
        })
    }
    if !text.contains("/-") {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut convert_words = |segment: &str, out: &mut String| {
        // `split_inclusive` keeps each separator so spacing and line breaks are preserved.
        for piece in segment.split_inclusive(char::is_whitespace) {
            let token = piece.trim_end_matches(char::is_whitespace);
            match emoji_for(token) {
                Some(emoji) => {
                    out.push_str(emoji);
                    out.push_str(&piece[token.len()..]);
                    changed = true;
                }
                None => out.push_str(piece),
            }
        }
    };
    // Code is left verbatim so a code block's Copy button returns the original text:
    // skip fenced ``` blocks and `inline code` spans.
    let mut in_fence = false;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }
        for (i, segment) in line.split('`').enumerate() {
            if i > 0 {
                out.push('`');
            }
            if i % 2 == 1 {
                out.push_str(segment);
            } else {
                convert_words(segment, &mut out);
            }
        }
    }
    if changed {
        std::borrow::Cow::Owned(out)
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}


/// Special reaction code sent to clear all of our own reactions on a message (`rType = -1`, `rIcon = ""`).
pub const CLEAR_REACTION_CODE: &str = "/-remove";

/// Map a visual reaction emoji or Zalo reaction code to `(rIcon, rType)` (`compact-app-pc.js:10848900`).
pub fn reaction_code_and_type(emoji_or_code: &str) -> (&'static str, i32) {
    match emoji_or_code.trim() {
        "" | "/-remove" | "clear" | "none" => ("", -1),
        "👍" | "/-strong" => ("/-strong", 3),
        "❤️" | "❤" | "/-heart" => ("/-heart", 5),
        "😆" | ":>" => (":>", 0),
        "😮" | ":o" => (":o", 32),
        "😢" | ":-(( " | ":-((" => (":-((", 2),
        "😠" | ":-h" => (":-h", 20),
        _ => ("/-heart", 5),
    }
}

/// Returns `true` when `emoji_or_code` requests clearing/removing reactions (`rType == -1`).
pub fn is_clear_reaction(emoji_or_code: &str) -> bool {
    reaction_code_and_type(emoji_or_code).1 == -1
}

/// `rMsg` identity of the reacted message: (`gMsgID` = server msgId, `cMsgID` = the
/// sender's cliMsgId), taken from the wire identity. `ChatMessage::id` may hold either
/// id (re-notes/35) and `ts` is not an id; using them made the server accept the
/// reaction while other devices could not match it to a message (re-notes/39).
/// Without wire identity the fallbacks are best effort.
fn reaction_target_ids(msg: &ChatMessage, now: u64) -> (Value, u64) {
    let is_local_id =
        msg.id.is_empty() || msg.id.starts_with("out_") || msg.id.starts_with("local_");
    // When `id` is the client id (a merged row that kept its bare cliMsgId), use the wire
    // server id even if the wire client id is missing; `server_message_id` would return `id`.
    let wire_server = wire_identity(msg.wire_ref.server_id.as_ref());
    let id_is_client = !msg.client_message_id.is_empty() && msg.id == msg.client_message_id;
    let server = if id_is_client {
        wire_server.or_else(|| server_message_id(msg))
    } else {
        server_message_id(msg)
    }
    .filter(|id| !is_local_id || id != &msg.id);
    let g_msg_id = match server {
        Some(id) => json!(id),
        None if is_local_id => json!(""),
        None => json!(msg.id),
    };
    let c_msg_id = client_message_id(msg)
        .and_then(|id| id.parse::<u64>().ok())
        .or_else(|| (!is_local_id).then(|| msg.id.parse::<u64>().ok()).flatten())
        .or_else(|| (msg.ts > 0).then_some(msg.ts as u64))
        .unwrap_or(now);
    (g_msg_id, c_msg_id)
}

/// Send a message reaction (`sendReactionMessage` in `compact-app-pc.b7bec208c4c8f73e09f8.js:14317097`, cmd `12410` / `12411`).
pub async fn send_reaction(
    s: &Session,
    to_id: &str,
    is_group: bool,
    msg: &ChatMessage,
    reaction: &str,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let (r_icon, r_type) = reaction_code_and_type(reaction);
    if msg.is_restored() {
        msg.action_message_id()?;
    }
    let (g_msg_id_val, c_msg_id) = reaction_target_ids(msg, now);

    let inner_msg = json!({
        "rMsg": [{
            "gMsgID": g_msg_id_val,
            "cMsgID": c_msg_id,
            "msgType": if msg.sticker_id.is_some() { 5 } else { 1 }
        }],
        "rIcon": r_icon,
        "rType": r_type,
        "source": 6
    })
    .to_string();

    let react_list = json!([{
        "message": inner_msg,
        "clientId": now
    }]);

    let (url, body) = if is_group {
        let clean_grid = to_id
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G');
        (
            format!(
                "https://reaction.api.zaloapp.com/api/group/reaction?{}",
                COMMON_PARAMS
            ),
            obj(&[
                ("react_list", react_list),
                ("grid", json!(clean_grid)),
                ("imei", json!(s.imei)),
            ]),
        )
    } else {
        (
            format!(
                "https://reaction.api.zaloapp.com/api/message/reaction?{}",
                COMMON_PARAMS
            ),
            obj(&[("react_list", react_list), ("toid", json!(to_id))]),
        )
    };

    let params = s.encoded_params(&body)?;
    let resp = s.post_form(&url, format!("params={params}")).await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Delete a message for me (`deleteOneOneMessageV2` / `deleteGroupMessageV2` @ `compact-app-pc.js:14373319`, cmd `11779` / `11834`).
pub async fn delete_message_for_me(
    s: &Session,
    to_id: &str,
    is_group: bool,
    msg: &ChatMessage,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let my_uid = s
        .login
        .as_ref()
        .map(|l| l.uin.clone())
        .unwrap_or_else(|| "0".into());
    let backup_sender = if msg.is_restored() {
        wire_sender(msg.wire_ref.sender.as_ref())
    } else {
        None
    };
    let owner_id = if msg.is_outgoing {
        my_uid.as_str()
    } else if !is_group {
        to_id
    } else {
        backup_sender.as_deref().unwrap_or(&msg.sender)
    };
    let backup_client_id = msg.is_restored().then(|| client_message_id(msg)).flatten();
    let cli_id = if let Some(id) = backup_client_id {
        id
    } else if msg.ts > 0 {
        msg.ts.to_string()
    } else {
        now.to_string()
    };

    let msgs_arr = json!([{
        "cliMsgId": cli_id,
        "globalMsgId": msg.action_message_id()?,
        "ownerId": owner_id,
        "destId": to_id
    }]);

    if is_group {
        let clean_grid = to_id
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G');
        let body = obj(&[
            ("grid", json!(clean_grid)),
            ("cliMsgId", json!(now)),
            ("msgs", msgs_arr),
            ("onlyMe", json!(1)),
        ]);
        let params = s.encoded_params(&body)?;
        let url = format!(
            "{}/api/group/deletemsg?{}",
            s.domains.group,
            COMMON_PARAMS
        );
        let resp = s.post_form(&url, format!("params={params}")).await?;
        Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
    } else {
        let host = if s.domains.chat.contains("-msg-chat.")
            || s.domains.chat.contains("tt-chat2-wpa")
            || s.domains.chat.is_empty()
        {
            "https://tt-chat3-wpa.api.zaloapp.com"
        } else {
            &s.domains.chat
        };
        let body = obj(&[
            ("toid", json!(to_id)),
            ("cliMsgId", json!(now)),
            ("msgs", msgs_arr),
            ("onlyMe", json!(1)),
            ("imei", json!(s.imei)),
        ]);
        let params = s.encoded_params(&body)?;
        let url = format!("{host}/api/message/delete?{}", COMMON_PARAMS);
        let resp = s.post_form(&url, format!("params={params}")).await?;
        Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
    }
}

pub(crate) fn build_recall_payload(
    to_id: &str,
    is_group: bool,
    msg: &ChatMessage,
    client_id: u64,
    imei: &str,
) -> Result<Value> {
    let action_id = msg.action_message_id()?;
    let msg_id = action_id.trim();
    if msg_id.is_empty() || msg_id.starts_with("out_") || msg_id.starts_with("local_") {
        anyhow::bail!("tin nhắn chưa có mã máy chủ");
    }
    let backup_client_id = if msg.is_restored() {
        let archived = wire_identity(msg.wire_ref.client_id.as_ref());
        let live = msg.client_message_id.trim();
        if !live.is_empty() && live != "0" && archived.as_deref().is_some_and(|id| id != live) {
            anyhow::bail!("Mã tin nhắn gốc không khớp mã hiện tại");
        }
        archived
    } else {
        None
    };
    let cli_id = if let Some(id) = backup_client_id {
        id
    } else if !msg.client_message_id.trim().is_empty() && msg.client_message_id.trim() != "0"
    {
        msg.client_message_id.trim().to_string()
    } else if let Some(h_cli) = msg
        .history_source
        .as_ref()
        .and_then(|v| pick_str(v, &["cliMsgId", "clientId", "client_message_id"]))
        .filter(|s| !s.trim().is_empty() && s.trim() != "0")
    {
        h_cli
    } else if msg.ts > 0 {
        msg.ts.to_string()
    } else {
        client_id.to_string()
    };

    if is_group {
        let clean_grid = to_id
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G');
        Ok(obj(&[
            ("msgId", json!(msg_id)),
            ("grid", json!(clean_grid)),
            ("clientId", json!(client_id)),
            ("visibility", json!(0)),
            ("cliMsgIdUndo", json!(cli_id)),
            ("imei", json!(imei)),
        ]))
    } else {
        Ok(obj(&[
            ("msgId", json!(msg_id)),
            ("toid", json!(to_id)),
            ("clientId", json!(client_id)),
            ("cliMsgIdUndo", json!(cli_id)),
            ("imei", json!(imei)),
        ]))
    }
}

#[cfg(test)]
mod recall_payload_tests {
    use super::*;

    static NOTICE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn quarantine_renames_corrupt_snapshot_and_preserves_bytes() {
        let _serial = NOTICE_TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("123_threads.json");
        let original = b"{not a snapshot";
        std::fs::write(&path, original).unwrap();
        let _ = take_snapshot_notices();

        let quarantined = quarantine_corrupt_snapshot(&path).unwrap();

        assert!(!path.exists());
        assert!(quarantined
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains(".corrupt-"));
        assert_eq!(std::fs::read(&quarantined).unwrap(), original);
        let notices = take_snapshot_notices();
        assert!(notices.iter().any(|n| n.contains("giữ lại")));
    }

    #[test]
    fn quarantine_never_overwrites_an_existing_quarantine_file() {
        let _serial = NOTICE_TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("123_threads.json");
        let reserved = dir.path().join("123_threads.json.corrupt-1700000000");
        std::fs::write(&reserved, b"older quarantine").unwrap();

        std::fs::write(&path, b"first").unwrap();
        let first = quarantine_corrupt_snapshot_at(&path, 1_700_000_000).unwrap();
        std::fs::write(&path, b"second").unwrap();
        let second = quarantine_corrupt_snapshot_at(&path, 1_700_000_000).unwrap();

        assert_ne!(first, second);
        assert_eq!(std::fs::read(&reserved).unwrap(), b"older quarantine");
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(std::fs::read(&second).unwrap(), b"second");
    }

    #[test]
    fn corrupt_thread_snapshot_is_quarantined_and_treated_as_absent() {
        let _serial = NOTICE_TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("123_threads.json");
        std::fs::write(&path, b"[broken").unwrap();
        assert!(parse_thread_snapshot_or_quarantine(&path, "[broken").is_none());
        assert!(!path.exists());
        assert!(dir
            .path()
            .read_dir()
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".corrupt-")));

        let valid = dir.path().join("456_threads.json");
        std::fs::write(&valid, b"[]").unwrap();
        let parsed = parse_thread_snapshot_or_quarantine(&valid, "[]");
        assert_eq!(parsed.map(|t| t.len()), Some(0));
        assert!(valid.exists());
    }

    #[test]
    fn corrupt_startup_snapshot_is_quarantined_and_ingest_continues() {
        let _serial = NOTICE_TEST_LOCK.lock().unwrap();
        let mut store = crate::store::MessageStore::open(":memory:").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let corrupt = dir.path().join("pending_threads.json");
        std::fs::write(&corrupt, b"[broken").unwrap();

        let result = ingest_snapshot_or_quarantine(&mut store, &corrupt).unwrap();

        assert!(result.is_none());
        assert!(!corrupt.exists());
        let missing = dir.path().join("missing_threads.json");
        assert!(ingest_snapshot_or_quarantine(&mut store, &missing)
            .unwrap()
            .is_none());
        let empty = dir.path().join("empty_threads.json");
        std::fs::write(&empty, b"[]").unwrap();
        assert_eq!(
            ingest_snapshot_or_quarantine(&mut store, &empty)
                .unwrap()
                .map(|(threads, _)| threads.len()),
            Some(0)
        );
    }

    #[test]
    fn restored_recall_rejects_conflicting_client_ids() {
        let msg = ChatMessage {
            id: "backup:1".into(),
            client_message_id: "live-client".into(),
            wire_ref: crate::message_model::WireMessageRef::from_raw(
                &json!({"msgId": "server", "cliMsgId": "archived-client"}),
            ),
            ..Default::default()
        };
        assert!(build_recall_payload("thread", false, &msg, 1, "device").is_err());
    }

    #[test]
    fn restored_recall_uses_live_client_id_when_archive_has_none() {
        let msg = ChatMessage {
            id: "backup:1".into(),
            client_message_id: "live-client".into(),
            wire_ref: crate::message_model::WireMessageRef::from_raw(&json!({"msgId": "server"})),
            ..Default::default()
        };
        let payload = build_recall_payload("thread", false, &msg, 1, "device").unwrap();
        assert_eq!(payload["cliMsgIdUndo"], "live-client");
    }
}

/// Recall / undo an outgoing message for everyone (`undoMessage` @ `compact-app-pc.js:14376599`, cmd `11281` / `11192`).
pub async fn recall_message(
    s: &Session,
    to_id: &str,
    is_group: bool,
    msg: &ChatMessage,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let body = build_recall_payload(to_id, is_group, msg, now, &s.imei)?;
    let params = s.encoded_params(&body)?;

    let url = if is_group {
        let group_host = if s.domains.group.is_empty() {
            "https://tt-group-wpa.chat.zalo.me"
        } else {
            s.domains.group.trim_end_matches('/')
        };
        format!("{group_host}/api/group/undomsg?{}", COMMON_PARAMS)
    } else {
        let host = if s.domains.chat.contains("-msg-chat.")
            || s.domains.chat.contains("tt-chat2-wpa")
            || s.domains.chat.is_empty()
        {
            "https://tt-chat3-wpa.chat.zalo.me"
        } else {
            s.domains.chat.trim_end_matches('/')
        };
        format!("{host}/api/message/undo?{}", COMMON_PARAMS)
    };
    let resp = s.post_form(&url, format!("params={params}")).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let emsg = dec
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            crate::logger::log_error(
                "chat::recall_message",
                &format!("msgId={} group={is_group} code={code} resp={dec}", msg.id),
            );
            return Err(crate::session::SessionError::new(code, emsg).into());
        }
    }
    if let Some(st) = dec
        .get("data")
        .and_then(|d| d.get("status"))
        .and_then(Value::as_i64)
    {
        if st < 0 {
            crate::logger::log_error(
                "chat::recall_message",
                &format!("rejected msgId={} group={is_group} status={st} resp={dec}", msg.id),
            );
            anyhow::bail!("máy chủ từ chối thu hồi (status={st})");
        }
    }
    Ok(dec)
}

/// `GET /api/preloadconvers/get-last-msgs` (cmd 10053).
///
/// [O] request: GET `{convers_api}/api/preloadconvers/get-last-msgs?{common}&params={encodeAES(json)}`
/// where payload is `{ threadIdLocalMsgId: map_object, imei }`.
pub async fn get_last_msgs(s: &Session, thread_ids: &[String]) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let mut map = serde_json::Map::new();
    if !thread_ids.is_empty() && thread_ids.len() <= 25 {
        for id in thread_ids {
            if !is_valid_numeric_thread_id(id) {
                continue;
            }
            let clean = id.trim_start_matches("group_").trim_start_matches('g');
            let key = if id.starts_with("group_") || id.starts_with('g') {
                format!("{clean}_1")
            } else {
                format!("{clean}_0")
            };
            map.insert(key, json!("1"));
        }
        if map.is_empty() {
            return Ok(json!({ "error_code": 0, "data": {} }));
        }
    }
    let map_str = serde_json::to_string(&map).unwrap_or_else(|_| "{}".into());
    let body = obj(&[
        ("threadIdLocalMsgId", json!(map_str)),
        ("imei", json!(s.imei)),
    ]);
    let params = match s.encoded_params(&body) {
        Ok(p) => format!("params={p}"),
        Err(e) => {
            crate::logger::log_error("chat::get_last_msgs::encoded_params", &e.to_string());
            eprintln!("! get_last_msgs: no session key for encoded_params ({e}), falling back to plain_params");
            Session::plain_params(&body)
        }
    };

    let url = format!(
        "{}/api/preloadconvers/get-last-msgs?{}&{params}",
        s.domains.convers_api,
        COMMON_PARAMS
    );
    let resp = s.get(&url).await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    Ok(resp)
}

/// `GET /api/pinconvers/list` (cmd 12120) — pinned threads.
pub async fn get_pinned(s: &Session) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = obj(&[("imei", json!(s.imei))]);
    let params = match s.encoded_params(&body) {
        Ok(p) => format!("params={p}"),
        Err(e) => {
            crate::logger::log_error("chat::get_pinned::encoded_params", &e.to_string());
            Session::plain_params(&body)
        }
    };
    let suffix = if params.is_empty() {
        String::new()
    } else {
        format!("&{params}")
    };
    let path = format!("/api/pinconvers/list?{}{suffix}", COMMON_PARAMS);
    let resp = match s.get_endpoint("conversation", &path).await {
        Ok(v) => v,
        Err(_) => {
            let url = format!(
                "{}/api/pinconvers/list?{}{suffix}",
                s.domains.conversation,
                COMMON_PARAMS
            );
            s.get(&url).await?
        }
    };
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Returns `true` when `id` (after stripping at most one Zalo group/user/OA prefix) is non-zero digits.
pub fn is_valid_numeric_thread_id(id: &str) -> bool {
    let trimmed = id.trim();
    let clean = trimmed
        .strip_prefix("group_")
        .or_else(|| trimmed.strip_prefix("g_"))
        .or_else(|| trimmed.strip_prefix("G_"))
        .or_else(|| trimmed.strip_prefix("oa_"))
        .or_else(|| trimmed.strip_prefix("OA_"))
        .or_else(|| trimmed.strip_prefix('g'))
        .or_else(|| trimmed.strip_prefix('G'))
        .or_else(|| trimmed.strip_prefix('u'))
        .or_else(|| trimmed.strip_prefix('U'))
        .unwrap_or(trimmed)
        .trim();
    !clean.is_empty() && clean != "0" && clean.bytes().all(|b| b.is_ascii_digit())
}

/// Returns `true` when `id` is a 13-digit Unix millisecond timestamp erroneously parsed as a thread ID.
pub fn is_epoch_ms_timestamp_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed.len() == 13
        && trimmed
            .parse::<u64>()
            .is_ok_and(|n| (1_500_000_000_000..=2_500_000_000_000).contains(&n))
}

/// Returns `true` when `id` is a real pinned conversation ID (not `"m1"`, `"0"`, or an epoch timestamp).
pub fn is_valid_pinned_conversation_id(id: &str) -> bool {
    let trimmed = id.trim();
    !trimmed.is_empty()
        && trimmed != "0"
        && !trimmed.eq_ignore_ascii_case("m1")
        && !is_epoch_ms_timestamp_id(trimmed)
        && is_valid_numeric_thread_id(trimmed)
}

/// Sanitize persisted or server-supplied pinned thread IDs, removing `"m1"` and 13-digit timestamps.
pub fn sanitize_pinned_thread_ids(ids: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in ids {
        let trimmed = raw.trim();
        if !is_valid_pinned_conversation_id(trimmed) {
            continue;
        }
        let clean = if trimmed.starts_with("group_")
            || trimmed.starts_with("g_")
            || trimmed.starts_with("G_")
            || trimmed.starts_with('g')
            || trimmed.starts_with('G')
        {
            trimmed.to_string()
        } else {
            trimmed
                .trim_start_matches('u')
                .trim_start_matches('U')
                .trim()
                .to_string()
        };
        if !clean.is_empty() && !out.contains(&clean) {
            out.push(clean);
        }
    }
    out
}

fn extract_pinned_id_from_value(item: &Value) -> Option<String> {
    if let Some(s) = item.as_str() {
        let trimmed = s.trim();
        if is_valid_pinned_conversation_id(trimmed) {
            return Some(trimmed.to_string());
        }
    }
    if let Some(n) = item.as_i64() {
        if n > 0 {
            let s = n.to_string();
            if is_valid_pinned_conversation_id(&s) {
                return Some(s);
            }
        }
    }
    if let Some(obj) = item.as_object() {
        for key in [
            "convId",
            "id",
            "conversId",
            "threadId",
            "grid",
            "uid",
            "targetId",
        ] {
            if let Some(v) = obj.get(key) {
                if let Some(s) = v.as_str() {
                    let trimmed = s.trim();
                    if is_valid_pinned_conversation_id(trimmed) {
                        return Some(trimmed.to_string());
                    }
                }
                if let Some(n) = v.as_i64() {
                    if n > 0 {
                        let s = n.to_string();
                        if is_valid_pinned_conversation_id(&s) {
                            return Some(s);
                        }
                    }
                }
            }
        }
    }
    None
}

/// Parse `/api/pinconvers/list` returning `None` on transport/API errors so existing local pins are not wiped.
pub fn parse_pinned_conversations_checked(resp: &Value) -> Option<Vec<String>> {
    if let Some(code) = resp.get("error_code").and_then(Value::as_i64) {
        if code == 212 {
            return Some(Vec::new());
        }
        if code != 0 {
            return None;
        }
    }
    Some(parse_pinned_conversations(resp))
}

/// Parse list of pinned conversation IDs from `/api/pinconvers/list` response (#87).
pub fn parse_pinned_conversations(resp: &Value) -> Vec<String> {
    if resp.get("error_code").and_then(Value::as_i64) == Some(212) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let data_node = if let Some(s) = resp.get("data").and_then(Value::as_str) {
        serde_json::from_str::<Value>(s.trim())
            .unwrap_or_else(|_| resp.get("data").cloned().unwrap_or_else(|| resp.clone()))
    } else {
        resp.get("data").cloned().unwrap_or_else(|| resp.clone())
    };

    let mut check_array = |arr: &[Value]| {
        for item in arr {
            if let Some(id) = extract_pinned_id_from_value(item) {
                if is_valid_pinned_conversation_id(&id) && !out.contains(&id) {
                    out.push(id);
                }
            }
        }
    };

    if let Some(arr) = data_node.as_array() {
        check_array(arr);
    } else if let Some(obj) = data_node.as_object() {
        for key in [
            "conversations",
            "pins",
            "pinned",
            "convs",
            "data",
            "list",
            "items",
        ] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                check_array(arr);
            }
        }
    }
    out
}

/// Determine whether `thread_id` matches any pinned conversation identifier in `pinned_ids`.
///
/// Handles Zalo's prefix conventions:
/// - Group threads (`is_group: true`) match `g{id}`, `group_{id}`, or unadorned `{id}` (when not starting with `u`).
/// - 1-1 User threads (`is_group: false`) match `u{id}` or unadorned `{id}` (when not starting with `g`).
pub fn is_pinned_in_list(thread_id: &str, is_group: bool, pinned_ids: &[String]) -> bool {
    let clean = thread_id
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G')
        .trim_start_matches('u')
        .trim_start_matches('U')
        .trim();
    if clean.is_empty() {
        return false;
    }
    pinned_ids.iter().any(|pid| {
        let p_trimmed = pid.trim();
        if p_trimmed == thread_id {
            return true;
        }
        let p_clean = p_trimmed
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G')
            .trim_start_matches('u')
            .trim_start_matches('U')
            .trim();
        if p_clean == clean {
            if is_group {
                !p_trimmed.starts_with('u') && !p_trimmed.starts_with('U')
            } else {
                !p_trimmed.starts_with('g')
                    && !p_trimmed.starts_with('G')
                    && !p_trimmed.starts_with("group_")
            }
        } else {
            false
        }
    })
}

/// Apply authoritative server pinned status to threads, clearing stale local pins.
pub fn apply_pinned_threads(threads: &mut [Thread], pinned_ids: &[String]) {
    for t in threads.iter_mut() {
        t.presentation.pinned = is_pinned_in_list(&t.id, t.is_group, pinned_ids);
    }
}

/// `GET /api/group/history` (cmd 11240) — group message history.
pub async fn get_group_history(s: &Session, group_id: &str, count: u32) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let grid = group_id
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G');
    let body = obj(&[
        ("grid", json!(grid)),
        ("count", json!(count)),
        ("imei", json!(s.imei)),
    ]);
    let params = match s.encoded_params(&body) {
        Ok(p) => format!("params={p}"),
        Err(e) => {
            crate::logger::log_error("chat::get_group_history::encoded_params", &e.to_string());
            Session::plain_params(&body)
        }
    };
    let url = format!(
        "{}/api/group/history?{}&{params}",
        s.domains.group,
        COMMON_PARAMS
    );
    match s.get(&url).await {
        Ok(resp) => Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await),
        Err(_) => get_group_history_raw(s, grid, count).await,
    }
}

/// Byte-exact replica of the shipped bundle's `getHistoryMessage(e, t)`.
///
/// [O] `compact-app-pc:14364564`:
/// `n = {grid: e, count: t}`
/// `getGroupDomain() + "/api/group/history?" + _getCommonParams() + "&params=" + encodeURIComponent(encodeAES(JSON.stringify(n)))`
/// Signing tag: **11240**.
///
/// Note: the bundle sends **only** `grid` and `count` — no `imei`, no `signkey` on this
/// path. Kept as a separate raw probe so the guessed `get_group_history` above can be
/// compared against it without breaking existing callers.
pub async fn get_group_history_raw(s: &Session, grid: &str, count: u32) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    // [O] getGroupIdFromConversationId: strip the group-id prefix if present.
    let grid = grid
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G');
    let body = obj(&[("grid", json!(grid)), ("count", json!(count))]);
    let params = match s.encoded_params(&body) {
        Ok(p) => format!("params={p}"),
        Err(e) => {
            crate::logger::log_error(
                "chat::get_group_history_raw::encoded_params",
                &e.to_string(),
            );
            Session::plain_params(&body)
        }
    };
    let url = format!(
        "{}/api/group/history?{}&{params}",
        s.domains.group,
        COMMON_PARAMS
    );
    let resp = s.get(&url).await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    Ok(resp)
}

/// Fetch group metadata (`name`, `avt`/`fullAvt`, `totalMember`, `removedsGroup`) from
/// `POST /api/group/getmg-v2` by sending `gridVerMap: {"<grid>": 0}` so the server always
/// returns `gridInfoMap` instead of putting groups into `unchangedsGroup`.
pub async fn fetch_group_profiles(
    s: &Session,
    group_ids: &[String],
) -> Result<(
    serde_json::Map<String, Value>,
    std::collections::HashSet<String>,
)> {
    if s.login.is_none() || group_ids.is_empty() {
        return Ok((serde_json::Map::new(), std::collections::HashSet::new()));
    }
    let mut gv_zero = serde_json::Map::new();
    for gid in group_ids {
        let clean = gid
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G')
            .trim();
        if !clean.is_empty() {
            gv_zero.insert(clean.to_string(), json!(0));
        }
    }
    let gv_str = serde_json::to_string(&gv_zero)?;
    let body = obj(&[("gridVerMap", json!(gv_str)), ("imei", json!(s.imei))]);
    let params = s.encoded_params(&body)?;
    let mg_url = format!(
        "{}/api/group/getmg-v2?{}",
        s.domains.group,
        COMMON_PARAMS
    );
    let mg_resp = s.post_form(&mg_url, format!("params={params}")).await?;
    let mut mg_dec = s.maybe_decrypt(mg_resp, s.session_key_bytes()).await;
    if let Some(d_str) = mg_dec.get("data").and_then(Value::as_str) {
        if let Ok(parsed) = serde_json::from_str::<Value>(d_str.trim()) {
            mg_dec["data"] = parsed;
        }
    }
    let data_node = mg_dec
        .pointer("/data/data")
        .or_else(|| mg_dec.get("data"))
        .unwrap_or(&mg_dec);
    let info_map = data_node
        .get("gridInfoMap")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let removed: std::collections::HashSet<String> = data_node
        .get("removedsGroup")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok((info_map, removed))
}

/// Extract up to 4 sorted member UIDs (`creatorId` first, then `adminIds`, then `memVerList`)
/// and total member count from a `getmg-v2` group info object.
fn extract_group_member_ids(info: &Value) -> (Vec<String>, usize) {
    let mut raw_ids: Vec<String> = Vec::new();
    if let Some(arr) = info.get("memVerList").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let uid = s.split('_').next().unwrap_or("").trim();
                if !uid.is_empty() && !raw_ids.iter().any(|x| x == uid) {
                    raw_ids.push(uid.to_string());
                }
            }
        }
    }
    let mut sorted: Vec<String> = Vec::new();
    if let Some(creator) = pick_str(info, &["creatorId"]) {
        if raw_ids.iter().any(|x| x == &creator) {
            sorted.push(creator);
        }
    }
    if let Some(admins) = info.get("adminIds").and_then(Value::as_array) {
        for a in admins {
            let aid = a
                .as_str()
                .map(str::to_string)
                .or_else(|| a.as_u64().map(|n| n.to_string()))
                .unwrap_or_default();
            if !aid.is_empty()
                && raw_ids.iter().any(|x| x == &aid)
                && !sorted.iter().any(|x| x == &aid)
            {
                sorted.push(aid);
            }
        }
    }
    for uid in &raw_ids {
        if !sorted.iter().any(|x| x == uid) {
            sorted.push(uid.clone());
        }
    }
    let total = server_total_members(info)
        .map(|n| n as usize)
        .unwrap_or(sorted.len());
    sorted.truncate(4);
    (sorted, total)
}

/// Format a `multi:<total>;<name1>|<url1>;...` composite group avatar string.
fn format_multi_group_avatar(
    group_name: &str,
    mem_ids: &[String],
    total_members: usize,
    profiles: &serde_json::Map<String, Value>,
) -> Option<String> {
    let fallback_names: Vec<&str> = group_name
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let mut slots: Vec<String> = Vec::new();
    for (idx, uid) in mem_ids.iter().take(4).enumerate() {
        let mut m_name = fallback_names
            .get(idx)
            .copied()
            .unwrap_or("Thành viên")
            .to_string();
        let mut m_ava = String::new();
        if let Some(p) = profiles.get(uid) {
            if let Some(n) = pick_str(p, &["displayName", "zaloName", "name", "display_name"]) {
                if !n.is_empty() {
                    m_name = n;
                }
            }
            if let Some(a) = pick_str(p, &["avatar", "avt", "profile_avatar"]) {
                if !a.is_empty() && !a.ends_with("/default") {
                    m_ava = a;
                }
            }
        }
        let clean_name = m_name.replace(';', " ").replace('|', " ");
        let clean_ava = m_ava.replace(';', "").replace('|', "");
        slots.push(format!("{clean_name}|{clean_ava}"));
    }
    if slots.is_empty() {
        return None;
    }
    // If the group name is a comma-separated list of member names (e.g. "Đỗ Thành, Đtc, Hoang"),
    // order the slots to match `fallback_names` so API-resolved and name-derived slots never swap positions.
    if fallback_names.len() >= 2 {
        slots.sort_by_key(|slot| {
            let s_name = slot.split('|').next().unwrap_or("").trim();
            let s_fold = strip_vn_for_sticker_kw(s_name);
            fallback_names
                .iter()
                .position(|cand| {
                    let c_fold = strip_vn_for_sticker_kw(cand);
                    !c_fold.is_empty()
                        && (c_fold == s_fold
                            || s_fold.contains(&c_fold)
                            || c_fold.contains(&s_fold))
                })
                .unwrap_or(99)
        });
    }
    let tot = total_members.max(slots.len());
    Some(format!("multi:{tot};{}", slots.join(";")))
}

fn group_posting_restricted(info: &Value, uid: &str) -> Option<bool> {
    let locked = info.pointer("/setting/lockSendMsg")?.as_i64()? != 0;
    if !locked {
        return Some(false);
    }
    let creator = info.get("creatorId")?.as_str()?;
    let admins = info.get("adminIds")?.as_array()?;
    if uid.is_empty() {
        return None;
    }
    Some(creator != uid && !admins.iter().any(|admin| admin.as_str() == Some(uid)))
}

/// `GET /api/group/getlg/v4` (cmd 12027) — list of all groups user belongs to.
pub async fn get_groups(s: &Session) -> Result<Vec<Thread>> {
    if s.login.is_none() {
        return Ok(Vec::new());
    }
    let url = format!(
        "{}/api/group/getlg/v4?{}",
        s.domains.group,
        COMMON_PARAMS
    );
    let resp = s.get(&url).await?;
    let mut resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(d_str) = resp.get("data").and_then(Value::as_str) {
        if let Ok(parsed) = serde_json::from_str::<Value>(d_str.trim()) {
            resp["data"] = parsed;
        }
    }
    let data_node = resp
        .pointer("/data/data")
        .or_else(|| resp.get("data"))
        .unwrap_or(&resp);

    let mut groups = Vec::new();
    if let Some(map) = data_node.get("gridVerMap").and_then(Value::as_object) {
        for (grid, _ver) in map {
            groups.push(Thread {
                presentation: Default::default(),
                unread: Default::default(),
                id: grid.clone(),
                name: format!("Nhóm {}", grid),
                preview: String::new(),
                time: crate::ui::clock(),
                avatar: None,
                is_group: true,
                messages: Vec::new(),
                vanish: None,
            });
        }
        if !groups.is_empty() {
            let gids: Vec<String> = groups.iter().map(|g| g.id.clone()).collect();
            if let Ok((info_map, rem_ids)) = fetch_group_profiles(s, &gids).await {
                let mut need_mem_uids: Vec<String> = Vec::new();
                for g in &mut groups {
                    if let Some(info) = info_map.get(&g.id) {
                        let uid = s
                            .login
                            .as_ref()
                            .map(|login| login.uin.as_str())
                            .unwrap_or("");
                        g.presentation.posting_restricted = group_posting_restricted(info, uid);
                        if let Some(total) = server_total_members(info) {
                            g.presentation.member_count = Some(total);
                        }
                        if let Some(name) = pick_str(info, &["name", "groupName", "displayName"]) {
                            g.name = name;
                        }
                        if let Some(avt) = pick_str(info, &["fullAvt", "avt", "avatar"])
                            .filter(|u| !u.is_empty() && !u.ends_with("/default"))
                        {
                            g.avatar = Some(avt);
                        } else {
                            let (mids, _) = extract_group_member_ids(info);
                            for uid in mids {
                                if !need_mem_uids.iter().any(|x| x == &uid) {
                                    need_mem_uids.push(uid);
                                }
                            }
                        }
                        if g.preview.is_empty() {
                            if let Some(n_mem) = server_total_members(info) {
                                if n_mem > 0 {
                                    g.preview = format!("Nhóm · {n_mem} thành viên");
                                }
                            }
                        }
                    }
                }
                if !need_mem_uids.is_empty() {
                    let mut all_profiles = serde_json::Map::new();
                    for chunk in need_mem_uids.chunks(50) {
                        if let Ok(mp) = get_mini_profiles(s, chunk).await {
                            for (k, v) in mp {
                                all_profiles.insert(k, v);
                            }
                        }
                    }
                    for g in &mut groups {
                        if g.avatar.is_none() {
                            if let Some(info) = info_map.get(&g.id) {
                                let (mids, tot) = extract_group_member_ids(info);
                                g.avatar =
                                    format_multi_group_avatar(&g.name, &mids, tot, &all_profiles);
                            }
                        }
                    }
                }
                if !rem_ids.is_empty() {
                    groups.retain(|g| !rem_ids.contains(&g.id));
                }
            }
        }
    }
    Ok(groups)
}

/// `POST /api/social/group/members` (cmd 12030) — fetch member display names and avatars for user IDs.
///
/// Zalo's `/api/social/friend/getminiprofiles` returns `error_code = 114` for raw UID lists,
/// whereas `/api/social/group/members` with `friend_pversion_map: ["<uid>_0", ...]` returns
/// `data.profiles.<uid>.{displayName, zaloName, avatar}` with `error_code = 0`.
pub async fn get_mini_profiles(
    s: &Session,
    user_ids: &[String],
) -> Result<serde_json::Map<String, Value>> {
    if s.login.is_none() || user_ids.is_empty() {
        return Ok(serde_json::Map::new());
    }
    let versioned_ids: Vec<String> = user_ids
        .iter()
        .map(|uid| {
            let clean = uid.trim();
            if clean.contains('_') {
                clean.to_string()
            } else {
                format!("{clean}_0")
            }
        })
        .collect();
    let body = obj(&[("friend_pversion_map", json!(versioned_ids))]);
    let params = s.encoded_params(&body)?;
    let url = format!(
        "{}/api/social/group/members?{}",
        s.domains.profile,
        COMMON_PARAMS
    );
    let form = format!("params={params}");
    let resp = s.post_form(&url, form).await?;
    let mut resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(d_str) = resp.get("data").and_then(Value::as_str) {
        if let Ok(parsed) = serde_json::from_str::<Value>(d_str.trim()) {
            resp["data"] = parsed;
        }
    }
    if let Some(profiles) = resp
        .pointer("/data/profiles")
        .or_else(|| resp.pointer("/data/data/profiles"))
        .or_else(|| resp.get("data"))
        .and_then(Value::as_object)
    {
        return Ok(profiles.clone());
    }
    Ok(serde_json::Map::new())
}

/// Automatically resolve real display names and avatars for 1-1 and group threads that only have placeholder names.
pub async fn resolve_thread_names(s: &Session, threads: &mut [Thread]) {
    let unknown_ids: Vec<String> = threads
        .iter()
        .filter(|t| {
            !t.is_group
                && !t.name.contains("Cloud của tôi")
                && ((!t.presentation.contact_name
                    && (t.name.is_empty()
                        || is_placeholder_thread_name(&t.name, &t.id)
                        || is_generic_thread_name(&t.name)))
                    || t.avatar.as_deref().unwrap_or("").is_empty()
                    || t.presentation.is_oa.is_none())
        })
        .map(|t| t.id.clone())
        .collect();

    if !unknown_ids.is_empty() {
        for chunk in unknown_ids.chunks(50) {
            if let Ok(profiles) = get_mini_profiles(s, chunk).await {
                for t in threads.iter_mut() {
                    if let Some(p) = profiles.get(&t.id) {
                        if let Some(oa) = profile_is_oa(p) {
                            t.presentation.is_oa = Some(oa);
                        }
                        if !t.presentation.contact_name
                            && (t.name.is_empty()
                                || is_placeholder_thread_name(&t.name, &t.id)
                                || is_generic_thread_name(&t.name))
                        {
                            if let Some(name) =
                                pick_str(p, &["displayName", "zaloName", "name", "display_name"])
                            {
                                if !name.is_empty() {
                                    t.name = name;
                                }
                            }
                        }
                        if let Some(ava) = pick_str(p, &["avatar", "avt", "profile_avatar"]) {
                            if !ava.is_empty() {
                                t.avatar = Some(ava);
                            }
                        }
                    }
                }
            }
        }
    }

    let unknown_group_ids: Vec<String> = threads
        .iter()
        .filter(|t| {
            t.is_group
                && (is_generic_thread_name(&t.name)
                    || t.preview.is_empty()
                    || t.avatar.as_deref().unwrap_or("").is_empty())
        })
        .map(|t| t.id.clone())
        .collect();

    if !unknown_group_ids.is_empty() {
        for chunk in unknown_group_ids.chunks(50) {
            if let Ok((info_map, _)) = fetch_group_profiles(s, chunk).await {
                let mut need_mem_uids: Vec<String> = Vec::new();
                for t in threads.iter_mut() {
                    let clean_id =
                        t.id.trim_start_matches("group_")
                            .trim_start_matches('g')
                            .trim_start_matches('G');
                    if let Some(info) = info_map.get(&t.id).or_else(|| info_map.get(clean_id)) {
                        if let Some(name) = pick_str(info, &["name", "groupName", "displayName"]) {
                            if !name.is_empty() {
                                t.name = name;
                            }
                        }
                        if let Some(avt) = pick_str(info, &["fullAvt", "avt", "avatar"])
                            .filter(|u| !u.is_empty() && !u.ends_with("/default"))
                        {
                            t.avatar = Some(avt);
                        } else {
                            let (mids, _) = extract_group_member_ids(info);
                            for uid in mids {
                                if !need_mem_uids.iter().any(|x| x == &uid) {
                                    need_mem_uids.push(uid);
                                }
                            }
                        }
                        if let Some(total) = server_total_members(info) {
                            t.presentation.member_count = Some(total);
                        }
                        if t.preview.is_empty() {
                            if let Some(n_mem) = server_total_members(info) {
                                if n_mem > 0 {
                                    t.preview = format!("Nhóm · {n_mem} thành viên");
                                }
                            }
                        }
                    }
                }
                if !need_mem_uids.is_empty() {
                    let mut all_profiles = serde_json::Map::new();
                    for mchunk in need_mem_uids.chunks(50) {
                        if let Ok(mp) = get_mini_profiles(s, mchunk).await {
                            for (k, v) in mp {
                                all_profiles.insert(k, v);
                            }
                        }
                    }
                    for t in threads.iter_mut() {
                        if !t.is_group {
                            continue;
                        }
                        let clean_id =
                            t.id.trim_start_matches("group_")
                                .trim_start_matches('g')
                                .trim_start_matches('G');
                        if let Some(info) = info_map.get(&t.id).or_else(|| info_map.get(clean_id)) {
                            let cur = t.avatar.as_deref().unwrap_or("");
                            if cur.is_empty() || cur.starts_with("multi:") {
                                let (mids, tot) = extract_group_member_ids(info);
                                if let Some(multi_s) =
                                    format_multi_group_avatar(&t.name, &mids, tot, &all_profiles)
                                {
                                    if should_replace_avatar(t.avatar.as_deref(), Some(&multi_s)) {
                                        t.avatar = Some(multi_s);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Offline / local contact fallback for composite group avatars: match comma-separated member names
    // against known 1-1 contact threads so group avatars display real member photos even without network.
    let known_contacts: Vec<(String, String)> = threads
        .iter()
        .filter(|t| {
            !t.is_group
                && !t.name.contains("Cloud của tôi")
                && !t.avatar.as_deref().unwrap_or("").is_empty()
                && !t.avatar.as_deref().unwrap_or("").ends_with("/default")
        })
        .map(|t| (t.name.clone(), t.avatar.clone().unwrap_or_default()))
        .collect();

    for t in threads.iter_mut() {
        if !t.is_group {
            continue;
        }
        let cur_ava = t.avatar.as_deref().unwrap_or("");
        if avatar_http_url_count(Some(cur_ava)) > 0 {
            continue;
        }
        let parts: Vec<&str> = t
            .name
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() >= 2 {
            let mut slots: Vec<String> = Vec::new();
            for p in parts.iter().take(4) {
                let p_fold = strip_vn_for_sticker_kw(p);
                let matched_url = known_contacts
                    .iter()
                    .find(|(cname, _)| {
                        let c_fold = strip_vn_for_sticker_kw(cname);
                        !p_fold.is_empty() && c_fold == p_fold
                    })
                    .map(|(_, url)| url.as_str())
                    .unwrap_or("");
                slots.push(format!(
                    "{}|{}",
                    p.replace(';', " ").replace('|', " "),
                    matched_url
                ));
            }
            let new_multi = format!("multi:{};{}", parts.len(), slots.join(";"));
            if should_replace_avatar(t.avatar.as_deref(), Some(&new_multi)) {
                t.avatar = Some(new_multi);
            }
        }
    }
}

/// Per-queue cursor for `getChatFromPolling` (`MultiQueueId` in module `1iR4`, `sync-v2-sub-worker.js:1620000`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct QueueCursor {
    #[serde(rename = "lastId")]
    pub last_id: String,
    pub ids: Vec<String>,
}

/// State machine for Zalo's native HTTP long-polling message receiver (`getChatFromPolling`, cmd `99100`).
///
/// [O] Observed in `sync-v2-sub-worker.b7bec208c4c8f73e09f8.js` (offsets `1620000`, `3498103`, `14557981`):
/// - `R = new y({ type: "MSG", qosId: 91021, queueIds: [1, 2, 3], ... })`
/// - `getLastActionIds()` builds:
///   `"{lastActionId},{lastActionIdOther}," + encodeURIComponent(btoa(JSON.stringify(queues)) + ",1")`
/// - `getChatFromPolling(params)`:
///   `GET {zpw_chts_new[0]}/?zpw_ver=694&zpw_type=30&params={params}&ts={unix_sec}`
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PollState {
    pub last_action_id: String,
    pub last_action_id_other: String,
    pub queues: std::collections::BTreeMap<String, QueueCursor>,
}

impl Default for PollState {
    fn default() -> Self {
        let mut queues = std::collections::BTreeMap::new();
        for qid in ["1", "2", "3"] {
            queues.insert(
                qid.to_string(),
                QueueCursor {
                    last_id: "1".into(),
                    ids: Vec::new(),
                },
            );
        }
        Self {
            last_action_id: "1".into(),
            last_action_id_other: "1".into(),
            queues,
        }
    }
}

fn max_action_id(a: &str, b: &str) -> String {
    let na = a.parse::<u128>().unwrap_or(0);
    let nb = b.parse::<u128>().unwrap_or(0);
    if nb >= na && nb > 0 {
        b.to_string()
    } else if na > 0 {
        a.to_string()
    } else {
        "1".into()
    }
}

impl PollState {
    pub fn encode_params(&self) -> String {
        use base64::Engine;
        let q_json = serde_json::to_string(&self.queues).unwrap_or_else(|_| "{}".into());
        let b64 = base64::engine::general_purpose::STANDARD.encode(q_json.as_bytes());
        let tail = crate::session::urlencode(&format!("{b64},1"));
        format!(
            "{},{},{}",
            self.last_action_id, self.last_action_id_other, tail
        )
    }

    pub fn update_from_response(&mut self, resp: &Value) {
        let mut data_node = resp.get("data").unwrap_or(resp);
        if let Some(inner) = data_node.get("data").filter(|v| v.is_object()) {
            data_node = inner;
        }
        if let Some(reset_id) = pick_str(data_node, &["resetLastActionId"]) {
            if reset_id != "0" && reset_id.parse::<u128>().unwrap_or(0) > 0 {
                self.last_action_id = reset_id.clone();
                self.last_action_id_other = "1".into();
                for q in self.queues.values_mut() {
                    q.last_id = reset_id.clone();
                    q.ids.clear();
                }
                return;
            }
        }
        if let Some(lai) = pick_str(data_node, &["lastActionId"]) {
            if lai != "0" {
                self.last_action_id = max_action_id(&self.last_action_id, &lai);
            }
        }
        if let Some(laio) = pick_str(data_node, &["lastActionIdOther"]) {
            if laio != "0" {
                self.last_action_id_other = max_action_id(&self.last_action_id_other, &laio);
            }
        }
        if let Some(qs) = data_node.get("queueStatus").and_then(Value::as_object) {
            for (qid, qval) in qs {
                // Only update configured HTTP long-polling MSG queues ("1", "2", "3").
                // Adding socket-only queues ("15", "16", "7", "8") causes lp_chat to reject subsequent requests.
                let Some(entry) = self.queues.get_mut(qid) else {
                    continue;
                };
                if let Some(lid) = pick_str(qval, &["lastId"]) {
                    if lid != "0" {
                        entry.last_id = max_action_id(&entry.last_id, &lid);
                    }
                }
                if let Some(ids_arr) = qval.get("ids").and_then(Value::as_array) {
                    let max_lid = entry.last_id.parse::<u128>().unwrap_or(u128::MAX);
                    let mut new_ids: Vec<String> = ids_arr
                        .iter()
                        .filter_map(|v| match v {
                            Value::String(s) if !s.is_empty() => Some(s.clone()),
                            Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        })
                        .filter(|s| s.parse::<u128>().map(|n| n <= max_lid).unwrap_or(true))
                        .collect();
                    if !new_ids.is_empty() {
                        // [O] `QueueControl.getLastActionIdsArray` (`sync-v2-sub-worker.js:1606950`):
                        // sort descending, take at most 10 <= lastId, then reverse so `ids` is ascending.
                        new_ids.sort_by_key(|s| std::cmp::Reverse(s.parse::<u128>().unwrap_or(0)));
                        new_ids.dedup();
                        new_ids.truncate(10);
                        new_ids.reverse();
                        entry.ids = new_ids;
                    }
                }
            }
        }
    }
}

/// Fetch cloud message history (`getCM` in `sync-v2-sub-worker.b7bec208c4c8f73e09f8.js:14595433`, cmd `12506` / `12507`).
///
/// [O] Observed in module `1EWQ` (`sync-v2-sub-worker.js:1545933`):
/// Cloud message history (`/api/cm/getrecentv2` and `/api/cm/getoldv2` on `group_cloud_message`)
/// is enabled for Group conversations (`g<groupId>`) and My Cloud (`sendToMeId`).
pub async fn get_cloud_messages(
    s: &Session,
    conv_id: &str,
    global_msg_id: &str,
    is_old: bool,
    count: u32,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let clean_id = conv_id
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G');
    let is_send2me = s
        .login
        .as_ref()
        .map(|l| !l.send2me_id.is_empty() && l.send2me_id == clean_id)
        .unwrap_or(false);
    let mut map = serde_json::Map::new();
    map.insert("groupId".into(), json!(clean_id));
    map.insert(
        "globalMsgId".into(),
        json!(if global_msg_id.is_empty() || global_msg_id == "0" {
            "9223372036854775808"
        } else {
            global_msg_id
        }),
    );
    map.insert("count".into(), json!(count));
    map.insert("msgIds".into(), json!([]));
    map.insert("imei".into(), json!(s.imei));
    if is_send2me {
        map.insert("isOA".into(), json!(1));
    }
    map.insert("src".into(), json!(if is_old { 3 } else { 1 }));

    let body = Value::Object(map);
    let params = s.encoded_params(&body)?;
    let ep = if is_old {
        "/api/cm/getoldv2"
    } else {
        "/api/cm/getrecentv2"
    };
    let host = if s.domains.cloud_msg.is_empty() {
        "https://tt-group-cm.api.zaloapp.com"
    } else {
        &s.domains.cloud_msg
    };
    let url = format!(
        "{}{ep}?{}&params={params}&nretry=0",
        host.trim_end_matches('/'),
        COMMON_PARAMS
    );
    let resp = s.get(&url).await?;
    let mut dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(d_str) = dec.get("data").and_then(Value::as_str) {
        let trimmed = d_str.trim();
        if (trimmed.starts_with('{') && trimmed.ends_with('}'))
            || (trimmed.starts_with('[') && trimmed.ends_with(']'))
        {
            if let Ok(parsed_data) = serde_json::from_str::<Value>(trimmed) {
                dec["data"] = parsed_data;
            }
        }
    }
    Ok(dec)
}

/// Extract `(has_more, is_old, last_msg_id)` from a `/api/cm/getrecentv2` or `/api/cm/getoldv2` response.
pub fn parse_cloud_page_meta(resp: &Value) -> (bool, bool, Option<String>) {
    let data_node = resp
        .pointer("/data/data")
        .filter(|v| v.is_object())
        .or_else(|| resp.get("data").filter(|v| v.is_object()))
        .unwrap_or(resp);
    let has_more = data_node
        .get("hasMore")
        .and_then(|v| v.as_i64().or_else(|| v.as_bool().map(i64::from)))
        .unwrap_or(0)
        != 0;
    let is_old = data_node
        .get("isOld")
        .and_then(|v| v.as_i64().or_else(|| v.as_bool().map(i64::from)))
        .unwrap_or(0)
        != 0;
    let last_msg_id = data_node
        .get("lastMsgId")
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .filter(|s| !s.is_empty() && s != "0" && s.bytes().all(|b| b.is_ascii_digit()));
    (has_more, is_old, last_msg_id)
}

/// True when Zalo's cloud message endpoint returns `error_code = -69` (`STOP_RETRY`),
/// indicating there are no further older pages to fetch for this conversation.
pub fn is_cloud_stop_retry(err: &anyhow::Error) -> bool {
    err.downcast_ref::<crate::session::SessionError>()
        .map(|se| se.code == -69)
        .unwrap_or(false)
}

/// Call Zalo's native HTTP long-polling message endpoint (`getChatFromPolling`, cmd `99100`).
///
/// Uses a 12-second timeout matching `lp_chat` long-polling windows (`sync-v2-sub-worker.js:3498030`).
pub async fn get_chat_from_polling(s: &Session, state: &mut PollState) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let host = if s.domains.lp_chat.is_empty() {
        "https://p4-msg-chat.zaloapp.com"
    } else {
        &s.domains.lp_chat
    };
    let ts = crate::login::unix_now();
    let url = format!(
        "{}/?{}&params={}&ts={ts}",
        host.trim_end_matches('/'),
        COMMON_PARAMS,
        state.encode_params()
    );
    let fut = s.get(&url);
    match tokio::time::timeout(std::time::Duration::from_millis(12000), fut).await {
        Ok(Ok(resp)) => {
            let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
            if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
                if code != 0 {
                    let msg = dec
                        .get("error_message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    return Err(crate::session::SessionError::new(code, msg).into());
                }
            }
            state.update_from_response(&dec);
            Ok(dec)
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Ok(json!({"error_code": 0, "data": {}})),
    }
}

/// Poll both `getChatFromPolling` (`lp_chat`) and `get-last-msgs` (`convers_api`),
/// merge all incoming/outgoing/group messages into `threads`, resolve unknown names,
/// and persist to `zalo_history.db` and `threads_cache.json`.
pub async fn poll_new_messages(
    s: &Session,
    state: &mut PollState,
    threads: &mut Vec<Thread>,
) -> Result<()> {
    poll_messages_and_previews(s, state, threads, true, None).await
}

pub(crate) async fn poll_gui_messages_scoped(
    s: &Session,
    state: &mut PollState,
    threads: &mut Vec<Thread>,
    scope: &crate::scheduler::ScheduledDispatchScope,
) -> Result<()> {
    poll_messages_and_previews(s, state, threads, false, Some(scope)).await
}

pub(crate) async fn poll_new_messages_scoped(
    s: &Session,
    state: &mut PollState,
    threads: &mut Vec<Thread>,
    scope: &crate::scheduler::ScheduledDispatchScope,
) -> Result<()> {
    poll_messages_and_previews(s, state, threads, true, Some(scope)).await
}

pub(crate) async fn poll_agent_messages(
    s: &Session,
    state: &mut PollState,
    threads: &mut Vec<Thread>,
    scope: &crate::scheduler::ScheduledDispatchScope,
) -> Result<()> {
    poll_messages_and_previews(s, state, threads, true, Some(scope)).await
}

/// Reject a poll step whose captured account activation is no longer current.
fn ensure_dispatch_scope(
    scope: Option<&crate::scheduler::ScheduledDispatchScope>,
    s: &Session,
) -> Result<()> {
    if let Some(scope) = scope {
        anyhow::ensure!(
            scope.matches_session(s),
            "account data changed while polling"
        );
    }
    Ok(())
}

/// Persist a polling snapshot only while its original account data still exists.
///
/// # Errors
/// Rejects snapshots invalidated by an account switch or wipe; SQLite failures stay
/// inside [`persist_account_threads_and_summary`]'s own best-effort contract.
pub fn persist_polled_threads(
    scope: &crate::scheduler::ScheduledDispatchScope,
    uin: &str,
    threads: &[Thread],
) -> Result<()> {
    crate::thread_script::with_current_data_scope(scope, || {
        persist_account_threads_and_summary(uin, threads, false)
    })
    .ok_or_else(|| anyhow::anyhow!("account data changed while polling"))?
    .map(|_| ())
}

async fn poll_messages_and_previews(
    s: &Session,
    state: &mut PollState,
    threads: &mut Vec<Thread>,
    preload_group_history: bool,
    scope: Option<&crate::scheduler::ScheduledDispatchScope>,
) -> Result<()> {
    ensure_dispatch_scope(scope, s)?;
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let self_uin = s
        .login
        .as_ref()
        .map(|l| l.uin.as_str())
        .filter(|u| crate::account_manager::is_safe_uin(u))
        .map(str::to_owned);
    for _ in 0..3 {
        let Ok(lp_resp) = get_chat_from_polling(s, state).await else {
            break;
        };
        ensure_dispatch_scope(scope, s)?;
        merge_previews_for_account(threads, &lp_resp, self_uin.as_deref());
        let data_node = lp_resp.get("data").unwrap_or(&lp_resp);
        let more = data_node.get("more").and_then(Value::as_i64).unwrap_or(0);
        let has_reset = pick_str(data_node, &["resetLastActionId"])
            .map(|r| r != "0" && !r.is_empty())
            .unwrap_or(false);
        if more == 0 && !has_reset {
            break;
        }
    }
    if let Ok(preview_resp) = get_last_msgs(s, &[]).await {
        ensure_dispatch_scope(scope, s)?;
        merge_previews_for_account(threads, &preview_resp, self_uin.as_deref());
    }
    prune_invalid_placeholder_threads(threads);
    let known_ids: Vec<String> = threads
        .iter()
        .filter(|t| !t.id.is_empty() && is_valid_numeric_thread_id(&t.id))
        .map(|t| {
            if t.is_group {
                group_wire_id(&t.id)
            } else {
                t.id.clone()
            }
        })
        .collect();
    for chunk in known_ids.chunks(25) {
        if let Ok(preview_resp) = get_last_msgs(s, chunk).await {
            ensure_dispatch_scope(scope, s)?;
            merge_previews_for_account(threads, &preview_resp, self_uin.as_deref());
        }
    }
    if preload_group_history {
        let send2me_id = s
            .login
            .as_ref()
            .map(|l| l.send2me_id.clone())
            .unwrap_or_default();
        if !send2me_id.is_empty() {
            if let Ok(cm_resp) = get_cloud_messages(s, &send2me_id, "0", false, 50).await {
                ensure_dispatch_scope(scope, s)?;
                if let Some(t) = threads.iter_mut().find(|t| t.id == send2me_id) {
                    merge_group_history(t, &cm_resp);
                } else {
                    merge_previews_for_account(threads, &cm_resp, self_uin.as_deref());
                }
            }
        }
        let group_ids: Vec<String> = threads
            .iter()
            .filter(|t| t.is_group && !t.id.is_empty())
            .map(|t| t.id.clone())
            .collect();
        let mut positions: std::collections::HashMap<String, usize> =
            std::collections::HashMap::with_capacity(threads.len());
        for (idx, thread) in threads.iter().enumerate() {
            positions.entry(thread.id.clone()).or_insert(idx);
        }
        for gid in group_ids {
            if let Ok(cm_resp) = get_cloud_messages(s, &gid, "0", false, 50).await {
                ensure_dispatch_scope(scope, s)?;
                if let Some(&idx) = positions.get(&gid) {
                    merge_group_history(&mut threads[idx], &cm_resp);
                }
            }
        }
    }
    resolve_thread_names(s, threads).await;
    ensure_dispatch_scope(scope, s)?;
    threads.retain(|t| !t.messages.is_empty() || !t.name.starts_with("Người dùng "));
    deduplicate_threads(threads, None);
    if let Some(uin) = self_uin.as_deref() {
        if let Some(scope) = scope {
            persist_polled_threads(scope, uin, threads)?;
        } else {
            let _ = persist_account_threads_and_summary(uin, threads, false);
        }
    }
    Ok(())
}

fn extract_content_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed == "sendBubbleMessage" {
                return None;
            }
            if (trimmed.starts_with('{') && trimmed.ends_with('}'))
                || (trimmed.starts_with('[') && trimmed.ends_with(']'))
            {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    if let Some(inner) = extract_content_text(&parsed) {
                        if !inner.is_empty() {
                            return Some(inner);
                        }
                    }
                    return None;
                }
            }
            Some(s.clone())
        }
        Value::Array(arr) => {
            for item in arr {
                let is_header = item
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.starts_with("l.a.header."));
                if is_header {
                    if let Some(title) = item
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(title.to_string());
                    }
                }
            }
            for item in arr {
                if let Some(inner) = extract_content_text(item) {
                    if !inner.trim().is_empty() {
                        return Some(inner);
                    }
                }
            }
            None
        }
        Value::Object(o) => {
            let href = o
                .get("href")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|h| {
                    !h.is_empty() && (h.starts_with("http://") || h.starts_with("https://"))
                });
            if o.get("action").and_then(Value::as_str) == Some("rtf") {
                if let Some(title) = o.get("title").and_then(Value::as_str) {
                    if let Some(params_s) = o.get("params").and_then(Value::as_str) {
                        return Some(format_incoming_zalo_rtf(title, params_s));
                    }
                    return Some(title.to_string());
                }
            }
            for k in [
                "description",
                "caption",
                "text",
                "msg",
                "title",
                "content",
                "message",
                "body",
            ] {
                if let Some(val) = o.get(k) {
                    match val {
                        Value::String(s) => {
                            let t = s.trim();
                            if !t.is_empty() && t != "sendBubbleMessage" {
                                if t.starts_with('{') && t.ends_with('}') {
                                    if let Some(inner) = extract_content_text(val) {
                                        if !inner.is_empty() {
                                            return Some(inner);
                                        }
                                    }
                                } else {
                                    return Some(s.clone());
                                }
                            }
                        }
                        Value::Object(_) => {
                            if let Some(inner) = extract_content_text(val) {
                                if !inner.is_empty() {
                                    return Some(inner);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            for nested_key in ["data", "params", "zinstant_msg", "customMsg"] {
                if let Some(nested) = o.get(nested_key) {
                    match nested {
                        Value::Object(_) => {
                            if let Some(inner) = extract_content_text(nested) {
                                if !inner.is_empty() {
                                    return Some(inner);
                                }
                            }
                        }
                        Value::String(s) if s.trim().starts_with('{') || s.trim().starts_with('[') => {
                            if let Some(inner) = extract_content_text(nested) {
                                if !inner.is_empty() {
                                    return Some(inner);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            if let Some(vi_en) = o
                .get("vi")
                .or_else(|| o.get("en"))
                .or_else(|| o.get("previewTxt"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(vi_en.to_string());
            }
            if let Some(Value::String(s)) = o.get("fileName").or_else(|| o.get("name")) {
                if !s.trim().is_empty() {
                    return Some(format!("[Tập tin] {s}"));
                }
            }
            if let Some(link) = href {
                return Some(link.to_string());
            }
            None
        }
        _ => None,
    }
}

fn normalize_msg_type(it: &Value) -> String {
    let raw = it
        .get("msgType")
        .or_else(|| it.get("messageType"))
        .or_else(|| it.get("type"));
    match raw {
        Some(Value::String(s)) => s.to_ascii_lowercase(),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(1) => "chat.text".into(),
            Some(2) | Some(11) => "chat.photo".into(),
            Some(3) => "chat.voice".into(),
            Some(4) | Some(5) | Some(13) => "chat.sticker".into(),
            Some(6) => "chat.contact".into(),
            Some(7) | Some(23) => "chat.gif".into(),
            Some(15) | Some(21) => "chat.list.action".into(),
            Some(17) | Some(24) => "chat.location".into(),
            Some(18) => "chat.video".into(),
            Some(19) => "chat.file".into(),
            Some(20) | Some(31) => "chat.undo".into(),
            Some(25) => "chat.ecard".into(),
            Some(53) => "chat.webcontent.v2".into(),
            _ => n.to_string(),
        },
        _ => String::new(),
    }
}

/// Shared contact UID from a contact-card attach payload: a direct
/// `contactUid`/`contact_uid` field, or the `params` field (a plain UID string
/// on `recommened.user`/`recommened.vip` echoes, or a JSON object carrying one).
fn extract_contact_uid(content: Option<&Value>) -> Option<String> {
    fn pick_uid(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
        keys.iter().find_map(|k| match obj.get(*k) {
            Some(Value::String(s)) => {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_string())
            }
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        })
    }
    let obj = content.and_then(Value::as_object)?;
    if let Some(uid) = pick_uid(obj, &["contactUid", "contact_uid"]) {
        return Some(uid);
    }
    match obj.get("params") {
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else if t.starts_with('{') {
                serde_json::from_str::<Value>(t)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .and_then(|o| pick_uid(&o, &["contactUid", "contact_uid", "uid", "id"]))
            } else {
                Some(t.to_string())
            }
        }
        Some(Value::Object(o)) => pick_uid(o, &["contactUid", "contact_uid", "uid", "id"]),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn extract_sticker_info(v: &Value) -> Option<(u64, u64, u32)> {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') && trimmed.ends_with('}') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    return extract_sticker_info(&parsed);
                }
            }
            None
        }
        Value::Object(o) => {
            let parse_u64 = |val: &Value| -> Option<u64> {
                match val {
                    Value::Number(n) => n.as_u64(),
                    Value::String(s) => s.parse::<u64>().ok(),
                    _ => None,
                }
            };
            let cat_id = o
                .get("catId")
                .or_else(|| o.get("cateId"))
                .and_then(parse_u64);
            let stk_id = o
                .get("stickerId")
                .or_else(|| o.get("id"))
                .and_then(parse_u64);
            let stk_type = o
                .get("type")
                .and_then(parse_u64)
                .map(|t| t as u32)
                .unwrap_or(7);
            if let Some(sid) = stk_id {
                if cat_id.is_some()
                    || o.contains_key("stickerId")
                    || o.contains_key("catId")
                    || o.contains_key("cateId")
                {
                    return Some((sid, cat_id.unwrap_or(0), stk_type));
                }
            }
            None
        }
        _ => None,
    }
}

/// Extract `(link_url, link_thumb, media_size)` from a GIF message content
/// object: `link_url` is `oriUrl` falling back to `normalUrl`, `link_thumb`
/// is `thumbUrl` falling back to `normalUrl` then `oriUrl`, and the size
/// comes from the `params` JSON (string or object) `width`/`height` fields.
fn extract_gif_info(v: &Value) -> Option<(Option<String>, Option<String>, Option<[u32; 2]>)> {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') && trimmed.ends_with('}') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    return extract_gif_info(&parsed);
                }
            }
            None
        }
        Value::Object(o) => {
            let pick = |key: &str| -> Option<String> {
                o.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .map(str::to_string)
            };
            let ori_url = pick("oriUrl");
            let normal_url = pick("normalUrl");
            let link_url = ori_url.clone().or_else(|| normal_url.clone());
            let link_thumb = pick("thumbUrl")
                .or_else(|| normal_url.clone())
                .or_else(|| ori_url.clone());
            let pick_dim = |source: &Value, key: &str| -> Option<u32> {
                source.get(key).and_then(|v| match v {
                    Value::Number(n) => n.as_u64().map(|n| n as u32),
                    Value::String(s) => s.trim().parse::<u32>().ok(),
                    _ => None,
                })
            };
            let params = o.get("params").and_then(parse_embedded_json);
            let size = params
                .as_ref()
                .and_then(|p| match (pick_dim(p, "width"), pick_dim(p, "height")) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => Some([w, h]),
                    _ => None,
                })
                .or_else(|| match (pick_dim(v, "width"), pick_dim(v, "height")) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => Some([w, h]),
                    _ => None,
                });
            Some((link_url, link_thumb, size))
        }
        _ => None,
    }
}

/// Image file extensions recognized on a parsed URL path (#72, #118).
const IMAGE_PATH_EXTENSIONS: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp", ".ico", ".jfif", ".tif", ".tiff", ".tga",
    ".qoi", ".jxl", ".heic", ".heif", ".avif", ".svg",
];

/// True when `path` ends with a known image extension. The caller passes only
/// the parsed path (or a bare file name), never a query string, so an
/// extension spelling inside `?query` cannot qualify.
fn image_path_has_image_extension(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    IMAGE_PATH_EXTENSIONS
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// True when a bare file name or local path ends with a known image
/// extension, ignoring any query or fragment suffix. Used for synthetic
/// local checks whose input is a file name, not a remote URL.
pub(crate) fn path_looks_like_image_file(name: &str) -> bool {
    let clean = name.trim().split(['?', '#']).next().unwrap_or("");
    image_path_has_image_extension(clean)
}

/// True when `url` parses and its parsed path ends with a known image
/// extension, regardless of host trust or safety. Used only to route
/// explicit photo messages into the forward fetch, which re-gates the URL
/// lexically and by DNS before connecting.
fn url_path_looks_like_image(url: &str) -> bool {
    match reqwest::Url::parse(url.trim()) {
        Ok(parsed) => path_looks_like_image_file(parsed.path()),
        Err(_) => false,
    }
}

/// Check whether `url` points to a Zalo photo CDN image (#72).
///
/// The URL is parsed and must carry a trusted Zalo CDN host (the shared
/// allowlist in [`crate::endpoints::is_trusted_zalo_cdn_parsed_url`]: a
/// domain under `zalo.me`, `zdn.vn`, `zadn.vn`, or `zaloapp.com`, empty
/// userinfo, default port for its `http`/`https` scheme), must not route
/// through `/renewmedia`, and its parsed path must end with a known image
/// extension. Host-looking text in userinfo, query, or path segments never
/// qualifies, and neither do image extensions on untrusted hosts.
pub fn is_zalo_photo_cdn_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    if !crate::endpoints::is_trusted_zalo_cdn_parsed_url(&parsed) {
        return false;
    }
    let path = parsed.path().to_ascii_lowercase();
    if path.contains("/renewmedia") {
        return false;
    }
    image_path_has_image_extension(&path)
}

/// Check whether `url` is a direct image link on any public host: an
/// `http`/`https` URL passing [`is_safe_external_image_url`] whose parsed
/// path ends with a known image extension (and does not route through
/// `/renewmedia`). This is a display classification for render picking and
/// raw-quote labeling only; it grants no CDN trust, and fetches of such URLs
/// still pass the lexical-plus-DNS sender-fetch gates at the fetch sites.
pub fn is_direct_image_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    if !is_safe_external_image_url(parsed.as_str()) {
        return false;
    }
    let path = parsed.path().to_ascii_lowercase();
    if path.contains("/renewmedia") {
        return false;
    }
    image_path_has_image_extension(&path)
}

/// Check that a remote URL does not target loopback, private RFC1918, or link-local destinations.
///
/// Only `http://`/`https://` URLs whose host is a public name or address pass.
/// The URL is first parsed with the WHATWG parser (the same one `reqwest`
/// uses), so ASCII tab/newline stripping and IPv4 number normalization apply
/// before judging: `https://127.0.0\t.1/` parses to host `127.0.0.1` and is
/// denied, as are integer/octal/hex/short-form spellings of denied addresses.
/// Every check runs against the parsed host and port — never raw string
/// splits — covering userinfo, percent-encoded hosts (decoded by the parser,
/// then judged), trailing-dot spellings of denied names, and non-global
/// IPv4/IPv6 literals (loopback, private, link-local, CGNAT, documentation,
/// unique-local, multicast, unspecified, IPv4-mapped private). This
/// synchronous helper cannot resolve DNS: a public hostname that resolves to
/// a private address is only detectable by callers that await resolution
/// before fetching (the link-preview scrape does; see
/// `scrape_opengraph_metadata`).
pub fn is_safe_external_image_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host_raw) = parsed.host_str() else {
        return false;
    };
    let host = host_raw
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
    {
        return false;
    }
    if let Ok(addr) = host.parse::<std::net::IpAddr>() {
        return is_public_ip_literal(addr);
    }
    if host
        .split('.')
        .all(|label| !label.is_empty() && is_numeric_ip_label(label))
    {
        return false;
    }
    true
}

/// True when every character of `label` belongs to a numeric IPv4 encoding
/// (decimal digits, or a `0x` hex label).
fn is_numeric_ip_label(label: &str) -> bool {
    if let Some(hex) = label.strip_prefix("0x") {
        !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
    } else {
        label.bytes().all(|b| b.is_ascii_digit())
    }
}

/// True when `addr` is a globally routable unicast literal.
fn is_public_ip_literal(addr: std::net::IpAddr) -> bool {
    match addr {
        std::net::IpAddr::V4(v4) => is_public_ipv4(v4),
        std::net::IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

/// True when `v4` is outside every non-global IPv4 range.
fn is_public_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    !(a == 0
        || a == 127
        || a >= 224
        || (a == 10)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 169 && b == 254)
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || (a == 198 && (18..=19).contains(&b)))
}

/// True when `v6` is outside every non-global IPv6 range, including
/// IPv4-mapped or IPv4-compatible spellings of a non-public IPv4 address.
fn is_public_ipv6(v6: std::net::Ipv6Addr) -> bool {
    let seg = v6.segments();
    if seg == [0, 0, 0, 0, 0, 0, 0, 1]
        || seg == [0; 8]
        || (seg[0] & 0xff00) == 0xff00
        || (seg[0] & 0xffc0) == 0xfe80
        || (seg[0] & 0xfe00) == 0xfc00
        || (seg[0] & 0xffc0) == 0xfec0
        || seg[..4] == [0x2001, 0x0db8, 0, 0]
        || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0)
    {
        return false;
    }
    if seg[..5] == [0, 0, 0, 0, 0] && (seg[5] == 0xffff || seg[5] == 0) {
        let embedded = std::net::Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            seg[6] as u8,
            (seg[7] >> 8) as u8,
            seg[7] as u8,
        );
        return is_public_ipv4(embedded);
    }
    true
}

/// Strip a trailing formatted file-size suffix such as `" (183.1 KB)"` or `" (1.4 MB)"`,
/// while keeping genuine parenthesized filename suffixes like `"report (final).pdf"` or `"photo (2).jpg"`.
fn strip_trailing_size_suffix(s: &str) -> &str {
    let trimmed = s.trim();
    let Some(without_close) = trimmed.strip_suffix(')') else {
        return trimmed;
    };
    let Some((base, inner)) = without_close.rsplit_once(" (") else {
        return trimmed;
    };
    let base = base.trim_end();
    if base.is_empty() {
        return trimmed;
    }
    let Some((num, unit)) = inner.trim().split_once(' ') else {
        return trimmed;
    };
    let num = num.trim();
    let unit = unit.trim();
    let valid_unit = matches!(unit, "B" | "KB" | "MB" | "GB" | "TB" | "KiB" | "MiB" | "GiB");
    let valid_num = !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && num.bytes().filter(|&b| b == b'.').count() <= 1
        && num.bytes().any(|b| b.is_ascii_digit());
    if valid_unit && valid_num {
        base
    } else {
        trimmed
    }
}

/// Extract the lowercase extension (without leading dot) from an attachment filename,
/// ignoring any trailing `" (<size>)"` suffix. Returns empty string if extensionless.
pub fn attachment_file_extension(file_name: &str) -> String {
    let clean = strip_trailing_size_suffix(file_name).trim();
    let Some((stem, ext)) = clean.rsplit_once('.') else {
        return String::new();
    };
    let ext = ext.trim();
    if stem.is_empty() || ext.is_empty() || ext.chars().any(char::is_whitespace) {
        return String::new();
    }
    ext.to_ascii_lowercase()
}

/// Sanitize and resolve the original sender filename for a Zalo file attachment (#74),
/// ensuring `/renewMedia` URLs never overwrite the sender's real filename.
pub fn resolve_attachment_file_name(title: Option<&str>, text: &str, url: &str) -> String {
    let is_usable_name = |s: &str| -> bool {
        let t = s.trim();
        !t.is_empty()
            && !t.starts_with("http://")
            && !t.starts_with("https://")
            && !t.eq_ignore_ascii_case("renewmedia")
            && !t.starts_with("renewMedia.")
            && !t.starts_with("renewmedia.")
            && !matches!(
                t,
                "[Tập tin]" | "[Chia sẻ]" | "[Hình ảnh]" | "[Video]" | "[Tin nhắn]"
            )
    };

    fn strip_prefix_tag(s: &str) -> &str {
        let t = s.trim();
        let stripped = t
            .strip_prefix("[Tập tin]")
            .or_else(|| t.strip_prefix("[Chia sẻ]"))
            .map(str::trim)
            .unwrap_or(t);
        strip_trailing_size_suffix(stripped)
    }

    let raw_candidate = title
        .map(strip_prefix_tag)
        .filter(|s| is_usable_name(s))
        .or_else(|| {
            let cleaned = strip_prefix_tag(text);
            is_usable_name(cleaned).then_some(cleaned)
        })
        .unwrap_or_else(|| {
            let path_seg = url
                .split('?')
                .next()
                .unwrap_or(url)
                .rsplit('/')
                .next()
                .unwrap_or("tap_tin_zalo");
            if path_seg.is_empty() || path_seg.eq_ignore_ascii_case("renewmedia") {
                "tap_tin_zalo"
            } else {
                path_seg
            }
        });

    let sanitized: String = raw_candidate
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = sanitized.trim().trim_matches('.');
    if trimmed.is_empty() {
        "tap_tin_zalo".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn is_video_file_extension(ext: &str) -> bool {
    attachment_family(ext) == AttachmentFamily::Video
}

/// Coarse media family of a file extension, shared by the send path and the receive-side
/// bubble classifier so both agree on what is an image, video, audio, voice or document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentFamily {
    Image,
    Video,
    Voice,
    Audio,
    Document,
}

/// Classify a file extension (leading dot optional, any case) into [`AttachmentFamily`].
///
/// The image set matches what the receive path can open (`heic`/`avif`/`jxl`/`tiff` included);
/// callers that transport images must still check whether the photo endpoint accepts the bytes.
pub fn attachment_family(ext: &str) -> AttachmentFamily {
    match ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico" | "jfif" | "tif" | "tiff"
        | "tga" | "qoi" | "pnm" | "avif" | "heic" | "heif" | "jxl" => AttachmentFamily::Image,
        "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" => AttachmentFamily::Video,
        "amr" | "awb" | "opus" => AttachmentFamily::Voice,
        "mp3" | "m4a" | "wav" | "ogg" | "flac" | "aac" => AttachmentFamily::Audio,
        _ => AttachmentFamily::Document,
    }
}

#[cfg(test)]
mod attachment_family_tests {
    use super::*;

    #[test]
    fn families_cover_the_send_and_receive_sets() {
        for ext in [
            "png", "jpg", "jpeg", "webp", "gif", "bmp", "ico", "jfif", "tif", "tiff", "tga", "qoi",
            "pnm", "avif", "heic", "heif", "jxl", ".HEIC",
        ] {
            assert_eq!(attachment_family(ext), AttachmentFamily::Image, "{ext}");
        }
        for ext in ["mp4", "mov", "mkv", "webm", "avi", "m4v"] {
            assert_eq!(attachment_family(ext), AttachmentFamily::Video, "{ext}");
        }
        assert_eq!(attachment_family("amr"), AttachmentFamily::Voice);
        assert_eq!(attachment_family("mp3"), AttachmentFamily::Audio);
        assert_eq!(attachment_family("pdf"), AttachmentFamily::Document);
        assert_eq!(attachment_family(""), AttachmentFamily::Document);
    }

    fn jpeg_with_orientation(orientation: u16) -> Vec<u8> {
        let mut tiff = vec![b'I', b'I', 0x2A, 0x00, 8, 0, 0, 0];
        tiff.extend([1, 0]);
        tiff.extend([0x12, 0x01]);
        tiff.extend([3, 0]);
        tiff.extend([1, 0, 0, 0]);
        tiff.extend(orientation.to_le_bytes());
        tiff.extend([0, 0]);
        tiff.extend([0, 0, 0, 0]);
        let mut app1 = vec![0xFF, 0xE1, 0, 0];
        app1.extend(b"Exif\0\0");
        app1.extend(tiff);
        let len = (app1.len() - 2) as u16;
        app1[2..4].copy_from_slice(&len.to_be_bytes());
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend(app1);
        jpeg.extend([0xFF, 0xD9]);
        jpeg
    }

    #[test]
    fn exif_orientation_is_read_from_ifd0() {
        assert_eq!(jpeg_exif_orientation(&jpeg_with_orientation(6)), Some(6));
        assert_eq!(jpeg_exif_orientation(&jpeg_with_orientation(1)), Some(1));
        assert_eq!(jpeg_exif_orientation(&[0xFF, 0xD8, 0xFF, 0xD9]), None);
    }

    #[test]
    fn exif_orientation_rotates_and_mirrors_upright() {
        let mut img = image::RgbaImage::new(3, 2);
        img.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        let dyn_img = image::DynamicImage::ImageRgba8(img);
        let rotated = apply_exif_orientation(dyn_img.clone(), 6).to_rgba8();
        assert_eq!(rotated.dimensions(), (2, 3));
        assert_eq!(rotated.get_pixel(1, 0), &image::Rgba([255, 0, 0, 255]));
        let mirrored = apply_exif_orientation(dyn_img, 2).to_rgba8();
        assert_eq!(mirrored.dimensions(), (3, 2));
        assert_eq!(mirrored.get_pixel(2, 0), &image::Rgba([255, 0, 0, 255]));
    }
}

/// Extract rich link/media card metadata (`link_url`, `link_title`, `link_desc`, `link_thumb`, `link_src`)
/// from a Zalo `chat.recommended` (`recommened.link`) or rich-object `content`.
fn extract_link_info(
    v: &Value,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') && trimmed.ends_with('}') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    return extract_link_info(&parsed);
                }
            }
            (None, None, None, None, None)
        }
        Value::Object(o) => {
            // href là chính, nhưng nhiều payload ảnh/video chỉ có normalUrl/hdUrl/oriUrl/url/videoUrl
            // hoặc mỗi thumb (#118) — fallback theo thứ tự để không mất URL.
            let href = [
                "href", "normalUrl", "hdUrl", "oriUrl", "url", "videoUrl", "playUrl", "thumb",
                "hd",
            ]
            .iter()
            .filter_map(|k| o.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .find(|h| {
                !h.is_empty() && (h.starts_with("http://") || h.starts_with("https://"))
            })
            .map(str::to_string);
            let Some(url) = href else {
                return (None, None, None, None, None);
            };
            let thumb = o
                .get("thumb")
                .or_else(|| o.get("hd"))
                .or_else(|| o.get("thumbUrl"))
                .or_else(|| o.get("video_thumb"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| {
                    !t.is_empty() && (t.starts_with("http://") || t.starts_with("https://"))
                })
                .map(str::to_string);
            let mut title = o
                .get("fileName")
                .or_else(|| o.get("name"))
                .or_else(|| o.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            let desc = o
                .get("description")
                .or_else(|| o.get("caption"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(str::to_string);
            let mut src = None;
            let mut file_ext: Option<String> = o
                .get("fileExt")
                .and_then(Value::as_str)
                .map(|s| s.trim().trim_start_matches('.').to_string())
                .filter(|s| !s.is_empty());
            let mut has_file_params =
                o.get("fileName").is_some() || url.to_ascii_lowercase().contains("/renewmedia");
            let mut has_duration = o.get("duration").is_some();

            let mut is_video = o.get("videoUrl").is_some()
                || o.get("video_width").is_some()
                || o.get("video_height").is_some()
                || url.to_ascii_lowercase().contains("video-")
                || url.to_ascii_lowercase().contains(".dlmd.me")
                || url.to_ascii_lowercase().contains("/video/")
                || file_ext.as_deref().is_some_and(is_video_file_extension);

            if let Some(params_str) = o.get("params").and_then(Value::as_str) {
                if let Ok(p_json) = serde_json::from_str::<Value>(params_str.trim()) {
                    if title.is_none() {
                        title = p_json
                            .get("fileName")
                            .or_else(|| p_json.get("mediaTitle"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                    }
                    if file_ext.is_none() {
                        file_ext = p_json
                            .get("fileExt")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().trim_start_matches('.').to_string())
                            .filter(|s| !s.is_empty());
                    }
                    if p_json.get("video_width").is_some() || p_json.get("video_height").is_some() {
                        is_video = true;
                    }
                    has_duration |= p_json.get("duration").is_some();
                    if p_json.get("fileExt").is_some()
                        || p_json.get("fileSize").is_some()
                        || p_json.get("checksum").is_some()
                    {
                        has_file_params = true;
                    }
                    src = p_json
                        .get("src")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
            let title_ext = title
                .as_deref()
                .filter(|name| !name.starts_with("http://") && !name.starts_with("https://"))
                .and_then(|name| name.rsplit_once('.'))
                .filter(|(base, ext)| {
                    !base.is_empty() && !ext.is_empty() && !ext.chars().any(char::is_whitespace)
                })
                .map(|(_, ext)| ext);
            let has_file_extension = file_ext.is_some() || title_ext.is_some();
            is_video |= file_ext.as_deref().is_some_and(is_video_file_extension)
                || title_ext.is_some_and(is_video_file_extension);
            is_video |= has_duration && !has_file_extension;
            if title.is_none() && file_ext.is_some() {
                title = Some(resolve_attachment_file_name(None, "", &url));
            }
            if let (Some(ref mut t), Some(ref ext)) = (&mut title, &file_ext) {
                let suffix = format!(".{ext}");
                if !t
                    .to_ascii_lowercase()
                    .ends_with(&suffix.to_ascii_lowercase())
                    && !t.starts_with("http://")
                    && !t.starts_with("https://")
                {
                    t.push_str(&suffix);
                }
            }
            if is_video {
                src = Some("Video Zalo".to_string());
                if file_ext.is_none() {
                    file_ext = Some("mp4".to_string());
                }
                if title.is_none()
                    || title
                        .as_deref()
                        .is_some_and(|t| t.len() > 20 && !t.contains(' ') && !t.contains('.'))
                {
                    title = Some("Video".to_string());
                }
            } else if src.is_none() && has_file_params {
                src = Some("Tập tin Zalo".to_string());
            }
            if src.is_none() && is_zalo_photo_cdn_url(&url) {
                src = Some("Hình ảnh Zalo".to_string());
            }
            if src.is_none() {
                src = url
                    .split("://")
                    .nth(1)
                    .and_then(|rest| rest.split('/').next())
                    .filter(|h| !h.is_empty())
                    .map(str::to_string);
            }
            (Some(url), title, desc, thumb, src)
        }
        _ => (None, None, None, None, None),
    }
}

fn parse_embedded_json(v: &Value) -> Option<Value> {
    match v {
        Value::Object(_) | Value::Array(_) => Some(v.clone()),
        Value::String(s) => {
            let t = s.trim();
            if (t.starts_with('{') && t.ends_with('}'))
                || (t.starts_with('[') && t.ends_with(']'))
            {
                serde_json::from_str::<Value>(t).ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

fn pick_nonempty_str(o: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|k| o.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty() && *s != "sendBubbleMessage")
        .map(str::to_string)
}

fn pick_http_url(o: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|k| o.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(str::to_string)
}

fn pick_action_url(o: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|k| o.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| {
            s.starts_with("http://") || s.starts_with("https://") || s.starts_with("zalo://")
        })
        .map(str::to_string)
}

fn extract_oa_card_items(arr: &[Value]) -> Vec<OaCardItem> {
    let mut out = Vec::new();
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let item_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let is_header = item_type.starts_with("l.a.header.")
            || obj
                .get("header")
                .or_else(|| obj.get("isHeader"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let title = pick_nonempty_str(obj, &["title", "name", "text"]).unwrap_or_default();
        let description = pick_nonempty_str(
            obj,
            &["description", "desc", "subTitle", "subtitle", "caption"],
        )
        .unwrap_or_default();
        let thumb = pick_http_url(
            obj,
            &["thumb", "thumbUrl", "image", "cover", "photo", "icon"],
        );
        let mut url = pick_action_url(obj, &["href", "url", "link"]);
        if url.is_none() {
            if let Some(p) = obj.get("params").and_then(parse_embedded_json) {
                if let Some(po) = p.as_object() {
                    url = pick_action_url(po, &["href", "url", "link"]);
                }
            }
        }
        if !title.is_empty() || thumb.is_some() {
            out.push(OaCardItem {
                is_header,
                title,
                description,
                thumb,
                url,
            });
        }
    }
    out
}

fn extract_oa_buttons_from_array(arr: &[Value], out: &mut Vec<OaCardButton>) {
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(label) = pick_nonempty_str(obj, &["title", "name", "label", "text"]) else {
            continue;
        };
        let action = pick_nonempty_str(obj, &["action", "actionId", "type"]);
        let mut url = pick_action_url(obj, &["href", "url", "link"]);
        if url.is_none() {
            if let Some(data_val) = obj.get("data").and_then(parse_embedded_json) {
                if let Some(data_obj) = data_val.as_object() {
                    url = pick_action_url(data_obj, &["href", "url", "link"]);
                }
            }
        }
        if url.is_none() {
            if let Some(p_val) = obj.get("params").and_then(parse_embedded_json) {
                if let Some(p_obj) = p_val.as_object() {
                    url = pick_action_url(p_obj, &["href", "url", "link"]);
                }
            }
        }
        if !out.iter().any(|b| b.label == label && b.url == url) {
            out.push(OaCardButton { label, url, action });
        }
    }
}

fn collect_oa_buttons(v: &Value, out: &mut Vec<OaCardButton>) {
    let Some(obj) = v.as_object() else {
        return;
    };
    for key in ["actions", "buttons"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            extract_oa_buttons_from_array(arr, out);
        }
    }
    for nested_key in ["customMsg", "data"] {
        if let Some(nested) = obj.get(nested_key).and_then(parse_embedded_json) {
            collect_oa_buttons(&nested, out);
        }
    }
}

fn collect_oa_nested_items(v: &Value) -> Vec<OaCardItem> {
    let Some(obj) = v.as_object() else {
        return Vec::new();
    };
    for key in ["elements", "list", "items", "articles"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            let parsed = extract_oa_card_items(arr);
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }
    if let Some(custom) = obj.get("customMsg").and_then(parse_embedded_json) {
        let parsed = collect_oa_nested_items(&custom);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    Vec::new()
}

fn extract_custom_msg_text(v: &Value) -> Option<String> {
    let obj = v.as_object()?;
    let custom = obj.get("customMsg").and_then(parse_embedded_json)?;
    let custom_obj = custom.as_object()?;
    if let Some(msg) = custom_obj.get("msg").and_then(Value::as_object) {
        if let Some(txt) = pick_nonempty_str(msg, &["vi", "en"]) {
            return Some(txt);
        }
    }
    pick_nonempty_str(custom_obj, &["msg", "description", "title", "text"])
}

fn build_oa_list_card(arr: &[Value]) -> Option<OaRichCard> {
    let parsed = extract_oa_card_items(arr);
    if parsed.is_empty() {
        return None;
    }
    let header_idx = parsed.iter().position(|it| it.is_header);
    let mut card = OaRichCard {
        card_type: "oa_list".to_string(),
        ..Default::default()
    };
    if let Some(idx) = header_idx {
        let header = &parsed[idx];
        card.banner_thumb = header.thumb.clone();
        if !header.title.is_empty() {
            card.title = Some(header.title.clone());
        }
        if !header.description.is_empty() {
            card.description = Some(header.description.clone());
        }
        card.url = header.url.clone();
        card.items = parsed
            .into_iter()
            .enumerate()
            .filter_map(|(i, it)| (i != idx).then_some(it))
            .collect();
    } else {
        card.items = parsed;
    }
    (!card.is_empty()).then_some(card)
}

fn decode_zinstant_data_payload(raw: &Value) -> Option<Value> {
    use base64::Engine;
    use std::io::Read;
    let parsed = parse_embedded_json(raw)?;
    let encoded = match &parsed {
        Value::Object(m) => {
            if m.contains_key("item") || m.contains_key("pcItem") || m.contains_key("post") {
                return Some(parsed);
            }
            m.get("data").and_then(Value::as_str)?
        }
        Value::String(s) => s.as_str(),
        _ => return None,
    };
    let clean = encoded.trim().trim_end_matches('=');
    if clean.is_empty() {
        return None;
    }
    let raw_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(clean)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(clean))
        .ok()?;
    const MAX_ZINSTANT_JSON: u64 = 256 * 1024;
    let mut out = Vec::new();
    if flate2::read::ZlibDecoder::new(&raw_bytes[..])
        .take(MAX_ZINSTANT_JSON)
        .read_to_end(&mut out)
        .is_ok()
        && !out.is_empty()
    {
        if let Ok(v) = serde_json::from_slice::<Value>(&out) {
            return Some(v);
        }
    }
    if raw_bytes.first().is_some_and(|b| *b == b'{' || *b == b'[') {
        if let Ok(v) = serde_json::from_slice::<Value>(&raw_bytes) {
            return Some(v);
        }
    }
    None
}

/// True when `url` is an HTTPS URL hosted directly on Zalo's `zadn.vn` CDN.
pub fn is_allowed_zinstant_url(url: &str) -> bool {
    let trimmed = url.trim();
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return false;
    };
    if rest.chars().any(char::is_whitespace) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = authority.split(':').next().unwrap_or("").to_ascii_lowercase();
    host == "zadn.vn" || host.ends_with(".zadn.vn")
}

/// Extract structured OA / MiniApp / ZInstant / ECard rich card metadata from a Zalo wire payload.
pub fn extract_oa_rich_card(msg_type: &str, raw_content_val: Option<&Value>) -> Option<OaRichCard> {
    let raw = raw_content_val?;
    let parsed = parse_embedded_json(raw)?;

    if let Some(arr) = parsed.as_array() {
        return build_oa_list_card(arr);
    }

    let obj = parsed.as_object()?;
    let action_str = obj
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    if action_str.starts_with("recommened.misscall")
        || action_str.starts_with("recommened.calling")
        || action_str.starts_with("recommened.receivecall")
        || action_str.starts_with("recommened.calltime")
        || action_str == "recommened.user"
        || action_str == "recommened.contact"
        || action_str == "recommened.stickerset"
    {
        return None;
    }

    let params_val = obj.get("params").and_then(parse_embedded_json);
    let params_obj_pre = params_val.as_ref().and_then(Value::as_object);
    let zinstant_data_val = obj
        .get("zinstant_data")
        .or_else(|| params_obj_pre.and_then(|p| p.get("zinstant_data")))
        .and_then(decode_zinstant_data_payload);
    let zinstant_val = obj
        .get("zinstant_msg")
        .and_then(parse_embedded_json)
        .or_else(|| {
            params_obj_pre
                .and_then(|p| p.get("zinstant_msg"))
                .and_then(parse_embedded_json)
        });
    let meta_val = zinstant_val
        .as_ref()
        .or(zinstant_data_val.as_ref())
        .or(params_val.as_ref());

    if msg_type == "chat.ecard" {
        let ecard_type = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if ecard_type == "7" || ecard_type == "client.onboarding" {
            return None;
        }
        let mut buttons = Vec::new();
        collect_oa_buttons(&parsed, &mut buttons);
        if let Some(p) = &params_val {
            collect_oa_buttons(p, &mut buttons);
        }
        let banner_thumb = pick_http_url(obj, &["href", "thumb", "image", "banner", "cover"]);
        let title = pick_nonempty_str(obj, &["title"]);
        let description = pick_nonempty_str(obj, &["description"]).or_else(|| {
            params_val
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|p| pick_nonempty_str(p, &["previewTxt"]))
        });
        let card = OaRichCard {
            card_type: "ecard".to_string(),
            banner_thumb,
            title,
            description,
            url: None,
            source_label: None,
            items: Vec::new(),
            buttons,
            zinstant_html_url: None,
        };
        return (!card.is_empty()).then_some(card);
    }

    let is_webcontent = matches!(msg_type, "chat.webcontent" | "chat.webcontent.v2");
    let is_oa_action_type = msg_type == "chat.list.action"
        || action_str.contains("miniapp")
        || action_str.starts_with("oa.")
        || action_str.contains("zinstant");

    let mut buttons = Vec::new();
    collect_oa_buttons(&parsed, &mut buttons);
    if let Some(p) = &params_val {
        collect_oa_buttons(p, &mut buttons);
    }
    if let Some(z) = &zinstant_val {
        collect_oa_buttons(z, &mut buttons);
    }
    if let Some(zd) = &zinstant_data_val {
        collect_oa_buttons(zd, &mut buttons);
    }

    let mut items = collect_oa_nested_items(&parsed);
    if items.is_empty() {
        if let Some(m) = meta_val {
            items = collect_oa_nested_items(m);
        }
    }

    let zdata_obj = zinstant_data_val.as_ref().and_then(Value::as_object);
    let params_obj = params_obj_pre;
    let item_obj = params_obj
        .and_then(|p| p.get("item"))
        .or_else(|| zdata_obj.and_then(|z| z.get("item")))
        .and_then(Value::as_object);
    let pc_item_obj = params_obj
        .and_then(|p| p.get("pcItem"))
        .or_else(|| zdata_obj.and_then(|z| z.get("pcItem")))
        .and_then(Value::as_object);
    let zinstant_html_url = pc_item_obj
        .and_then(|m| pick_http_url(m, &["data_url"]))
        .filter(|u| is_allowed_zinstant_url(u))
        .or_else(|| {
            item_obj
                .and_then(|m| pick_http_url(m, &["data_url"]))
                .filter(|u| u.contains("data=html") && is_allowed_zinstant_url(u))
        });
    let bundle_val = item_obj
        .and_then(|m| m.get("bundle_data"))
        .and_then(parse_embedded_json)
        .or_else(|| {
            pc_item_obj
                .and_then(|m| m.get("bundle_data"))
                .and_then(parse_embedded_json)
        });
    let post_obj = bundle_val
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|b| b.get("post"))
        .and_then(Value::as_object);

    if items.is_empty() {
        if let Some(arr) = bundle_val
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|b| b.get("items"))
            .and_then(Value::as_array)
        {
            items = extract_oa_card_items(arr);
        }
    }

    let has_http_href = pick_http_url(obj, &["href", "normalUrl", "hdUrl", "oriUrl", "url"]).is_some();
    let banner_thumb = pick_http_url(
        obj,
        &["thumb", "thumbUrl", "image", "banner", "cover", "icon"],
    )
    .or_else(|| {
        post_obj.and_then(|p| pick_http_url(p, &["thumbnail", "thumb", "image", "banner", "cover"]))
    })
    .or_else(|| {
        meta_val
            .and_then(Value::as_object)
            .and_then(|m| pick_http_url(m, &["thumb", "thumbUrl", "image", "banner", "cover"]))
    });
    let title = pick_nonempty_str(obj, &["title", "name"])
        .or_else(|| post_obj.and_then(|p| pick_nonempty_str(p, &["title", "name"])))
        .or_else(|| {
            meta_val
                .and_then(Value::as_object)
                .and_then(|m| pick_nonempty_str(m, &["title", "name"]))
        });
    let description = pick_nonempty_str(obj, &["description", "caption", "subTitle"])
        .or_else(|| post_obj.and_then(|p| pick_nonempty_str(p, &["description", "desc", "caption"])))
        .or_else(|| meta_val.and_then(extract_custom_msg_text))
        .or_else(|| {
            meta_val
                .and_then(Value::as_object)
                .and_then(|m| pick_nonempty_str(m, &["description", "previewTxt"]))
        });
    let url = pick_action_url(obj, &["href", "url", "link"])
        .or_else(|| post_obj.and_then(|p| pick_action_url(p, &["url", "href", "link"])))
        .or_else(|| {
            meta_val
                .and_then(Value::as_object)
                .and_then(|m| pick_action_url(m, &["href", "url", "link"]))
        });
    let source_label = pick_nonempty_str(obj, &["src", "appName", "oaName"]).or_else(|| {
        meta_val
            .and_then(Value::as_object)
            .and_then(|m| pick_nonempty_str(m, &["src", "source", "appName", "oaName"]))
    });

    let is_banner_only_notice = !has_http_href
        && banner_thumb.is_some()
        && (title.is_some() || description.is_some())
        && obj.get("catId").is_none()
        && obj.get("stickerId").is_none()
        && obj.get("fileName").is_none();

    if !is_webcontent
        && !is_oa_action_type
        && items.is_empty()
        && buttons.is_empty()
        && zinstant_html_url.is_none()
        && !is_banner_only_notice
    {
        return None;
    }

    let is_miniapp = action_str.contains("miniapp")
        || url.as_deref().is_some_and(|u| u.starts_with("zalo://") || u.contains("mini.zalo.me"))
        || meta_val
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key("appId") || m.contains_key("miniAppId"));

    let card_type = if !items.is_empty() && msg_type == "chat.list.action" {
        "oa_list"
    } else if is_miniapp {
        "miniapp"
    } else if is_webcontent {
        "webcontent"
    } else if !items.is_empty() {
        "oa_list"
    } else {
        "banner"
    };

    let mut card = OaRichCard {
        card_type: card_type.to_string(),
        banner_thumb,
        title,
        description,
        url,
        source_label,
        items,
        buttons,
        zinstant_html_url,
    };
    if let (Some(t), Some(d)) = (card.title.as_deref(), card.description.as_deref()) {
        if t.trim() == d.trim() {
            card.description = None;
        }
    }
    (!card.is_empty()).then_some(card)
}

fn decode_basic_html_entities(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

fn strip_html_tags_and_normalize(raw: &str) -> String {
    let mut text_only = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => text_only.push(ch),
            _ => {}
        }
    }
    let decoded = decode_basic_html_entities(&text_only);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_html_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let mut offset = 0usize;
    while let Some(pos) = tag[offset..].find(attr) {
        let abs = offset + pos;
        let boundary_ok = abs == 0
            || tag.as_bytes()[abs - 1].is_ascii_whitespace()
            || tag.as_bytes()[abs - 1] == b'<';
        let after = abs + attr.len();
        if boundary_ok && tag[after..].starts_with('=') {
            let val_part = &tag[after + 1..];
            let mut chars = val_part.char_indices();
            if let Some((_, quote @ ('"' | '\''))) = chars.next() {
                if let Some(end) = val_part[1..].find(quote) {
                    return Some(&val_part[1..1 + end]);
                }
            }
        }
        offset = after;
    }
    None
}

fn resolve_zinstant_click_url(raw: &str) -> Option<String> {
    let decoded = decode_basic_html_entities(raw.trim());
    let t = decoded.trim();
    if t.starts_with("http://") || t.starts_with("https://") || t.starts_with("zalo://") {
        return Some(t.to_string());
    }
    if t.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(t) {
            return pick_action_url(&obj, &["url", "href", "link"]);
        }
    }
    None
}

fn parse_zinstant_attr_theme_urls(html: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let Some(start_tag) = html.find("<zinstant-attr-theme>") else {
        return map;
    };
    let json_start = start_tag + "<zinstant-attr-theme>".len();
    let Some(rel_end) = html[json_start..].find("</zinstant-attr-theme>") else {
        return map;
    };
    let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(&html[json_start..json_start + rel_end]) else {
        return map;
    };
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        for (class_name, attrs_val) in obj {
            let Some(attrs) = attrs_val.as_object() else {
                continue;
            };
            let url = attrs
                .get("data-click-data")
                .or_else(|| attrs.get("data-href"))
                .and_then(Value::as_str)
                .and_then(resolve_zinstant_click_url);
            if let Some(u) = url {
                let base_class = class_name.split("--").next().unwrap_or(class_name);
                map.entry(base_class.to_string()).or_insert(u);
            }
        }
    }
    map
}

fn find_first_class_url(
    tag: &str,
    url_map: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let classes = extract_html_attr(tag, "class")?;
    for tok in classes.split_whitespace().rev() {
        if let Some(url) = url_map.get(tok) {
            return Some(url.clone());
        }
    }
    None
}

fn extract_zinstant_banner_url(html: &str) -> Option<String> {
    if let Some(img_pos) = html.find("id=\"img_banner\"").or_else(|| html.find("id='img_banner'")) {
        let tag_start = html[..img_pos].rfind('<').unwrap_or(img_pos);
        if let Some(tag_end_rel) = html[tag_start..].find('>') {
            let img_tag = &html[tag_start..tag_start + tag_end_rel + 1];
            if let Some(src) = extract_html_attr(img_tag, "src").map(str::trim) {
                if src.starts_with("https://") || src.starts_with("http://") {
                    return Some(src.to_string());
                }
            }
            if let Some(classes) = extract_html_attr(img_tag, "class") {
                if let (Some(st_s), Some(st_e)) = (html.find("<style>"), html.find("</style>")) {
                    let style = &html[st_s..st_e];
                    for cls in classes.split_whitespace().rev() {
                        let selector = format!(".{cls} ");
                        let selector_brace = format!(".{cls}{{");
                        if let Some(rule_pos) = style.find(&selector).or_else(|| style.find(&selector_brace)) {
                            let rule_end = style[rule_pos..].find('}').map_or(style.len(), |r| rule_pos + r);
                            let rule = &style[rule_pos..rule_end];
                            if let Some(url_idx) = rule.find("url(") {
                                let after = &rule[url_idx + 4..];
                                if let Some(close_idx) = after.find(')') {
                                    let candidate = after[..close_idx].trim().trim_matches(|c| c == '"' || c == '\'');
                                    if candidate.starts_with("https://") || candidate.starts_with("http://") {
                                        return Some(candidate.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut search_from = 0usize;
    while let Some(link_rel) = html[search_from..].find("<link") {
        let tag_start = search_from + link_rel;
        let Some(tag_end_rel) = html[tag_start..].find('>') else {
            break;
        };
        let tag = &html[tag_start..tag_start + tag_end_rel + 1];
        search_from = tag_start + tag_end_rel + 1;
        let is_preload = extract_html_attr(tag, "rel") == Some("preload");
        let is_img = extract_html_attr(tag, "type").is_some_and(|t| t.starts_with("image/"));
        if is_preload && is_img {
            if let Some(href) = extract_html_attr(tag, "href").map(str::trim) {
                if (href.starts_with("https://") || href.starts_with("http://"))
                    && !href.contains("zds_ic_")
                    && !href.contains("/icon_")
                {
                    return Some(href.to_string());
                }
            }
        }
    }
    None
}

fn extract_tag_inner_by_id(html: &str, id_attr: &str, close_tag: &str) -> Option<String> {
    let needle_d = format!("id=\"{id_attr}\"");
    let needle_s = format!("id='{id_attr}'");
    let pos = html.find(&needle_d).or_else(|| html.find(&needle_s))?;
    let open_end = html[pos..].find('>')? + pos + 1;
    let close_rel = html[open_end..].find(close_tag)?;
    let cleaned = strip_html_tags_and_normalize(&html[open_end..open_end + close_rel]);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn collect_p_paragraphs(slice: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(p_rel) = slice[pos..].find("<p") {
        let p_start = pos + p_rel;
        let next_ch = slice.as_bytes().get(p_start + 2).copied();
        if !matches!(next_ch, Some(b' ' | b'>' | b'\t' | b'\r' | b'\n')) {
            pos = p_start + 2;
            continue;
        }
        let Some(open_end_rel) = slice[p_start..].find('>') else {
            break;
        };
        let inner_start = p_start + open_end_rel + 1;
        let Some(close_rel) = slice[inner_start..].find("</p>") else {
            break;
        };
        let cleaned = strip_html_tags_and_normalize(&slice[inner_start..inner_start + close_rel]);
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
        pos = inner_start + close_rel + 4;
    }
    out
}

/// Parse a Zalo ZInstant PC HTML document (`pcItem.data_url`) into an enriched [`OaRichCard`].
pub fn parse_zinstant_html(html: &str, base: &OaRichCard) -> Option<OaRichCard> {
    if html.trim().is_empty() {
        return None;
    }
    let url_map = parse_zinstant_attr_theme_urls(html);
    let banner_thumb = extract_zinstant_banner_url(html);
    let title = extract_tag_inner_by_id(html, "title", "</p>")
        .or_else(|| extract_tag_inner_by_id(html, "title", "</div>"))
        .or_else(|| extract_tag_inner_by_id(html, "title", "</span>"))
        .or_else(|| extract_tag_inner_by_id(html, "title", "</h1>"))
        .or_else(|| extract_tag_inner_by_id(html, "title", "</h2>"))
        .or_else(|| extract_tag_inner_by_id(html, "title", "</h3>"));

    let primary_url = html
        .find("id=\"content\"")
        .or_else(|| html.find("id='content'"))
        .and_then(|pos| {
            let start = html[..pos].rfind('<')?;
            let end = html[start..].find('>')? + start + 1;
            find_first_class_url(&html[start..end], &url_map)
        });

    let messages_desc = html
        .find("id=\"messages\"")
        .or_else(|| html.find("id='messages'"))
        .map(|pos| {
            let tail = &html[pos..];
            let end_rel = tail
                .find("id=\"messages_wmen\"")
                .or_else(|| tail.find("id=\"buttons\""))
                .or_else(|| tail.find("id=\"ReactionContainer\""))
                .unwrap_or(tail.len());
            collect_p_paragraphs(&tail[..end_rel]).join("\n")
        })
        .filter(|s| !s.is_empty());

    let mut buttons = Vec::new();
    if let Some(btn_pos) = html.find("id=\"buttons\"").or_else(|| html.find("id='buttons'")) {
        let tail = &html[btn_pos..];
        let end_rel = tail
            .find("id=\"buttons_wmen\"")
            .or_else(|| tail.find("id=\"ReactionContainer\""))
            .unwrap_or(tail.len());
        let btn_slice = &tail[..end_rel];
        let mut search = 0usize;
        while let Some(b_rel) = btn_slice[search..].find("id=\"button_") {
            let attr_pos = search + b_rel;
            let tag_start = btn_slice[..attr_pos].rfind('<').unwrap_or(attr_pos);
            let Some(tag_end_rel) = btn_slice[tag_start..].find('>') else {
                break;
            };
            let btn_tag = &btn_slice[tag_start..tag_start + tag_end_rel + 1];
            let block_start = tag_start + tag_end_rel + 1;
            let next_btn = btn_slice[block_start..]
                .find("id=\"button_")
                .map_or(btn_slice.len(), |n| block_start + n);
            let block = &btn_slice[block_start..next_btn];
            let label = collect_p_paragraphs(block).into_iter().next().unwrap_or_default();
            let btn_url = find_first_class_url(btn_tag, &url_map);
            if !label.is_empty() && !buttons.iter().any(|b: &OaCardButton| b.label == label && b.url == btn_url) {
                buttons.push(OaCardButton {
                    label,
                    url: btn_url,
                    action: None,
                });
            }
            search = next_btn;
        }
    }

    let mut updated = base.clone();
    if banner_thumb.is_some() {
        updated.banner_thumb = banner_thumb;
    }
    if title.is_some() {
        updated.title = title;
    }
    if let Some(desc) = messages_desc {
        updated.description = Some(desc);
    }
    if let Some(u) = primary_url {
        updated.url = Some(u);
    }
    if !buttons.is_empty() {
        if updated.url.is_none() {
            updated.url = buttons.first().and_then(|b| b.url.clone());
        }
        updated.buttons = buttons;
    }
    if let (Some(t), Some(d)) = (updated.title.as_deref(), updated.description.as_deref()) {
        if t.trim() == d.trim() {
            updated.description = None;
        }
    }
    (updated.richness() > base.richness() || updated.description != base.description)
        .then_some(updated)
}

pub(crate) fn parse_chat_message(it: &Value) -> Option<ChatMessage> {
    parse_chat_message_for_account(it, None)
}

pub(crate) fn parse_chat_message_for_account(
    it: &Value,
    self_uin: Option<&str>,
) -> Option<ChatMessage> {
    let msg_type = normalize_msg_type(it);

    let raw_content_val = it
        .get("content")
        .or_else(|| {
            it.get("message")
                .and_then(|m| m.get("content"))
                .or_else(|| it.get("message"))
        })
        .or_else(|| it.get("msg"));

    let mut sticker_meta = raw_content_val.and_then(extract_sticker_info);
    if sticker_meta.is_none()
        && (msg_type == "chat.sticker" || msg_type == "sticker" || msg_type == "5")
    {
        sticker_meta = extract_sticker_info(it);
    }
    let contact_action = raw_content_val
        .and_then(|v| v.get("action"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_contact_action = matches!(
        contact_action.as_str(),
        "recommened.user" | "recommened.vip" | "recommended.user" | "recommended.vip"
    );
    let is_contact_type = matches!(msg_type.as_str(), "chat.contact" | "contact" | "6");
    let contact_uid = if is_contact_action || is_contact_type {
        extract_contact_uid(raw_content_val)
    } else {
        None
    };
    let is_contact_msg = is_contact_action
        || (is_contact_type && contact_uid.is_some() && !contact_action.contains("call"));
    let is_location_type = crate::location::is_location_msg_type(&msg_type);
    let (mut link_url, mut link_title, mut link_desc, mut link_thumb, mut link_src) =
        if is_location_type {
            (None, None, None, None, None)
        } else {
            raw_content_val
                .map(extract_link_info)
                .unwrap_or((None, None, None, None, None))
        };

    /// GIF messages (`chat.gif`, numeric `7`/`23`): the media URLs and size
    /// come from `extract_gif_info`, never the photo/link classification.
    let is_gif_msg = matches!(msg_type.as_str(), "chat.gif" | "gif" | "7" | "23");
    let mut gif_media_size: Option<[u32; 2]> = None;
    if is_gif_msg {
        sticker_meta = None;
        if let Some((gif_url, gif_thumb, gif_size)) =
            raw_content_val.and_then(extract_gif_info)
        {
            link_url = gif_url;
            link_thumb = gif_thumb;
            gif_media_size = gif_size;
        }
        link_title = None;
        link_desc = None;
        link_src = None;
    }

    let mut content = raw_content_val
        .and_then(extract_content_text)
        .unwrap_or_default();
    if is_gif_msg {
        content = "[GIF]".to_string();
    }

    // Voice & Video ưu tiên trước file: params voice/video có fileSize khiến extract_link_info
    // gán nhầm "Tập tin Zalo" (tin thoại/video hiện thành [Tập tin] token).
    let is_voice_msg = matches!(msg_type.as_str(), "chat.voice" | "voice" | "3");
    if is_voice_msg {
        link_src = Some("Thoại Zalo".to_string());
    }
    let is_video_msg = !is_voice_msg
        && !is_contact_msg
        && !is_gif_msg
        && !is_location_type
        && (matches!(
            msg_type.as_str(),
            "chat.video" | "video" | "18" | "chat.video.msg"
        ) || link_src.as_deref() == Some("Video Zalo")
            || raw_content_val.and_then(|v| v.get("videoUrl")).is_some()
            || link_url.as_deref().is_some_and(|u| {
                let l = u.to_ascii_lowercase();
                l.ends_with(".mp4")
                    || l.ends_with(".mov")
                    || l.ends_with(".webm")
                    || l.contains("/video/")
                    || l.contains("videomedia")
                    || l.contains("video-")
                    || l.contains("video.")
                    || l.contains(".dlmd.me")
            }));
    if is_video_msg {
        link_src = Some("Video Zalo".to_string());
    }
    let is_undo_type = matches!(msg_type.as_str(), "chat.undo" | "undo" | "31");
    let wire_location =
        if !is_voice_msg && !is_gif_msg && !is_video_msg && !is_undo_type && sticker_meta.is_none() {
            crate::location::extract_location_from_wire(raw_content_val, it, &msg_type)
        } else {
            None
        };
    let is_explicit_non_location_card = matches!(
        msg_type.as_str(),
        "chat.list.action"
            | "chat.webcontent"
            | "chat.webcontent.v2"
            | "chat.ecard"
            | "chat.photo"
            | "photo"
            | "2"
            | "11"
            | "chat.file"
            | "file"
            | "19"
            | "share.file"
    );
    let is_location_msg = !is_voice_msg
        && !is_video_msg
        && !is_undo_type
        && sticker_meta.is_none()
        && (is_location_type || (wire_location.is_some() && !is_explicit_non_location_card));
    if is_location_msg {
        link_url = None;
        link_title = None;
        link_desc = None;
        link_thumb = None;
        link_src = None;
    }
    let oa_card = if !is_voice_msg
        && !is_video_msg
        && !is_contact_msg
        && !is_undo_type
        && !is_location_msg
        && sticker_meta.is_none()
    {
        extract_oa_rich_card(&msg_type, raw_content_val)
    } else {
        None
    };
    let is_link_card_msg = !is_voice_msg
        && !is_video_msg
        && !is_contact_msg
        && !is_location_msg
        && oa_card.is_none()
        && (matches!(
            msg_type.as_str(),
            "chat.link" | "link" | "6" | "share.link" | "chat.recommended"
        ) || (link_url.is_some()
            && (link_title.is_some() || link_desc.is_some())
            && link_src.as_deref() != Some("Hình ảnh Zalo")
            && link_src.as_deref() != Some("Tập tin Zalo")
            && link_src.as_deref() != Some("Video Zalo")
            && !matches!(
                msg_type.as_str(),
                "chat.photo" | "photo" | "2" | "11" | "chat.file" | "file" | "19" | "share.file"
            )));

    let is_photo_msg = !is_video_msg
        && !is_contact_msg
        && !is_location_msg
        && !is_link_card_msg
        && oa_card.is_none()
        && (matches!(msg_type.as_str(), "chat.photo" | "photo" | "2" | "11")
            || link_src.as_deref() == Some("Hình ảnh Zalo")
            || link_url.as_deref().is_some_and(is_zalo_photo_cdn_url)
            || link_thumb.as_deref().is_some_and(is_zalo_photo_cdn_url));
    let is_explicit_photo_type = matches!(msg_type.as_str(), "chat.photo" | "photo" | "2" | "11");
    let is_file_msg = !is_voice_msg
        && !is_video_msg
        && !is_contact_msg
        && !is_location_msg
        && !is_explicit_photo_type
        && oa_card.is_none()
        && (matches!(
            msg_type.as_str(),
            "chat.file" | "file" | "19" | "share.file"
        ) || link_src.as_deref() == Some("Tập tin Zalo")
            || link_url
                .as_deref()
                .is_some_and(|u| u.to_ascii_lowercase().contains("/renewmedia")));

    if is_contact_msg && !content.starts_with("[Danh thiếp]") {
        let name = raw_content_val
            .and_then(|v| v.get("title"))
            .and_then(Value::as_str)
            .or_else(|| {
                raw_content_val
                    .and_then(|v| v.get("description"))
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|t| !t.is_empty());
        if let Some(name) = name {
            content = format!("[Danh thiếp] {name}");
        }
    }

    if is_gif_msg {
        content = "[GIF]".to_string();
    } else if is_video_msg && sticker_meta.is_none() {
        link_src = Some("Video Zalo".to_string());
        if link_thumb.is_none() {
            link_thumb = link_url.clone();
        }
        let is_raw_token_title = link_title.as_deref().is_some_and(|t| {
            t.len() > 20 && !t.contains(' ') && !t.contains('.')
        });
        if link_title.is_none() || is_raw_token_title {
            link_title = Some("Video".to_string());
        }
        let trimmed_c = content.trim();
        let is_raw_token_content = trimmed_c.len() > 20 && !trimmed_c.contains(' ');
        let is_raw_url_content =
            trimmed_c.starts_with("http://") || trimmed_c.starts_with("https://");
        if trimmed_c.is_empty()
            || is_raw_url_content
            || is_raw_token_content
            || trimmed_c.starts_with("[Tập tin]")
        {
            content = "[Video]".to_string();
        }
    } else if is_photo_msg && !is_file_msg && sticker_meta.is_none() {
        link_src = Some("Hình ảnh Zalo".to_string());
        if link_thumb.is_none() {
            link_thumb = link_url.clone();
        }
        let trimmed_c = content.trim();
        let is_raw_url_content =
            trimmed_c.starts_with("http://") || trimmed_c.starts_with("https://");
        let is_hash_image_filename = trimmed_c.len() >= 16
            && !trimmed_c.contains(' ')
            && path_looks_like_image_file(trimmed_c);
        if trimmed_c.is_empty()
            || is_raw_url_content
            || trimmed_c.starts_with("[Tập tin]")
            || is_hash_image_filename
        {
            if let Some(cap) = link_desc.as_deref().map(str::trim).filter(|d| {
                !d.is_empty() && !d.starts_with("http://") && !d.starts_with("https://")
            }) {
                content = format!("[Hình ảnh] {cap}");
            } else {
                content = "[Hình ảnh]".to_string();
            }
        }
    } else if is_file_msg && sticker_meta.is_none() {
        link_src = Some("Tập tin Zalo".to_string());
        if link_url.is_some() || link_title.is_some() {
            let resolved_name = resolve_attachment_file_name(
                link_title.as_deref(),
                &content,
                link_url.as_deref().unwrap_or_default(),
            );
            if link_title.is_none()
                || link_title
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("renewmedia"))
            {
                link_title = Some(resolved_name.clone());
            }
            let final_title = link_title.as_deref().unwrap_or(&resolved_name);
            let trimmed_c = content.trim();
            if !trimmed_c.starts_with("[Tập tin]") {
                content = format!("[Tập tin] {final_title}");
            }
        }
    }
    if is_undo_type {
        content = "[Tin nhắn đã thu hồi]".to_string();
        sticker_meta = None;
    } else if sticker_meta.is_some() && (content.is_empty() || content.starts_with('{')) {
        content = "[Nhãn dán]".to_string();
    } else if content.is_empty() {
        if let Some(ref card) = oa_card {
            content = card
                .title
                .clone()
                .or_else(|| card.description.clone())
                .or_else(|| {
                    card.items
                        .iter()
                        .find(|it| !it.title.is_empty())
                        .map(|it| it.title.clone())
                })
                .unwrap_or_else(|| "[Tin nhắn OA]".to_string());
        }
    }
    if sticker_meta.is_none() && !is_gif_msg {
        let parse_ami = |s: &str| -> Option<(u64, u64, u32)> {
            let pos = s.find("ami_fat_cat_")?;
            let num_str = s.get(pos + 12..pos + 14)?;
            let idx = num_str.parse::<u64>().ok()?;
            if (1..=15).contains(&idx) {
                Some((999000 + idx, 99901, 7))
            } else {
                None
            }
        };
        if let Some(m) = parse_ami(&content)
            .or_else(|| link_desc.as_deref().and_then(parse_ami))
            .or_else(|| link_title.as_deref().and_then(parse_ami))
            .or_else(|| link_url.as_deref().and_then(parse_ami))
        {
            sticker_meta = Some(m);
            content = "[Nhãn dán]".to_string();
        }
    }

    // Poll events ("X voted in the poll: …") carry an empty href/thumb and no text, and
    // used to fall through to the "[Hình ảnh]" label below.
    let is_poll_event = msg_type == "group.poll";
    if is_poll_event {
        let actor = it.get("dName").and_then(Value::as_str).unwrap_or_default();
        if let Some(notice) = raw_content_val.and_then(|c| poll_notice_text(c, actor)) {
            content = notice;
        }
    }

    if content.is_empty() && is_location_msg {
        content = "[Vị trí]".to_string();
    }
    if content.is_empty() {
        content = match msg_type.as_str() {
            "chat.sticker" | "sticker" | "4" | "5" | "13" => "[Nhãn dán]".to_string(),
            "chat.photo" | "photo" | "2" | "11" => "[Hình ảnh]".to_string(),
            "chat.voice" | "voice" | "3" => "[Tin nhắn thoại]".to_string(),
            "chat.video" | "video" | "18" => "[Video]".to_string(),
            "chat.file" | "file" | "19" => "[Tập tin]".to_string(),
            "chat.location" | "chat.location.new" | "location" | "17" | "24" => {
                "[Vị trí]".to_string()
            }
            "chat.contact" | "contact" | "6" => "[Danh thiếp]".to_string(),
            "chat.undo" | "undo" | "20" | "31" => "[Tin nhắn đã thu hồi]".to_string(),
            "chat.recommended" | "share.file" => "[Chia sẻ]".to_string(),
            _ => {
                let obj = it.get("content").or_else(|| it.get("message"));
                if let Some(o) = obj {
                    if o.get("catId").is_some()
                        || o.get("stickerId").is_some()
                        || o.get("id").is_some()
                    {
                        "[Nhãn dán]".to_string()
                    } else if [o.get("href"), o.get("thumb")]
                        .into_iter()
                        .flatten()
                        .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
                    {
                        "[Hình ảnh]".to_string()
                    } else if o.is_object() {
                        "[Tin nhắn]".to_string()
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                }
            }
        };
    }

    let location = if is_undo_type {
        None
    } else {
        wire_location
            .or_else(|| crate::location::extract_location_from_text(&content))
            .or_else(|| {
                link_url
                    .as_deref()
                    .and_then(crate::location::extract_location_from_text)
            })
    };
    if let Some(ref loc) = location {
        if content.is_empty() || content == "[Vị trí]" {
            content = loc.summary_text();
        }
    }

    let (undo_server_id, undo_client_id) = if is_undo_type {
        let pick_non_zero = |v: &Value, keys: &[&str]| -> Option<String> {
            keys.iter().find_map(|k| wire_identity(v.get(*k)))
        };
        let from_rv = raw_content_val.and_then(|rv| match rv {
            Value::Object(_) => Some((
                pick_non_zero(
                    rv,
                    &["globalMsgId", "msgId", "realMsgId", "undoMsgId", "srcMsgId"],
                ),
                pick_non_zero(rv, &["cliMsgId", "clientId", "client_message_id"]),
            )),
            Value::String(s) if s.trim().starts_with('{') => {
                serde_json::from_str::<Value>(s.trim()).ok().map(|parsed| {
                    (
                        pick_non_zero(
                            &parsed,
                            &["globalMsgId", "msgId", "realMsgId", "undoMsgId", "srcMsgId"],
                        ),
                        pick_non_zero(&parsed, &["cliMsgId", "clientId", "client_message_id"]),
                    )
                })
            }
            _ => None,
        });
        let srv = from_rv
            .as_ref()
            .and_then(|(s, _)| s.clone())
            .or_else(|| pick_non_zero(it, &["globalMsgId", "realMsgId", "undoMsgId", "srcMsgId"]));
        let cli = from_rv
            .and_then(|(_, c)| c)
            .or_else(|| pick_non_zero(it, &["cliMsgId", "clientId", "client_message_id"]));
        (srv, cli)
    } else {
        (None, None)
    };

    // Preserve the persisted canonical ID contract until a schema-aware migration
    // can replace legacy cliMsgId keys without duplicating cached messages.
    let msg_id = if is_undo_type {
        undo_server_id
            .clone()
            .or_else(|| undo_client_id.clone())
            .or_else(|| {
                ["msgId", "cliMsgId", "globalMsgId", "lastMsgId", "id"]
                    .iter()
                    .find_map(|key| wire_identity(it.get(*key)))
            })
            .unwrap_or_default()
    } else {
        ["msgId", "cliMsgId", "globalMsgId", "lastMsgId", "id"]
            .iter()
            .find_map(|key| wire_identity(it.get(*key)))
            .unwrap_or_default()
    };

    if content.is_empty() && msg_id.is_empty() {
        return None;
    }

    let uid_from = it
        .get("uidFrom")
        .or_else(|| it.get("fromUid"))
        .or_else(|| it.get("fromId"))
        .or_else(|| it.get("senderId"))
        .or_else(|| it.get("sender"))
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default();

    let self_uin_clean = self_uin
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0");

    let is_outgoing = uid_from == "0"
        || uid_from.is_empty()
        || self_uin_clean.is_some_and(|me| uid_from == me)
        || it
            .get("isOutgoing")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || it
            .get("is_outgoing")
            .and_then(Value::as_i64)
            .map(|n| n == 1)
            .unwrap_or(false);

    let raw_display_sender = it
        .get("dName")
        .or_else(|| it.get("displayName"))
        .or_else(|| it.get("fromName"))
        .or_else(|| it.get("senderName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty() && !s.starts_with("Hội thoại ") && !s.starts_with("Người dùng ")
        })
        .map(str::to_string);

    let display_sender = if is_outgoing
        && (uid_from == "0" || self_uin_clean.is_some_and(|me| uid_from == me))
    {
        "Tôi".to_owned()
    } else {
        raw_display_sender.unwrap_or_else(|| uid_from.clone())
    };

    let ts = it
        .get("ts")
        .or_else(|| it.get("cliMsgId"))
        .or_else(|| it.get("sendTime"))
        .or_else(|| it.get("serverTime"))
        .or_else(|| it.get("time"))
        .and_then(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.parse::<i64>().ok(),
            _ => None,
        })
        .unwrap_or(0);

    let time = if ts > 0 {
        crate::clock::message_time(ts)
    } else {
        crate::ui::clock()
    };

    let quote_val = it
        .get("quote")
        .and_then(parse_embedded_json)
        .filter(Value::is_object);
    let (reply_to_id, reply_to_sender, reply_to_text) = quote_val
        .as_ref()
        .map(extract_quote_reply_fields)
        .unwrap_or((None, None, None));
    let reply_to_thumb = quote_val
        .as_ref()
        .and_then(extract_quote_thumb_url)
        .map(|(u, _)| u);

    let (reactions, reaction_summaries) = {
        let mut summaries = crate::reactions::parse_reactions(it);
        if summaries.is_empty() {
            if let Some(c) = raw_content_val {
                summaries = crate::reactions::parse_reactions(c);
            }
        }
        let reacts = if !summaries.is_empty() {
            crate::reactions::legacy_emojis(&summaries)
        } else {
            let legacy = extract_reactions(it);
            if legacy.is_empty() {
                if let Some(c) = raw_content_val {
                    extract_reactions(c)
                } else {
                    Vec::new()
                }
            } else {
                legacy
            }
        };
        if summaries.is_empty() && !reacts.is_empty() {
            summaries = reacts
                .iter()
                .map(|e| crate::reactions::ReactionSummary {
                    emoji: e.clone(),
                    count: 1,
                    ..Default::default()
                })
                .collect();
        }
        (reacts, summaries)
    };

    // Voice: giữ params (duration/waveform/m4a) vào history_source để bubble
    // thoại hiển thị duration + waveform + nút chuyển thành chữ.
    let history_source = if is_voice_msg {
        raw_content_val.and_then(|rv| {
            let params_str = rv.get("params").and_then(Value::as_str)?;
            let mut params: Value = serde_json::from_str(params_str.trim()).ok()?;
            if let Some(obj) = params.as_object_mut() {
                // Giữ cả href để bubble biết URL gốc.
                if obj.get("href").is_none() {
                    if let Some(h) = rv.get("href").and_then(Value::as_str) {
                        obj.insert("href".into(), Value::String(h.to_string()));
                    }
                }
            }
            Some(params)
        })
    } else {
        None
    };

    let parsed_client_id = if is_undo_type {
        undo_client_id
            .clone()
            .or_else(|| {
                ["cliMsgId", "clientId", "client_message_id"]
                    .iter()
                    .find_map(|key| wire_identity(it.get(*key)))
            })
            .unwrap_or_default()
    } else {
        ["cliMsgId", "clientId", "client_message_id"]
            .iter()
            .find_map(|key| wire_identity(it.get(*key)))
            .unwrap_or_default()
    };

    let mut wire_ref = crate::message_model::WireMessageRef::from_raw(it);
    if is_undo_type && (undo_server_id.is_some() || undo_client_id.is_some()) {
        wire_ref.server_id = undo_server_id.map(Value::String);
        if let Some(cli) = undo_client_id {
            wire_ref.client_id = Some(Value::String(cli));
        }
    }

    let msg_kind = if is_poll_event {
        crate::message_model::MessageKind::System
    } else if is_gif_msg {
        crate::message_model::MessageKind::Gif
    } else if sticker_meta.is_some() {
        crate::message_model::MessageKind::Sticker
    } else if is_voice_msg {
        crate::message_model::MessageKind::Voice
    } else if is_video_msg {
        crate::message_model::MessageKind::Video
    } else if is_file_msg {
        crate::message_model::MessageKind::File
    } else if is_location_msg {
        crate::message_model::MessageKind::Location
    } else if is_contact_msg {
        crate::message_model::MessageKind::Contact
    } else if msg_type == "chat.list.action"
        || oa_card
            .as_ref()
            .is_some_and(|c| c.card_type == "oa_list")
    {
        crate::message_model::MessageKind::Action
    } else if matches!(
        msg_type.as_str(),
        "chat.webcontent" | "chat.webcontent.v2" | "chat.ecard"
    ) || oa_card.is_some()
    {
        crate::message_model::MessageKind::WebContent
    } else if is_link_card_msg {
        crate::message_model::MessageKind::Link
    } else if is_photo_msg {
        crate::message_model::MessageKind::Photo
    } else if location.is_some() {
        crate::message_model::MessageKind::Location
    } else if link_url.is_some()
        && (link_title.is_some() || link_thumb.is_some() || link_desc.is_some())
    {
        crate::message_model::MessageKind::Link
    } else {
        crate::message_model::MessageKind::Text
    };

    Some(ChatMessage {
        kind: msg_kind,
        id: msg_id,
        client_message_id: parsed_client_id,
        wire_ref,
        sender: display_sender,
        text: content,
        time,
        is_outgoing,
        ts,
        delivery: if is_outgoing {
            crate::message_model::DeliveryState::ServerAccepted
        } else {
            crate::message_model::DeliveryState::Unknown
        },
        sticker_id: sticker_meta.map(|(sid, _, _)| sid),
        sticker_cate_id: sticker_meta.map(|(_, cid, _)| cid),
        sticker_type: sticker_meta.map(|(_, _, st)| st),
        reply_to_id,
        reply_to_sender,
        reply_to_text,
        reply_to_thumb,
        reactions,
        reaction_summaries,
        is_pinned: false,
        is_starred: false,
        link_url,
        link_title,
        link_desc,
        link_thumb,
        link_src,
        location,
        contact_uid,
        oa_card,
        media_group: if is_photo_msg {
            raw_content_val.and_then(MediaGroupLayout::from_content)
        } else {
            None
        },
        media_size: if is_gif_msg {
            gif_media_size
                .or_else(|| raw_content_val.and_then(photo_size_from_content))
        } else if is_photo_msg {
            raw_content_val.and_then(photo_size_from_content)
        } else if is_video_msg {
            raw_content_val.and_then(video_size_from_content)
        } else {
            None
        },
        media_duration_ms: if is_video_msg {
            raw_content_val.and_then(video_duration_ms_from_content)
        } else {
            None
        },
        history_source,

        ..Default::default()
    })
}

fn extract_reactions(it: &Value) -> Vec<String> {
    let mut res = Vec::new();
    if let Some(r) = it.get("reacts").or_else(|| it.get("reactions")) {
        let arr_opt = r
            .get("reactions")
            .and_then(Value::as_array)
            .or_else(|| r.as_array());
        if let Some(arr) = arr_opt {
            for item in arr {
                let icon = item
                    .as_str()
                    .or_else(|| item.get("rIcon").and_then(Value::as_str));
                if let Some(icon) = icon {
                    let em = icon_to_emoji(icon);
                    if !res.contains(&em.to_string()) {
                        res.push(em.to_string());
                    }
                }
            }
        }
    }
    res
}

fn is_group_flag(v: &Value) -> bool {
    v.get("isGroup")
        .map(|g| g.as_bool() == Some(true) || g.as_i64() == Some(1))
        .unwrap_or(false)
}

fn extract_message_thread_id_for_account(
    entry: &Value,
    m_val: &Value,
    in_group_bucket: bool,
    cloud_thread_id: Option<&str>,
    self_uin: Option<&str>,
) -> Option<(String, bool)> {
    let is_group = in_group_bucket || is_group_flag(m_val) || is_group_flag(entry);

    for obj in [m_val, entry] {
        if let Some(grid) = pick_str(obj, &["grid", "groupId"]) {
            if !grid.is_empty() && grid != "0" {
                let clean = canonical_group_id(&grid);
                if !clean.is_empty() {
                    return Some((clean, true));
                }
            }
        }
    }
    if is_group {
        if let Some(gid) = pick_str(m_val, &["idTo", "toid", "toId", "threadId", "conversId"])
            .or_else(|| pick_str(entry, &["idTo", "toid", "toId", "threadId", "conversId"]))
        {
            if !gid.is_empty() && gid != "0" {
                let clean = canonical_group_id(&gid);
                if !clean.is_empty() {
                    return Some((clean, true));
                }
            }
        }
    }

    let uid_from = pick_str(m_val, &["uidFrom", "fromUid", "fromId", "senderId"])
        .or_else(|| pick_str(entry, &["uidFrom", "fromUid", "fromId", "senderId"]))
        .unwrap_or_default();
    let id_to = pick_str(m_val, &["idTo", "toid", "toId"])
        .or_else(|| pick_str(entry, &["idTo", "toid", "toId"]))
        .unwrap_or_default();
    let self_uin_clean = self_uin
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0");

    if let Some(cid) = cloud_thread_id.filter(|c| !c.is_empty()) {
        if ((id_to.is_empty() || id_to == "0")
            && (uid_from.is_empty() || uid_from == "0" || self_uin_clean == Some(uid_from.as_str())))
            || id_to == cid
            || uid_from == cid
            || (self_uin_clean == Some(uid_from.as_str())
                && self_uin_clean == Some(id_to.as_str()))
        {
            return Some((cid.to_string(), false));
        }
    }

    if let Some(me) = self_uin_clean {
        if !uid_from.is_empty()
            && uid_from != "0"
            && uid_from != me
            && (id_to.is_empty() || id_to == "0" || id_to == me)
        {
            return Some((uid_from, false));
        }
        if (uid_from == "0" || uid_from == me)
            && !id_to.is_empty()
            && id_to != "0"
            && id_to != me
        {
            return Some((id_to, false));
        }
    }

    if !uid_from.is_empty() && uid_from != "0" && (id_to.is_empty() || id_to == "0") {
        Some((uid_from, false))
    } else if !id_to.is_empty() && id_to != "0" {
        Some((id_to, false))
    } else if !uid_from.is_empty() && uid_from != "0" {
        Some((uid_from, false))
    } else {
        pick_str(
            m_val,
            &["threadId", "conversId", "userId", "friendId", "id"],
        )
        .or_else(|| {
            pick_str(
                entry,
                &["threadId", "conversId", "userId", "friendId", "id"],
            )
        })
        .filter(|s| s != "0" && !s.is_empty())
        .map(|s| (s, is_group))
    }
}

/// Drop empty non-numeric placeholder threads (e.g. unresolved base32 `globalId` entries) while preserving threads that hold messages.
pub fn prune_invalid_placeholder_threads(threads: &mut Vec<Thread>) {
    threads.retain(|t| {
        is_valid_numeric_thread_id(&t.id) || !t.messages.is_empty() || !t.preview.trim().is_empty()
    });
}

/// Fold a `get-last-msgs` or `getChatFromPolling` response into thread previews and conversation messages.
pub fn merge_previews(threads: &mut Vec<Thread>, resp: &Value) {
    merge_previews_for_account(threads, resp, None);
}

/// Fold a `get-last-msgs` or `getChatFromPolling` response into thread previews using explicit account identity when available.
pub fn merge_previews_for_account(
    threads: &mut Vec<Thread>,
    resp: &Value,
    self_uin: Option<&str>,
) {
    let mut entries: Vec<(&Value, bool, bool)> = Vec::new();
    let parsed_str_data: Option<Value> = resp
        .get("data")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s.trim()).ok());
    let mut data_node = parsed_str_data
        .as_ref()
        .unwrap_or_else(|| resp.get("data").unwrap_or(resp));
    if let Some(inner_data) = data_node
        .get("data")
        .filter(|v| v.is_object() || v.is_array())
    {
        data_node = inner_data;
    }
    let cloud_tid: Option<String> = threads
        .iter()
        .find(|t| t.name.contains("Cloud của tôi"))
        .map(|t| t.id.clone());

    if let Some(arr) = data_node.as_array() {
        for item in arr {
            entries.push((item, is_group_flag(item), false));
        }
    } else if let Some(obj) = data_node.as_object() {
        let mut found_list = false;
        for (key, is_grp, is_page) in [
            ("msgs", false, false),
            ("groupMsgs", true, false),
            ("pageMsgs", false, true),
            ("conversations", false, false),
            ("threads", false, false),
            ("allmsgs", false, false),
        ] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                for item in arr {
                    entries.push((item, is_grp || is_group_flag(item), is_page));
                }
                found_list = true;
            }
        }
        if let Some(cu_arr) = obj.get("clearUnreads").and_then(Value::as_array) {
            for cu in cu_arr {
                let Some(tid) = pick_str(cu, &["idTo", "threadId", "userId"]) else {
                    continue;
                };
                if tid.is_empty() || tid == "0" || !is_valid_numeric_thread_id(&tid) {
                    continue;
                }
                let is_grp = is_group_flag(cu);
                if !is_grp && !threads.iter().any(|t| t.id == tid) {
                    threads.push(Thread {
                        presentation: Default::default(),
                        unread: Default::default(),
                        id: tid.clone(),
                        name: format!("Người dùng {tid}"),
                        preview: String::new(),
                        time: String::new(),
                        avatar: None,
                        is_group: false,
                        messages: Vec::new(),
                        vanish: None,
                    });
                }
            }
            found_list = true;
        }
        if !found_list {
            for (_, val) in obj {
                if val.is_object() {
                    entries.push((val, is_group_flag(val), false));
                }
            }
        }
    }

    let mut message_indices: Vec<MessageIdentityIndex> = threads
        .iter()
        .map(|thread| {
            let mut index = MessageIdentityIndex::default();
            for (row, message) in thread.messages.iter().enumerate() {
                index.insert(message, row);
            }
            index
        })
        .collect();
    let mut thread_positions: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(threads.len());
    for (idx, thread) in threads.iter().enumerate() {
        thread_positions.entry(thread.id.clone()).or_insert(idx);
    }

    for (entry, is_grp_bucket, is_page_bucket) in entries {
        let mut raw_msgs: Vec<(&Value, bool, bool)> = Vec::new();
        if let Some(arr) = entry.get("messages").and_then(Value::as_array) {
            for m in arr {
                raw_msgs.push((m, is_grp_bucket || is_group_flag(m), is_page_bucket));
            }
        }
        if let Some(arr) = entry.get("msgs").and_then(Value::as_array) {
            for m in arr {
                raw_msgs.push((m, is_grp_bucket || is_group_flag(m), is_page_bucket));
            }
        }
        if let Some(arr) = entry.get("groupMsgs").and_then(Value::as_array) {
            for m in arr {
                raw_msgs.push((m, true, false));
            }
        }
        if let Some(arr) = entry.get("pageMsgs").and_then(Value::as_array) {
            for m in arr {
                raw_msgs.push((m, false, true));
            }
        }
        if let Some(obj) = entry.get("lastMsg").filter(|v| v.is_object()) {
            raw_msgs.push((obj, is_grp_bucket || is_group_flag(obj), is_page_bucket));
        }
        if let Some(obj) = entry.get("message").filter(|v| v.is_object()) {
            raw_msgs.push((obj, is_grp_bucket || is_group_flag(obj), is_page_bucket));
        }
        if raw_msgs.is_empty()
            && (entry.get("content").is_some()
                || entry.get("msg").is_some()
                || entry.get("msgId").is_some())
        {
            raw_msgs.push((entry, is_grp_bucket, is_page_bucket));
        }

        for (m_val, is_grp, is_page) in raw_msgs {
            if m_val.get("msgType").and_then(Value::as_str) == Some("chat.reaction") {
                let events = crate::reactions::parse_reaction_events(m_val);
                for ev in events {
                    for t in threads.iter_mut() {
                        for m in t.messages.iter_mut() {
                            if (!ev.message_id.is_empty() && m.id == ev.message_id)
                                || (!ev.client_message_id.is_empty()
                                    && m.client_message_id == ev.client_message_id)
                            {
                                m.apply_reaction(&ev);
                            }
                        }
                    }
                }
                continue;
            }

            let Some(parsed) = parse_chat_message_for_account(m_val, self_uin) else {
                continue;
            };

            let Some((tid, thread_is_group)) = (if is_page {
                pick_str(m_val, &["uidFrom", "fromUid", "fromId", "senderId"])
                    .or_else(|| pick_str(entry, &["uidFrom", "fromUid", "fromId", "senderId"]))
                    .filter(|s| !s.is_empty() && s != "0" && Some(s.as_str()) != self_uin)
                    .map(|u| (u, false))
                    .or_else(|| {
                        extract_message_thread_id_for_account(
                            entry,
                            m_val,
                            is_grp,
                            cloud_tid.as_deref(),
                            self_uin,
                        )
                    })
            } else {
                extract_message_thread_id_for_account(
                    entry,
                    m_val,
                    is_grp,
                    cloud_tid.as_deref(),
                    self_uin,
                )
            }) else {
                continue;
            };
            if parsed.oa_card.is_none() {
                let raw_mt = m_val.get("msgType").and_then(Value::as_str).unwrap_or("");
                let cval = m_val.get("content");
                let has_structured_content = cval.is_some_and(|v| {
                    v.is_object()
                        || v.is_array()
                        || v.as_str().is_some_and(|s| {
                            let t = s.trim_start();
                            t.starts_with('{') || t.starts_with('[')
                        })
                });
                if raw_mt.contains("webcontent")
                    || raw_mt.contains("list")
                    || raw_mt.contains("oa")
                    || raw_mt.contains("ecard")
                    || has_structured_content
                {
                    let c_keys: String = match cval {
                        Some(Value::Object(map)) => {
                            let mut ks: Vec<&str> = map.keys().map(String::as_str).collect();
                            ks.sort_unstable();
                            format!("obj[{}]", ks.join(","))
                        }
                        Some(Value::Array(arr)) => format!("arr({})", arr.len()),
                        Some(Value::String(s)) => {
                            if let Ok(pv) = serde_json::from_str::<Value>(s.trim()) {
                                match pv {
                                    Value::Object(map) => {
                                        let mut ks: Vec<&str> =
                                            map.keys().map(String::as_str).collect();
                                        ks.sort_unstable();
                                        format!("json_str_obj[{}]", ks.join(","))
                                    }
                                    Value::Array(arr) => format!("json_str_arr({})", arr.len()),
                                    _ => format!("str({})", s.len()),
                                }
                            } else {
                                format!("str({})", s.len())
                            }
                        }
                        Some(_) => "other".into(),
                        None => "none".into(),
                    };
                    let has_params = m_val.get("params").is_some();
                    crate::logger::log_sync(&format!(
                        "preview_diag tid={} mid={} mt={} content={} has_params={}",
                        tid, parsed.id, raw_mt, c_keys, has_params
                    ));
                }
            }

            if let Some(&thread_index) = thread_positions.get(&tid) {
                let t = &mut threads[thread_index];
                let identities = &mut message_indices[thread_index];
                if thread_is_group {
                    t.is_group = true;
                }
                if is_page {
                    t.presentation.is_oa = Some(true);
                }
                let is_incoming = !parsed.is_outgoing;
                let parsed_ts = parsed.ts;
                if let Some(row) = identities.find(&t.messages, &parsed) {
                    let existing = &mut t.messages[row];
                    identities.remove(existing, row);
                    existing.merge_reaction_metadata(&parsed);
                    existing.delivery = existing.delivery.merge(parsed.delivery);
                    merge_reply_metadata(existing, &parsed);
                    if existing.id.starts_with("out_")
                        && !parsed.id.is_empty()
                        && !parsed.id.starts_with("out_")
                    {
                        existing.id = parsed.id;
                    }
                    let is_undo_msg = parsed.text.trim() == "[Tin nhắn đã thu hồi]";
                    if parsed.ts > 0
                        && existing.ts != parsed.ts
                        && (!is_undo_msg || existing.ts == 0)
                    {
                        existing.ts = parsed.ts;
                        existing.time = parsed.time;
                    }
                    apply_recall_merge(existing, &parsed.text);
                    if existing.sticker_id.is_none() && parsed.sticker_id.is_some() {
                        existing.sticker_id = parsed.sticker_id;
                        existing.sticker_cate_id = parsed.sticker_cate_id;
                        existing.sticker_type = parsed.sticker_type;
                    }
                    if existing.link_url.is_none() && parsed.link_url.is_some() {
                        existing.link_url = parsed.link_url;
                        existing.link_title = parsed.link_title;
                        existing.link_desc = parsed.link_desc;
                        existing.link_thumb = parsed.link_thumb;
                        existing.link_src = parsed.link_src;
                        if !parsed.text.is_empty()
                            && !existing.text.starts_with("[Đã thu hồi]")
                            && existing.text.trim() != "[Tin nhắn đã thu hồi]"
                        {
                            existing.text = parsed.text;
                        }
                    } else if existing.link_url.is_none()
                        && parsed.link_url.is_none()
                        && existing.link_thumb.is_none()
                        && parsed.link_thumb.is_some()
                    {
                        existing.link_thumb = parsed.link_thumb;
                        if existing.link_title.is_none() {
                            existing.link_title = parsed.link_title;
                        }
                        if existing.link_desc.is_none() {
                            existing.link_desc = parsed.link_desc;
                        }
                        if existing.link_src.is_none() {
                            existing.link_src = parsed.link_src;
                        }
                    }
                    let cur_oa_richness = existing
                        .oa_card
                        .as_ref()
                        .map_or(0, OaRichCard::richness);
                    if parsed
                        .oa_card
                        .as_ref()
                        .is_some_and(|c| c.richness() > cur_oa_richness)
                    {
                        existing.oa_card = parsed.oa_card;
                        if existing.kind == crate::message_model::MessageKind::Text
                            && parsed.kind != crate::message_model::MessageKind::Text
                        {
                            existing.kind = parsed.kind;
                        }
                    }
                    if existing.location.is_none() && parsed.location.is_some() {
                        existing.location = parsed.location;
                        existing.kind = crate::message_model::MessageKind::Location;
                    }
                    if !parsed.reactions.is_empty() {
                        existing.reactions = parsed.reactions;
                    }
                    if !parsed.reaction_summaries.is_empty() {
                        crate::reactions::trace_count_change(
                            "merge_previews:overwrite_summaries",
                            &existing.id,
                            crate::reactions::total_count(&existing.reaction_summaries),
                            crate::reactions::total_count(&parsed.reaction_summaries),
                        );
                        existing.reaction_summaries = parsed.reaction_summaries;
                    }
                    existing.is_pinned = existing.is_pinned || parsed.is_pinned;
                    existing.is_starred = existing.is_starred || parsed.is_starred;
                    identities.insert(existing, row);
                } else {
                    identities.insert(&parsed, t.messages.len());
                    t.messages.push(parsed);
                }
                if is_incoming {
                    for em in t.messages.iter_mut() {
                        if em.is_outgoing && em.ts > 0 && (em.ts <= parsed_ts || parsed_ts == 0) {
                            em.delivery = crate::message_model::DeliveryState::Read;
                        }
                    }
                }
            } else {
                // New thread detected from incoming message!
                let default_name = if thread_is_group {
                    format!("Nhóm {}", tid)
                } else {
                    format!("Người dùng {}", tid)
                };
                let mut identities = MessageIdentityIndex::default();
                identities.insert(&parsed, 0);
                message_indices.push(identities);
                thread_positions.insert(tid.clone(), threads.len());
                threads.push(Thread {
                    presentation: SidebarPresentation {
                        is_oa: if is_page { Some(true) } else { None },
                        ..Default::default()
                    },
                    unread: Default::default(),
                    id: tid,
                    name: default_name,
                    preview: parsed.text.clone(),
                    time: parsed.time.clone(),
                    avatar: None,
                    is_group: thread_is_group,
                    messages: vec![parsed],
                    vanish: None,
                });
            }
        }
    }

    for t in threads.iter_mut() {
        if !t.messages.is_empty() {
            t.messages.sort_by_key(|m| m.ts);
            repair_thread_quote_replies(&mut t.messages);
            if let Some(newest) = t.messages.last() {
                if !newest.text.is_empty() {
                    let resolved = resolve_thread_preview_source(&newest.text, Some(newest));
                    t.preview = resolved.replace('\n', " ");
                    t.time = newest.time.clone();
                }
            }
        }
    }
}

/// Resolve sidebar preview source text, upgrading bare URLs to `[Link] <title>` and cached photo-as-file items to `[Hình ảnh]`.
pub fn resolve_thread_preview_source(raw_preview: &str, latest_msg: Option<&ChatMessage>) -> String {
    let trimmed = raw_preview.trim();
    if let Some(msg) = latest_msg {
        let is_bare_url = (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
            && !trimmed.chars().any(char::is_whitespace);
        if is_bare_url {
            if let Some(title) = msg
                .link_title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty() && !t.starts_with("http://") && !t.starts_with("https://"))
            {
                return format!("[Link] {}", title.replace('\n', " "));
            }
        }
        if let Some(file_rest) = trimmed.strip_prefix("[Tập tin] ") {
            let clean_rest = file_rest.trim();
            let looks_img = path_looks_like_image_file(clean_rest);
            let is_photo_src = msg.link_src.as_deref() == Some("Hình ảnh Zalo")
                || msg.link_url.as_deref().is_some_and(is_zalo_photo_cdn_url);
            if looks_img && is_photo_src {
                return "[Hình ảnh]".to_string();
            }
        }
    }
    raw_preview.to_string()
}

/// Merge group history response into a thread's messages, sorted by timestamp and deduplicated by msg_id.
pub fn merge_group_history(thread: &mut Thread, resp: &Value) {
    let mut raw_msgs: Vec<&Value> = Vec::new();
    let parsed_str_data: Option<Value> = resp
        .get("data")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s.trim()).ok());
    let mut data_node = parsed_str_data
        .as_ref()
        .unwrap_or_else(|| resp.get("data").unwrap_or(resp));
    if let Some(inner_data) = data_node
        .get("data")
        .filter(|v| v.is_object() || v.is_array())
    {
        data_node = inner_data;
    }

    if let Some(arr) = data_node.as_array() {
        raw_msgs.extend(arr);
    } else if let Some(obj) = data_node.as_object() {
        for key in ["msgs", "groupMsgs", "messages"] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                raw_msgs.extend(arr);
            }
        }
    }

    let clean_thread_id = thread
        .id
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G')
        .to_string();

    let mut identities = MessageIdentityIndex::default();
    for (row, message) in thread.messages.iter().enumerate() {
        identities.insert(message, row);
    }

    for it in raw_msgs {
        if !clean_thread_id.is_empty() {
            if let Some(id_to) = pick_str(it, &["idTo", "toId", "grid", "groupId"]) {
                let clean_to = id_to
                    .trim_start_matches("group_")
                    .trim_start_matches('g')
                    .trim_start_matches('G');
                if !clean_to.is_empty() && clean_to != "0" && clean_to != clean_thread_id {
                    continue;
                }
            }
        }
        if let Some(m) = parse_chat_message(it) {
            if let Some(row) = identities.find(&thread.messages, &m) {
                let existing = &mut thread.messages[row];
                identities.remove(existing, row);
                existing.merge_reaction_metadata(&m);
                existing.delivery = existing.delivery.merge(m.delivery);
                merge_reply_metadata(existing, &m);
                if existing.id.starts_with("out_") && !m.id.is_empty() && !m.id.starts_with("out_")
                {
                    existing.id = m.id.clone();
                }
                let is_undo_msg = m.text.trim() == "[Tin nhắn đã thu hồi]";
                if m.ts > 0 && existing.ts != m.ts && (!is_undo_msg || existing.ts == 0) {
                    existing.ts = m.ts;
                    existing.time = m.time;
                }
                apply_recall_merge(existing, &m.text);
                if existing.sticker_id.is_none() && m.sticker_id.is_some() {
                    existing.sticker_id = m.sticker_id;
                    existing.sticker_cate_id = m.sticker_cate_id;
                    existing.sticker_type = m.sticker_type;
                }
                if existing.link_url.is_none() && m.link_url.is_some() {
                    existing.link_url = m.link_url;
                    existing.link_title = m.link_title;
                    existing.link_desc = m.link_desc;
                    existing.link_thumb = m.link_thumb;
                    existing.link_src = m.link_src;
                    if !m.text.is_empty()
                        && !existing.text.starts_with("[Đã thu hồi]")
                        && existing.text.trim() != "[Tin nhắn đã thu hồi]"
                    {
                        existing.text = m.text;
                    }
                }
                let cur_oa_richness = existing
                    .oa_card
                    .as_ref()
                    .map_or(0, OaRichCard::richness);
                if m.oa_card
                    .as_ref()
                    .is_some_and(|c| c.richness() > cur_oa_richness)
                {
                    existing.oa_card = m.oa_card;
                    if existing.kind == crate::message_model::MessageKind::Text
                        && m.kind != crate::message_model::MessageKind::Text
                    {
                        existing.kind = m.kind;
                    }
                }
                if existing.location.is_none() && m.location.is_some() {
                    existing.location = m.location;
                    existing.kind = crate::message_model::MessageKind::Location;
                }
                identities.insert(existing, row);
            } else {
                identities.insert(&m, thread.messages.len());
                thread.messages.push(m);
            }
        }
    }

    thread.messages.sort_by_key(|m| m.ts);
    repair_thread_quote_replies(&mut thread.messages);

    if let Some(newest) = thread.messages.last() {
        if !newest.text.is_empty() {
            thread.preview = newest.text.replace('\n', " ");
            thread.time = newest.time.clone();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum FriendshipStatus {
    #[default]
    Unknown,
    Friend,
    OutgoingPending,
    IncomingPending,
    Stranger,
}

/// Parse `/api/friend/reqstatus` (`cmd 11430`) JSON into `FriendshipStatus`
/// (`compact-app-pc.js:8351970`: `is_friend`, `is_requested` = I requested you, `is_requesting` = you requested me).
pub fn parse_friendship_status_response(resp: &Value) -> FriendshipStatus {
    let d = resp
        .get("data")
        .and_then(|x| x.get("data").or(Some(x)))
        .unwrap_or(resp);
    let is_friend = d
        .get("is_friend")
        .or_else(|| d.get("isFriend"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_bool().map(|b| if b { 1 } else { 0 }))
        })
        .unwrap_or(0);
    if is_friend == 1 {
        return FriendshipStatus::Friend;
    }
    let is_requesting = d
        .get("is_requesting")
        .or_else(|| d.get("isRequesting"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_bool().map(|b| if b { 1 } else { 0 }))
        })
        .unwrap_or(0);
    if is_requesting == 1 {
        return FriendshipStatus::IncomingPending;
    }
    let is_requested = d
        .get("is_requested")
        .or_else(|| d.get("isRequested"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_bool().map(|b| if b { 1 } else { 0 }))
        })
        .unwrap_or(0);
    if is_requested == 1 {
        return FriendshipStatus::OutgoingPending;
    }
    FriendshipStatus::Stranger
}

/// Returns `true` when a 1-1 thread is a Zalo system account or Official Account (OA)
/// that cannot be friended and must not display "Người lạ" / "Kết bạn" UI.
pub fn is_system_or_oa_thread(thread_id: &str, thread_name: &str) -> bool {
    let tid = thread_id.trim();
    if tid.starts_with("oa_") || tid.starts_with("OA_") {
        return true;
    }
    let norm = thread_name.trim().to_lowercase();
    if norm.is_empty() {
        return false;
    }
    const EXACT_NAMES: &[&str] = &[
        "zalo",
        "trợ lý kiki",
        "kiki",
        "thời tiết",
        "cloudotp",
        "zalopay",
        "zalo cloud",
        "zcloud",
        "zalo security",
        "zalo bảo mật",
        "zalo official",
        "zalo oa",
        "zalo video",
        "zalo mini app",
        "zalo stickers",
        "zing mp3",
        "zing news",
        "báo mới",
        "baomoi",
        "truyền thông số",
        "nạp điện thoại",
    ];
    if EXACT_NAMES.contains(&norm.as_str()) {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "zalo ",
        "zalo-",
        "zalo –",
        "zstyle",
        "zalopay",
        "trợ lý ",
        "cloudotp",
        "tổng đài ",
        "cskh ",
        "thông báo ",
    ];
    PREFIXES.iter().any(|p| norm.starts_with(p))
}

/// Query `/api/friend/reqstatus` (`cmd 11430`) and return the typed `FriendshipStatus`.
pub async fn check_friendship_status(s: &Session, fid: &str) -> Result<FriendshipStatus> {
    let resp = get_friend_request_status(s, fid).await?;
    Ok(parse_friendship_status_response(&resp))
}

/// Check friendship status and clarify whether a `Stranger` result actually belongs to an OA (`type >= 1`).
pub async fn check_friendship_or_oa(s: &Session, fid: &str) -> Result<(FriendshipStatus, bool)> {
    let st = check_friendship_status(s, fid).await?;
    if st == FriendshipStatus::Stranger {
        if let Ok(profiles) = get_mini_profiles(s, &[fid.to_string()]).await {
            if let Some(p) = profiles.get(fid) {
                if profile_is_oa(p) == Some(true) {
                    return Ok((FriendshipStatus::Unknown, true));
                }
            }
        }
    }
    Ok((st, false))
}
/// Check friend request status with a target user (`/api/friend/reqstatus`, cmd `11430`).
pub async fn get_friend_request_status(s: &Session, fid: &str) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = obj(&[("fid", json!(fid)), ("imei", json!(s.imei))]);
    let enc = s.encoded_params(&body)?;
    let host = if s.domains.friend.is_empty() {
        "https://tt-friend-wpa.chat.zalo.me"
    } else {
        &s.domains.friend
    };
    let url = format!(
        "{}/api/friend/reqstatus?{}&params={enc}",
        host.trim_end_matches('/'),
        COMMON_PARAMS
    );
    let resp = s.get(&url).await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Query `/api/social/profile/lastOnline` (`cmd 12090`) and return `(is_online, label)`
/// matching Zalo PC's `getLastActiveText` (`user_active_time = 5 minutes`).
pub async fn get_user_online_status(s: &Session, uid: &str) -> Result<(bool, String)> {
    if s.login.is_none() || uid.trim().is_empty() {
        return Ok((false, String::new()));
    }
    let body = obj(&[
        ("uid", json!(uid.trim())),
        ("conv_type", json!(1)),
        ("imei", json!(s.imei)),
    ]);
    let enc = s.encoded_params(&body)?;
    let host = if s.domains.profile.is_empty() {
        "https://tt-profile-wpa.chat.zalo.me"
    } else {
        &s.domains.profile
    };
    let url = format!(
        "{}/api/social/profile/lastOnline?{}&params={enc}",
        host.trim_end_matches('/'),
        COMMON_PARAMS
    );
    let resp = s.get(&url).await?;
    let mut dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(d_str) = dec.get("data").and_then(Value::as_str) {
        if let Ok(parsed) = serde_json::from_str::<Value>(d_str.trim()) {
            dec["data"] = parsed;
        }
    }
    let d = dec
        .pointer("/data/data")
        .or_else(|| dec.get("data"))
        .unwrap_or(&dec);
    let show_online = d
        .pointer("/settings/show_online_status")
        .and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|n| n != 0)))
        .unwrap_or(true);
    if !show_online {
        return Ok((false, String::new()));
    }
    let last_onl_raw = d
        .get("lastOnline")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .unwrap_or(0);
    if last_onl_raw <= 0 {
        return Ok((false, String::new()));
    }
    let last_sec = if last_onl_raw > 10_000_000_000 {
        last_onl_raw / 1000
    } else {
        last_onl_raw
    };
    let now_sec = crate::login::unix_now() as i64;
    let diff_sec = (now_sec - last_sec).max(0);
    if diff_sec <= 300 {
        return Ok((true, "Vừa mới truy cập".into()));
    }
    let mins = diff_sec / 60;
    if mins < 60 {
        return Ok((false, format!("Truy cập {mins} phút trước")));
    }
    let hours = diff_sec / 3600;
    if hours < 24 {
        return Ok((false, format!("Truy cập {hours} giờ trước")));
    }
    let days = (diff_sec / 86400).min(7);
    Ok((false, format!("Truy cập {days} ngày trước")))
}

/// Send a friend request to a target user (`/api/friend/sendreq`, cmd `11424`).
pub async fn send_friend_request(s: &Session, to_id: &str, msg: &str) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = obj(&[
        ("toid", json!(to_id)),
        ("msg", json!(msg)),
        ("reqsrc", json!(30)),
        ("imei", json!(s.imei)),
        ("language", json!("vi")),
    ]);
    let enc = s.encoded_params(&body)?;
    let host = if s.domains.friend.is_empty() {
        "https://tt-friend-wpa.chat.zalo.me"
    } else {
        &s.domains.friend
    };
    let url = format!(
        "{}/api/friend/sendreq?{}",
        host.trim_end_matches('/'),
        COMMON_PARAMS
    );
    let resp = s.post_form(&url, format!("params={enc}")).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let err_msg = dec
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            anyhow::bail!("sendreq error {code}: {err_msg}");
        }
    }
    Ok(dec)
}

/// Accept a pending incoming friend request (`/api/friend/accept`, cmd `11427`).
pub async fn accept_friend_request(s: &Session, fid: &str) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = obj(&[("fid", json!(fid)), ("language", json!("vi"))]);
    let enc = s.encoded_params(&body)?;
    let host = if s.domains.friend.is_empty() {
        "https://tt-friend-wpa.chat.zalo.me"
    } else {
        &s.domains.friend
    };
    let url = format!(
        "{}/api/friend/accept?{}",
        host.trim_end_matches('/'),
        COMMON_PARAMS
    );
    let resp = s.post_form(&url, format!("params={enc}")).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let err_msg = dec
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            anyhow::bail!("accept error {code}: {err_msg}");
        }
    }
    Ok(dec)
}

/// Cancel / undo a pending outgoing friend request (`/api/friend/undo`, cmd `11441`).
pub async fn undo_friend_request(s: &Session, fid: &str) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = obj(&[("fid", json!(fid)), ("imei", json!(s.imei))]);
    let enc = s.encoded_params(&body)?;
    let host = if s.domains.friend.is_empty() {
        "https://tt-friend-wpa.chat.zalo.me"
    } else {
        &s.domains.friend
    };
    let url = format!(
        "{}/api/friend/undo?{}",
        host.trim_end_matches('/'),
        COMMON_PARAMS
    );
    let resp = s.post_form(&url, format!("params={enc}")).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let err_msg = dec
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            anyhow::bail!("undo error {code}: {err_msg}");
        }
    }
    Ok(dec)
}

/// Reject a pending incoming friend request (`/api/friend/reject`, cmd `11428`).
pub async fn reject_friend_request(s: &Session, fid: &str) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = obj(&[("fid", json!(fid)), ("imei", json!(s.imei))]);
    let enc = s.encoded_params(&body)?;
    let host = if s.domains.friend.is_empty() {
        "https://tt-friend-wpa.chat.zalo.me"
    } else {
        &s.domains.friend
    };
    let url = format!(
        "{}/api/friend/reject?{}",
        host.trim_end_matches('/'),
        COMMON_PARAMS
    );
    let resp = s.post_form(&url, format!("params={enc}")).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let err_msg = dec
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            anyhow::bail!("reject error {code}: {err_msg}");
        }
    }
    Ok(dec)
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct PhoneLookupResult {
    pub user_id: String,
    pub display_name: String,
    pub zalo_name: String,
    pub phone: String,
    pub avatar: String,
    pub status: String,
    #[serde(default)]
    pub friendship: FriendshipStatus,
}

/// The phone number is personal data: `Debug` redacts it (like the wire
/// proxy URL) so a `{:?}` of a lookup result can never leak it into logs.
impl std::fmt::Debug for PhoneLookupResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhoneLookupResult")
            .field("user_id", &self.user_id)
            .field("display_name", &self.display_name)
            .field("zalo_name", &self.zalo_name)
            .field("phone", &"..")
            .field("avatar", &self.avatar)
            .field("status", &self.status)
            .field("friendship", &self.friendship)
            .finish()
    }
}

/// Normalize a Vietnamese or international phone string for Zalo's `/api/friend/profile/get`.
///
/// Converts leading `0` to `84` (e.g. `0912345678` -> `84912345678`), strips `+`, spaces, dots, and dashes.
pub fn normalize_phone_for_lookup(raw: &str) -> String {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if let Some(rest) = digits.strip_prefix('0') {
        format!("84{rest}")
    } else {
        digits
    }
}

/// Look up a Zalo user profile by phone number (`getUserByPhone` in `compact-app-pc.js:14306443`, cmd `11420`).
///
/// Endpoint: `GET {domains.friend}/api/friend/profile/get?{common}&params={encodeAES({ phone, avatar_size: 240, language: "vi", imei, reqSrc: 40 })}`
pub async fn find_user_by_phone(s: &Session, raw_phone: &str) -> Result<PhoneLookupResult> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let normalized = normalize_phone_for_lookup(raw_phone);
    if normalized.len() < 8 {
        anyhow::bail!("Số điện thoại không hợp lệ (cần ít nhất 9 chữ số)");
    }
    let body = obj(&[
        ("phone", json!(normalized)),
        ("avatar_size", json!(240)),
        ("language", json!("vi")),
        ("imei", json!(s.imei)),
        ("reqSrc", json!(40)),
    ]);
    let enc = s.encoded_params(&body)?;
    let host = if s.domains.friend.is_empty() {
        "https://tt-friend-wpa.chat.zalo.me"
    } else {
        s.domains.friend.trim_end_matches('/')
    };
    let url = format!(
        "{host}/api/friend/profile/get?{}&params={enc}",
        COMMON_PARAMS
    );
    let resp = s.get(&url).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            if code == 216 {
                anyhow::bail!(
                    "Số điện thoại chưa đăng ký Zalo hoặc người dùng đã chặn tìm kiếm qua SĐT (mã 216)"
                );
            }
            let err_msg = dec
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("Không tìm thấy tài khoản");
            anyhow::bail!("{err_msg} (mã {code})");
        }
    }

    let data = dec.get("data").unwrap_or(&dec);
    let Some(uid) = pick_str(data, &["uid", "userId", "id", "globalId"]) else {
        anyhow::bail!("Không tìm thấy tài khoản Zalo ứng với số điện thoại này");
    };
    let display_name = pick_str(
        data,
        &["display_name", "displayName", "zalo_name", "zaloName"],
    )
    .unwrap_or_else(|| raw_phone.trim().to_string());
    let zalo_name = pick_str(
        data,
        &["zalo_name", "zaloName", "display_name", "displayName"],
    )
    .unwrap_or_else(|| display_name.clone());
    let avatar = pick_str(data, &["avatar", "avt"]).unwrap_or_default();
    let status = pick_str(data, &["status"]).unwrap_or_default();

    let friendship = check_friendship_status(s, &uid)
        .await
        .unwrap_or(FriendshipStatus::Unknown);

    Ok(PhoneLookupResult {
        user_id: uid,
        display_name,
        zalo_name,
        phone: raw_phone.trim().to_string(),
        avatar,
        status,
        friendship,
    })
}
/// Fetch a group poll (`GET group_poll /api/poll/detail`, cmd `12081`).
///
/// # Errors
/// Fails when logged out, on transport errors, or when the server rejects the poll
/// (see [`crate::poll::parse_poll_detail`]).
pub async fn get_poll_detail(s: &Session, poll_id: &str) -> Result<crate::poll::PollDetail> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let params = s.encoded_params(&crate::poll::detail_params(poll_id, &s.imei))?;
    let path = format!("/api/poll/detail?{}&params={params}", COMMON_PARAMS);
    let resp = s.get_endpoint("group_poll", &path).await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    crate::poll::parse_poll_detail(&resp)
}

/// Vote, change or clear a vote in a group poll (`GET group_poll /api/poll/vote`, cmd `12084`).
/// `option_ids` is the full new selection. Returns the options from the reply.
///
/// # Errors
/// Fails when logged out, on transport errors, or when the server rejects the vote
/// (code `166`: poll closed or locked).
pub async fn vote_poll(
    s: &Session,
    poll_id: &str,
    option_ids: &[i64],
) -> Result<Vec<crate::poll::PollOption>> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let params = s.encoded_params(&crate::poll::vote_params(poll_id, option_ids, &s.imei))?;
    let path = format!("/api/poll/vote?{}&params={params}", COMMON_PARAMS);
    let resp = s.get_endpoint("group_poll", &path).await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    let data = crate::poll::poll_response_data(&resp)?;
    Ok(crate::poll::parse_options(&data).unwrap_or_default())
}

/// Create a poll in a group (`POST group_poll /api/poll/create`, cmd `12080`).
/// The reply has the detail shape, so it parses with [`crate::poll::parse_poll_detail`].
///
/// # Errors
/// Fails when logged out, on transport errors, or when the server rejects the create
/// (code `161`: invalid group).
pub async fn create_poll(
    s: &Session,
    thread_id: &str,
    draft: &crate::poll::PollCreateDraft,
) -> Result<crate::poll::PollDetail> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let params = s.encoded_params(&crate::poll::create_params(
        &board_grid(thread_id),
        draft,
        &s.imei,
    ))?;
    let path = format!("/api/poll/create?{}", COMMON_PARAMS);
    let resp = s
        .post_endpoint_form("group_poll", &path, format!("params={params}"))
        .await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    crate::poll::parse_poll_detail(&resp)
}

/// Share a poll to the group board (`POST group_poll /api/poll/share`, cmd `12085`).
///
/// # Errors
/// Fails when logged out, on transport errors, or when the server rejects the share.
pub async fn share_poll(s: &Session, poll_id: &str) -> Result<()> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let params = s.encoded_params(&crate::poll::share_params(poll_id, &s.imei))?;
    let path = format!("/api/poll/share?{}", COMMON_PARAMS);
    let resp = s
        .post_endpoint_form("group_poll", &path, format!("params={params}"))
        .await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    crate::poll::poll_response_data(&resp)?;
    Ok(())
}

/// Close a poll (`POST group_poll /api/poll/end`, cmd `12089`); the server allows the
/// creator only.
///
/// # Errors
/// Fails when logged out, on transport errors, or when the server rejects the close.
pub async fn lock_poll(s: &Session, poll_id: &str) -> Result<()> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let params = s.encoded_params(&crate::poll::end_params(poll_id, &s.imei))?;
    let path = format!("/api/poll/end?{}", COMMON_PARAMS);
    let resp = s
        .post_endpoint_form("group_poll", &path, format!("params={params}"))
        .await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    crate::poll::poll_response_data(&resp)?;
    Ok(())
}

/// Add one option to a poll (`GET group_poll /api/poll/option/add`, cmd `12083`).
///
/// # Errors
/// Fails when logged out, on transport errors, or when the server rejects the add
/// (code `166`: poll closed or locked).
pub async fn add_poll_option(
    s: &Session,
    poll_id: &str,
    content: &str,
    voted_option_ids: &[i64],
) -> Result<()> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let params = s.encoded_params(&crate::poll::add_option_params(
        poll_id,
        content,
        voted_option_ids,
    ))?;
    let path = format!("/api/poll/option/add?{}&params={params}", COMMON_PARAMS);
    let resp = s.get_endpoint("group_poll", &path).await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    crate::poll::poll_response_data(&resp)?;
    Ok(())
}

/// Board topic type for a pinned chat message (`MSG_TOPIC` = 2 in Zalo's topic enum:
/// `TEXT_TOPIC=0`, `LINK_TOPIC=1`, `MSG_TOPIC=2`, `POLL_TOPIC=3`, `REMINDER_TOPIC=4`).
pub const MSG_TOPIC: i32 = 2;

/// Group id as the board API expects it: no `g`/`group_` prefix.
fn board_grid(thread_id: &str) -> String {
    thread_id
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G')
        .trim()
        .to_string()
}

/// Zalo answers HTTP 200 with `error_code` in the body; non-zero means the board call was refused
/// (permissions, stale grid, unsupported thread) and nothing changed server-side.
fn board_reject_nonzero(resp: Value) -> Result<Value> {
    let code = resp.get("error_code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        let msg = resp
            .get("error_message")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .unwrap_or("board request rejected");
        anyhow::bail!("mã lỗi {code}: {msg}");
    }
    Ok(resp)
}

/// Topic `params` object for a pinned message, using the field names Zalo reads back
/// (`params.global_msg_id`, `params.client_msg_id`, `params.senderUid`, `params.msg_type`,
/// `params.title` — `getTopicDataFromMessage` in `compact-app-pc.js`).
fn message_topic_params(msg: &ChatMessage, thread_id: &str) -> Value {
    let title = if msg.sticker_id.is_some() {
        "[Nhãn dán]".to_string()
    } else {
        let trimmed = msg.text.trim();
        let mut s: String = trimmed.chars().take(120).collect();
        if trimmed.chars().count() > 120 {
            s.push('…');
        }
        if s.is_empty() {
            "[Tin nhắn]".to_string()
        } else {
            s
        }
    };
    let sender = if msg.is_outgoing {
        "0".to_string()
    } else {
        sidebar_sender_id(msg).unwrap_or_else(|| thread_id.to_string())
    };
    json!({
        "global_msg_id": msg.id,
        "client_msg_id": msg.client_message_id,
        "senderUid": sender,
        "title": title,
        "createTime": msg.ts,
    })
}

fn board_topic_body(grid: &str, thread_id: &str, msg: &ChatMessage, imei: &str) -> Value {
    json!({
        "grid": grid,
        "type": MSG_TOPIC,
        "color": -16777216,
        "emoji": "",
        "startTime": -1,
        "duration": -1,
        "params": message_topic_params(msg, thread_id).to_string(),
        "needPin": true,
        "pinAct": 1,
        "repeat": 0,
        "src": 0,
        "imei": imei,
    })
}

/// Pin one chat message.
///
/// Zalo stores a pinned message as a *board topic* of type `MSG_TOPIC` and pins it in the same
/// call. Groups: POST `groupboard-wpa` `/api/board/topic/createv2` (cmd `12007`). 1-1 chats:
/// GET `friendboard-wpa` `/api/friendboard/create` (cmd `12067`, confirmed by a live web capture).
pub async fn pin_message(
    s: &Session,
    thread_id: &str,
    is_group: bool,
    msg: &ChatMessage,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let grid = board_grid(thread_id);
    let body = if is_group {
        board_topic_body(&grid, thread_id, msg, &s.imei)
    } else {
        // 1-1 uses the friend board: same topic fields, keyed by the peer uid.
        let mut v = board_topic_body(&grid, thread_id, msg, &s.imei);
        if let Some(obj) = v.as_object_mut() {
            obj.remove("grid");
            obj.insert("uid".into(), json!(grid));
        }
        v
    };
    let params = s.encoded_params(&body)?;
    if is_group {
        let url = format!(
            "{}/api/board/topic/createv2?{}",
            crate::endpoints::GROUP_BOARD,
            COMMON_PARAMS
        );
        let resp = s.post_form(&url, format!("params={params}")).await?;
        board_reject_nonzero(s.maybe_decrypt(resp, s.session_key_bytes()).await)
    } else {
        let url = format!(
            "{}/api/friendboard/create?{}&params={params}",
            crate::endpoints::FRIEND_BOARD,
            COMMON_PARAMS
        );
        let resp = s.get(&url).await?;
        board_reject_nonzero(s.maybe_decrypt(resp, s.session_key_bytes()).await)
    }
}

/// Unpin a chat message previously pinned with [`pin_message`].
pub async fn unpin_message(
    s: &Session,
    thread_id: &str,
    is_group: bool,
    topic_id: &str,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    if topic_id.trim().is_empty() {
        // Without the board topic id the server has nothing to address; say so instead of letting
        // it answer with the opaque 114 "invalid parameter".
        anyhow::bail!("chưa có mã bảng tin (topic id) của tin nhắn này");
    }
    let grid = board_grid(thread_id);
    // Zalo unpins topics through the multi_unpin GET endpoint. Its `topics` array carries
    // `{topicId, topicType}` objects (module `L()` in `compact-app-pc.js`), not bare id strings —
    // sending strings is rejected with error 114 "invalid parameter".
    let topic_entry = json!({ "topicId": topic_id, "topicType": MSG_TOPIC });
    let body = if is_group {
        json!({ "grid": grid, "topics": [topic_entry], "boardVersion": 0 })
    } else {
        json!({ "uid": grid, "topics": [topic_entry], "boardVersion": 0 })
    };
    let params = s.encoded_params(&body)?;
    let url = if is_group {
        format!(
            "{}/api/board/multi_unpin?{}&params={params}",
            crate::endpoints::GROUP_BOARD,
            COMMON_PARAMS
        )
    } else {
        format!(
            "{}/api/friendboard/multi_unpin?{}&params={params}",
            crate::endpoints::FRIEND_BOARD,
            COMMON_PARAMS
        )
    };
    let resp = s.get(&url).await?;
    board_reject_nonzero(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// One pinned board item as the server reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BoardTopic {
    pub id: String,
    /// Message ids from `topic.params` (`global_msg_id` / `client_msg_id`), used to match the
    /// pinned message back to a loaded bubble.
    pub msg_ids: Vec<String>,
}

fn collect_msg_ids(params: &Value, out: &mut Vec<String>) {
    for key in ["global_msg_id", "client_msg_id", "msgId", "cliMsgId"] {
        if let Some(v) = params.get(key) {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            };
            if !s.is_empty() && s != "0" && !out.contains(&s) {
                out.push(s);
            }
        }
    }
}

/// Parse a board list response into topics. `data` is normally a JSON object, but some endpoints
/// hand it back as a JSON string.
pub fn parse_board_topics(resp: &Value) -> Vec<BoardTopic> {
    let mut data = resp.get("data").cloned().unwrap_or(Value::Null);
    if let Value::String(txt) = &data {
        data = serde_json::from_str::<Value>(txt).unwrap_or(Value::Null);
    }
    let mut raw: Vec<Value> = Vec::new();
    match &data {
        Value::Array(items) => raw.extend(items.iter().cloned()),
        Value::Object(map) => {
            for key in ["topics", "topic", "items", "data", "boards"] {
                match map.get(key) {
                    Some(Value::Array(items)) => raw.extend(items.iter().cloned()),
                    Some(v @ Value::Object(_)) => raw.push(v.clone()),
                    _ => {}
                }
            }
        }
        _ => {}
    }

    let mut out: Vec<BoardTopic> = Vec::new();
    for item in raw {
        let id = ["id", "topicId"]
            .iter()
            .find_map(|k| item.get(*k))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let mut msg_ids: Vec<String> = Vec::new();
        if let Some(params) = item.get("params") {
            let params = match params {
                Value::String(txt) => serde_json::from_str::<Value>(txt).unwrap_or(Value::Null),
                other => other.clone(),
            };
            collect_msg_ids(&params, &mut msg_ids);
        }
        out.push(BoardTopic { id, msg_ids });
    }
    out
}

fn board_trace(label: &str, detail: &str) {
    // Opt-in diagnostics: `CTDOZLITE_BOARD_TRACE=1` appends the board calls to `board_trace.log`
    // (gitignored). Off by default: payloads carry conversation content.
    if std::env::var("CTDOZLITE_BOARD_TRACE").ok().as_deref() != Some("1") {
        return;
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("board_trace.log")
    {
        let _ = writeln!(f, "{label} | {detail}");
    }
}

async fn board_get_json(s: &Session, url: &str) -> Result<Value> {
    let resp = s.get(url).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    board_reject_nonzero(dec)
}

#[allow(dead_code)]
async fn board_post_json(s: &Session, url: &str, body: &Value) -> Result<Value> {
    let params = s.encoded_params(body)?;
    let resp = s.post_form(url, format!("params={params}")).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    board_reject_nonzero(dec)
}

/// Fetch the pinned board items of a conversation, so pins made elsewhere show up here too.
///
/// Zalo has two generations of this API and which one answers depends on the account/session, so
/// both are tried in order and the first accepted reply wins:
/// - 1-1: `GET /api/friendboard/list` (cmd `12065`), then `POST /api/board/oneone/list` (cmd `12432`).
/// - group: `GET /api/board/pin/list` (cmd `12001`), then `GET /api/board/list` (cmd `12140`).
pub async fn list_board_topics(
    s: &Session,
    thread_id: &str,
    is_group: bool,
) -> Result<Vec<BoardTopic>> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let grid = board_grid(thread_id);
    let mut errors: Vec<String> = Vec::new();

    if is_group {
        let body = json!({ "groupId": grid, "boardVersion": 0, "imei": s.imei });
        if let Ok(params) = s.encoded_params(&body) {
            let url = format!(
                "{}/api/board/pin/list?{}&params={params}",
                crate::endpoints::GROUP_BOARD,
                COMMON_PARAMS
            );
            match board_get_json(s, &url).await {
                Ok(v) => {
                    let topics = parse_board_topics(&v);
                    board_trace("pin/list", &format!("ok topics={}", topics.len()));
                    return Ok(topics);
                }
                Err(e) => {
                    board_trace("pin/list", &format!("err {e}"));
                    errors.push(format!("pin/list: {e}"));
                }
            }
        }
        let body = json!({
            "group_id": grid, "board_type": 0, "page": 0, "count": 50,
            "last_id": 0, "last_type": 0, "imei": s.imei,
        });
        if let Ok(params) = s.encoded_params(&body) {
            let url = format!(
                "{}/api/board/list?{}&params={params}",
                crate::endpoints::GROUP_BOARD,
                COMMON_PARAMS
            );
            match board_get_json(s, &url).await {
                Ok(v) => {
                    let topics = parse_board_topics(&v);
                    board_trace("board/list", &format!("ok topics={}", topics.len()));
                    return Ok(topics);
                }
                Err(e) => {
                    board_trace("board/list", &format!("err {e}"));
                    errors.push(format!("board/list: {e}"));
                }
            }
        }
    } else {
        let body = json!({
            "uid": grid, "page": 0, "count": 50, "boardVersion": 0, "imei": s.imei,
        });
        if let Ok(params) = s.encoded_params(&body) {
            let url = format!(
                "{}/api/friendboard/list?{}&params={params}",
                crate::endpoints::FRIEND_BOARD,
                COMMON_PARAMS
            );
            match board_get_json(s, &url).await {
                Ok(v) => {
                    let topics = parse_board_topics(&v);
                    board_trace("friendboard/list", &format!("ok topics={}", topics.len()));
                    return Ok(topics);
                }
                Err(e) => {
                    board_trace("friendboard/list", &format!("err {e}"));
                    errors.push(format!("friendboard/list: {e}"));
                }
            }
        }
        // `getListBoardOneOne`: GET, and everything except `objectData` sits inside that JSON
        // string — sending it as a POST body is what returned a generic -1.
        let object = json!({
            "uid": grid, "board_type": 0, "page": 0, "count": 50,
            "last_id": 0, "last_type": 0,
        });
        let body = json!({ "objectData": object.to_string() });
        if let Ok(params) = s.encoded_params(&body) {
            let url = format!(
                "{}/api/board/oneone/list?{}&params={params}",
                crate::endpoints::GROUP_BOARD,
                COMMON_PARAMS
            );
            match board_get_json(s, &url).await {
                Ok(v) => {
                    let topics = parse_board_topics(&v);
                    board_trace("oneone/list", &format!("ok topics={}", topics.len()));
                    return Ok(topics);
                }
                Err(e) => {
                    board_trace("oneone/list", &format!("err {e}"));
                    errors.push(format!("oneone/list: {e}"));
                }
            }
        }
    }

    anyhow::bail!("{}", errors.join(" · "))
}

/// Pin or unpin a conversation (`updatePinnedConversationsV2` @ `compact-app-pc.js:14354215`, cmd `12122`).
pub async fn update_pinned_conversation(
    s: &Session,
    thread_id: &str,
    is_group: bool,
    pin: bool,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let prefixed = if is_group {
        group_wire_id(thread_id)
    } else {
        let clean = thread_id
            .trim_start_matches("oneone/")
            .trim_start_matches("oneone_")
            .trim_start_matches('u')
            .trim_start_matches('U')
            .trim();
        format!("u{clean}")
    };
    let body = json!({
        "actionType": if pin { 1 } else { 2 },
        "conversations": [prefixed],
        "tab": 0
    });
    let params = s.encoded_params(&body)?;
    let url = format!(
        "{}/api/pinconvers/updatev2?{}",
        s.domains.conversation,
        COMMON_PARAMS
    );
    let resp = s.post_form(&url, format!("params={params}")).await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Mark a conversation as unread or read (`addMarkAsUnread` / `removeMarkAsUnread` @ `compact-app-pc.js:14299958`, cmd `12013` / `12014`).
pub async fn set_unread_mark(
    s: &Session,
    thread_id: &str,
    is_group: bool,
    unread: bool,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let clean = thread_id
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G')
        .trim();
    let (convs_group, convs_user) = if is_group {
        (vec![clean], Vec::<&str>::new())
    } else {
        (Vec::<&str>::new(), vec![clean])
    };
    let (path, inner) = if unread {
        (
            "/api/conv/addUnreadMark",
            json!({
                "convsGroup": convs_group,
                "convsUser": convs_user,
                "imei": s.imei
            }),
        )
    } else {
        (
            "/api/conv/removeUnreadMark",
            json!({
                "convsGroup": convs_group,
                "convsUser": convs_user,
                "convsGroupData": [],
                "convsUserData": []
            }),
        )
    };
    let outer = json!({ "param": inner.to_string() });
    let params = s.encoded_params(&outer)?;
    let url = format!("{}{path}?{}", s.domains.conversation, COMMON_PARAMS);
    let resp = s.post_form(&url, format!("params={params}")).await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Wire action code for muting a conversation (`SET_MUTE` in Official Zalo PC JS).
pub const MUTE_ACTION_SET: u8 = 1;
/// Wire action code for unmuting a conversation (`UNSET_MUTE` in Official Zalo PC JS).
pub const MUTE_ACTION_UNSET: u8 = 3;

/// Build the decrypted JSON payload for `/api/social/profile/setmute`.
pub fn build_set_mute_payload(
    thread_id: &str,
    is_group: bool,
    duration_sec: i64,
    mute: bool,
    start_time: i64,
    imei: &str,
) -> Value {
    let clean = thread_id
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G')
        .trim();
    json!({
        "toid": clean,
        "duration": if mute { duration_sec } else { -1 },
        "action": if mute { MUTE_ACTION_SET } else { MUTE_ACTION_UNSET },
        "startTime": start_time,
        "muteType": if is_group { 2 } else { 1 },
        "imei": imei
    })
}

/// Mute or unmute notifications for a conversation (`setMuteConversation` @ `compact-app-pc.js`, cmd `11288`).
/// `duration_sec`: `3600` (1h), `14400` (4h), seconds until 8:00 AM, or `-1` (until reopened).
/// `mute`: `true` -> `action = 1` (`MUTE_ACTION_SET`), `false` -> `action = 3` (`MUTE_ACTION_UNSET`).
pub async fn set_mute_conversation(
    s: &Session,
    thread_id: &str,
    is_group: bool,
    duration_sec: i64,
    mute: bool,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = build_set_mute_payload(
        thread_id,
        is_group,
        duration_sec,
        mute,
        crate::login::unix_now(),
        &s.imei,
    );
    let params = s.encoded_params(&body)?;
    let path = format!("/api/social/profile/setmute?{}", COMMON_PARAMS);
    let resp = s
        .post_endpoint_form("profile", &path, format!("params={params}"))
        .await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Fetch the full mute snapshot (`chatEntries` + `groupChatEntries`) from Official Zalo PC
/// (`getMuteConversations` @ `default-login-main-startup-shared-worker.js`, cmd `11280`, #67).
pub async fn get_mute_conversations(s: &Session) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = json!({
        "imei": s.imei
    });
    let params = s.encoded_params(&body)?;
    let path = format!(
        "/api/social/profile/getmute?{}&params={params}",
        COMMON_PARAMS
    );
    let resp = s.get_endpoint("profile", &path).await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Real-time mute/unmute control notification (`act_type: "mute"`, `act: "set" | "unset"`, #67).
///
/// Serde derives (all fields defaulted) let the event cross the daemon IPC
/// wire inside `MuteEventsReceived`; decoding stays additive for older frames.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MuteControlEvent {
    /// Canonical thread ID (`g<id>` for groups, `<id>` for 1-1 peers).
    pub thread_id: String,
    pub is_group: bool,
    pub muted: bool,
    /// Expiry Unix timestamp (`Some(ts)`), or `None` when indefinite (`duration == -1`) or unmuted.
    pub muted_until: Option<i64>,
    /// Value for `AppSettings::muted_threads` (`Some(-1)` for indefinite, `Some(until)` for timed, `None` when unmuted).
    pub settings_until: Option<i64>,
}

fn collect_control_candidates(data_node: &Value) -> Vec<&Value> {
    let mut candidates = Vec::new();
    if let Some(arr) = data_node.get("controls").and_then(Value::as_array) {
        candidates.extend(arr.iter());
    } else if let Some(arr) = data_node.as_array() {
        for item in arr {
            if let Some(sub) = item.get("controls").and_then(Value::as_array) {
                candidates.extend(sub.iter());
            } else {
                candidates.push(item);
            }
        }
    } else {
        candidates.push(data_node);
    }
    candidates
}

pub fn has_mute_control_items(data_node: &Value) -> bool {
    collect_control_candidates(data_node).into_iter().any(|item| {
        let c = item.get("content").unwrap_or(item);
        c.get("act_type").and_then(Value::as_str) == Some("mute")
    })
}

/// Parse `act_type: "mute"` items inside WebSocket `cmd 601`/`602`/`603` or `lp_control`
/// payloads (`_processMuteConversations` in Zalo PC `app.asar`, #67).
pub fn extract_mute_controls(data_node: &Value, now_unix: i64) -> Vec<MuteControlEvent> {
    let mut out = Vec::new();
    let candidates = collect_control_candidates(data_node);

    for item in candidates {
        let c = item.get("content").unwrap_or(item);
        let act_type = c
            .get("act_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if act_type != "mute" {
            continue;
        }
        let act = c.get("act").and_then(Value::as_str).unwrap_or_default();
        let raw_data = c.get("data").unwrap_or(c);
        let parsed_data: Value;
        let d = if let Some(s) = raw_data.as_str() {
            if let Ok(v) = serde_json::from_str::<Value>(s) {
                parsed_data = v;
                &parsed_data
            } else {
                continue;
            }
        } else {
            raw_data
        };

        let raw_id = d
            .get("toId")
            .or_else(|| d.get("toid"))
            .or_else(|| d.get("id"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        let clean = raw_id
            .trim()
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G');
        if clean.is_empty() || clean == "0" {
            continue;
        }

        let mute_type = d
            .get("muteType")
            .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(1);
        let is_group = mute_type == 2 || raw_id.starts_with('g') || raw_id.starts_with("group_");
        let thread_id = if is_group {
            group_wire_id(clean)
        } else {
            clean.to_string()
        };

        let duration = d
            .get("duration")
            .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(-1);
        let normalize_sec = |ts: i64| if ts > 100_000_000_000 { ts / 1000 } else { ts };
        let positive_i64 = |key: &str| {
            d.get(key)
                .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
                .filter(|&v| v > 0)
                .map(normalize_sec)
        };
        let base_time = positive_i64("systemTime").or_else(|| positive_i64("startTime"));
        let current_time = positive_i64("currentTime");

        let is_set = match act {
            "set" => duration != 0,
            "unset" => false,
            _ => {
                let action_code = d.get("action").and_then(Value::as_i64).unwrap_or(1);
                action_code == 1 && duration != 0
            }
        };

        if !is_set {
            out.push(MuteControlEvent {
                thread_id,
                is_group,
                muted: false,
                muted_until: None,
                settings_until: None,
            });
            continue;
        }

        if duration < 0 {
            out.push(MuteControlEvent {
                thread_id,
                is_group,
                muted: true,
                muted_until: None,
                settings_until: Some(-1),
            });
        } else {
            let until = match (current_time, base_time) {
                (Some(cur), Some(base)) => {
                    now_unix.saturating_add(duration.saturating_sub(cur.saturating_sub(base)))
                }
                (_, Some(base)) => base.saturating_add(duration),
                (_, None) => now_unix.saturating_add(duration),
            };
            if until > now_unix {
                out.push(MuteControlEvent {
                    thread_id,
                    is_group,
                    muted: true,
                    muted_until: Some(until),
                    settings_until: Some(until),
                });
            }
        }
    }
    out
}

/// Real-time typing notification event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TypingEvent {
    pub thread_id: String,
    pub uid: String,
    pub is_typing: bool,
}

/// Real-time message read receipt / seen event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SeenEvent {
    pub thread_id: String,
    pub uid: String,
    pub seen_ts: i64,
}

/// Parse `act_type: "typing"` and `act_type: "seen"` controls from WebSocket `ev.payload` or `lp_control`.
pub fn extract_typing_and_seen_controls(data_node: &Value) -> (Vec<TypingEvent>, Vec<SeenEvent>) {
    let mut typing_events = Vec::new();
    let mut seen_events = Vec::new();
    let mut candidates: Vec<&Value> = Vec::new();

    if let Some(arr) = data_node.get("controls").and_then(Value::as_array) {
        candidates.extend(arr.iter());
    } else if let Some(arr) = data_node.as_array() {
        for item in arr {
            if let Some(sub) = item.get("controls").and_then(Value::as_array) {
                candidates.extend(sub.iter());
            } else {
                candidates.push(item);
            }
        }
    } else {
        candidates.push(data_node);
    }

    for item in candidates {
        let c = item.get("content").unwrap_or(item);
        let act_type = c
            .get("act_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let act = c.get("act").and_then(Value::as_str).unwrap_or_default();

        let raw_data = c.get("data").unwrap_or(c);
        let parsed_data: Value;
        let d = if let Some(s) = raw_data.as_str() {
            if let Ok(v) = serde_json::from_str::<Value>(s) {
                parsed_data = v;
                &parsed_data
            } else {
                continue;
            }
        } else {
            raw_data
        };

        if act_type == "typing" || act == "typing" {
            let from_uid = d
                .get("fromUid")
                .or_else(|| d.get("uid"))
                .or_else(|| d.get("from"))
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_default();

            let grid = d.get("grid").and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            });

            let to_id = d.get("toid").or_else(|| d.get("toId")).and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            });

            let thread_id = if let Some(g) = grid {
                canonical_group_id(&g)
            } else if !from_uid.is_empty() {
                from_uid.clone()
            } else if let Some(t) = to_id {
                t
            } else {
                continue;
            };
            if thread_id.is_empty() {
                continue;
            }

            let is_typing = d
                .get("status")
                .and_then(Value::as_i64)
                .map(|s| s != 0)
                .unwrap_or(true);

            typing_events.push(TypingEvent {
                thread_id,
                uid: from_uid,
                is_typing,
            });
        } else if act_type == "seen" || act_type == "read" || act == "seen" {
            let from_uid = d
                .get("fromUid")
                .or_else(|| d.get("uid"))
                .or_else(|| d.get("from"))
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_default();

            let grid = d.get("grid").and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            });

            let to_id = d.get("toid").or_else(|| d.get("toId")).and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            });

            let thread_id = if let Some(g) = grid {
                canonical_group_id(&g)
            } else if !from_uid.is_empty() {
                from_uid.clone()
            } else if let Some(t) = to_id {
                t
            } else {
                continue;
            };
            if thread_id.is_empty() {
                continue;
            }

            let seen_ts = d
                .get("seenTime")
                .or_else(|| d.get("ts"))
                .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
                .unwrap_or(0);

            seen_events.push(SeenEvent {
                thread_id,
                uid: from_uid,
                seen_ts,
            });
        }
    }

    (typing_events, seen_events)
}

/// Send typing indicator signal to recipient or group (`/api/message/typing` or `/api/group/typing`).
pub async fn send_typing(s: &Session, to_id: &str, is_group: bool) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let host = if s.domains.conversation.is_empty() {
        "https://tt-conversation-wpa.zaloapp.com"
    } else {
        s.domains.conversation.trim_end_matches('/')
    };
    let clean_target = if is_group {
        to_id
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G')
    } else {
        to_id
    };
    let ep = if is_group {
        "/api/group/typing"
    } else {
        "/api/message/typing"
    };
    let mut m = serde_json::Map::new();
    m.insert("status".into(), json!(1));
    m.insert("imei".into(), json!(s.imei));
    if is_group {
        m.insert("grid".into(), json!(clean_target));
    } else {
        m.insert("toid".into(), json!(clean_target));
    }
    let params = s.encoded_params(&Value::Object(m))?;
    let url = format!("{host}{ep}?{}", COMMON_PARAMS);
    let r = s.post_form(&url, format!("params={params}")).await?;
    Ok(s.maybe_decrypt(r, s.session_key_bytes()).await)
}

/// Send a real-time "is typing" indicator to a 1-1 contact (`cmd 11144`, `/api/message/typing`)
/// or a group (`cmd 11196`, `/api/group/typing`), unless blocked by `block_typing`.
pub async fn send_typing_indicator(s: &Session, thread_id: &str, is_group: bool) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    if crate::session::privacy_blocker_state().0 {
        return Ok(json!({"error_code": 0, "data": {}}));
    }
    let clean = thread_id
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G')
        .trim_start_matches('u')
        .trim();
    if clean.is_empty() {
        return Ok(json!({"error_code": 0, "data": {}}));
    }
    let (endpoint, path_and_q, body) = if is_group {
        (
            "group",
            format!("/api/group/typing?{}", COMMON_PARAMS),
            json!({
                "grid": clean,
                "imei": s.imei,
            }),
        )
    } else {
        (
            "chat",
            format!("/api/message/typing?{}", COMMON_PARAMS),
            json!({
                "toid": clean,
                "destType": 0,
                "imei": s.imei,
            }),
        )
    };
    let params = s.encoded_params(&body)?;
    let resp = s
        .post_endpoint_form(endpoint, &path_and_q, format!("params={params}"))
        .await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Send a "seen" receipt (`cmd 12118` `/api/message/seenv2` or `cmd 12124` `/api/group/seenv2`),
/// unless blocked by `block_seen`.
pub async fn send_seen_v2(
    s: &Session,
    thread_id: &str,
    is_group: bool,
    last_msg_id: &str,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    if crate::session::privacy_blocker_state().2 {
        return Ok(json!({"error_code": 0, "data": {}}));
    }
    let clean = thread_id
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G')
        .trim_start_matches('u')
        .trim();
    if clean.is_empty() || last_msg_id.trim().is_empty() {
        return Ok(json!({"error_code": 0, "data": {}}));
    }
    let (endpoint, path_and_q, body) = if is_group {
        (
            "group",
            format!("/api/group/seenv2?{}", COMMON_PARAMS),
            json!({
                "msgInfos": json!({
                    "data": [{ "gmi": last_msg_id, "cmi": last_msg_id }],
                    "grid": clean,
                }).to_string(),
                "imei": s.imei,
            }),
        )
    } else {
        (
            "chat",
            format!("/api/message/seenv2?{}", COMMON_PARAMS),
            json!({
                "msgInfos": json!({
                    "data": [{ "gmi": last_msg_id, "cmi": last_msg_id }],
                    "senderId": clean,
                }).to_string(),
                "imei": s.imei,
            }),
        )
    };
    let params = s.encoded_params(&body)?;
    let resp = s
        .post_endpoint_form(endpoint, &path_and_q, format!("params={params}"))
        .await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Request mobile message sync (`pullMobileMsg` @ `app.asar`, cmd `12000`, `file` endpoint, #68, #73).
/// Sends a wake-up/sync signal with a 2048-bit RSA SPKI DER public key to the user's phone Zalo client.
pub async fn request_phone_sync(s: &Session, public_key: &str) -> Result<Value> {
    let temp_key = crate::history_sync::latest_mobile_temp_key();
    request_phone_sync_with_temp_key(s, public_key, &temp_key).await
}

/// Request mobile message sync (`pullMobileMsg`, cmd `12000`) with an explicit `temp_key`
/// (received from `transfer_after_login` control event or empty for manual request).
pub async fn request_phone_sync_with_temp_key(
    s: &Session,
    public_key: &str,
    temp_key: &str,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = json!({
        "pc_name": s.computer_name,
        "public_key": public_key,
        "from_seq_id": 0,
        "is_retry": 0,
        "min_seq_id": 0,
        "temp_key": temp_key,
        "imei": s.imei
    });
    let params = s.encoded_params(&body)?;
    let path = format!(
        "/api/message/pull_mobile_msg?{}&params={params}",
        COMMON_PARAMS
    );
    if let Ok(resp) = s.get_endpoint("file", &path).await {
        let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
        if dec.get("error_code").and_then(Value::as_i64) == Some(0) {
            return Ok(dec);
        }
    }
    let post_url = format!(
        "{}/api/message/pull_mobile_msg?{}",
        s.domains.file,
        COMMON_PARAMS
    );
    let resp = s.post_form(&post_url, format!("params={params}")).await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Wake-up điện thoại cho Sync V2 (`cmd 592`). Zalo PC gửi wake-up TRƯỚC, chờ
/// user xác nhận trên điện thoại, RỒI mới gửi `cmd 590` (xem sync state machine
/// `waiting_for_mobile_open` → `USER_CONFIRM` → sync trong sync-v2-sub-worker.js).
/// Gửi 590 quá sớm khiến phone bỏ qua, chỉ hiện "đang đồng bộ" mà không nén.
/// Trả về `sync_id` để dùng cho [`send_sync_v2_request`].
pub async fn wake_phone_sync_v2(s: &Session) -> Result<String> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    // Đúng Zalo `generateRandomString(32)`: 32 ký tự base62 (A-Za-z0-9),
    // KHÔNG phải hex. Phone/server validate format, hex bị bỏ qua.
    let uin = s.login.as_ref().map(|l| l.uin.as_str()).unwrap_or_default();
    let sync_id = crate::param_cipher::random_base62(32);
    crate::history_sync::set_active_v2_sync_id(Some(sync_id.clone()));
    // Sync V2 BẮT BUỘC có keypair thật từ WASM libzproto (host bằng wasmtime,
    // không cần Node.js). Fail rõ ở đây thay vì gửi request rác.
    // The loader's error already says how to fix a missing Zalo PC / WASM.
    crate::history_sync::generate_sync_v2_keys_for(uin)
        .map_err(|e| anyhow::anyhow!("Không sinh được khóa Sync V2: {e}"))?;
    crate::logger::log_sync(&format!(
        "V2 session mở: sync={}",
        &sync_id.chars().take(8).collect::<String>()
    ));
    // KHÔNG gửi 592 ở đây: Zalo chỉ dùng 592 wake-up cho session ĐÃ tồn tại
    // (shared-worker.js `session.wakeup()`). Lệnh mở màn là 590.
    Ok(sync_id)
}

/// Default timeout (`10_000 ms`) for outbound Sync V2/V1 HTTP control and ID-resolution calls.
pub const SYNC_HTTP_TIMEOUT_MS: u64 = 10_000;
/// Maximum global noised IDs per `/api/gid/decrypt` (`12054`) or `/api/gid/encrypt` (`12053`) call.
pub const SYNC_GID_CHUNK_SIZE: usize = 100;
/// Maximum IDs per `/api/znoise` (`12390`) call.
pub const SYNC_ZNOISE_CHUNK_SIZE: usize = 200;
/// Recommended maximum queries per Sync V2 `cmd 590`/`12888` request (server enforces `< 30`).
pub const SYNC2_MAX_QUERIES_PER_REQUEST: usize = 25;
/// Hard server ceiling on queries per Sync V2 request (`< 30`).
pub const SYNC2_HARD_QUERY_LIMIT: usize = 30;
/// Default batch size for Sync V2 message/conversation transfer (`main-startup:86493`).
pub const SYNC2_DEFAULT_BATCH_SIZE: u32 = 2_000;
/// Upper bound timestamp (`Number.MAX_SAFE_INTEGER`) for full-range Sync V2 queries.
pub const SYNC2_MAX_TS_RANGE_END: i64 = 9_007_199_254_740_991;
/// High priority (`0`) for conversation discovery and preview Sync V2 queries.
pub const SYNC2_PRIORITY_HIGH: u8 = 0;
/// Normal priority (`1`) for bulk Sync V2 message queries.
pub const SYNC2_PRIORITY_NORMAL: u8 = 1;

static SYNC2_USSIDX_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Return the next monotonic `ussidx` counter for Sync V2 requests.
pub fn next_sync_v2_ussidx() -> u64 {
    SYNC2_USSIDX_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Reset the monotonic `ussidx` counter (for a fresh user sync session).
pub fn reset_sync_v2_ussidx() {
    SYNC2_USSIDX_SEQ.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// Target database type for a Sync V2 request (`req.type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sync2RequestType {
    Conversation,
    Message,
}

impl Sync2RequestType {
    /// Wire representation of `req.type` (`"conversation"` or `"message"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Conversation => "conversation",
            Self::Message => "message",
        }
    }
}

/// One Sync V2 query range entry inside `req.queries`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Sync2QuerySpec {
    pub partition: String,
    pub from: i64,
    pub to: i64,
    pub limit: i64,
}

/// Build a Sync V2 `requestSync` payload from explicit keys, request type, priority (`0 = HIGH`,
/// `1 = NORMAL`), monotonic `ussidx`, and incremental `from`/`to` queries.
///
/// Enforces `1 <= queries.len() <= SYNC2_MAX_QUERIES_PER_REQUEST` (strictly `< 30`).
///
/// Device-list research note (backup-export slice): the `deviceName` below is
/// only the local label sent with sync requests. Grepping this file and
/// `src/endpoints.rs` found no evidenced device-list or device-revoke
/// endpoint, and `docs/re-notes/` has no capture of one. Until then Settings ships
/// guidance-only text telling the user to revoke sessions in the official app.
///
/// blocked_on: devices-endpoint-evidence
/// blocked_kind: capture-evidence
/// blocked_plan: capture the official client's device-management request
/// (host, path, params, signing) from an authenticated session; only then add
/// the host to `src/endpoints.rs`, wrap it here, and replace the guidance-only
/// Settings text. Never invent device params or mutate devices without it.
/// Records follow the redacted-shape rule of
/// `docs/re-notes/privacy-setting-capture.md` (endpoint, cmd id, key names and
/// value encodings only; never cookies, session keys, IMEI, UIN, phone
/// numbers, display names, tokens or proxy URLs) and are written up in
/// `docs/re-notes/device-management-capture.md`.
#[allow(clippy::too_many_arguments)]
pub fn build_sync_v2_payload_from_parts(
    sync_id: &str,
    ik_pub: &str,
    ek_pub: &str,
    temp_key: &str,
    device_name: &str,
    req_type: Sync2RequestType,
    priority: u8,
    ussidx: u64,
    queries: &[Sync2QuerySpec],
) -> Result<Value> {
    if queries.is_empty() {
        anyhow::bail!("sync v2 request requires at least one query");
    }
    if queries.len() > SYNC2_MAX_QUERIES_PER_REQUEST || queries.len() >= SYNC2_HARD_QUERY_LIMIT {
        anyhow::bail!(
            "sync v2 request has {} queries; maximum allowed is {} (< {})",
            queries.len(),
            SYNC2_MAX_QUERIES_PER_REQUEST,
            SYNC2_HARD_QUERY_LIMIT
        );
    }
    let normalized_priority = if priority == SYNC2_PRIORITY_HIGH {
        SYNC2_PRIORITY_HIGH
    } else {
        SYNC2_PRIORITY_NORMAL
    };
    Ok(json!({
        "syncId": sync_id,
        "syncType": 0,
        "ek": ek_pub,
        "ik": ik_pub,
        "toDevice": 0,
        "tempKey": temp_key,
        "deviceName": device_name,
        "req": {
            "type": req_type.as_str(),
            "priority": normalized_priority,
            "queries": queries,
            "batchSize": SYNC2_DEFAULT_BATCH_SIZE
        },
        "ver": 1,
        "ussidx": ussidx
    }))
}

/// Build a Sync V2 `requestSync` payload using the active session keys, explicit request type,
/// priority (`0 = HIGH`, `1 = NORMAL`), `ussidx`, and incremental `from`/`to` queries.
pub fn build_sync_v2_payload_with_options(
    s: &Session,
    sync_id: &str,
    req_type: Sync2RequestType,
    priority: u8,
    ussidx: u64,
    queries: &[Sync2QuerySpec],
) -> Result<Value> {
    let temp_key = crate::history_sync::latest_mobile_temp_key();
    let keys = crate::history_sync::current_v2_keys()
        .map_err(|_| anyhow::anyhow!("chưa có khóa Sync V2 — gọi wake_phone_sync_v2 trước"))?;
    build_sync_v2_payload_from_parts(
        sync_id,
        &keys.ik_pub,
        &keys.ek_pub,
        &temp_key,
        &s.computer_name,
        req_type,
        priority,
        ussidx,
        queries,
    )
}

/// Tạo payload cho SyncFull v2 request theo đúng Zalo PC (`shared-worker.js:282247` & `314736`).
/// Khi `partitions` rỗng: gửi `type: "conversation"` với `priority = 0` (`HIGH`).
/// Khi `partitions` có phần tử: gửi `type: "message"` với tối đa `25` (`< 30`) queries.
pub fn build_sync_v2_payload(
    s: &Session,
    sync_id: &str,
    partitions: &[String],
) -> Result<serde_json::Value> {
    let (req_type, priority, queries) = if partitions.is_empty() {
        (
            Sync2RequestType::Conversation,
            SYNC2_PRIORITY_HIGH,
            vec![Sync2QuerySpec {
                partition: String::new(),
                from: 0,
                to: SYNC2_MAX_TS_RANGE_END,
                limit: 1_000,
            }],
        )
    } else {
        let q: Vec<Sync2QuerySpec> = partitions
            .iter()
            .take(SYNC2_MAX_QUERIES_PER_REQUEST)
            .map(|p| {
                let partition_str = if p.starts_with("oneone/") || p.starts_with("group/") {
                    p.clone()
                } else {
                    format!("oneone/{p}")
                };
                Sync2QuerySpec {
                    partition: partition_str,
                    from: 0,
                    to: SYNC2_MAX_TS_RANGE_END,
                    limit: 100_000,
                }
            })
            .collect();
        (Sync2RequestType::Message, SYNC2_PRIORITY_NORMAL, q)
    };
    build_sync_v2_payload_with_options(
        s,
        sync_id,
        req_type,
        priority,
        next_sync_v2_ussidx(),
        &queries,
    )
}

/// Send a Sync V2 request over HTTP `/api/transfer-sync-v2/request-sync` (`cmd 12888`, `file` domain).
///
/// Deprecated: Zalo PC dispatches Sync V2 via WebSocket `cmd 590`; this HTTP endpoint
/// returns HTTP 404 Not Found on `tt-files-wpa.chat.zalo.me`.
#[deprecated(
    note = "Zalo PC uses WS cmd 590; /api/transfer-sync-v2/request-sync returns HTTP 404 on the file domain"
)]
pub async fn request_phone_sync_v2_http(
    s: &Session,
    req_id: &str,
    sync_data: &Value,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = json!({
        "reqId": req_id,
        "data": sync_data.to_string()
    });
    let params = s.encoded_params(&body)?;
    let get_path = format!(
        "/api/transfer-sync-v2/request-sync?{}&params={params}",
        COMMON_PARAMS
    );
    let timeout = std::time::Duration::from_millis(SYNC_HTTP_TIMEOUT_MS);
    match tokio::time::timeout(timeout, s.get_endpoint("file", &get_path)).await {
        Ok(Ok(resp)) => {
            let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
            if matches!(
                dec.get("error_code").and_then(Value::as_i64),
                Some(0 | 211 | 1034)
            ) {
                return Ok(dec);
            }
        }
        Ok(Err(err)) => {
            if err
                .downcast_ref::<crate::session::SessionError>()
                .is_some_and(|se| matches!(se.code, 211 | 1034))
            {
                return Err(err);
            }
        }
        Err(_) => {}
    }
    let post_path = format!("/api/transfer-sync-v2/request-sync?{}", COMMON_PARAMS);
    let resp = tokio::time::timeout(
        timeout,
        s.post_endpoint_form("file", &post_path, format!("params={params}")),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timeout /api/transfer-sync-v2/request-sync"))??;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Build the JSON payload for `POST /api/syncmsg/confirm` (`cmd 12111`, `"auth"` domain).
pub fn build_confirm_sync_msg_body(sync_id: &str, confirmed: bool, imei: &str) -> Value {
    json!({
        "syncId": sync_id,
        "confirmed": i32::from(confirmed),
        "imei": imei
    })
}

/// Confirm or decline a sync message session (`POST /api/syncmsg/confirm`, cmd `12111`,
/// `"auth"` domain) with an explicit `10_000 ms` timeout.
pub async fn confirm_sync_msg(s: &Session, sync_id: &str, confirmed: bool) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = build_confirm_sync_msg_body(sync_id, confirmed, &s.imei);
    let params = s.encoded_params(&body)?;
    let path = format!("/api/syncmsg/confirm?{}", COMMON_PARAMS);
    let resp = tokio::time::timeout(
        std::time::Duration::from_millis(SYNC_HTTP_TIMEOUT_MS),
        s.post_endpoint_form("auth", &path, format!("params={params}")),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timeout /api/syncmsg/confirm"))??;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Build the JSON payload for `POST /api/sync_action/media` (`cmd 16213`, `"sync_action"` domain).
pub fn build_sync_media_actions_body(sync_list: &Value, imei: &str) -> Value {
    json!({
        "syncList": sync_list.to_string(),
        "imei": imei
    })
}

/// Submit post-sync media actions (`POST /api/sync_action/media`, cmd `16213`, `"sync_action"` domain)
/// with an explicit `10_000 ms` timeout.
pub async fn submit_sync_media_actions(s: &Session, sync_list: &Value) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = build_sync_media_actions_body(sync_list, &s.imei);
    let params = s.encoded_params(&body)?;
    let path = format!("/api/sync_action/media?{}", COMMON_PARAMS);
    let resp = tokio::time::timeout(
        std::time::Duration::from_millis(SYNC_HTTP_TIMEOUT_MS),
        s.post_endpoint_form("sync_action", &path, format!("params={params}")),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timeout /api/sync_action/media"))??;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Build the JSON payload for `GET /api/gid/decrypt` (`cmd 12054`, `"profile"` domain).
pub fn build_decrypt_global_noise_ids_body(global_uids: &[String]) -> Value {
    let inner = serde_json::to_string(global_uids).unwrap_or_else(|_| "[]".to_string());
    json!({
        "globalUids": inner
    })
}

/// Parse a decrypted `/api/gid/decrypt` response into a `global_id -> local_uid` map.
pub fn parse_decrypt_global_noise_ids_response(
    dec: &Value,
) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let data = dec.get("data").unwrap_or(dec);
    if let Some(obj) = data.as_object() {
        for (global, val) in obj {
            let local = match val {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            if !global.trim().is_empty() && !local.is_empty() && local != "0" {
                out.insert(global.trim().to_string(), local);
            }
        }
    }
    out
}

/// Resolve base32 global noised IDs via `GET /api/gid/decrypt` (`cmd 12054`), retaining
/// all mappings completed before any chunk failure so callers can apply partial progress
/// and retry only unresolved IDs.
pub async fn decrypt_global_noise_ids_partial(
    s: &Session,
    global_uids: &[String],
) -> (std::collections::HashMap<String, String>, Option<anyhow::Error>) {
    let mut combined = std::collections::HashMap::new();
    if s.login.is_none() {
        return (combined, Some(anyhow::anyhow!("chưa đăng nhập")));
    }
    if global_uids.is_empty() {
        return (combined, None);
    }
    let timeout = std::time::Duration::from_millis(SYNC_HTTP_TIMEOUT_MS);
    for chunk in global_uids.chunks(SYNC_GID_CHUNK_SIZE) {
        let body = build_decrypt_global_noise_ids_body(chunk);
        let params = match s.encoded_params(&body) {
            Ok(p) => p,
            Err(err) => return (combined, Some(err)),
        };
        let path = format!("/api/gid/decrypt?{}&params={params}", COMMON_PARAMS);
        let resp = match tokio::time::timeout(timeout, s.get_endpoint("profile", &path)).await {
            Ok(Ok(r)) => r,
            Ok(Err(err)) => return (combined, Some(err)),
            Err(_) => return (combined, Some(anyhow::anyhow!("timeout /api/gid/decrypt"))),
        };
        let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
        if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
            if code != 0 {
                let msg = dec
                    .get("error_message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                return (
                    combined,
                    Some(anyhow::anyhow!("/api/gid/decrypt error_code={code}: {msg}")),
                );
            }
        }
        combined.extend(parse_decrypt_global_noise_ids_response(&dec));
    }
    (combined, None)
}

/// Resolve base32 global noised IDs to canonical numeric UIDs via `GET /api/gid/decrypt`
/// (`cmd 12054`, `"profile"` domain), chunked at 100 IDs per request with a `10_000 ms` timeout.
pub async fn decrypt_global_noise_ids(
    s: &Session,
    global_uids: &[String],
) -> Result<std::collections::HashMap<String, String>> {
    let (combined, err) = decrypt_global_noise_ids_partial(s, global_uids).await;
    if let Some(err) = err {
        return Err(err);
    }
    Ok(combined)
}

/// Build the JSON payload for `GET /api/gid/encrypt` (`cmd 12053`, `"profile"` domain).
pub fn build_encrypt_global_noise_ids_body(noise_uids: &[String]) -> Value {
    json!({
        "noiseUids": noise_uids
    })
}

/// Parse a decrypted `/api/gid/encrypt` response into a `noise_uid -> global_id` map.
pub fn parse_encrypt_global_noise_ids_response(
    dec: &Value,
) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let data = dec.get("data").unwrap_or(dec);
    if let Some(obj) = data.as_object() {
        for (noise_uid, val) in obj {
            let global = match val {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            if !noise_uid.trim().is_empty() && !global.is_empty() && global != "0" {
                out.insert(noise_uid.trim().to_string(), global);
            }
        }
    }
    out
}

/// Encrypt noise UIDs to global noised IDs via `GET /api/gid/encrypt` (`cmd 12053`,
/// `"profile"` domain), chunked at 100 IDs per request with a `10_000 ms` timeout.
pub async fn encrypt_global_noise_ids(
    s: &Session,
    noise_uids: &[String],
) -> Result<std::collections::HashMap<String, String>> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let mut combined = std::collections::HashMap::new();
    if noise_uids.is_empty() {
        return Ok(combined);
    }
    let timeout = std::time::Duration::from_millis(SYNC_HTTP_TIMEOUT_MS);
    for chunk in noise_uids.chunks(SYNC_GID_CHUNK_SIZE) {
        let body = build_encrypt_global_noise_ids_body(chunk);
        let params = s.encoded_params(&body)?;
        let path = format!("/api/gid/encrypt?{}&params={params}", COMMON_PARAMS);
        let resp = tokio::time::timeout(timeout, s.get_endpoint("profile", &path))
            .await
            .map_err(|_| anyhow::anyhow!("timeout /api/gid/encrypt"))??;
        let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
        if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
            if code != 0 {
                let msg = dec
                    .get("error_message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                anyhow::bail!("/api/gid/encrypt error_code={code}: {msg}");
            }
        }
        combined.extend(parse_encrypt_global_noise_ids_response(&dec));
    }
    Ok(combined)
}

/// Bidirectional map between canonical PC conversation/user IDs and global noised IDs (`/api/znoise`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZNoiseIdMap {
    pub local_to_global: std::collections::HashMap<String, String>,
    pub global_to_local: std::collections::HashMap<String, String>,
}

fn strip_sync_group_prefix(id: &str) -> Option<&str> {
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

fn is_canonical_sync_thread_id(id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return false;
    }
    let digits = trimmed.strip_prefix('g').unwrap_or(trimmed);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn is_global_noised_sync_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    let body = trimmed.strip_prefix('g').unwrap_or(trimmed);
    body.len() >= 12
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && body.bytes().any(|b| b.is_ascii_alphabetic())
}

impl ZNoiseIdMap {
    /// Insert a `(local, global)` ID mapping pair in both directions.
    pub fn insert_pair(&mut self, local: &str, global: &str) {
        let local = local.trim();
        let global = global.trim();
        if local.is_empty() || global.is_empty() {
            return;
        }
        self.local_to_global
            .insert(local.to_string(), global.to_string());
        self.global_to_local
            .insert(global.to_string(), local.to_string());
        if let Some(bare_global) = strip_sync_group_prefix(global) {
            self.global_to_local
                .entry(bare_global.to_string())
                .or_insert_with(|| strip_sync_group_prefix(local).unwrap_or(local).to_string());
        }
        if let Some(bare_local) = strip_sync_group_prefix(local) {
            self.local_to_global
                .entry(bare_local.to_string())
                .or_insert_with(|| global.to_string());
        }
    }

    /// Merge another [`ZNoiseIdMap`] into `self`.
    pub fn merge(&mut self, other: ZNoiseIdMap) {
        for (local, global) in other.local_to_global {
            self.insert_pair(&local, &global);
        }
    }

    /// Resolve a global noised ID back to its local ID, returning the trimmed input if unknown.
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

    /// Resolve a local ID to its global noised ID if known.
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

/// Build the JSON payload for `GET /api/znoise` (`cmd 12390`, `"zwid"` domain).
pub fn build_znoise_ids_body(fids: &[String], gids: &[String]) -> Value {
    json!({
        "fids": fids,
        "gids": gids
    })
}

/// Parse a decrypted `/api/znoise` response supporting both object maps (`{ local: global }`)
/// and index-aligned arrays (`{ fids: [...], gids: [...] }`).
pub fn parse_znoise_response(dec: &Value, fids: &[String], gids: &[String]) -> ZNoiseIdMap {
    let data = dec.get("data").unwrap_or(dec);
    let mut out = ZNoiseIdMap::default();
    for (key, inputs) in [("fids", fids), ("gids", gids)] {
        match data.get(key) {
            Some(Value::Object(obj)) => {
                for (local, val) in obj {
                    let global = match val {
                        Value::String(s) => s.trim().to_string(),
                        Value::Number(n) => n.to_string(),
                        _ => continue,
                    };
                    if !global.is_empty() && global != "0" {
                        out.insert_pair(local, &global);
                    }
                }
            }
            Some(Value::Array(arr)) => {
                for (local, val) in inputs.iter().zip(arr.iter()) {
                    let mapped = match val {
                        Value::String(s) => s.trim().to_string(),
                        Value::Number(n) => n.to_string(),
                        _ => continue,
                    };
                    if mapped.is_empty() || mapped == "0" {
                        continue;
                    }
                    if is_global_noised_sync_id(local) && is_canonical_sync_thread_id(&mapped) {
                        out.insert_pair(&mapped, local);
                    } else {
                        out.insert_pair(local, &mapped);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Resolve friend and group IDs via `GET /api/znoise` (`cmd 12390`, `"zwid"` domain with
/// automatic `"profile"` failover via `Session::candidates("zwid")`) and explicit `10_000 ms` timeout.
pub async fn resolve_znoise_ids(
    s: &Session,
    fids: &[String],
    gids: &[String],
) -> Result<ZNoiseIdMap> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let mut combined = ZNoiseIdMap::default();
    if fids.is_empty() && gids.is_empty() {
        return Ok(combined);
    }
    let fid_chunks: Vec<&[String]> = if fids.is_empty() {
        Vec::new()
    } else {
        fids.chunks(SYNC_ZNOISE_CHUNK_SIZE).collect()
    };
    let gid_chunks: Vec<&[String]> = if gids.is_empty() {
        Vec::new()
    } else {
        gids.chunks(SYNC_ZNOISE_CHUNK_SIZE).collect()
    };
    let n_calls = fid_chunks.len().max(gid_chunks.len());
    let timeout = std::time::Duration::from_millis(SYNC_HTTP_TIMEOUT_MS);
    for i in 0..n_calls {
        let f_slice = fid_chunks.get(i).copied().unwrap_or(&[]);
        let g_slice = gid_chunks.get(i).copied().unwrap_or(&[]);
        let body = build_znoise_ids_body(f_slice, g_slice);
        let params = s.encoded_params(&body)?;
        let path = format!("/api/znoise?{}&params={params}", COMMON_PARAMS);
        let resp = tokio::time::timeout(timeout, s.get_endpoint("zwid", &path))
            .await
            .map_err(|_| anyhow::anyhow!("timeout /api/znoise"))??;
        let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
        if let Some(code) = dec.get("error_code").and_then(Value::as_i64) {
            if code != 0 {
                let msg = dec
                    .get("error_message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                anyhow::bail!("/api/znoise error_code={code}: {msg}");
            }
        }
        combined.merge(parse_znoise_response(&dec, f_slice, g_slice));
    }
    Ok(combined)
}

/// Tra cứu danh sách partition (`oneone/<globalId>` và `group/<globalId>`) đúng chuẩn Zalo PC
/// (`GetGlobalNoisedIdsHandler` @ `app.asar`: `getprofiles/v2` → `profile.globalId` cho 1-1,
/// `getmg-v2` → `groupInfo.globalId` cho nhóm; KHÔNG dùng `/api/znoise` vì `znoise` trả ID khác
/// khiến iPhone báo `transfer_error` `err=999` cho mọi partition).
pub async fn resolve_thread_partitions(s: &Session, threads: &[Thread]) -> Vec<String> {
    let own_uin = s
        .login
        .as_ref()
        .map(|l| l.uin.trim().to_string())
        .unwrap_or_default();
    let send2me_id = s
        .login
        .as_ref()
        .map(|l| l.send2me_id.trim().to_string())
        .unwrap_or_default();

    let mut fids: Vec<String> = Vec::new();
    // (clean_numeric_gid, original_thread_id)
    let mut gids: Vec<(String, String)> = Vec::new();

    for t in threads {
        let tid = t.id.trim();
        if tid.is_empty() || (!send2me_id.is_empty() && tid == send2me_id) {
            continue;
        }
        if t.is_group || tid.starts_with('g') || tid.starts_with("group_") {
            let clean = tid
                .trim_start_matches("group_")
                .trim_start_matches('g')
                .trim_start_matches('G')
                .trim();
            if !clean.is_empty()
                && clean.bytes().all(|b| b.is_ascii_digit())
                && !gids.iter().any(|(c, _)| c == clean)
            {
                gids.push((clean.to_string(), tid.to_string()));
            }
        } else if tid.bytes().all(|b| b.is_ascii_digit()) && !fids.iter().any(|u| u == tid) {
            fids.push(tid.to_string());
        }
    }

    let extract_gid = |v: &Value| -> Option<String> {
        v.get("globalId")
            .and_then(|g| {
                g.as_str()
                    .map(str::trim)
                    .map(str::to_string)
                    .or_else(|| g.as_i64().map(|n| n.to_string()))
                    .or_else(|| g.as_u64().map(|n| n.to_string()))
            })
            .filter(|id| !id.is_empty() && id != "0" && id != "-1")
    };

    let mut lookup_uids = fids.clone();
    if !own_uin.is_empty() && !lookup_uids.iter().any(|u| u == &own_uin) {
        lookup_uids.push(own_uin.clone());
    }

    let mut resolved_users: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for chunk in lookup_uids.chunks(40) {
        let pversion_map: Vec<String> = chunk.iter().map(|u| format!("{u}_0")).collect();
        let body = json!({
            "phonebook_version": 0,
            "friend_pversion_map": pversion_map,
            "avatar_size": 240,
            "language": "vi",
            "show_online_status": 1,
            "imei": s.imei,
        });
        let Ok(enc) = s.encoded_params(&body) else {
            continue;
        };
        let url = format!(
            "{}/api/social/friend/getprofiles/v2?{}",
            s.domains.profile,
            COMMON_PARAMS
        );
        let Ok(resp) = s.post_form(&url, format!("params={enc}")).await else {
            continue;
        };
        let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
        if let Some(changed) = dec
            .get("data")
            .and_then(|d| d.get("changed_profiles").or(Some(d)))
            .and_then(Value::as_object)
        {
            for (uid, pval) in changed {
                let clean_uid = uid.split('_').next().unwrap_or(uid).trim();
                if let Some(gid) = extract_gid(pval) {
                    resolved_users.insert(clean_uid.to_string(), gid);
                }
            }
        }
    }

    // Fallback cho hội thoại 1-1 người lạ chưa nằm trong `changed_profiles` (tối đa 12 hội thoại).
    let missing_uids: Vec<String> = fids
        .iter()
        .filter(|u| !resolved_users.contains_key(*u))
        .take(12)
        .cloned()
        .collect();
    for uid in &missing_uids {
        let body = json!({
            "phonebook_version": 0,
            "friend_pversion_map": [format!("{uid}_0")],
            "avatar_size": 240,
            "language": "vi",
            "show_online_status": 1,
            "imei": s.imei,
        });
        let Ok(enc) = s.encoded_params(&body) else {
            continue;
        };
        let url = format!(
            "{}/api/social/friend/getprofiles?{}&params={enc}&os=8",
            s.domains.profile,
            COMMON_PARAMS
        );
        if let Ok(resp) = s.get(&url).await {
            let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
            if let Some(prof_obj) = dec.get("data").and_then(|d| d.get(uid).or(Some(d))) {
                if let Some(gid) = extract_gid(prof_obj) {
                    resolved_users.insert(uid.clone(), gid);
                }
            }
        }
    }

    let mut partitions = Vec::new();
    let mut noised_to_real: Vec<(String, String, bool)> = Vec::new();

    if !own_uin.is_empty() {
        if let Some(my_gid) = resolved_users.get(&own_uin) {
            noised_to_real.push((my_gid.clone(), own_uin.clone(), false));
        }
    }

    for fid in &fids {
        if !own_uin.is_empty() && fid == &own_uin {
            continue;
        }
        if let Some(gid) = resolved_users.get(fid) {
            partitions.push(format!("oneone/{gid}"));
            noised_to_real.push((gid.clone(), fid.clone(), false));
        }
    }

    if !gids.is_empty() {
        let raw_gids: Vec<String> = gids.iter().map(|(c, _)| c.clone()).collect();
        if let Ok((info_map, _)) = fetch_group_profiles(s, &raw_gids).await {
            for (clean_gid, orig_tid) in &gids {
                if let Some(gval) = info_map
                    .get(clean_gid)
                    .or_else(|| info_map.get(&group_wire_id(clean_gid)))
                {
                    if let Some(gid) = extract_gid(gval) {
                        partitions.push(format!("group/{gid}"));
                        noised_to_real.push((gid, orig_tid.clone(), true));
                    }
                }
            }
        }
    }

    if !noised_to_real.is_empty() {
        crate::history_sync::record_sync_v2_partition_map(&noised_to_real);
    }
    partitions
}

/// Gửi `cmd 590` (SYNC_MESSAGE.REQUEST) SAU KHI user đã xác nhận trên điện
/// thoại. Keys phải đã sinh bởi [`wake_phone_sync_v2`] (giữ trong RAM).
pub fn send_sync_v2_request(s: &Session, sync_id: &str) -> Result<bool> {
    send_sync_v2_request_with_queries(s, sync_id, &[])
}

/// Gửi `cmd 590` với queries partition thật (`oneone/<globalNoisedId>` hoặc `group/<globalNoisedId>`).
/// Chỉ gửi đúng `cmd 590` để mở phiên Sync V2 (không kèm `cmd 592` hay HTTP `/request-sync`).
pub fn send_sync_v2_request_with_queries(
    s: &Session,
    sync_id: &str,
    noised_ids: &[String],
) -> Result<bool> {
    let sync_data = build_sync_v2_payload(s, sync_id, noised_ids)?;
    crate::logger::log_sync(&format!(
        "590 payload: {}",
        sync_data.to_string().chars().take(600).collect::<String>()
    ));
    let sent_ws = crate::socket::send_sync_message_ws_request(&sync_data);
    crate::logger::log_sync(&format!(
        "590 gửi: sync={} ws_590={}",
        &sync_id.chars().take(8).collect::<String>(),
        sent_ws
    ));
    Ok(sent_ws)
}

/// Cancel an active mobile message sync request (`cancelTransferMessage` @ `app.asar:14372356`, cmd `12700`, #68).
pub async fn cancel_phone_sync(s: &Session, public_key: &str) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = json!({
        "pc_name": s.computer_name,
        "public_key": public_key,
        "imei": s.imei
    });
    let params = s.encoded_params(&body)?;
    let path = format!(
        "/api/message/cancel_pull_mobile_msg?{}&params={params}",
        COMMON_PARAMS
    );
    let resp = s.get_endpoint("file", &path).await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Notify Zalo server and mobile device that sync snapshot download is completed
/// (`cleanSync` @ `app.asar`, cmd `12003`), dismissing the mobile sync spinner.
pub async fn clean_sync(s: &Session, public_key: &str) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = json!({
        "public_key": public_key,
        "imei": s.imei
    });
    let params = s.encoded_params(&body)?;
    let path = format!(
        "/api/message/delete_snapshot_mobile_msg?{}&params={params}",
        COMMON_PARAMS
    );
    let resp = s.get_endpoint("file", &path).await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Sync V2 mobile confirmation/transfer status codes (`transfer_status.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Sync2MobileStatus {
    Active = 1,
    Idle = 2,
    WaitingConfirm = 3,
    Confirmed = 4,
    BypassConfirmed = 5,
    UserReject = 6,
    UserCancel = 7,
    MasterDeviceBusy = 8,
    MasterDeviceLowStorage = 9,
    MasterDeviceLogout = 10,
}

impl Sync2MobileStatus {
    /// Decode a wire integer status (`1..=10`) into [`Sync2MobileStatus`].
    pub fn from_i64(v: i64) -> Option<Self> {
        match v {
            1 => Some(Self::Active),
            2 => Some(Self::Idle),
            3 => Some(Self::WaitingConfirm),
            4 => Some(Self::Confirmed),
            5 => Some(Self::BypassConfirmed),
            6 => Some(Self::UserReject),
            7 => Some(Self::UserCancel),
            8 => Some(Self::MasterDeviceBusy),
            9 => Some(Self::MasterDeviceLowStorage),
            10 => Some(Self::MasterDeviceLogout),
            _ => None,
        }
    }

    /// Return the wire integer representation (`1..=10`).
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Mobile sync control event received via WebSocket (`cmd 601`/`602`/`603`) or `lp_control`
/// (`act_type: "transfer_msg" | "syncmsgmb" | "transfer_sync2"`, `main-startup.js:647494`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MobileSyncV1Status {
    Active,
    Idle,
    Failed(i64),
}

/// Complete typed Sync V2/V1 control event preserving `sync_id`, `SyncV2Batch.idx`,
/// `SyncV2MobileActive`, and distinct `UserRejected` / `UserCancelled` / `MobileLowStorage` /
/// `MobileLogout` variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncControlEventV2 {
    /// `act == "transfer_after_login"` — carries `temp_key` issued right after QR scan.
    TransferAfterLogin { temp_key: String },
    /// `act == "transfer_status"` (`status == 3`) — phone displayed confirmation prompt.
    WaitingConfirmOnPhone { sync_id: String },
    /// `act == "transfer_status"` (`status == 1`) — phone resumed active sync upload.
    SyncV2MobileActive { sync_id: String },
    /// `act == "transfer_status"` (`status == 2`) — phone went idle/backgrounded.
    SyncV2MobileIdle { sync_id: String },
    /// `act == "user_confirm"` (`user_action == 1 | 3`) or `transfer_status` (`status == 4 | 5`).
    UserConfirmed {
        sync_id: Option<String>,
        bypass: bool,
    },
    /// `act == "user_confirm"` (`user_action == 0`) or `transfer_status` (`status == 6`).
    UserRejected { sync_id: Option<String> },
    /// `act == "transfer_status"` (`status == 7`) — user cancelled an in-progress sync on phone.
    UserCancelled { sync_id: Option<String> },
    /// `act == "user_confirm"` (`user_action == 2`) or `transfer_status` (`status == 8`).
    MobileBusyRestoring { sync_id: Option<String> },
    /// `act == "transfer_status"` (`status == 9`) — master mobile device is low on storage.
    MobileLowStorage { sync_id: String },
    /// `act == "transfer_status"` (`status == 10`) — master mobile device logged out.
    MobileLogout { sync_id: String },
    /// `act == "syncmsg_info"` — V1 phone backup archive ready to download.
    BackupReady {
        url: String,
        file_name: String,
        encrypted_key: String,
        checksum: String,
    },
    /// `act == "upload_batch"` (`act_type == "transfer_sync2"`) — Sync V2 batch with optional `idx`.
    SyncV2Batch {
        url: String,
        sync_id: String,
        batch_type: u8,
        idx: Option<u32>,
        is_last: bool,
    },
    /// `act == "upload_batch"` with `err == 0`, empty `msgUrl`, and `isLast == 1`.
    SyncV2EmptyDone { sync_id: String, idx: Option<u32> },
    /// V1 `transfer_error` carrying active/idle status or failure code.
    SyncV1Status {
        pc_name: String,
        public_key: String,
        status: MobileSyncV1Status,
    },
    /// `act == "transfer_error"` or `upload_batch` with `err != 0`.
    SyncV2Error {
        sync_id: String,
        idx: Option<u32>,
        err: i64,
        message: String,
        is_last: bool,
    },
}

impl SyncControlEventV2 {
    /// Project into the backward-compatible [`MobileSyncControlEvent`] enum.
    pub fn into_legacy(self) -> Option<MobileSyncControlEvent> {
        match self {
            Self::TransferAfterLogin { temp_key } => {
                Some(MobileSyncControlEvent::TransferAfterLogin { temp_key })
            }
            Self::WaitingConfirmOnPhone { sync_id } => {
                Some(MobileSyncControlEvent::WaitingConfirmOnPhone { sync_id })
            }
            Self::SyncV2MobileActive { .. } => None,
            Self::SyncV2MobileIdle { sync_id } => {
                Some(MobileSyncControlEvent::SyncV2MobileIdle { sync_id })
            }
            Self::UserConfirmed { .. } => Some(MobileSyncControlEvent::UserConfirmed),
            Self::UserRejected { .. } | Self::UserCancelled { .. } => {
                Some(MobileSyncControlEvent::UserRejected)
            }
            Self::MobileBusyRestoring { .. } => Some(MobileSyncControlEvent::MobileBusyRestoring),
            Self::MobileLowStorage { sync_id } => Some(MobileSyncControlEvent::SyncV2Error {
                sync_id,
                err: 1105,
                message: "Điện thoại hết dung lượng trống".to_string(),
                is_last: true,
            }),
            Self::MobileLogout { sync_id } => Some(MobileSyncControlEvent::SyncV2Error {
                sync_id,
                err: 1107,
                message: "Zalo trên điện thoại đã đăng xuất".to_string(),
                is_last: true,
            }),
            Self::BackupReady {
                url,
                file_name,
                encrypted_key,
                checksum,
            } => Some(MobileSyncControlEvent::BackupReady {
                url,
                file_name,
                encrypted_key,
                checksum,
            }),
            Self::SyncV2Batch {
                url,
                sync_id,
                batch_type,
                is_last,
                ..
            } => Some(MobileSyncControlEvent::SyncV2Batch {
                url,
                sync_id,
                batch_type,
                is_last,
            }),
            Self::SyncV2EmptyDone { sync_id, .. } => {
                Some(MobileSyncControlEvent::SyncV2EmptyDone { sync_id })
            }
            Self::SyncV1Status {
                pc_name,
                public_key,
                status,
            } => Some(MobileSyncControlEvent::SyncV1Status {
                pc_name,
                public_key,
                status,
            }),
            Self::SyncV2Error {
                sync_id,
                idx: _,
                err,
                message,
                is_last,
            } => Some(MobileSyncControlEvent::SyncV2Error {
                sync_id,
                err,
                message,
                is_last,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MobileSyncControlEvent {
    /// `act == "transfer_after_login"` — carries `temp_key` issued right after QR scan.
    TransferAfterLogin { temp_key: String },
    /// `act == "transfer_status"` (`status == 3`) — phone displayed confirmation prompt and is waiting for user tap!
    WaitingConfirmOnPhone { sync_id: String },
    /// `act == "user_confirm"` (`user_action == 1 | 3`) or `transfer_status` (`status == 4 | 5`) — user tapped "Đồng bộ" on their phone!
    UserConfirmed,
    /// `act == "user_confirm"` (`user_action == 0`) or `transfer_status` (`status == 6 | 7`) — user declined sync on their phone.
    UserRejected,
    /// `act == "user_confirm"` (`user_action == 2`) or `transfer_status` (`status == 8`) — phone is busy backing up/restoring (`BUSY_RESTORING`).
    MobileBusyRestoring,
    /// `act == "syncmsg_info"` or `act == "upload_batch"` — phone finished uploading backup package (`url`, `file_name`, `encrypted_key`).
    BackupReady {
        url: String,
        file_name: String,
        encrypted_key: String,
        checksum: String,
    },
    /// `act == "upload_batch"` (`act_type == "transfer_sync2"`) — Sync v2 chunk (used by iOS).
    SyncV2Batch {
        url: String,
        sync_id: String,
        batch_type: u8,
        is_last: bool,
    },
    /// `act == "upload_batch"` with `err == 0`, empty `msgUrl`, and `isLast == 1`.
    SyncV2EmptyDone { sync_id: String },
    /// `act == "transfer_status"` (`status == 2`) — phone went idle/backgrounded.
    SyncV2MobileIdle { sync_id: String },
    SyncV1Status {
        pc_name: String,
        public_key: String,
        status: MobileSyncV1Status,
    },
    /// `act == "transfer_error"`, `upload_batch` with `err != 0`, or fatal mobile status (9/10).
    SyncV2Error {
        sync_id: String,
        err: i64,
        message: String,
        is_last: bool,
    },
}

fn parse_sync_json_i64(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.trim().parse().ok())
}

fn parse_sync_json_u32(v: &Value) -> Option<u32> {
    v.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| v.as_i64().and_then(|n| u32::try_from(n).ok()))
        .or_else(|| v.as_str()?.trim().parse().ok())
}

fn parse_sync_json_bool_flag(v: &Value) -> bool {
    v.as_i64()
        .or_else(|| v.as_str()?.trim().parse().ok())
        .or_else(|| v.as_bool().map(|b| if b { 1 } else { 0 }))
        .unwrap_or(0)
        == 1
}

/// Extract complete typed [`SyncControlEventV2`] events from a control payload
/// (`act_type: "transfer_msg" | "syncmsgmb" | "transfer_sync2"`), supporting both
/// object and stringified-JSON `data` fields.
pub fn extract_sync_control_events_v2(data_node: &Value) -> Vec<SyncControlEventV2> {
    let mut out = Vec::new();
    let mut candidates: Vec<&Value> = Vec::new();
    if let Some(arr) = data_node.get("controls").and_then(Value::as_array) {
        candidates.extend(arr.iter());
    } else if let Some(arr) = data_node.as_array() {
        for item in arr {
            if let Some(sub) = item.get("controls").and_then(Value::as_array) {
                candidates.extend(sub.iter());
            } else {
                candidates.push(item);
            }
        }
    } else {
        candidates.push(data_node);
    }

    for item in candidates {
        let c = item.get("content").unwrap_or(item);
        let act_type = c
            .get("act_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !matches!(act_type, "transfer_msg" | "syncmsgmb" | "transfer_sync2") {
            continue;
        }
        let act = c.get("act").and_then(Value::as_str).unwrap_or_default();
        let parsed_data: Value = match c.get("data") {
            Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
            Some(v) => v.clone(),
            None => Value::Null,
        };
        if act_type == "transfer_sync2" && act != "transfer_after_login" {
            let sid_log = parsed_data
                .get("syncId")
                .and_then(Value::as_str)
                .unwrap_or("-");
            let st_log = parsed_data.get("status").and_then(parse_sync_json_i64);
            let bt_log = parsed_data.get("batchType").and_then(parse_sync_json_i64);
            let idx_log = parsed_data.get("idx").and_then(parse_sync_json_u32);
            let err_log = parsed_data
                .get("err")
                .or_else(|| parsed_data.get("errorCode"))
                .and_then(parse_sync_json_i64);
            let last_log = parsed_data.get("isLast").map(parse_sync_json_bool_flag);
            let has_url = parsed_data
                .get("msgUrl")
                .or_else(|| parsed_data.get("url"))
                .and_then(Value::as_str)
                .is_some_and(|u| !u.is_empty());
            crate::logger::log_sync(&format!(
                "ctrl transfer_sync2: act={act} sync={sid_log} status={st_log:?} batchType={bt_log:?} idx={idx_log:?} err={err_log:?} isLast={last_log:?} has_url={has_url}"
            ));
        } else if matches!(act_type, "transfer_msg" | "syncmsgmb")
            && !matches!(act, "transfer_after_login" | "transfer_error")
        {
            let ua_log = parsed_data
                .get("user_action")
                .and_then(parse_sync_json_i64);
            let has_url = parsed_data
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|u| !u.is_empty());
            crate::logger::log_sync(&format!(
                "ctrl {act_type}: act={act} user_action={ua_log:?} has_url={has_url}"
            ));
        }
        let opt_sid = parsed_data
            .get("syncId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        match act {
            "transfer_after_login" => {
                if let Some(tk) = parsed_data
                    .get("temp_key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    out.push(SyncControlEventV2::TransferAfterLogin {
                        temp_key: tk.to_string(),
                    });
                }
            }
            "user_confirm" => {
                let ua = parsed_data
                    .get("user_action")
                    .and_then(parse_sync_json_i64)
                    .unwrap_or(-1);
                let confirm_sid = if act_type == "transfer_sync2" {
                    Some(opt_sid.unwrap_or_default())
                } else {
                    opt_sid
                };
                if ua == 1 || ua == 3 {
                    out.push(SyncControlEventV2::UserConfirmed {
                        sync_id: confirm_sid,
                        bypass: ua == 3,
                    });
                } else if ua == 2 {
                    out.push(SyncControlEventV2::MobileBusyRestoring {
                        sync_id: confirm_sid,
                    });
                } else if ua == 0 {
                    out.push(SyncControlEventV2::UserRejected {
                        sync_id: confirm_sid,
                    });
                }
            }
            "transfer_status" => {
                let st = parsed_data
                    .get("status")
                    .and_then(parse_sync_json_i64)
                    .and_then(Sync2MobileStatus::from_i64);
                let sid = opt_sid.clone().unwrap_or_default();
                match st {
                    Some(Sync2MobileStatus::Active) => {
                        out.push(SyncControlEventV2::SyncV2MobileActive { sync_id: sid });
                    }
                    Some(Sync2MobileStatus::Idle) => {
                        out.push(SyncControlEventV2::SyncV2MobileIdle { sync_id: sid });
                    }
                    Some(Sync2MobileStatus::WaitingConfirm) => {
                        out.push(SyncControlEventV2::WaitingConfirmOnPhone { sync_id: sid });
                    }
                    Some(Sync2MobileStatus::Confirmed) => {
                        out.push(SyncControlEventV2::UserConfirmed {
                            sync_id: Some(sid),
                            bypass: false,
                        });
                    }
                    Some(Sync2MobileStatus::BypassConfirmed) => {
                        out.push(SyncControlEventV2::UserConfirmed {
                            sync_id: Some(sid),
                            bypass: true,
                        });
                    }
                    Some(Sync2MobileStatus::UserReject) => {
                        out.push(SyncControlEventV2::UserRejected { sync_id: Some(sid) });
                    }
                    Some(Sync2MobileStatus::UserCancel) => {
                        out.push(SyncControlEventV2::UserCancelled { sync_id: Some(sid) });
                    }
                    Some(Sync2MobileStatus::MasterDeviceBusy) => {
                        out.push(SyncControlEventV2::MobileBusyRestoring { sync_id: Some(sid) });
                    }
                    Some(Sync2MobileStatus::MasterDeviceLowStorage) => {
                        out.push(SyncControlEventV2::MobileLowStorage { sync_id: sid });
                    }
                    Some(Sync2MobileStatus::MasterDeviceLogout) => {
                        out.push(SyncControlEventV2::MobileLogout { sync_id: sid });
                    }
                    None => {}
                }
            }
            "upload_batch" => {
                let err = parsed_data
                    .get("err")
                    .or_else(|| parsed_data.get("errorCode"))
                    .and_then(parse_sync_json_i64)
                    .unwrap_or(0);
                let sid = opt_sid.unwrap_or_else(|| "sync_v2_batch".to_string());
                let batch_type = parsed_data
                    .get("batchType")
                    .and_then(parse_sync_json_i64)
                    .unwrap_or(0) as u8;
                let idx = parsed_data.get("idx").and_then(parse_sync_json_u32);
                let is_last = parsed_data
                    .get("isLast")
                    .is_some_and(parse_sync_json_bool_flag);
                if err != 0 {
                    let message = parsed_data
                        .get("errorMessage")
                        .or_else(|| parsed_data.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("Điện thoại báo lỗi upload batch")
                        .to_string();
                    out.push(SyncControlEventV2::SyncV2Error {
                        sync_id: sid,
                        idx,
                        err,
                        message,
                        is_last: is_last || batch_type == 2,
                    });
                    continue;
                }
                let url = parsed_data
                    .get("msgUrl")
                    .or_else(|| parsed_data.get("url"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !url.is_empty() {
                    out.push(SyncControlEventV2::SyncV2Batch {
                        url,
                        sync_id: sid,
                        batch_type,
                        idx,
                        is_last,
                    });
                } else if is_last && act_type == "transfer_sync2" {
                    out.push(SyncControlEventV2::SyncV2EmptyDone { sync_id: sid, idx });
                } else {
                    out.push(SyncControlEventV2::MobileBusyRestoring { sync_id: Some(sid) });
                }
            }
            "transfer_error" if act_type != "transfer_sync2" => {
                let number = |field| parsed_data.get(field).and_then(parse_sync_json_i64);
                let status = match (number("error_code"), number("status")) {
                    (Some(code), _) if code != 0 => MobileSyncV1Status::Failed(code),
                    (_, Some(1)) => MobileSyncV1Status::Active,
                    (_, Some(2)) => MobileSyncV1Status::Idle,
                    _ => continue,
                };
                let Some(pc_name) = parsed_data.get("pc_name").and_then(Value::as_str) else {
                    continue;
                };
                let Some(public_key) = parsed_data.get("public_key").and_then(Value::as_str) else {
                    continue;
                };
                if !pc_name.is_empty() && !public_key.is_empty() {
                    out.push(SyncControlEventV2::SyncV1Status {
                        pc_name: pc_name.to_owned(),
                        public_key: public_key.to_owned(),
                        status,
                    });
                }
            }
            "transfer_error" => {
                let sid = opt_sid.unwrap_or_default();
                let err = parsed_data
                    .get("errorCode")
                    .or_else(|| parsed_data.get("err"))
                    .and_then(parse_sync_json_i64)
                    .unwrap_or(-1);
                let batch_type = parsed_data
                    .get("batchType")
                    .and_then(parse_sync_json_i64)
                    .unwrap_or(0) as u8;
                let idx = parsed_data
                    .get("idx")
                    .and_then(parse_sync_json_i64)
                    .and_then(|v| u32::try_from(v).ok());
                let is_last = parsed_data
                    .get("isLast")
                    .is_some_and(parse_sync_json_bool_flag);
                let message = parsed_data
                    .get("errorMessage")
                    .or_else(|| parsed_data.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Điện thoại báo lỗi đồng bộ")
                    .to_string();
                out.push(SyncControlEventV2::SyncV2Error {
                    sync_id: sid,
                    idx,
                    err,
                    message,
                    is_last: is_last || batch_type == 2,
                });
            }
            "syncmsg_info" => {
                let url = parsed_data
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let file_name = parsed_data
                    .get("file_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let encrypted_key = parsed_data
                    .get("encrypted_key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let checksum = parsed_data
                    .get("checksum_code")
                    .or_else(|| parsed_data.get("checksum"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !url.is_empty() {
                    out.push(SyncControlEventV2::BackupReady {
                        url,
                        file_name,
                        encrypted_key,
                        checksum,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// Extract `transfer_msg` / `syncmsgmb` / `transfer_sync2` events from a control payload
/// in the backward-compatible [`MobileSyncControlEvent`] format.
pub fn extract_mobile_sync_controls(data_node: &Value) -> Vec<MobileSyncControlEvent> {
    extract_sync_control_events_v2(data_node)
        .into_iter()
        .filter_map(SyncControlEventV2::into_legacy)
        .collect()
}

/// Hide or unhide a conversation (`updateItemHiddenChat` @ `compact-app-pc.js:14384423`, cmd `10049`).
pub async fn set_hidden_conversation(
    s: &Session,
    thread_id: &str,
    is_group: bool,
    hide: bool,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let clean = thread_id
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G')
        .trim();
    let entry = json!([{
        "thread_id": clean,
        "is_group": if is_group { 1 } else { 0 }
    }]);
    let (add_str, del_str) = if hide {
        (entry.to_string(), "[]".to_string())
    } else {
        ("[]".to_string(), entry.to_string())
    };
    let body = json!({
        "del_threads": del_str,
        "add_threads": add_str,
        "imei": s.imei
    });
    let params = s.encoded_params(&body)?;
    let url = format!(
        "{}/api/hiddenconvers/add-remove?{}",
        s.domains.conversation,
        COMMON_PARAMS
    );
    let resp = s.post_form(&url, format!("params={params}")).await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Delete conversation history for me (`deleteOneOneConversationV2` / `deleteGroupConversationV2` @ `compact-app-pc.js:14374881`, cmd `11778` / `11835`).
pub async fn delete_conversation(
    s: &Session,
    thread_id: &str,
    is_group: bool,
    last_cli_msg_id: &str,
) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let clean = thread_id
        .trim_start_matches("group_")
        .trim_start_matches('g')
        .trim_start_matches('G')
        .trim();
    let cli_id = if last_cli_msg_id.is_empty() {
        format!("{}", crate::login::unix_now() * 1000)
    } else {
        last_cli_msg_id.to_string()
    };
    if is_group {
        let body = json!({
            "grid": clean,
            "cliMsgId": cli_id,
            "conver": {},
            "onlyMe": 1,
            "imei": s.imei
        });
        let params = s.encoded_params(&body)?;
        let url = format!(
            "{}/api/group/deleteconver?{}",
            s.domains.group,
            COMMON_PARAMS
        );
        let resp = s.post_form(&url, format!("params={params}")).await?;
        Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
    } else {
        let body = json!({
            "toid": clean,
            "cliMsgId": cli_id,
            "conver": {},
            "onlyMe": 1,
            "imei": s.imei
        });
        let params = s.encoded_params(&body)?;
        let url = format!(
            "{}/api/message/deleteconver?{}",
            s.domains.chat,
            COMMON_PARAMS
        );
        let resp = s.post_form(&url, format!("params={params}")).await?;
        Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
    }
}

/// Leave a Zalo group: `POST {domains.group}/api/group/leave?{common}` (commandId 11189).
/// Payload (AES encrypted): `{ "grids": [clean_grid], "imei": s.imei, "silent": 0|1, "language": "vi" }`
pub async fn leave_group(s: &Session, grid: &str, silent: bool) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let clean = grid
        .trim()
        .trim_start_matches("g_")
        .trim_start_matches("group_")
        .trim();
    if clean.is_empty() {
        anyhow::bail!("group ID không hợp lệ");
    }
    let body = json!({
        "grids": [clean],
        "imei": s.imei,
        "silent": if silent { 1 } else { 0 },
        "language": "vi"
    });
    let params = s.encoded_params(&body)?;
    let url = format!(
        "{}/api/group/leave?{}",
        s.domains.group,
        COMMON_PARAMS
    );
    let resp = s.post_form(&url, format!("params={params}")).await?;
    let resp = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = resp.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = resp
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("Không thể rời nhóm");
            anyhow::bail!("{msg} (mã {code})");
        }
    }
    Ok(resp)
}

/// Entry in Zalo's archived chat list (`/api/archivedchat/list` and `/api/archivedchat/update`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ArchivedChatItem {
    /// Raw Zalo peer or group ID without `g` / `group_` prefix.
    pub id: String,
    /// `0` for 1-1 direct chat, `1` for group chat.
    #[serde(rename = "type")]
    pub item_type: u8,
}

impl ArchivedChatItem {
    /// Convert this server entry into the canonical local thread ID (`g<id>` for groups, `<id>` for 1-1).
    pub fn to_canonical_thread_id(&self) -> String {
        canonical_archived_thread_id(&self.id, self.item_type == 1)
    }
}

/// Snapshot returned by `GET /api/archivedchat/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchivedChatListSnapshot {
    /// `Some(items)` when the server included an `items` array; `None` when omitted (unchanged version).
    pub items: Option<Vec<ArchivedChatItem>>,
    pub version: i64,
}

/// Result returned by `POST /api/archivedchat/update`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchivedChatUpdateResult {
    pub version: i64,
    /// True when the server set either `needSync` or `needResync`.
    pub need_sync: bool,
}

/// Real-time `act_type == "archived_chat"` control payload from WebSocket or `lp_control`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedChatControlEvent {
    pub version: i64,
    pub items: Vec<ArchivedChatItem>,
}

/// Real-time `act_type == "my_settings"` control payload updating `archived_chat_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchivedChatStatusEvent {
    pub enabled: bool,
}

/// Sidebar inbox filter tab mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InboxTabFilter {
    /// "Ưu tiên" when priority split is enabled, or "Tất cả" when disabled.
    AllOrPriority,
    /// "Khác" (archived conversations) when priority split is enabled.
    Other,
    /// "Cá nhân" (non-archived direct chats when split is enabled).
    Direct,
    /// "Nhóm" (non-archived group chats when split is enabled).
    Groups,
}

/// Canonicalize a group identifier to its bare numeric/raw ID without a leading
/// `group/`, `group_`, `g_`, `G_`, `g`, or `G` prefix.
#[must_use]
pub fn canonical_group_id(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("group/")
        .or_else(|| trimmed.strip_prefix("group_"))
        .or_else(|| trimmed.strip_prefix("g_"))
        .or_else(|| trimmed.strip_prefix("G_"))
        .or_else(|| trimmed.strip_prefix('g'))
        .or_else(|| trimmed.strip_prefix('G'))
        .unwrap_or(trimmed)
        .trim();
    if stripped.is_empty() || stripped == "0" {
        String::new()
    } else {
        stripped.to_string()
    }
}

/// Canonicalize a stored/domain `Thread.id` using `canonical_group_id` for groups and
/// bare UID form (`oneone/`, `oneone_`, `u`, `U` stripped) for 1-1 conversations.
#[must_use]
pub fn canonical_thread_id(raw: &str, is_group: bool) -> String {
    let trimmed = raw.trim();
    let looks_group = is_group
        || trimmed.starts_with("group/")
        || trimmed.starts_with("group_")
        || trimmed.starts_with("g_")
        || trimmed.starts_with("G_")
        || trimmed.starts_with('g')
        || trimmed.starts_with('G');
    if looks_group {
        return canonical_group_id(trimmed);
    }
    let stripped = trimmed
        .strip_prefix("oneone/")
        .or_else(|| trimmed.strip_prefix("oneone_"))
        .or_else(|| trimmed.strip_prefix('u'))
        .or_else(|| trimmed.strip_prefix('U'))
        .unwrap_or(trimmed)
        .trim();
    if stripped.is_empty() || stripped == "0" {
        String::new()
    } else {
        stripped.to_string()
    }
}

/// Format a canonical group ID as `g<gid>` strictly at Zalo wire/map boundaries.
#[must_use]
pub fn group_wire_id(raw: &str) -> String {
    let bare = canonical_group_id(raw);
    if bare.is_empty() {
        String::new()
    } else {
        format!("g{bare}")
    }
}

/// Strip a single group prefix (`group_`, `g_`, `G_`, `g`, `G`) from a thread ID for Zalo API payloads.
pub fn raw_archived_item_id(thread_id: &str) -> String {
    canonical_group_id(thread_id)
}

/// Canonicalize a thread ID for archived-chat membership (`g<id>` for groups, `<id>` for 1-1 chats).
pub fn canonical_archived_thread_id(raw_id: &str, is_group: bool) -> String {
    if is_group {
        group_wire_id(raw_id)
    } else {
        canonical_group_id(raw_id)
    }
}

/// Return whether `(thread_id, is_group)` is present in a canonical archived-thread set.
pub fn is_thread_archived_in_set(
    thread_id: &str,
    is_group: bool,
    archived_ids: &std::collections::HashSet<String>,
) -> bool {
    let canonical = canonical_archived_thread_id(thread_id, is_group);
    !canonical.is_empty() && archived_ids.contains(&canonical)
}

/// Return whether a thread belongs in the active sidebar tab under priority-inbox rules.
///
/// Hidden threads are never shown in [`InboxTabFilter::Other`]. Searching (`!query_is_empty`)
/// still matches archived threads across tabs.
pub fn thread_matches_inbox_filter(
    tab: InboxTabFilter,
    split_priority_inbox: bool,
    query_is_empty: bool,
    is_group: bool,
    is_archived: bool,
    is_hidden: bool,
) -> bool {
    if !split_priority_inbox {
        return match tab {
            InboxTabFilter::AllOrPriority | InboxTabFilter::Other => true,
            InboxTabFilter::Direct => !is_group,
            InboxTabFilter::Groups => is_group,
        };
    }
    if tab == InboxTabFilter::Other && is_hidden {
        return false;
    }
    if !query_is_empty {
        return match tab {
            InboxTabFilter::AllOrPriority | InboxTabFilter::Other => true,
            InboxTabFilter::Direct => !is_group,
            InboxTabFilter::Groups => is_group,
        };
    }
    match tab {
        InboxTabFilter::AllOrPriority => !is_archived,
        InboxTabFilter::Other => is_archived && !is_hidden,
        InboxTabFilter::Direct => !is_group && !is_archived,
        InboxTabFilter::Groups => is_group && !is_archived,
    }
}

/// Summary metrics for unanswered stranger conversations ("Tin nhắn từ người lạ").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StrangerBoxSummary {
    pub count: usize,
    pub unread_total: usize,
    pub latest_ts: i64,
    pub latest_time: String,
}

/// Returns `true` when `thread` is the Cloud của tôi (`send2me`) thread.
pub fn is_cloud_thread(thread: &Thread, send2me_id: &str) -> bool {
    !thread.is_group
        && ((!send2me_id.is_empty() && thread.id == send2me_id)
            || thread.name.contains("Cloud của tôi"))
}

/// Returns `true` when `thread` is a Zalo Official Account or system account.
pub fn is_oa_or_system_thread(thread: &Thread) -> bool {
    !thread.is_group
        && (thread.presentation.is_oa == Some(true)
            || is_system_or_oa_thread(&thread.id, &thread.name)
            || thread.messages.iter().any(|m| m.oa_card.is_some()))
}

/// Returns `true` when `thread` is a 1-1 stranger conversation (`!friend && !group && !OA && !cloud && !self`).
pub fn is_stranger_thread(
    thread: &Thread,
    friend_ids: &std::collections::HashSet<String>,
    send2me_id: &str,
    own_uin: &str,
) -> bool {
    if thread.is_group || thread.id.is_empty() || thread.id == "0" {
        return false;
    }
    if !own_uin.is_empty() && thread.id == own_uin {
        return false;
    }
    if is_cloud_thread(thread, send2me_id) || is_oa_or_system_thread(thread) {
        return false;
    }
    if thread.presentation.is_friend == Some(true) {
        return false;
    }
    if !friend_ids.is_empty() {
        return !friend_ids.contains(&thread.id);
    }
    match thread.presentation.is_friend {
        Some(v) => !v,
        None => !thread.presentation.contact_name,
    }
}

/// Returns `true` when the local user has sent at least one message in `thread`.
pub fn thread_responded_by_me(thread: &Thread) -> bool {
    thread.presentation.last_outgoing || thread.messages.iter().any(|m| m.is_outgoing)
}

/// Returns `true` when `thread` belongs in the collapsed "Tin nhắn từ người lạ" box (unanswered non-hidden stranger with messages).
pub fn is_in_stranger_box(
    thread: &Thread,
    friend_ids: &std::collections::HashSet<String>,
    send2me_id: &str,
    own_uin: &str,
    is_hidden: bool,
) -> bool {
    if is_hidden {
        return false;
    }
    let has_content = !thread.messages.is_empty() || !thread.preview.trim().is_empty();
    has_content
        && is_stranger_thread(thread, friend_ids, send2me_id, own_uin)
        && !thread_responded_by_me(thread)
}

/// Compute count, total unread badge, and newest timestamp across conversations in the stranger box.
pub fn summarize_stranger_box<F>(
    threads: &[Thread],
    unread_counts: &std::collections::HashMap<String, usize>,
    friend_ids: &std::collections::HashSet<String>,
    send2me_id: &str,
    own_uin: &str,
    mut is_hidden: F,
) -> StrangerBoxSummary
where
    F: FnMut(&Thread) -> bool,
{
    let mut summary = StrangerBoxSummary::default();
    for t in threads {
        let hidden = is_hidden(t);
        if !is_in_stranger_box(t, friend_ids, send2me_id, own_uin, hidden) {
            continue;
        }
        summary.count += 1;
        summary.unread_total += unread_counts.get(&t.id).copied().unwrap_or(0);
        let msg_ts = t
            .messages
            .iter()
            .map(|m| crate::clock::normalize_ts_ms(m.ts))
            .max()
            .unwrap_or(0)
            .max(crate::clock::normalize_ts_ms(t.presentation.last_message_ts));
        if msg_ts >= summary.latest_ts {
            summary.latest_ts = msg_ts;
            if let Some(last_m) = t.messages.last() {
                summary.latest_time = last_m.time.clone();
            } else if !t.time.is_empty() {
                summary.latest_time = t.time.clone();
            }
        }
    }
    summary
}

/// Sum unread message counts across non-hidden archived threads for the "Khác" tab indicator.
pub fn count_other_inbox_unread<F>(
    threads: &[Thread],
    unread_counts: &std::collections::HashMap<String, usize>,
    archived_ids: &std::collections::HashSet<String>,
    mut is_hidden: F,
) -> usize
where
    F: FnMut(&Thread) -> bool,
{
    threads
        .iter()
        .filter(|t| !is_hidden(t) && is_thread_archived_in_set(&t.id, t.is_group, archived_ids))
        .map(|t| unread_counts.get(&t.id).copied().unwrap_or(0))
        .sum()
}

fn parse_json_i64(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok())),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_json_bool(v: Option<&Value>) -> Option<bool> {
    match v? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n
            .as_i64()
            .map(|x| x != 0)
            .or_else(|| n.as_u64().map(|x| x != 0)),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn parse_json_id_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Return whether an archived-chat list snapshot is fresh enough to replace local state.
///
/// Rejects snapshots with an older version than `current_version` so slow background refreshes
/// cannot roll back newer local or server-confirmed mutations.
pub fn should_apply_archived_list_snapshot(current_version: i64, incoming_version: i64) -> bool {
    current_version <= 0 || incoming_version >= current_version
}

fn parse_json_object_or_str(v: &Value) -> Option<std::borrow::Cow<'_, Value>> {
    match v {
        Value::Object(_) => Some(std::borrow::Cow::Borrowed(v)),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') {
                serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .filter(Value::is_object)
                    .map(std::borrow::Cow::Owned)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn check_error_code_on_obj(obj: &serde_json::Map<String, Value>, default_msg: &str) -> Result<()> {
    if let Some(code) = parse_json_i64(obj.get("error_code")) {
        if code != 0 {
            let msg = obj
                .get("error_message")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(default_msg);
            anyhow::bail!("{msg} (mã {code})");
        }
    }
    Ok(())
}

fn check_nested_error_code(resp: &Value, default_msg: &str) -> Result<()> {
    let Some(obj) = resp.as_object() else {
        anyhow::bail!("{default_msg} (phản hồi không hợp lệ)");
    };
    check_error_code_on_obj(obj, default_msg)?;
    if let Some(data_val) = obj.get("data").and_then(parse_json_object_or_str) {
        if let Some(data_obj) = data_val.as_object() {
            check_error_code_on_obj(data_obj, default_msg)?;
        }
        if let Some(inner_val) = data_val.get("data").and_then(parse_json_object_or_str) {
            if let Some(inner_obj) = inner_val.as_object() {
                check_error_code_on_obj(inner_obj, default_msg)?;
            }
        }
    }
    Ok(())
}

fn unwrap_response_payload(resp: &Value) -> std::borrow::Cow<'_, Value> {
    if let Some(data_val) = resp.get("data").and_then(parse_json_object_or_str) {
        if let Some(inner_val) = data_val.get("data").and_then(parse_json_object_or_str) {
            return std::borrow::Cow::Owned(inner_val.into_owned());
        }
        return data_val;
    }
    std::borrow::Cow::Borrowed(resp)
}

fn parse_archived_items_array(arr: &[Value]) -> Vec<ArchivedChatItem> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in arr {
        let Some(raw) = parse_json_id_str(entry.get("id")) else {
            continue;
        };
        let clean = raw_archived_item_id(&raw);
        if clean.is_empty() {
            continue;
        }
        let item_type = match parse_json_i64(entry.get("type")).unwrap_or(0) {
            1 => 1,
            _ => 0,
        };
        if seen.insert((clean.clone(), item_type)) {
            out.push(ArchivedChatItem {
                id: clean,
                item_type,
            });
        }
    }
    out
}

/// Build the inner JSON params for `GET /api/archivedchat/list` (`commandId 12076`).
pub fn build_archived_chat_list_params(version: i64, imei: &str) -> Value {
    json!({
        "version": version,
        "imei": imei,
    })
}

/// Build the inner JSON params for `POST /api/archivedchat/update` (`commandId 12077`).
///
/// `actionType = 0` moves a conversation to "Khác" (archive); `actionType = 1` moves it back
/// to "Ưu tiên" (unarchive).
///
/// # Errors
/// Returns an error when `thread_id` normalizes to an empty or zero identifier.
pub fn build_archived_chat_update_params(
    thread_id: &str,
    is_group: bool,
    archive: bool,
    version: i64,
    imei: &str,
) -> Result<Value> {
    let raw_id = raw_archived_item_id(thread_id);
    if raw_id.is_empty() {
        anyhow::bail!("ID hội thoại không hợp lệ");
    }
    Ok(json!({
        "ids": [{
            "id": raw_id,
            "type": if is_group { 1 } else { 0 },
        }],
        "version": version,
        "actionType": if archive { 0 } else { 1 },
        "imei": imei,
    }))
}

/// Build the inner JSON params for `GET /api/setting/update` (`commandId 12033`).
pub fn build_archived_chat_status_update_params(enabled: bool) -> Value {
    json!({
        "archivedChatStatus": if enabled { 1 } else { 0 },
    })
}

/// Parse a decrypted `GET /api/archivedchat/list` response envelope.
///
/// # Errors
/// Returns an error when the server reports a non-zero `error_code`.
pub fn parse_archived_chat_list(resp: &Value) -> Result<ArchivedChatListSnapshot> {
    check_nested_error_code(resp, "Không thể tải danh sách mục Khác")?;
    let node = unwrap_response_payload(resp);
    let version = parse_json_i64(node.get("version")).unwrap_or(0);
    let items = node
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| parse_archived_items_array(arr));
    Ok(ArchivedChatListSnapshot { items, version })
}

/// Parse a decrypted `POST /api/archivedchat/update` response envelope.
///
/// Handles both `needSync` and `needResync` resync flags.
///
/// # Errors
/// Returns an error when the server reports a non-zero `error_code`.
pub fn parse_archived_chat_update(resp: &Value) -> Result<ArchivedChatUpdateResult> {
    check_nested_error_code(resp, "Không thể cập nhật mục Ưu tiên/Khác")?;
    let node = unwrap_response_payload(resp);
    let version = parse_json_i64(node.get("version")).unwrap_or(0);
    let need_sync = parse_json_bool(node.get("needSync")).unwrap_or(false)
        || parse_json_bool(node.get("needResync")).unwrap_or(false);
    Ok(ArchivedChatUpdateResult { version, need_sync })
}

fn find_archived_status_in_node(node: &Value) -> Option<bool> {
    let candidates = [
        node.get("setting"),
        node.get("privacy_settings"),
        Some(node),
    ];
    for obj in candidates.into_iter().flatten() {
        if let Some(val) = obj
            .get("archived_chat_status")
            .or_else(|| obj.get("archivedChatStatus"))
        {
            if let Some(enabled) = parse_json_bool(Some(val)) {
                return Some(enabled);
            }
        }
    }
    None
}

/// Parse `archived_chat_status` (`0` or `1`) from a decrypted `GET /api/setting/me` response.
///
/// Returns `Ok(None)` when the field is absent from the response.
///
/// # Errors
/// Returns an error when the server reports a non-zero `error_code`.
pub fn parse_archived_chat_status_setting(resp: &Value) -> Result<Option<bool>> {
    check_nested_error_code(resp, "Không thể tải cài đặt tài khoản")?;
    let payload = unwrap_response_payload(resp);
    if let Some(enabled) = find_archived_status_in_node(payload.as_ref()) {
        return Ok(Some(enabled));
    }
    if let Some(data_val) = resp.get("data").and_then(parse_json_object_or_str) {
        if let Some(enabled) = find_archived_status_in_node(data_val.as_ref()) {
            return Ok(Some(enabled));
        }
    }
    Ok(find_archived_status_in_node(resp))
}

fn collect_control_items(data_node: &Value) -> Vec<&Value> {
    let mut candidates = Vec::new();
    if let Some(arr) = data_node.get("controls").and_then(Value::as_array) {
        candidates.extend(arr.iter());
    } else if let Some(arr) = data_node.as_array() {
        for item in arr {
            if let Some(sub) = item.get("controls").and_then(Value::as_array) {
                candidates.extend(sub.iter());
            } else {
                candidates.push(item);
            }
        }
    } else {
        candidates.push(data_node);
    }
    candidates
}

fn unwrap_control_content(item: &Value) -> Option<std::borrow::Cow<'_, Value>> {
    match item.get("content") {
        Some(raw) => parse_json_object_or_str(raw),
        None => parse_json_object_or_str(item),
    }
}

/// Extract `act_type == "archived_chat"` (`act == "update"`) control events from WebSocket
/// (`cmd 601`/`602`/`603`) or `lp_control` payloads.
pub fn extract_archived_chat_controls(data_node: &Value) -> Vec<ArchivedChatControlEvent> {
    let mut out = Vec::new();
    for item in collect_control_items(data_node) {
        let Some(c) = unwrap_control_content(item) else {
            continue;
        };
        if c.get("act_type").and_then(Value::as_str) != Some("archived_chat") {
            continue;
        }
        if c.get("act").and_then(Value::as_str) != Some("update") {
            continue;
        }
        let d = match c.get("data") {
            Some(raw) => {
                let Some(parsed) = parse_json_object_or_str(raw) else {
                    continue;
                };
                parsed
            }
            None => std::borrow::Cow::Borrowed(c.as_ref()),
        };
        let version = parse_json_i64(d.get("version")).unwrap_or(0);
        let items = d
            .get("items")
            .and_then(Value::as_array)
            .map(|arr| parse_archived_items_array(arr))
            .unwrap_or_default();
        out.push(ArchivedChatControlEvent { version, items });
    }
    out
}

/// Extract `archived_chat_status` updates from `act_type == "my_settings"` (`act == "update"`)
/// control events received over WebSocket or `lp_control`.
pub fn extract_archived_chat_status_controls(data_node: &Value) -> Vec<ArchivedChatStatusEvent> {
    let mut out = Vec::new();
    for item in collect_control_items(data_node) {
        let Some(c) = unwrap_control_content(item) else {
            continue;
        };
        if c.get("act_type").and_then(Value::as_str) != Some("my_settings") {
            continue;
        }
        if c.get("act").and_then(Value::as_str) != Some("update") {
            continue;
        }
        let d = match c.get("data") {
            Some(raw) => {
                let Some(parsed) = parse_json_object_or_str(raw) else {
                    continue;
                };
                parsed
            }
            None => std::borrow::Cow::Borrowed(c.as_ref()),
        };
        if let Some(enabled) = find_archived_status_in_node(d.as_ref()) {
            out.push(ArchivedChatStatusEvent { enabled });
        }
    }
    out
}

/// Fetch the archived conversation list via `GET {label}/api/archivedchat/list` (`commandId 12076`).
///
/// Pass `version = 0` to force a full snapshot from the server.
///
/// # Errors
/// Returns an error when not signed in, parameter encryption fails, the HTTP call fails,
/// or Zalo responds with a non-zero `error_code`.
pub async fn get_archived_chat_list(
    s: &Session,
    version: i64,
) -> Result<ArchivedChatListSnapshot> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = build_archived_chat_list_params(version, &s.imei);
    let params = s.encoded_params(&body)?;
    let path = format!("/api/archivedchat/list?{}&params={params}", COMMON_PARAMS);
    let resp = s.get_endpoint("label", &path).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    parse_archived_chat_list(&dec)
}

/// Move a conversation between "Ưu tiên" and "Khác" via `POST {label}/api/archivedchat/update` (`commandId 12077`).
///
/// # Errors
/// Returns an error when not signed in, `thread_id` is invalid, parameter encryption fails,
/// the HTTP call fails, or Zalo responds with a non-zero `error_code`.
pub async fn update_archived_chat_list(
    s: &Session,
    thread_id: &str,
    is_group: bool,
    archive: bool,
    version: i64,
) -> Result<ArchivedChatUpdateResult> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = build_archived_chat_update_params(thread_id, is_group, archive, version, &s.imei)?;
    let params = s.encoded_params(&body)?;
    let path = format!("/api/archivedchat/update?{}", COMMON_PARAMS);
    let resp = s
        .post_endpoint_form("label", &path, format!("params={params}"))
        .await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    parse_archived_chat_update(&dec)
}

/// Fetch account privacy/inbox settings via `GET {wpa_chat}/api/setting/me` (`commandId 12113`).
///
/// # Errors
/// Returns an error when not signed in or the HTTP call fails.
pub async fn get_user_settings(s: &Session) -> Result<Value> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let path = format!("/api/setting/me?{}", COMMON_PARAMS);
    let resp = s.get_endpoint("wpa_chat", &path).await?;
    Ok(s.maybe_decrypt(resp, s.session_key_bytes()).await)
}

/// Fetch the server's `archived_chat_status` setting via `GET {wpa_chat}/api/setting/me`.
///
/// # Errors
/// Returns an error when not signed in, the HTTP call fails, or Zalo returns a non-zero `error_code`.
pub async fn get_archived_chat_status(s: &Session) -> Result<Option<bool>> {
    let dec = get_user_settings(s).await?;
    parse_archived_chat_status_setting(&dec)
}

/// Validate a decrypted `GET /api/setting/update` response envelope for `archivedChatStatus`.
///
/// # Errors
/// Returns an error when the decrypted response is not a JSON object or reports a non-zero `error_code`.
pub fn parse_archived_chat_status_update(resp: &Value) -> Result<()> {
    check_nested_error_code(resp, "Không thể cập nhật cài đặt mục Ưu tiên/Khác")
}

/// Update `archivedChatStatus` (`0` or `1`) via `GET {wpa_chat}/api/setting/update` (`commandId 12033`).
///
/// # Errors
/// Returns an error when not signed in, parameter encryption fails, the HTTP call fails,
/// or Zalo responds with a non-object payload or non-zero `error_code`.
pub async fn update_archived_chat_status(s: &Session, enabled: bool) -> Result<()> {
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let body = build_archived_chat_status_update_params(enabled);
    let params = s.encoded_params(&body)?;
    let path = format!("/api/setting/update?{}&params={params}", COMMON_PARAMS);
    let resp = s.get_endpoint("wpa_chat", &path).await?;
    let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    parse_archived_chat_status_update(&dec)
}

/// Return whether an account-scoped command or event matches the currently active account and activation generation.
pub fn matches_account_activation(
    event_uin: &str,
    event_gen: u64,
    active_uin: &str,
    active_gen: u64,
) -> bool {
    !event_uin.is_empty()
        && !active_uin.is_empty()
        && event_uin == active_uin
        && event_gen == active_gen
}

/// Resolve the effective `split_priority_inbox` preference for `uin` from per-account storage.
///
/// Accounts with no stored entry default to `false` instead of inheriting another account's global value.
pub fn resolve_split_priority_inbox_for_uin(
    uin: Option<&str>,
    by_uin: &std::collections::HashMap<String, bool>,
) -> bool {
    uin.filter(|u| !u.is_empty())
        .and_then(|u| by_uin.get(u).copied())
        .unwrap_or(false)
}

/// Return whether a background archived-status read captured at `start_epoch` is still fresh.
pub fn is_archived_status_epoch_current(start_epoch: u64, current_epoch: u64) -> bool {
    start_epoch == current_epoch
}

/// Drain `rx` sequentially so queued mutations execute strictly in FIFO submission order.
pub async fn process_fifo_channel<T, F, Fut>(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<T>,
    mut handler: F,
) where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    while let Some(item) = rx.recv().await {
        handler(item).await;
    }
}

/// Effect returned when reconciling a `split_priority_inbox` server update or sync event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitPriorityUpdateEffect {
    NoUiChange,
    Apply(bool),
}

/// Tracks optimistic `split_priority_inbox` toggles separately from the last server-confirmed value.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SplitPriorityOptimisticState {
    op_seq: u64,
    confirmed_seq: u64,
    confirmed_baseline: Option<bool>,
}

impl SplitPriorityOptimisticState {
    pub fn has_in_flight(&self) -> bool {
        self.confirmed_baseline.is_some()
    }

    /// Record a new optimistic toggle from `previous`, returning `(rollback_target, op_seq)`.
    pub fn begin_toggle(&mut self, previous: bool) -> (bool, u64) {
        let rollback_target = *self.confirmed_baseline.get_or_insert(previous);
        self.op_seq = self.op_seq.wrapping_add(1);
        (rollback_target, self.op_seq)
    }

    /// Reconcile a write completion while advancing confirmed state on earlier successes.
    pub fn on_update_result(
        &mut self,
        op_seq: u64,
        enabled: bool,
        previous: bool,
        is_ok: bool,
    ) -> SplitPriorityUpdateEffect {
        if !is_ok {
            if self.op_seq == op_seq {
                let rollback = self.confirmed_baseline.take().unwrap_or(previous);
                self.confirmed_seq = op_seq;
                return SplitPriorityUpdateEffect::Apply(rollback);
            }
            return SplitPriorityUpdateEffect::NoUiChange;
        }
        if op_seq > self.confirmed_seq {
            self.confirmed_seq = op_seq;
            if self.op_seq == op_seq {
                self.confirmed_baseline = None;
                return SplitPriorityUpdateEffect::Apply(enabled);
            }
            if self.confirmed_baseline.is_some() {
                self.confirmed_baseline = Some(enabled);
            }
        }
        SplitPriorityUpdateEffect::NoUiChange
    }

    /// Reconcile an authoritative server status sync without overwriting a pending toggle.
    pub fn on_synced(&mut self, enabled: bool) -> SplitPriorityUpdateEffect {
        if self.confirmed_baseline.is_some() {
            self.confirmed_baseline = Some(enabled);
            SplitPriorityUpdateEffect::NoUiChange
        } else {
            SplitPriorityUpdateEffect::Apply(enabled)
        }
    }

    /// Clear pending optimistic state across account switches or sign-out.
    pub fn reset(&mut self) {
        self.op_seq = self.op_seq.wrapping_add(1);
        self.confirmed_seq = self.op_seq;
        self.confirmed_baseline = None;
    }
}

/// Tracks local archived ("Khác") thread membership, server version, and per-thread
/// confirmed rollback baselines for optimistic move reconciliation.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ArchivedMembershipState {
    pub archived_threads: std::collections::HashSet<String>,
    pub version: i64,
    op_seq: std::collections::HashMap<String, u64>,
    confirmed_seq: std::collections::HashMap<String, u64>,
    rollback_baseline: std::collections::HashMap<String, bool>,
}

impl ArchivedMembershipState {
    pub fn is_archived(&self, tid: &str, is_group: bool) -> bool {
        is_thread_archived_in_set(tid, is_group, &self.archived_threads)
    }

    /// Update local membership directly and return `true` when `tid` normalized to a valid key.
    pub fn set_local(&mut self, tid: &str, is_group: bool, archive: bool) -> bool {
        let canonical = canonical_archived_thread_id(tid, is_group);
        if canonical.is_empty() {
            return false;
        }
        if archive {
            self.archived_threads.insert(canonical);
        } else {
            self.archived_threads.remove(&canonical);
        }
        true
    }

    /// Begin an optimistic move for `tid`, returning `(rollback_target, op_seq)`.
    pub fn begin_toggle(&mut self, tid: &str, is_group: bool, archive: bool) -> (bool, u64) {
        let canonical = canonical_archived_thread_id(tid, is_group);
        let current = self.is_archived(tid, is_group);
        let rollback_target = if canonical.is_empty() {
            current
        } else {
            *self
                .rollback_baseline
                .entry(canonical.clone())
                .or_insert(current)
        };
        let next = self
            .op_seq
            .get(&canonical)
            .copied()
            .unwrap_or(0)
            .wrapping_add(1);
        if !canonical.is_empty() {
            self.op_seq.insert(canonical, next);
        }
        self.set_local(tid, is_group, archive);
        (rollback_target, next)
    }

    /// Apply a fresh snapshot while keeping pending UI choices and advancing their confirmed baselines.
    pub fn apply_snapshot_preserving_in_flight(
        &mut self,
        items: Vec<ArchivedChatItem>,
        snapshot_version: i64,
    ) -> bool {
        if !should_apply_archived_list_snapshot(self.version, snapshot_version) {
            return false;
        }
        let in_flight_ui: Vec<(String, bool)> = self
            .rollback_baseline
            .keys()
            .map(|k| (k.clone(), self.archived_threads.contains(k)))
            .collect();
        let server_set: std::collections::HashSet<String> = items
            .into_iter()
            .map(|it| it.to_canonical_thread_id())
            .filter(|id| !id.is_empty())
            .collect();
        for (k, baseline) in &mut self.rollback_baseline {
            *baseline = server_set.contains(k);
        }
        self.archived_threads = server_set;
        for (k, want_archived) in in_flight_ui {
            if want_archived {
                self.archived_threads.insert(k);
            } else {
                self.archived_threads.remove(&k);
            }
        }
        self.version = self.version.max(snapshot_version.max(0));
        true
    }

    /// Apply an `ArchivedChatListSynced` event (`items: None` only advances `version`).
    pub fn apply_synced_list(
        &mut self,
        items: Option<Vec<ArchivedChatItem>>,
        version: i64,
    ) -> bool {
        if !should_apply_archived_list_snapshot(self.version, version) {
            return false;
        }
        if let Some(list) = items {
            self.apply_snapshot_preserving_in_flight(list, version)
        } else {
            if version > self.version {
                self.version = version;
            }
            false
        }
    }

    /// Reconcile an `ArchivedThreadUpdated` completion, keeping `ack_version` separate from
    /// `synced_snapshot`'s own `(items, snapshot_version)`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_thread_updated(
        &mut self,
        thread_id: &str,
        is_group: bool,
        archived: bool,
        previous_archived: bool,
        op_seq: u64,
        ack_version: i64,
        synced_snapshot: Option<(Vec<ArchivedChatItem>, i64)>,
        is_ok: bool,
    ) -> bool {
        let canonical = canonical_archived_thread_id(thread_id, is_group);
        let is_latest = self.op_seq.get(&canonical).copied() == Some(op_seq);
        if !is_ok {
            if is_latest {
                let rollback = self
                    .rollback_baseline
                    .remove(&canonical)
                    .unwrap_or(previous_archived);
                if !canonical.is_empty() {
                    self.confirmed_seq.insert(canonical, op_seq);
                }
                return self.set_local(thread_id, is_group, rollback);
            }
            return false;
        }
        if ack_version > self.version {
            self.version = ack_version;
        }
        let prev_confirmed = self.confirmed_seq.get(&canonical).copied().unwrap_or(0);
        if is_latest {
            self.rollback_baseline.remove(&canonical);
            if !canonical.is_empty() && op_seq > prev_confirmed {
                self.confirmed_seq.insert(canonical, op_seq);
            }
            if let Some((list, snap_ver)) = synced_snapshot {
                if self.apply_snapshot_preserving_in_flight(list, snap_ver) {
                    return true;
                }
            }
            self.set_local(thread_id, is_group, archived)
        } else {
            if !canonical.is_empty() && op_seq > prev_confirmed {
                self.confirmed_seq.insert(canonical.clone(), op_seq);
                if let Some(baseline) = self.rollback_baseline.get_mut(&canonical) {
                    *baseline = archived;
                }
            }
            if let Some((list, snap_ver)) = synced_snapshot {
                return self.apply_snapshot_preserving_in_flight(list, snap_ver);
            }
            false
        }
    }

    /// Remove a group after leaving it and clear any pending rollback state for that group.
    pub fn on_group_left(&mut self, group_id: &str) -> bool {
        let canonical = canonical_archived_thread_id(group_id, true);
        if !canonical.is_empty() {
            self.rollback_baseline.remove(&canonical);
            self.op_seq.remove(&canonical);
            self.confirmed_seq.remove(&canonical);
        }
        self.set_local(group_id, true, false)
    }

    /// Reset all per-account archived membership state across account switches or sign-out.
    pub fn reset(&mut self) {
        self.archived_threads.clear();
        self.version = 0;
        self.op_seq.clear();
        self.confirmed_seq.clear();
        self.rollback_baseline.clear();
    }
}

/// Outcome of validating a resync snapshot fetched after `needSync`/`needResync`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchivedResyncEval {
    Apply {
        items: Vec<ArchivedChatItem>,
        snapshot_version: i64,
    },
    StillPending,
}

/// Validate a resync snapshot against `required_version` using the snapshot's own version.
pub fn evaluate_archived_resync_snapshot(
    required_version: i64,
    snap: ArchivedChatListSnapshot,
) -> ArchivedResyncEval {
    match snap.items {
        Some(items) if should_apply_archived_list_snapshot(required_version, snap.version) => {
            ArchivedResyncEval::Apply {
                items,
                snapshot_version: snap.version,
            }
        }
        _ => ArchivedResyncEval::StillPending,
    }
}

/// Return whether a background archived-list sync response should advance state and notify GUI.
///
/// Suppresses itemless responses while a resync is pending so GUI's snapshot version cannot
/// advance ahead of the worker's `ARCHIVED_CHAT_VERSION` and reject a subsequent item-bearing
/// resync snapshot that satisfies `pending_resync_version`.
pub fn should_emit_archived_list_sync(
    current_version: i64,
    pending_resync_version: Option<i64>,
    incoming_version: i64,
    has_items: bool,
) -> bool {
    if !has_items && pending_resync_version.is_some() {
        return false;
    }
    let min_ver = current_version.max(pending_resync_version.unwrap_or(0));
    should_apply_archived_list_snapshot(min_ver, incoming_version)
}

/// Tracks an unfinished server-requested archived-list resync across coalesced retries
/// and account activation changes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ArchivedResyncState {
    pending_min_version: Option<i64>,
    activation_gen: u64,
    active_retry_id: Option<u64>,
    next_retry_id: u64,
}

impl ArchivedResyncState {
    pub const fn new() -> Self {
        Self {
            pending_min_version: None,
            activation_gen: 0,
            active_retry_id: None,
            next_retry_id: 0,
        }
    }

    /// Record a pending resync requirement for `activation_gen` without spawning a retry loop.
    pub fn record_pending(&mut self, required_version: i64, activation_gen: u64) {
        if activation_gen < self.activation_gen {
            return;
        }
        if self.activation_gen != activation_gen {
            self.pending_min_version = None;
            self.active_retry_id = None;
            self.activation_gen = activation_gen;
        }
        let req = required_version.max(0);
        self.pending_min_version = Some(
            self.pending_min_version
                .map_or(req, |existing| existing.max(req)),
        );
    }

    /// Mark a resync as pending for `activation_gen` at `required_version`.
    ///
    /// Returns `Some(retry_id)` when the caller should spawn a coalesced retry loop, or `None`
    /// when an active retry loop is already running for this activation or `activation_gen` is stale.
    pub fn mark_pending(&mut self, required_version: i64, activation_gen: u64) -> Option<u64> {
        if activation_gen < self.activation_gen {
            return None;
        }
        self.record_pending(required_version, activation_gen);
        if self.active_retry_id.is_none() {
            self.next_retry_id = self.next_retry_id.wrapping_add(1).max(1);
            let retry_id = self.next_retry_id;
            self.active_retry_id = Some(retry_id);
            Some(retry_id)
        } else {
            None
        }
    }

    /// Return the required minimum snapshot version if a resync is pending for `activation_gen`.
    pub fn pending_version(&self, activation_gen: u64) -> Option<i64> {
        (self.activation_gen == activation_gen)
            .then_some(self.pending_min_version)
            .flatten()
    }

    /// Return the active retry loop token if one is running for `activation_gen`.
    pub fn active_retry_id(&self, activation_gen: u64) -> Option<u64> {
        (self.activation_gen == activation_gen)
            .then_some(self.active_retry_id)
            .flatten()
    }

    /// Clear the pending resync when an item-bearing snapshot satisfies the pending version.
    ///
    /// Preserves `active_retry_id` ownership so an uncancelled sleeping loop cannot collide
    /// with a newly spawned retry; callers that abort the active task should also call
    /// [`Self::cancel_active_retry`].
    pub fn complete_with_snapshot(
        &mut self,
        activation_gen: u64,
        snapshot_version: i64,
        has_items: bool,
    ) -> bool {
        if self.activation_gen != activation_gen {
            return false;
        }
        match self.pending_min_version {
            Some(required) => {
                if has_items && should_apply_archived_list_snapshot(required, snapshot_version) {
                    self.pending_min_version = None;
                    true
                } else {
                    false
                }
            }
            None => true,
        }
    }

    /// Release the active retry slot after the caller has cancelled the running retry task.
    pub fn cancel_active_retry(&mut self, activation_gen: u64) {
        if self.activation_gen == activation_gen {
            self.active_retry_id = None;
        }
    }

    /// Mark the coalesced retry loop `retry_id` as stopped while preserving any unsatisfied
    /// pending version. Ignores stale completions from superseded retry loops.
    pub fn finish_retry_loop(&mut self, activation_gen: u64, retry_id: u64) -> bool {
        if self.activation_gen == activation_gen && self.active_retry_id == Some(retry_id) {
            self.active_retry_id = None;
            true
        } else {
            false
        }
    }

    /// Cancel any pending resync and retry loop when the active account activation changes.
    pub fn reset_for_activation(&mut self, activation_gen: u64) {
        if activation_gen < self.activation_gen {
            return;
        }
        self.pending_min_version = None;
        self.active_retry_id = None;
        self.activation_gen = activation_gen;
    }
}

#[cfg(test)]
mod attachment_tests {
    use super::*;

    #[test]
    fn resolve_attachment_file_name_strips_trailing_size_suffix() {
        assert_eq!(
            resolve_attachment_file_name(
                Some("Flight Booking CTA Preference Test Report.pdf (183.1 KB)"),
                "[Tập tin] Flight Booking CTA Preference Test Report.pdf",
                "https://cdn.example.com/renewMedia?foo=1",
            ),
            "Flight Booking CTA Preference Test Report.pdf"
        );
        assert_eq!(
            resolve_attachment_file_name(
                Some("4B-Trees2.ppt (1.4 MB)"),
                "[Tập tin] 4B-Trees2.ppt",
                "https://cdn.example.com/file.ppt",
            ),
            "4B-Trees2.ppt"
        );
        assert_eq!(
            resolve_attachment_file_name(
                None,
                "[Tập tin] tiny.txt (512 B)",
                "https://cdn.example.com/renewMedia",
            ),
            "tiny.txt"
        );
        assert_eq!(
            resolve_attachment_file_name(
                Some("archive.tar.gz (2.0 GB)"),
                "",
                "",
            ),
            "archive.tar.gz"
        );
    }

    #[test]
    fn resolve_attachment_file_name_keeps_legitimate_parentheses() {
        assert_eq!(
            resolve_attachment_file_name(Some("report (final).pdf"), "", ""),
            "report (final).pdf"
        );
        assert_eq!(
            resolve_attachment_file_name(Some("photo (2).jpg"), "", ""),
            "photo (2).jpg"
        );
        assert_eq!(
            resolve_attachment_file_name(Some("report.pdf (copy)"), "", ""),
            "report.pdf (copy)"
        );
        assert_eq!(
            resolve_attachment_file_name(Some("Tin nhắn thoại (00:15)"), "", ""),
            "Tin nhắn thoại (00_15)"
        );
        assert_eq!(
            resolve_attachment_file_name(Some("Hình ảnh (1200×800 · 1.2 MB)"), "", ""),
            "Hình ảnh (1200×800 · 1.2 MB)"
        );
    }

    #[test]
    fn roster_membership_delta_never_removes_on_empty_fetch() {
        let cached: std::collections::HashSet<String> =
            ["a".to_string(), "b".to_string()].into_iter().collect();
        assert_eq!(
            roster_membership_delta(&cached, &std::collections::HashSet::new()),
            (Vec::new(), Vec::new()),
            "an empty fetch is a failed/absent response, not an empty roster"
        );
    }

    #[test]
    fn roster_membership_delta_reports_added_removed_and_identical() {
        let cached: std::collections::HashSet<String> =
            ["a".to_string(), "b".to_string()].into_iter().collect();
        let fetched: std::collections::HashSet<String> =
            ["b".to_string(), "c".to_string()].into_iter().collect();
        assert_eq!(
            roster_membership_delta(&cached, &fetched),
            (vec!["c".to_string()], vec!["a".to_string()])
        );
        assert_eq!(
            roster_membership_delta(&cached, &cached),
            (Vec::new(), Vec::new())
        );
    }

    #[test]
    fn attachment_file_extension_handles_size_suffix_and_edge_cases() {
        assert_eq!(
            attachment_file_extension("Flight Booking CTA Preference Test Report.pdf (183.1 KB)"),
            "pdf"
        );
        assert_eq!(attachment_file_extension("4B-Trees2.ppt (1.4 MB)"), "ppt");
        assert_eq!(attachment_file_extension("tiny.TXT (512 B)"), "txt");
        assert_eq!(attachment_file_extension("report (final).pdf"), "pdf");
        assert_eq!(attachment_file_extension("pdf"), "");
        assert_eq!(attachment_file_extension("README"), "");
        assert_eq!(attachment_file_extension(".gitignore"), "");
        assert_eq!(attachment_file_extension("file."), "");
    }

    #[test]
    fn send_kind_resolves_upload_branch() {
        assert_eq!(resolve_send_branch(SendKind::Auto, "png"), (true, false));
        assert_eq!(resolve_send_branch(SendKind::Auto, "mp4"), (false, true));
        assert_eq!(resolve_send_branch(SendKind::Auto, "pdf"), (false, false));
        assert_eq!(resolve_send_branch(SendKind::File, "png"), (false, false));
        assert_eq!(resolve_send_branch(SendKind::Photo, "pdf"), (true, false));
        assert_eq!(resolve_send_branch(SendKind::Video, "png"), (false, true));
    }

    #[test]
    fn video_duration_from_content_reads_params_in_both_shapes() {
        // `content.params` may arrive as an object or as a JSON string.
        assert_eq!(
            video_duration_ms_from_content(&serde_json::json!({
                "params": {"duration": 34567, "video_width": 640}
            })),
            Some(34567)
        );
        assert_eq!(
            video_duration_ms_from_content(&serde_json::json!({
                "params": "{\"duration\": \"12000\"}"
            })),
            Some(12000)
        );
        assert_eq!(
            video_duration_ms_from_content(&serde_json::json!({"params": {"dur": 8000.4}})),
            Some(8000)
        );
        assert_eq!(
            video_duration_ms_from_content(&serde_json::json!({"duration": 9000})),
            Some(9000)
        );
        // Missing, zero or negative durations never produce a badge value.
        assert_eq!(
            video_duration_ms_from_content(&serde_json::json!({"params": {}})),
            None
        );
        assert_eq!(
            video_duration_ms_from_content(&serde_json::json!({"params": {"duration": 0}})),
            None
        );
        assert_eq!(
            video_duration_ms_from_content(&serde_json::json!({"params": {"duration": -1}})),
            None
        );
    }
}

#[cfg(test)]
mod avatar_freshness_tests {
    use super::*;

    const AVATAR_V1: &str = "https://avatar.example.com/p/abc123456789.jpg?time=100&key=a";
    const AVATAR_V2: &str = "https://avatar.example.com/p/abc123456789.jpg?time=200&key=b";
    const OTHER_AVATAR: &str = "https://avatar.example.com/p/fff987654321.jpg?time=200";

    #[test]
    fn same_file_key_with_newer_token_replaces_avatar() {
        assert!(should_replace_avatar(Some(AVATAR_V1), Some(AVATAR_V2)));
        assert!(!should_replace_avatar(Some(AVATAR_V2), Some(AVATAR_V1)));
        assert!(!should_replace_avatar(Some(AVATAR_V1), Some(AVATAR_V1)));
    }

    #[test]
    fn avatar_url_is_fresher_requires_same_file_and_newer_token() {
        assert!(avatar_url_is_fresher(Some(AVATAR_V1), Some(AVATAR_V2)));
        assert!(!avatar_url_is_fresher(Some(AVATAR_V2), Some(AVATAR_V1)));
        assert!(!avatar_url_is_fresher(Some(AVATAR_V1), Some(OTHER_AVATAR)));
        assert!(!avatar_url_is_fresher(None, Some(AVATAR_V2)));
        assert!(!avatar_url_is_fresher(Some(AVATAR_V1), Some("")));
    }

    fn thread_with_name(id: &str, name: &str) -> Thread {
        Thread {
            id: id.to_string(),
            name: name.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn profile_name_adopts_real_rename_but_never_downgrades() {
        let mut t = thread_with_name("u1", "Tên cũ");
        adopt_profile_thread_name(&mut t, "Tên mới");
        assert_eq!(t.name, "Tên mới");

        let mut generic = thread_with_name("u1", "Tên mới");
        adopt_profile_thread_name(&mut generic, "Người dùng abc");
        assert_eq!(
            generic.name, "Tên mới",
            "generic names never downgrade a real one"
        );

        let mut placeholder = thread_with_name("u1", "Người dùng u1");
        adopt_profile_thread_name(&mut placeholder, "");
        assert_eq!(placeholder.name, "Người dùng u1", "empty names are ignored");
    }

    #[test]
    fn profile_name_keeps_local_contact_alias() {
        let mut t = thread_with_name("u1", "Alias của tôi");
        t.presentation.contact_name = true;
        adopt_profile_thread_name(&mut t, "Tên trên Zalo");
        assert_eq!(t.name, "Alias của tôi");
    }
}

#[cfg(test)]
mod thread_list_index_tests {
    use super::*;

    /// Former O(N^2) implementation, kept verbatim as the behavioural reference.
    fn naive_deduplicate_threads(
        threads: &mut Vec<Thread>,
        authoritative_ids: Option<&std::collections::HashSet<String>>,
    ) {
        let mut merged: Vec<Thread> = Vec::with_capacity(threads.len());
        for mut t in threads.drain(..) {
            if t.id.is_empty() || t.id == "0" {
                continue;
            }
            if t.is_group {
                let cid = canonical_group_id(&t.id);
                if cid.is_empty() {
                    continue;
                }
                t.id = cid;
            }
            t.messages.retain(|m| m.text != "sendBubbleMessage");
            if let Some(newest) = t.messages.last() {
                if !newest.text.is_empty()
                    && (t.preview.is_empty() || t.preview == "sendBubbleMessage")
                {
                    t.preview = newest.text.replace('\n', " ");
                    t.time = newest.time.clone();
                }
            }
            if let Some(existing) = merged.iter_mut().find(|e| {
                if e.id == t.id {
                    return true;
                }
                if let Some(auth) = authoritative_ids {
                    if is_authoritative(auth, e) && is_authoritative(auth, &t) {
                        return false;
                    }
                }
                threads_represent_same_contact(e, &t)
            }) {
                let incoming_auth = if let Some(auth) = authoritative_ids {
                    is_authoritative(auth, &t) && !is_authoritative(auth, existing)
                } else {
                    let t_time = avatar_url_time(t.avatar.as_deref());
                    let e_time = avatar_url_time(existing.avatar.as_deref());
                    if t_time != e_time {
                        t_time > e_time
                    } else {
                        true
                    }
                };
                merge_thread_into(existing, t, incoming_auth);
            } else {
                merged.push(t);
            }
        }
        let cloud_msg_ids: std::collections::HashSet<String> = merged
            .iter()
            .filter(|t| t.name.contains("Cloud của tôi"))
            .flat_map(|t| t.messages.iter())
            .filter_map(|m| {
                if !m.id.is_empty() && !m.id.starts_with("out_") && !m.id.starts_with("local_") {
                    Some(m.id.clone())
                } else {
                    None
                }
            })
            .collect();
        if !cloud_msg_ids.is_empty() {
            for t in merged.iter_mut() {
                if !t.name.contains("Cloud của tôi") {
                    let before = t.messages.len();
                    t.messages.retain(|m| !cloud_msg_ids.contains(&m.id));
                    if t.messages.len() != before {
                        if let Some(newest) = t.messages.last() {
                            t.preview = newest.text.replace('\n', " ");
                            t.time = newest.time.clone();
                        } else {
                            t.preview.clear();
                            t.time.clear();
                        }
                    }
                }
            }
        }
        for t in merged.iter_mut() {
            repair_thread_quote_replies(&mut t.messages);
        }
        *threads = merged;
    }

    fn avatar_url(key: usize, time: i64) -> String {
        format!("https://cdn.example/avatar/s120/{key:012}.jpg?time={time}")
    }

    fn message(id: &str, ts: i64, text: &str) -> ChatMessage {
        ChatMessage {
            id: id.to_string(),
            ts,
            time: format!("t{ts}"),
            text: text.to_string(),
            sender: "sender".to_string(),
            ..Default::default()
        }
    }

    /// Deterministic 10k-thread corpus: exact id duplicates, shared-avatar contacts,
    /// generic names, groups, cloud threads and unique contacts, with no randomness source.
    fn fixture() -> Vec<Thread> {
        let mut threads = Vec::with_capacity(10_000);
        for i in 0..10_000usize {
            let base = i / 10;
            let slot = i % 10;
            let (id, name, avatar, is_group): (String, String, Option<String>, bool) = match slot {
                0 | 1 => (format!("u{base}"), format!("Contact {base}"), None, false),
                2 => (
                    format!("u{base}-alt"),
                    format!("Contact {base}"),
                    Some(avatar_url(base, base as i64)),
                    false,
                ),
                3 => (
                    format!("x{base}"),
                    format!("Người dùng {base}"),
                    Some(avatar_url(base, base as i64 + 1)),
                    false,
                ),
                4 => (
                    format!("g{base}"),
                    format!("Group {base}"),
                    Some(avatar_url(base, base as i64)),
                    true,
                ),
                5 => (
                    format!("cloud{}", base % 5),
                    "Cloud của tôi".to_string(),
                    None,
                    false,
                ),
                6 | 7 => (format!("u{i}"), format!("Unique {i}"), None, false),
                8 => (
                    format!("g{i}"),
                    format!("Nhóm {i}"),
                    Some(avatar_url(900_000 + i, i as i64)),
                    true,
                ),
                _ => (
                    format!("u{i}"),
                    String::new(),
                    Some(avatar_url(800_000 + i, i as i64)),
                    false,
                ),
            };
            let messages = if i % 3 == 0 {
                vec![
                    message(&format!("m{i}-a"), i as i64, &format!("hello {i}")),
                    message(&format!("m{i}-b"), i as i64 + 1, &format!("reply {i}")),
                ]
            } else {
                vec![message(&format!("m{i}"), i as i64, &format!("msg {i}"))]
            };
            threads.push(Thread {
                presentation: SidebarPresentation {
                    last_message_ts: i as i64 + 1,
                    ..Default::default()
                },
                unread: Default::default(),
                id,
                name,
                preview: String::new(),
                time: String::new(),
                avatar,
                is_group,
                messages,
                vanish: None,
            });
        }
        threads
    }

    fn assert_same_threads(indexed: &[Thread], naive: &[Thread]) {
        let indexed_ids: Vec<&str> = indexed.iter().map(|t| t.id.as_str()).collect();
        let naive_ids: Vec<&str> = naive.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            indexed_ids, naive_ids,
            "thread order and ids must match the reference"
        );
        for (pos, (a, b)) in indexed.iter().zip(naive.iter()).enumerate() {
            assert_eq!(
                format!("{a:?}"),
                format!("{b:?}"),
                "thread {pos} differs from the reference"
            );
        }
    }

    #[test]
    fn dedupe_index_matches_naive_reference_on_10k_threads() {
        let mut indexed = fixture();
        let mut naive = fixture();
        deduplicate_threads(&mut indexed, None);
        naive_deduplicate_threads(&mut naive, None);
        assert_same_threads(&indexed, &naive);
    }

    #[test]
    fn dedupe_index_matches_naive_reference_with_authoritative_ids() {
        let auth: std::collections::HashSet<String> = (0..10_000usize)
            .filter(|i| i % 3 == 0)
            .map(|i| format!("u{i}"))
            .collect();
        let mut indexed = fixture();
        let mut naive = fixture();
        deduplicate_threads(&mut indexed, Some(&auth));
        naive_deduplicate_threads(&mut naive, Some(&auth));
        assert_same_threads(&indexed, &naive);
    }

    #[test]
    fn dedupe_keeps_first_seen_slot_and_authoritative_id() {
        let threads = vec![
            Thread {
                id: "a".into(),
                name: "One".into(),
                ..Default::default()
            },
            Thread {
                id: "b".into(),
                name: "Two".into(),
                ..Default::default()
            },
            Thread {
                id: "a".into(),
                name: "One newer".into(),
                ..Default::default()
            },
        ];
        let auth: std::collections::HashSet<String> =
            ["a".to_string(), "b".to_string()].into_iter().collect();
        let mut indexed = threads.clone();
        let mut naive = threads;
        deduplicate_threads(&mut indexed, Some(&auth));
        naive_deduplicate_threads(&mut naive, Some(&auth));
        assert_same_threads(&indexed, &naive);
        assert_eq!(indexed.len(), 2);
        assert_eq!(indexed[0].id, "a");
        assert_eq!(indexed[1].id, "b");
    }
}

#[cfg(test)]
mod upload_monitor_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn monitor_reports_progress_and_stops_when_cancelled() {
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let monitor = UploadMonitor::new(cancel.clone(), move |p| {
            sink.lock().unwrap().push(p);
        });
        monitor.report(UploadChunkProgress {
            done_chunks: 1,
            total_chunks: 2,
            done_bytes: 512,
            total_bytes: 1024,
        });
        assert!(monitor.check_cancel().is_ok());
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        let err = monitor.check_cancel().expect_err("cancelled upload");
        assert!(err.downcast_ref::<UploadCancelled>().is_some());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}

#[cfg(test)]
mod sender_fetch_safety_tests {
    use super::*;

    #[test]
    fn public_urls_pass_the_sender_fetch_gate() {
        for url in [
            "https://example.com/page?a=1",
            "http://cdn.example.com/img.jpg",
            "HTTPS://EXAMPLE.COM/IMG.JPG",
            "https://example.com:443/img.jpg",
            "http://8.8.8.8/img.jpg",
            "http://172.32.0.1/img.jpg",
            "https://stc-chat.zdn.vn/images/stickers/default/thumb/1.png",
            "https://[2606:4700:4700::1111]/img.jpg",
            "https://exam\tple.com/img.jpg",
        ] {
            assert!(is_safe_external_image_url(url), "expected allowed: {url}");
        }
    }

    #[test]
    fn private_and_encoded_targets_fail_the_sender_fetch_gate() {
        for url in [
            "http://192.168.1.10/img.jpg",
            "http://10.0.0.5/img.jpg",
            "http://172.16.0.5/img.jpg",
            "http://172.31.255.1/img.jpg",
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:8080/img.jpg",
            "http://127.5.0.9/img.jpg",
            "http://0.0.0.0/img.jpg",
            "http://100.64.0.1/img.jpg",
            "http://localhost/img.jpg",
            "http://localhost./img.jpg",
            "http://service.localhost/img.jpg",
            "http://printer.local/img.jpg",
            "http://[::1]/img.jpg",
            "http://[::]/img.jpg",
            "http://[fe80::1]/img.jpg",
            "http://[fd00::1]/img.jpg",
            "http://[::ffff:192.168.0.1]/img.jpg",
            "http://2130706433/img.jpg",
            "http://0177.0.0.1/img.jpg",
            "http://127.1/img.jpg",
            "http://0x7f000001/img.jpg",
            "https://user@example.com/img.jpg",
            "https://example.com@192.168.1.10/img.jpg",
            "https://user:pass@10.0.0.5/img.jpg",
            "ftp://example.com/img.jpg",
            "file:///etc/passwd",
            "gopher://example.com/img.jpg",
            "",
            "https://127.0.0\t.1/img.jpg",
            "https://127.0.0\n.1/img.jpg",
            "https://127.0.0.1\t/img.jpg",
            "https://127.0.0.1%09@example.com/img.jpg",
            "https://example.com%09@127.0.0.1/img.jpg",
            "https://127.0.0.1\t@example.com/img.jpg",
            "http://2852039166/latest/meta-data/",
            "http://0x7f.0.0.1/img.jpg",
            "http://0177.0.0.01/img.jpg",
            "http://127.0.0.1./img.jpg",
            "http://[::ffff:7f00:1]/img.jpg",
            "http://[0:0:0:0:0:ffff:127.0.0.1]/img.jpg",
        ] {
            assert!(!is_safe_external_image_url(url), "expected denied: {url}");
        }
    }

    #[test]
    fn redirect_targets_use_the_same_gate() {
        let public = reqwest::Url::parse("https://example.com/next").unwrap();
        let private = reqwest::Url::parse("http://169.254.169.254/latest/meta-data/").unwrap();
        assert!(sender_fetch_redirect_allowed(&public));
        assert!(!sender_fetch_redirect_allowed(&private));
    }

    #[test]
    fn opengraph_fixture_extracts_title_thumb_and_site() {
        let html = "<html><head>\
            <meta property=\"og:title\" content=\"Tin tức &amp; sự kiện\">\
            <meta property=\"og:image\" content=\"https://cdn.example.com/cover.jpg\">\
            <meta property=\"og:site_name\" content=\"Example News\">\
            </head><body></body></html>";
        let meta = parse_opengraph_html(html, "https://example.com/story");
        assert_eq!(meta.title, "Tin tức & sự kiện");
        assert_eq!(meta.thumb, "https://cdn.example.com/cover.jpg");
        assert_eq!(meta.src, "Example News");
    }

    #[test]
    fn opengraph_private_thumb_is_dropped() {
        let html = "<head><meta property=\"og:title\" content=\"T\">\
            <meta property=\"og:image\" content=\"http://192.168.1.10/cover.jpg\"></head>";
        let meta = parse_opengraph_html(html, "https://example.com/story");
        assert_eq!(meta.title, "T");
        assert_eq!(meta.thumb, "");
    }

    #[test]
    fn resolved_addrs_gate_requires_nonempty_all_public() {
        let public_v4: std::net::IpAddr = "8.8.8.8".parse().unwrap();
        let public_v6: std::net::IpAddr = "2606:4700:4700::1111".parse().unwrap();
        let private_v4: std::net::IpAddr = "192.168.1.10".parse().unwrap();
        let metadata_v4: std::net::IpAddr = "169.254.169.254".parse().unwrap();
        let mapped_loopback: std::net::IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let ula_v6: std::net::IpAddr = "fd00::1".parse().unwrap();
        assert!(resolved_addrs_all_public(&[public_v4, public_v6]));
        assert!(resolved_addrs_all_public(&[public_v4]));
        assert!(!resolved_addrs_all_public(&[public_v4, private_v4]));
        assert!(!resolved_addrs_all_public(&[public_v4, metadata_v4]));
        assert!(!resolved_addrs_all_public(&[mapped_loopback]));
        assert!(!resolved_addrs_all_public(&[public_v6, ula_v6]));
        assert!(!resolved_addrs_all_public(&[]));
    }

    #[test]
    fn zalo_photo_cdn_url_requires_trusted_host_and_parsed_image_path() {
        for url in [
            "https://photo-stal-30.zdn.vn/no/p1.jpg",
            "https://f2005-zpcloud.zdn.vn/photo/abc123.jpg",
            "https://img.zadn.vn/photo.JPG?w=100",
            "HTTPS://IMG.ZADN.VN/PHOTO.PNG",
            "https://img.zadn.vn:443/photo.webp",
            "http://img.zadn.vn/photo.jpg",
            "https://stc-chat.zdn.vn/images/stickers/default/thumb/1.png",
            "https://img.zadn.vn/a.jpg?next=.pdf",
            "https://s120-ava-avatar.zdn.vn/0123456789.jpg?time=111",
            "https://f63-zpsocial.zadn.vn/photo/img101.jxl",
        ] {
            assert!(is_zalo_photo_cdn_url(url), "expected allowed: {url}");
        }
        for url in [
            "https://zdn.vn@evil.example/x.jpg",
            "https://img.zdn.vn@evil.example/x.jpg",
            "https://evil.example/?zdn.vn/jpg/x",
            "https://evil.example/x.jpg",
            "https://evil.example/photo-stal/x.jpg",
            "https://user@img.zdn.vn/x.jpg",
            "https://user:pass@img.zdn.vn/x.jpg",
            "https://img.zdn.vn/x?format=.jpg",
            "https://img.zdn.vn/x.pdf?x=.jpg",
            "https://img.zdn.vn/x.jpg/extra",
            "https://img.zdn.vn/jpg/abc123",
            "https://img.zdn.vn:8443/x.jpg",
            "http://img.zadn.vn:8080/x.jpg",
            "https://zdn.vn.evil.example/x.jpg",
            "https://evilzdn.vn/x.jpg",
            "https://img.zdn.vn./x.jpg",
            "https://img.zdn.vn/renewmedia/x.jpg",
            "https://img.zdn.vn/x.mp4",
            "ftp://img.zdn.vn/x.jpg",
            "local:///tmp/photo.jpg",
            "https://[2606:4700:4700::1111]/x.jpg",
            "",
        ] {
            assert!(!is_zalo_photo_cdn_url(url), "expected denied: {url}");
        }
    }

    #[test]
    fn direct_image_url_requires_public_host_and_parsed_image_path() {
        for url in [
            "https://example.com/cat.JPG?size=2",
            "https://media.giphy.com/media/abc123/giphy.gif",
            "http://cdn.example.com/a/b.webp",
            "HTTPS://EXAMPLE.COM/IMG.PNG",
        ] {
            assert!(is_direct_image_url(url), "expected allowed: {url}");
        }
        for url in [
            "https://example.com/cat?format=.jpg",
            "https://127.0.0.1/cat.jpg",
            "https://user@example.com/cat.jpg",
            "https://example.com/cat.pdf",
            "https://example.com/renewmedia/cat.jpg",
            "https://localhost/cat.jpg",
            "https://example.com/cat.jpg/extra",
            "ftp://example.com/cat.jpg",
            "",
        ] {
            assert!(!is_direct_image_url(url), "expected denied: {url}");
        }
    }

    #[test]
    fn image_file_helper_uses_bare_name_extension_only() {
        assert!(path_looks_like_image_file("abc123.jpg"));
        assert!(path_looks_like_image_file("photo.PNG?size=2"));
        assert!(path_looks_like_image_file("dir/photo.webp#frag"));
        assert!(!path_looks_like_image_file("report.pdf"));
        assert!(!path_looks_like_image_file("hashname"));
        assert!(!path_looks_like_image_file("photo.pdf.jpg.exe"));
    }

    #[test]
    fn sender_fetch_hop_decision_uses_url_and_addr_set() {
        let public_ip: std::net::IpAddr = "8.8.8.8".parse().unwrap();
        let private_ip: std::net::IpAddr = "192.168.1.10".parse().unwrap();
        let public_url = reqwest::Url::parse("https://example.com/img.jpg").unwrap();
        assert!(sender_fetch_hop_allowed(&public_url, &[public_ip]));
        assert!(!sender_fetch_hop_allowed(
            &public_url,
            &[public_ip, private_ip]
        ));
        assert!(!sender_fetch_hop_allowed(&public_url, &[]));
        let private_url = reqwest::Url::parse("http://192.168.1.10/img.jpg").unwrap();
        assert!(!sender_fetch_hop_allowed(&private_url, &[private_ip]));
        assert!(!sender_fetch_hop_allowed(&private_url, &[public_ip]));
        let userinfo_url = reqwest::Url::parse("https://user@example.com/img.jpg").unwrap();
        assert!(!sender_fetch_hop_allowed(&userinfo_url, &[public_ip]));
        let localhost_url = reqwest::Url::parse("https://localhost/img.jpg").unwrap();
        assert!(!sender_fetch_hop_allowed(&localhost_url, &[public_ip]));
    }

    #[tokio::test]
    async fn sender_url_hop_gate_judges_ip_literals_without_dns() {
        let public_literal = reqwest::Url::parse("https://8.8.8.8/img.jpg").unwrap();
        assert!(sender_url_hop_allowed(&public_literal).await);
        let private_literal = reqwest::Url::parse("http://10.0.0.5/img.jpg").unwrap();
        assert!(!sender_url_hop_allowed(&private_literal).await);
        assert!(external_host_resolves_public("https://8.8.8.8/img.jpg").await);
        assert!(!external_host_resolves_public("http://127.0.0.1/img.jpg").await);
        assert!(!external_host_resolves_public("not a url").await);
    }

    #[test]
    fn scrape_cap_is_two_html_limits() {
        assert_eq!(
            LINK_PREVIEW_MAX_BYTES,
            2 * crate::media_resources::HTML_LIMIT
        );
        assert_eq!(LINK_PREVIEW_MAX_BYTES, 256 * 1024);
    }
}
mod gif_tests {
    use super::*;

    fn sample_gif() -> GifItem {
        GifItem {
            id: "abc123".to_string(),
            thumb: "https://media.giphy.com/media/abc123/giphy-downsized.gif".to_string(),
            href: "https://media.giphy.com/media/abc123/giphy.gif".to_string(),
            width: 480,
            height: 270,
            preview_url: Some(
                "https://media.giphy.com/media/abc123/giphy-preview.gif".to_string(),
            ),
            hd_url: None,
        }
    }

    fn gif_wire(msg_type: Value) -> Value {
        json!({
            "msgId": "9001",
            "cliMsgId": "1700000000000001",
            "msgType": msg_type,
            "uidFrom": "2002",
            "dName": "Người gửi",
            "ts": 1700000000000_i64,
            "content": {
                "oriUrl": "https://media.giphy.com/media/abc123/giphy.gif",
                "normalUrl": "https://media.giphy.com/media/abc123/giphy-downsized.gif",
                "thumbUrl": "https://media.giphy.com/media/abc123/giphy-preview.gif",
                "params": "{\"width\":480,\"height\":270}"
            }
        })
    }

    fn assert_gif_parsed(msg_type: Value) {
        let parsed = parse_chat_message_for_account(&gif_wire(msg_type), Some("1001"))
            .expect("gif wire message parses");
        assert_eq!(parsed.kind, crate::message_model::MessageKind::Gif);
        assert_eq!(
            parsed.link_url.as_deref(),
            Some("https://media.giphy.com/media/abc123/giphy.gif")
        );
        assert_eq!(
            parsed.link_thumb.as_deref(),
            Some("https://media.giphy.com/media/abc123/giphy-preview.gif")
        );
        assert_eq!(parsed.media_size, Some([480, 270]));
        assert_eq!(parsed.text, "[GIF]");
        assert_eq!(parsed.sticker_id, None);
    }

    #[test]
    fn gif_receive_numeric_7() {
        assert_gif_parsed(json!(7));
    }

    #[test]
    fn gif_receive_archive_23() {
        assert_gif_parsed(json!(23));
    }

    #[test]
    fn gif_receive_named_type() {
        assert_gif_parsed(json!("chat.gif"));
    }

    #[test]
    fn photo_receive_unchanged() {
        let wire = json!({
            "msgId": "9002",
            "msgType": 2,
            "uidFrom": "2002",
            "ts": 1700000000000_i64,
            "content": {
                "href": "https://img.zadn.vn/photo.jpg",
                "thumbUrl": "https://img.zadn.vn/photo_thumb.jpg",
                "params": "{\"width\":800,\"height\":600}"
            }
        });
        let parsed = parse_chat_message_for_account(&wire, Some("1001")).expect("photo parses");
        assert_eq!(parsed.kind, crate::message_model::MessageKind::Photo);
        assert_eq!(parsed.media_size, Some([800, 600]));
        assert_ne!(parsed.text, "[GIF]");
    }

    #[test]
    fn sticker_receive_unchanged() {
        let wire = json!({
            "msgId": "9003",
            "msgType": 5,
            "uidFrom": "2002",
            "ts": 1700000000000_i64,
            "content": {"stickerId": 42, "cateId": 7, "type": 7}
        });
        let parsed =
            parse_chat_message_for_account(&wire, Some("1001")).expect("sticker parses");
        assert_eq!(parsed.kind, crate::message_model::MessageKind::Sticker);
        assert_eq!(parsed.sticker_id, Some(42));
    }

    #[test]
    fn gif_send_params_1_to_1_exact() {
        let gif = sample_gif();
        let body = build_gif_send_params("2002", false, &gif, 1700000000000001);
        assert_eq!(
            body,
            json!({
                "thumb": gif.thumb,
                "width": 480,
                "height": 270,
                "msg": "",
                "type": 0,
                "href": gif.href,
                "contentId": "abc123",
                "src": 1,
                "ttl": 0,
                "toid": "2002",
                "clientId": "1700000000000001",
            })
        );
        assert!(body.get("visibility").is_none());
        assert!(body.get("grid").is_none());
        assert!(body.get("imei").is_none());
        assert!(body.get("zsource").is_none());
    }

    #[test]
    fn gif_send_params_group_exact() {
        let gif = sample_gif();
        let body = build_gif_send_params("group_123", true, &gif, 42);
        assert_eq!(
            body,
            json!({
                "thumb": gif.thumb,
                "width": 480,
                "height": 270,
                "msg": "",
                "type": 0,
                "href": gif.href,
                "contentId": "abc123",
                "src": 1,
                "ttl": 0,
                "grid": "123",
                "visibility": 0,
                "clientId": "42",
            })
        );
        assert!(body.get("toid").is_none());
    }

    #[test]
    fn gif_send_params_empty_id_omits_content_id() {
        let mut gif = sample_gif();
        gif.id = String::new();
        let body = build_gif_send_params("2002", false, &gif, 7);
        assert!(body.get("contentId").is_none());
        assert_eq!(body.get("clientId"), Some(&json!("7")));
    }

    #[test]
    fn gif_list_parses_all_envelope_nestings() {
        let item = json!({
            "id": "abc123",
            "normal": {"url": "https://media.giphy.com/n.gif"},
            "original": {"url": "https://media.giphy.com/o.gif", "width": 480, "height": 270},
            "hd": {"url": "https://media.giphy.com/hd.gif"},
            "preview": {"url": "https://media.giphy.com/p.gif"}
        });
        for envelope in [
            json!({"data_list": [item.clone()]}),
            json!({"data": {"data_list": [item.clone()]}}),
            json!({"data": {"data": {"data_list": [item.clone()]}}}),
        ] {
            let items = parse_gif_list(&envelope);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].id, "abc123");
            assert_eq!(items[0].thumb, "https://media.giphy.com/n.gif");
            assert_eq!(items[0].href, "https://media.giphy.com/o.gif");
            assert_eq!((items[0].width, items[0].height), (480, 270));
            assert_eq!(
                items[0].preview_url.as_deref(),
                Some("https://media.giphy.com/p.gif")
            );
            assert_eq!(
                items[0].hd_url.as_deref(),
                Some("https://media.giphy.com/hd.gif")
            );
        }
    }

    #[test]
    fn gif_list_drops_items_missing_id_or_normal_url() {
        let envelope = json!({"data_list": [
            {"normal": {"url": "https://media.giphy.com/n.gif"}},
            {"id": "no-normal", "original": {"url": "https://media.giphy.com/o.gif"}},
            {"id": "", "normal": {"url": "https://media.giphy.com/n.gif"}},
            {"id": "ok", "normal": {"url": "https://media.giphy.com/n.gif"}}
        ]});
        let items = parse_gif_list(&envelope);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "ok");
        assert_eq!(items[0].href, items[0].thumb);
    }

    #[test]
    fn giphy_media_url_is_safe_external_image() {
        assert!(is_safe_external_image_url(
            "https://media.giphy.com/media/abc123/giphy.gif"
        ));
        assert!(is_safe_external_image_url(
            "https://media2.giphy.com/media/abc123/giphy-downsized.gif"
        ));
    }
}

/// Shared send-outbox retry keys, failed-bubble surfacing and ack ids,
/// used by both the GUI worker and the TUI send paths.
/// Append the durable outbox rows of `thread` as Failed bubbles.
///
/// The `pending_sends` row is the only owner of an unacknowledged send (the
/// messages table never stores optimistic bubbles), so without this a restart
/// hides the message. `client_message_id` carries the stored cli id, which
/// makes a retry reuse it instead of allocating a new one. Quote/forward rows
/// surface with the retry-key prefix stripped: a quote keeps `reply_to_id` so
/// its retry replays as a quote, and a forward keeps its source identity in a
/// `history_source` marker (see [`forward_source_marker`]) so its retry
/// replays as a forward instead of sending the key text as a plain message.
/// Edit rows surface only after their recall was recorded, stripped to the
/// replacement body so the retry sends it plain under the same client id;
/// a still-pending edit row surfaces nothing, because its recall never
/// completed and a plain resend would duplicate the original.
pub(crate) fn append_failed_send_bubbles(
    store: &crate::store::MessageStore,
    thread: &mut Thread,
) {
    let Ok(rows) = store.failed_pending_sends_for_thread(&thread.id) else {
        return;
    };
    let ts = crate::login::unix_now() * 1000;
    for row in rows {
        if row.kind != crate::store::PendingSendKind::Text {
            continue;
        }
        if is_edit_pending_outbox_text(&row.text) {
            continue;
        }
        let (text, reply_to_id, history_source) = match parse_outbox_retry_key(&row.text) {
            Some(OutboxRetryKey::Quote { quoted_id, body, .. }) => {
                (body, Some(quoted_id), None)
            }
            Some(OutboxRetryKey::Forward {
                source_id,
                source_ts,
                body,
            }) => (
                body,
                None,
                Some(forward_source_marker(&source_id, source_ts)),
            ),
            Some(OutboxRetryKey::EditPending { .. }) => continue,
            Some(OutboxRetryKey::EditRecalled { body, .. }) => (body, None, None),
            None => (row.text.clone(), None, None),
        };
        thread.messages.push(ChatMessage {
            id: if row.cli_msg_id.is_empty() {
                format!("out_failed_{}", row.id)
            } else {
                format!("out_{}", row.cli_msg_id)
            },
            client_message_id: row.cli_msg_id,
            sender: "Tôi".into(),
            text,
            time: crate::ui::clock(),
            is_outgoing: true,
            ts,
            reply_to_id,
            history_source,
            delivery: crate::message_model::DeliveryState::Failed,
            ..Default::default()
        });
    }
}

/// Retry key stored as a quote's outbox text.
///
/// The quoted id and timestamp keep the row distinct from a plain text row with
/// the same body, so a retry can never resurrect another message's client id.
pub(crate) fn quote_outbox_key(quoted: &ChatMessage, text: &str) -> String {
    format!("[quote {} {}] {text}", quoted.id, quoted.ts)
}

/// Retry key stored as a forwarded message's outbox text.
///
/// The source message identity keeps repeated forwards of different messages
/// apart even when their text is identical.
pub(crate) fn forward_outbox_key(msg: &ChatMessage) -> String {
    format!("[forward {} {}] {}", msg.id, msg.ts, msg.text)
}

/// Retry key staged before an edit's recall runs, carrying the new text.
///
/// The row exists before the network recall so the replacement text is
/// durable from the start, but while it carries this prefix it is not a
/// resendable message: the original still exists until the recall succeeds,
/// and a plain retry would duplicate the text. The recall-failure path
/// deletes the row; the success path retargets it to
/// [`edit_recalled_outbox_key`].
pub(crate) fn edit_pending_outbox_key(old: &ChatMessage, new_text: &str) -> String {
    format!("[edit-pending {} {}] {new_text}", old.id, old.ts)
}

/// Retry key recorded once an edit's original message was recalled.
///
/// From this point a retry sends the body as a plain new message with the
/// same client id and must not recall again: the original is already gone.
pub(crate) fn edit_recalled_outbox_key(old: &ChatMessage, new_text: &str) -> String {
    format!("[edit-recalled {} {}] {new_text}", old.id, old.ts)
}

/// True when a stored outbox text is an edit row whose recall never completed.
///
/// Such rows surface no Failed bubble and no startup retry: until the recall
/// is recorded the body must not be resent as a plain message.
pub(super) fn is_edit_pending_outbox_text(text: &str) -> bool {
    matches!(
        parse_outbox_retry_key(text),
        Some(OutboxRetryKey::EditPending { .. })
    )
}

/// Parsed durable retry key stored as a quote or forward outbox row's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OutboxRetryKey {
    /// `[quote <quoted id> <quoted ts>] <body>`
    Quote {
        quoted_id: String,
        quoted_ts: i64,
        body: String,
    },
    /// `[forward <source id> <source ts>] <body>`
    Forward {
        source_id: String,
        source_ts: i64,
        body: String,
    },
    /// `[edit-pending <old id> <old ts>] <body>`: staged before the recall,
    /// never resendable as plain text.
    EditPending {
        old_id: String,
        old_ts: i64,
        body: String,
    },
    /// `[edit-recalled <old id> <old ts>] <body>`: the recall succeeded, so a
    /// retry sends the body as a plain new message under the same client id.
    EditRecalled {
        old_id: String,
        old_ts: i64,
        body: String,
    },
}

/// Parse a stored outbox retry key, or `None` for a plain text row.
///
/// The quoted/source id is the text before the last space inside the bracket
/// and the timestamp is the trailing integer, mirroring [`quote_outbox_key`]
/// and [`forward_outbox_key`]; a bracketed prefix without a numeric timestamp
/// stays plain text so a user-typed lookalike is shown verbatim. The edit
/// prefixes parse the same way: pending rows are never plain-resendable,
/// recalled rows retry as a plain send of the body.
pub(super) fn parse_outbox_retry_key(text: &str) -> Option<OutboxRetryKey> {
    for (prefix, tag) in [
        ("[quote ", 0_u8),
        ("[forward ", 1_u8),
        ("[edit-pending ", 2_u8),
        ("[edit-recalled ", 3_u8),
    ] {
        let Some(rest) = text.strip_prefix(prefix) else {
            continue;
        };
        let Some(close) = rest.find("] ") else {
            continue;
        };
        let (inside, body) = (&rest[..close], &rest[close + 2..]);
        let Some(split) = inside.rfind(' ') else {
            continue;
        };
        let id = &inside[..split];
        let Ok(ts) = inside[split + 1..].parse::<i64>() else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        return Some(match tag {
            0 => OutboxRetryKey::Quote {
                quoted_id: id.to_string(),
                quoted_ts: ts,
                body: body.to_string(),
            },
            1 => OutboxRetryKey::Forward {
                source_id: id.to_string(),
                source_ts: ts,
                body: body.to_string(),
            },
            2 => OutboxRetryKey::EditPending {
                old_id: id.to_string(),
                old_ts: ts,
                body: body.to_string(),
            },
            _ => OutboxRetryKey::EditRecalled {
                old_id: id.to_string(),
                old_ts: ts,
                body: body.to_string(),
            },
        });
    }
    None
}

/// `history_source` marker carrying a recovered forward's source identity.
///
/// A forwarded message's source usually lives in another thread, so the thread
/// lookup that resolves a quote cannot recover it; the surfaced Failed bubble
/// carries the source id/timestamp here and the retry handler rebuilds the
/// source stub from it, which reproduces the stored forward outbox key.
pub(super) fn forward_source_marker(source_id: &str, source_ts: i64) -> serde_json::Value {
    serde_json::json!({
        "outbox_forward_source": { "id": source_id, "ts": source_ts }
    })
}

/// Source identity stored by [`forward_source_marker`] on a recovered bubble.
pub(super) fn forward_source_from_bubble(msg: &ChatMessage) -> Option<(String, i64)> {
    let source = msg.history_source.as_ref()?.get("outbox_forward_source")?;
    let id = source.get("id")?.as_str()?.to_string();
    let ts = source.get("ts")?.as_i64()?;
    (!id.is_empty()).then_some((id, ts))
}

pub(crate) fn extract_msg_id(resp: &serde_json::Value) -> String {
    resp.get("data")
        .and_then(|d| d.get("msgId"))
        .and_then(|v| match v {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default()
}

/// Media reference stored for a sticker outbox row.
///
/// The store has no failed-media finder, so a retried sticker cannot reuse its
/// stored `cli_msg_id`; the row still records the in-flight attempt and keeps
/// the server error for diagnostics.
pub(crate) fn sticker_outbox_ref(sticker_id: u64, cate_id: u64, sticker_type: u32) -> String {
    format!("sticker:{cate_id}:{sticker_id}:{sticker_type}")
}

