//! GUI <-> IPC wire conversions.
//!
//! The wire protocol lives in [`crate::ipc`]; the types it converts to and from
//! are GUI types, so the mapping lives here in the GUI layer.

use super::{
    BackupImageError, BackupMediaScope, CopyImageError, DownloadOutcome, GuiEvent, WorkerCmd,
};
use crate::ipc::{
    RedactedProxyUrl, SnapshotKind, WireCmd, WireDownloadOutcome, WireEvent,
    color_image_raw_rgba, decode_wire_image, encode_wire_image, raw_rgba_color_image,
};

impl From<&DownloadOutcome> for WireDownloadOutcome {
    fn from(outcome: &DownloadOutcome) -> Self {
        match outcome {
            DownloadOutcome::Saved { file_name, path } => Self::Saved {
                file_name: file_name.clone(),
                path: path.clone(),
            },
            DownloadOutcome::Cancelled => Self::Cancelled,
            DownloadOutcome::Failed(error) => Self::Failed {
                error: error.clone(),
            },
        }
    }
}

impl From<WireDownloadOutcome> for DownloadOutcome {
    fn from(outcome: WireDownloadOutcome) -> Self {
        match outcome {
            WireDownloadOutcome::Saved { file_name, path } => Self::Saved { file_name, path },
            WireDownloadOutcome::Cancelled => Self::Cancelled,
            WireDownloadOutcome::Failed { error } => Self::Failed(error),
        }
    }
}
use std::collections::HashSet;

/// Encodes one call access unit for the wire, dropping oversize payloads at
/// the IPC boundary (the cap is enforced before base64, so a rejected unit
/// never costs a wire frame).
fn call_video_au_to_wire(job: &super::CallVideoAu) -> Option<WireEvent> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
    if job.au.is_empty() {
        crate::ipc::record_call_au_drop(&job.stream_key, 0, "empty");
        return None;
    }
    if job.au.len() > crate::ipc::MAX_CALL_AU_BYTES {
        crate::ipc::record_call_au_drop(&job.stream_key, job.au.len(), "oversize");
        return None;
    }
    Some(WireEvent::CallVideoAu {
        stream_key: job.stream_key.clone(),
        au_b64: B64.encode(&job.au),
        keyframe: job.keyframe,
        seq: job.seq,
        ts: job.ts,
    })
}

/// GUI-side permit for one wire-relayed backup image.
///
/// The daemon worker's decode permit cannot cross IPC, so the viewer
/// recreates the bound locally: a semaphore sized to the pending-upload
/// queue cap, held until the pending upload drains or is evicted like
/// the in-process permit. `None` means the queue cap is already held,
/// which the caller reports as a transient failure.
fn backup_image_permit() -> Option<tokio::sync::OwnedSemaphorePermit> {
    static PERMITS: std::sync::OnceLock<
        std::sync::Arc<tokio::sync::Semaphore>,
    > = std::sync::OnceLock::new();
    let semaphore = PERMITS.get_or_init(|| {
        std::sync::Arc::new(tokio::sync::Semaphore::new(
            super::MAX_PENDING_TEXTURE_UPLOADS,
        ))
    });
    semaphore.clone().try_acquire_owned().ok()
}

impl WireEvent {
    pub fn from_gui_event(ev: &GuiEvent) -> Option<Self> {
        Some(match ev {
            GuiEvent::ThreadsUpdated {
                account,
                epoch,
                threads,
            } => WireEvent::Threads {
                kind: SnapshotKind::Normal,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
                name: String::new(),
                avatar: None,
                send2me_id: String::new(),
                is_logged_in: false,
                expired: false,
            },
            GuiEvent::LiveThreadsUpdated {
                account,
                epoch,
                threads,
            } => WireEvent::Threads {
                kind: SnapshotKind::Live,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
                name: String::new(),
                avatar: None,
                send2me_id: String::new(),
                is_logged_in: false,
                expired: false,
            },
            GuiEvent::SyncThreadsUpdated {
                account,
                epoch,
                threads,
            } => WireEvent::Threads {
                kind: SnapshotKind::Sync,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
                name: String::new(),
                avatar: None,
                send2me_id: String::new(),
                is_logged_in: false,
                expired: false,
            },
            GuiEvent::StartupThreadsLoaded {
                account,
                epoch,
                threads,
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
            } => WireEvent::Threads {
                kind: SnapshotKind::Startup,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
                name: name.clone(),
                avatar: avatar.clone(),
                send2me_id: send2me_id.clone(),
                is_logged_in: *is_logged_in,
                expired: *expired,
            },
            GuiEvent::FriendsLoaded {
                account,
                epoch,
                ids,
            } => WireEvent::FriendsLoaded {
                account: account.clone(),
                epoch: *epoch,
                ids: ids.iter().cloned().collect(),
            },
            GuiEvent::RosterUpdated {
                account,
                epoch,
                added_friends,
                removed_friends,
                added_groups,
                removed_groups,
            } => WireEvent::RosterUpdated {
                account: account.clone(),
                epoch: *epoch,
                added_friends: added_friends.clone(),
                removed_friends: removed_friends.clone(),
                added_groups: added_groups.clone(),
                removed_groups: removed_groups.clone(),
            },
            GuiEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            } => WireEvent::MuteSnapshotSynced {
                account: account.clone(),
                epoch: *epoch,
                mute_map: mute_map.clone(),
            },
            GuiEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
                user_initiated,
                window_edge_ts,
            } => WireEvent::HistoryThreadsLoaded {
                threads: threads.clone(),
                account_uin: account_uin.clone(),
                epoch: *epoch,
                user_initiated: *user_initiated,
                window_edge_ts: *window_edge_ts,
            },
            GuiEvent::LocalHistoryLoaded { request, thread } => WireEvent::LocalHistoryLoaded {
                request: request.clone(),
                thread: thread.clone().map(Box::new),
            },
            GuiEvent::LoginSuccess { name, uin, avatar } => WireEvent::LoginSuccess {
                name: name.clone(),
                uin: uin.clone(),
                avatar: avatar.clone(),
            },
            GuiEvent::LoginFailed(text) => WireEvent::LoginFailed(text.clone()),
            GuiEvent::AccountSwitchFailed(text) => WireEvent::AccountSwitchFailed(text.clone()),
            GuiEvent::SessionExpired(text) => WireEvent::SessionExpired(text.clone()),
            GuiEvent::SessionUnreachable(text) => WireEvent::SessionUnreachable(text.clone()),
            GuiEvent::LoggedOut => WireEvent::LoggedOut,
            GuiEvent::MessageSent {
                client_message_id,
                thread_id,
                text,
                msg_id,
            } => WireEvent::MessageSent {
                client_message_id: client_message_id.clone(),
                thread_id: thread_id.clone(),
                text: text.clone(),
                msg_id: msg_id.clone(),
            },
            GuiEvent::GifSent {
                client_message_id,
                thread_id,
                msg_id,
                gif_id,
                gif,
            } => WireEvent::GifSent {
                client_message_id: client_message_id.clone(),
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                gif_id: gif_id.clone(),
                gif: gif.clone(),
            },
            GuiEvent::GifSearchResults {
                keyword,
                offset,
                items,
            } => WireEvent::GifSearchResults {
                keyword: keyword.clone(),
                offset: *offset,
                items: items.clone(),
            },
            GuiEvent::GifTrendingLoaded { offset, items } => WireEvent::GifTrendingLoaded {
                offset: *offset,
                items: items.clone(),
            },
            GuiEvent::AttachmentSent { thread_id, msg } => WireEvent::AttachmentSent {
                thread_id: thread_id.clone(),
                msg: Box::new(msg.clone()),
            },
            GuiEvent::SendFailed {
                thread_id,
                text,
                error,
                client_message_id,
            } => WireEvent::SendFailed {
                thread_id: thread_id.clone(),
                text: text.clone(),
                error: error.clone(),
                client_message_id: client_message_id.clone(),
            },
            GuiEvent::MessageEdited {
                thread_id,
                old_msg_id,
                old_text,
                new_text,
                new_msg_id,
                new_ts,
            } => WireEvent::MessageEdited {
                thread_id: thread_id.clone(),
                old_msg_id: old_msg_id.clone(),
                old_text: old_text.clone(),
                new_text: new_text.clone(),
                new_msg_id: new_msg_id.clone(),
                new_ts: *new_ts,
            },
            GuiEvent::MessageDeleted {
                thread_id,
                msg_id,
                ts,
            } => WireEvent::MessageDeleted {
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                ts: *ts,
            },
            GuiEvent::MessageRecalled {
                thread_id,
                msg_id,
                ts,
            } => WireEvent::MessageRecalled {
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                ts: *ts,
            },
            GuiEvent::StickerSent {
                client_message_id,
                thread_id,
                msg_id,
                sticker_id,
                cate_id,
                sticker_type,
            } => WireEvent::StickerSent {
                client_message_id: client_message_id.clone(),
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                sticker_id: *sticker_id,
                cate_id: *cate_id,
                sticker_type: *sticker_type,
            },
            GuiEvent::Reacted {
                thread_id,
                msg_id,
                ts,
                reaction,
            } => WireEvent::Reacted {
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                ts: *ts,
                reaction: reaction.clone(),
            },
            GuiEvent::StickerSearchResults { keyword, items } => {
                WireEvent::StickerSearchResults {
                    keyword: keyword.clone(),
                    items: items.clone(),
                }
            }
            GuiEvent::MessageTranslated {
                thread_id,
                msg_id,
                result,
                generation,
            } => WireEvent::MessageTranslated {
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                result: result.clone(),
                generation: *generation,
            },
            GuiEvent::PhoneLookupSuccess(result) => {
                WireEvent::PhoneLookupSuccess(result.clone())
            }
            GuiEvent::PhoneLookupFailed(error) => {
                WireEvent::PhoneLookupFailed(error.clone())
            }
            GuiEvent::StickerStoreLoaded(packs) => {
                WireEvent::StickerStoreLoaded(packs.clone())
            }
            GuiEvent::StickerPackItemsLoaded {
                cate_id,
                name,
                items,
            } => WireEvent::StickerPackItemsLoaded {
                cate_id: *cate_id,
                name: name.clone(),
                items: items.clone(),
            },
            GuiEvent::ZInstantCardLoaded { msg_id, card } => WireEvent::ZInstantCardLoaded {
                msg_id: msg_id.clone(),
                card: card.clone(),
            },
            GuiEvent::MessagePinResult {
                thread_id,
                msg_id,
                pin,
                topic_id,
                error,
            } => WireEvent::MessagePinResult {
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                pin: *pin,
                topic_id: topic_id.clone(),
                error: error.clone(),
            },
            GuiEvent::FileDownloaded(result) => WireEvent::FileDownloaded {
                result: result.clone(),
            },
            GuiEvent::VanishExpired {
                thread_id,
                expired_ids,
            } => WireEvent::VanishExpired {
                thread_id: thread_id.clone(),
                expired_ids: expired_ids.clone(),
            },
            GuiEvent::ReactionEventsReceived(events) => {
                WireEvent::ReactionEventsReceived(events.clone())
            }
            GuiEvent::VanishSettingChanged {
                thread_id,
                duration_sec,
                started_at_sec,
            } => WireEvent::VanishSettingChanged {
                thread_id: thread_id.clone(),
                duration_sec: *duration_sec,
                started_at_sec: *started_at_sec,
            },
            GuiEvent::MuteEventsReceived {
                account,
                epoch,
                events,
            } => WireEvent::MuteEventsReceived {
                account: account.clone(),
                epoch: *epoch,
                events: events.clone(),
            },
            GuiEvent::ArchivedChatStatusUpdated {
                uin,
                activation_gen,
                enabled,
                previous,
                op_seq,
                error,
            } => WireEvent::ArchivedChatStatusUpdated {
                uin: uin.clone(),
                activation_gen: *activation_gen,
                enabled: *enabled,
                previous: *previous,
                op_seq: *op_seq,
                error: error.clone(),
            },
            GuiEvent::ArchivedThreadUpdated {
                uin,
                activation_gen,
                thread_id,
                is_group,
                archived,
                previous_archived,
                op_seq,
                version,
                synced_snapshot,
                error,
            } => WireEvent::ArchivedThreadUpdated {
                uin: uin.clone(),
                activation_gen: *activation_gen,
                thread_id: thread_id.clone(),
                is_group: *is_group,
                archived: *archived,
                previous_archived: *previous_archived,
                op_seq: *op_seq,
                version: *version,
                synced_snapshot: synced_snapshot.clone(),
                error: error.clone(),
            },
            GuiEvent::GroupLeft {
                uin,
                activation_gen,
                group_id,
                success,
                error,
            } => WireEvent::GroupLeft {
                uin: uin.clone(),
                activation_gen: *activation_gen,
                group_id: group_id.clone(),
                success: *success,
                error: error.clone(),
            },
            GuiEvent::ThreadDeleted {
                thread_id,
                is_group,
                error,
            } => WireEvent::ThreadDeleted {
                thread_id: thread_id.clone(),
                is_group: *is_group,
                error: error.clone(),
            },
            GuiEvent::ReminderDue(items) => WireEvent::ReminderDue(items.clone()),
            GuiEvent::TypingEventsReceived(events) => {
                WireEvent::TypingEventsReceived(events.clone())
            }
            GuiEvent::SeenEventsReceived(events) => WireEvent::SeenEventsReceived(events.clone()),
            GuiEvent::MessageSearchResults { generation, hits } => {
                WireEvent::MessageSearchResults {
                    generation: *generation,
                    hits: hits.clone(),
                }
            }
            GuiEvent::StatusUpdate(text) => WireEvent::StatusUpdate(text.clone()),
            GuiEvent::Toast(text) => WireEvent::Toast(text.clone()),
            GuiEvent::RefreshFinished {
                threads,
                messages,
                errors,
                manual,
            } => WireEvent::RefreshFinished {
                threads: *threads,
                messages: *messages,
                errors: errors.clone(),
                manual: *manual,
            },
            GuiEvent::HistoryReachedStart {
                thread_id,
                account_uin,
            } => WireEvent::HistoryReachedStart {
                thread_id: thread_id.clone(),
                account_uin: account_uin.clone(),
            },
            GuiEvent::HistoryLoadFinished {
                thread_id,
                account_uin,
                completed,
            } => WireEvent::HistoryLoadFinished {
                thread_id: thread_id.clone(),
                account_uin: account_uin.clone(),
                completed: *completed,
            },
            GuiEvent::HistoryStatusUpdate { text, account_uin } => WireEvent::HistoryStatusUpdate {
                text: text.clone(),
                account_uin: account_uin.clone(),
            },
            GuiEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
                show_share_screen_btn,
            } => WireEvent::IncomingCall {
                call_id: *call_id,
                caller_id: caller_id.clone(),
                caller_name: caller_name.clone(),
                is_video: *is_video,
                is_group: *is_group,
                show_share_screen_btn: *show_share_screen_btn,
            },
            GuiEvent::CallScreenShareChanged {
                sharing,
                self_sharing,
                sharer_uid,
                sharer_name,
                show_share_screen_btn,
                cam_enabled,
            } => WireEvent::CallScreenShareChanged {
                sharing: *sharing,
                self_sharing: *self_sharing,
                sharer_uid: sharer_uid.clone(),
                sharer_name: sharer_name.clone(),
                show_share_screen_btn: *show_share_screen_btn,
                cam_enabled: *cam_enabled,
            },
            GuiEvent::CallStateChanged(text) => WireEvent::CallStateChanged(text.clone()),
            GuiEvent::CallRejected { code, reason } => WireEvent::CallRejected {
                code: *code,
                reason: reason.clone(),
            },
            GuiEvent::CallVideoAu(job) => call_video_au_to_wire(job)?,
            GuiEvent::CallParticipants(list) => WireEvent::CallParticipants(list.clone()),
            GuiEvent::DownloadProgress {
                id,
                name,
                downloaded,
                total,
                percent,
            } => WireEvent::DownloadProgress {
                id: *id,
                name: name.clone(),
                downloaded: *downloaded,
                total: *total,
                percent: *percent,
            },
            GuiEvent::DownloadFinished { id, outcome } => WireEvent::DownloadFinished {
                id: *id,
                outcome: outcome.into(),
            },
            GuiEvent::ThreadMediaPageLoaded {
                request_seq,
                thread_id,
                category,
                page,
            } => WireEvent::ThreadMediaPageLoaded {
                request_seq: *request_seq,
                thread_id: thread_id.clone(),
                category: *category,
                page: page.clone(),
            },
            GuiEvent::DocPreviewReady {
                msg_id,
                text,
                thumb,
                total_pages,
                failed_pages,
                pages,
            } => WireEvent::DocPreviewReady {
                msg_id: msg_id.clone(),
                text: text.clone(),
                thumb: thumb.as_ref().map(|image| {
                    let (rgba, width, height) = color_image_raw_rgba(image);
                    (rgba, width, height)
                }),
                total_pages: *total_pages,
                failed_pages: failed_pages.clone(),
                pages: pages
                    .iter()
                    .map(|(index, image, png)| {
                        let (rgba, width, height) = color_image_raw_rgba(image);
                        (*index, rgba, width, height, png.as_ref().clone())
                    })
                    .collect(),
            },
            GuiEvent::DocPreviewFailed { msg_id, err } => WireEvent::DocPreviewFailed {
                msg_id: msg_id.clone(),
                err: err.clone(),
            },
            GuiEvent::ClipboardImageReady {
                path,
                width,
                height,
            } => WireEvent::ClipboardImageReady {
                path: path.clone(),
                width: *width,
                height: *height,
            },
            GuiEvent::ImageCopiedToClipboard { request_id, result } => {
                WireEvent::ImageCopiedToClipboard {
                    request_id: *request_id,
                    error: match result {
                        Ok(()) => None,
                        Err(error) => Some(error.wire_code().to_string()),
                    },
                }
            }
            GuiEvent::UploadProgress { progress } => WireEvent::UploadProgress {
                progress: progress.clone(),
            },
            GuiEvent::AttachmentsPrepared(batch) => WireEvent::AttachmentsPrepared {
                items: batch
                    .items
                    .iter()
                    .map(|item| crate::ipc::WirePreparedAttachment {
                        path: item.path.clone(),
                        dims: item.preview.as_ref().map(|(w, h, _)| (*w, *h)),
                        preview: item
                            .preview
                            .as_ref()
                            .and_then(|(_, _, image)| encode_wire_image(image)),
                    })
                    .collect(),
                truncated: batch.truncated,
                rejections: batch
                    .rejected
                    .iter()
                    .map(|r| crate::ipc::WireRejectedAttachment {
                        path: r.path.clone(),
                        reason: r.reason.clone(),
                    })
                    .collect(),
            },
            GuiEvent::ForwardFinished {
                target_name,
                error,
                sent,
                total,
            } => WireEvent::ForwardFinished {
                target_name: target_name.clone(),
                error: error.clone(),
                sent: *sent,
                total: *total,
            },
            GuiEvent::DraftRestored {
                account,
                thread_id,
                text,
                reply_ref,
            } => WireEvent::DraftRestored {
                account: account.clone(),
                thread_id: thread_id.clone(),
                text: text.clone(),
                reply_ref: reply_ref.clone(),
            },
            GuiEvent::MessageStarred {
                uin,
                epoch,
                thread_id,
                msg_id,
                starred,
                error,
            } => WireEvent::MessageStarred {
                uin: uin.clone(),
                epoch: *epoch,
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                starred: *starred,
                error: error.clone(),
            },
            GuiEvent::ThreadSearchResults {
                thread_id,
                query,
                request_id,
                match_ids,
                truncated,
                error,
            } => WireEvent::ThreadSearchResults {
                thread_id: thread_id.clone(),
                query: query.clone(),
                request_id: *request_id,
                match_ids: match_ids.clone(),
                truncated: *truncated,
                error: error.clone(),
            },
            GuiEvent::PollDetailLoaded { poll_id, result } => WireEvent::PollDetailLoaded {
                poll_id: poll_id.clone(),
                result: result.clone(),
            },
            GuiEvent::PollVoted { poll_id, result } => WireEvent::PollVoted {
                poll_id: poll_id.clone(),
                result: result.clone(),
            },
            GuiEvent::PollCreated { thread_id, result } => WireEvent::PollCreated {
                thread_id: thread_id.clone(),
                result: result.clone(),
            },
            GuiEvent::PollShared { poll_id, result } => WireEvent::PollShared {
                poll_id: poll_id.clone(),
                result: result.clone(),
            },
            GuiEvent::PollLocked { poll_id, result } => WireEvent::PollLocked {
                poll_id: poll_id.clone(),
                result: result.clone(),
            },
            GuiEvent::PollOptionAdded { poll_id, result } => WireEvent::PollOptionAdded {
                poll_id: poll_id.clone(),
                result: result.clone(),
            },
            GuiEvent::QrReady {
                qr_login,
                qr_image,
            } => {
                let (rgba, width, height) = color_image_raw_rgba(qr_image);
                WireEvent::QrReady {
                    qr_image: crate::ipc::WireQrImage {
                        rgba,
                        width,
                        height,
                    },
                    qr_timeout: qr_login.qr_timeout,
                }
            }
            GuiEvent::QrScanned { name } => WireEvent::QrScanned {
                name: name.clone(),
            },
            GuiEvent::QrFailed(err) => WireEvent::QrFailed(err.clone()),
            GuiEvent::MediaSaved { url, result } => WireEvent::MediaSaved {
                url: url.clone(),
                result: result.clone(),
            },
            GuiEvent::StickerImageReady { key, image } => match encode_wire_image(image) {
                Some(image) => WireEvent::StickerImageReady {
                    key: key.clone(),
                    image,
                },
                None => WireEvent::StickerImageFailed {
                    key: key.clone(),
                    permanent: true,
                },
            },
            GuiEvent::StickerImageFailed { key, permanent } => {
                WireEvent::StickerImageFailed {
                    key: key.clone(),
                    permanent: *permanent,
                }
            }
            GuiEvent::BackupImageFetched {
                scope,
                key,
                result,
            } => {
                let (image, error) = match result {
                    Ok((image, _permit)) => match encode_wire_image(image) {
                        Some(image) => (Some(image), None),
                        None => (
                            None,
                            Some(BackupImageError::Permanent.wire_code().to_string()),
                        ),
                    },
                    Err(error) => (None, Some(error.wire_code().to_string())),
                };
                WireEvent::BackupImageFetched {
                    account_id: scope.wire_account_id().to_string(),
                    generation: scope.wire_generation(),
                    key: key.clone(),
                    image,
                    error,
                }
            }
            GuiEvent::MapImageReady { key, image } => match encode_wire_image(image) {
                Some(image) => WireEvent::MapImageReady {
                    key: key.clone(),
                    image,
                },
                None => WireEvent::MapImageFailed {
                    key: key.clone(),
                    error: "Dữ liệu ảnh bản đồ quá lớn".to_string(),
                },
            },
            GuiEvent::MapImageFailed { key, error } => WireEvent::MapImageFailed {
                key: key.clone(),
                error: error.clone(),
            },
            GuiEvent::MediaPageLoaded {
                request_id,
                rows,
                has_more,
                error,
            } => WireEvent::MediaPageLoaded {
                request_id: *request_id,
                rows: rows.clone(),
                has_more: *has_more,
                error: error.clone(),
            },
            GuiEvent::ProxyUpdated(Ok(url)) => WireEvent::ProxyUpdated {
                proxy_url: url.clone().map(RedactedProxyUrl),
                error: None,
            },
            GuiEvent::ProxyUpdated(Err(error)) => WireEvent::ProxyUpdated {
                proxy_url: None,
                error: Some(error.clone()),
            },
            GuiEvent::SocialProfileLoaded(result) => WireEvent::SocialProfileLoaded {
                result: result.clone(),
            },
            GuiEvent::SocialAvatarsLoaded(result) => WireEvent::SocialAvatarsLoaded {
                result: result.clone(),
            },
            GuiEvent::SocialTimelineLoaded(result) => WireEvent::SocialTimelineLoaded {
                result: result.clone(),
            },
            GuiEvent::QuoteSent {
                client_message_id,
                thread_id,
                text,
                msg_id,
                quoted,
            } => WireEvent::QuoteSent {
                client_message_id: client_message_id.clone(),
                thread_id: thread_id.clone(),
                text: text.clone(),
                msg_id: msg_id.clone(),
                quoted: quoted.clone(),
            },
            GuiEvent::ContactCardSent {
                client_message_id,
                thread_id,
                msg_id,
                contact_uid,
            } => WireEvent::ContactCardSent {
                client_message_id: client_message_id.clone(),
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                contact_uid: contact_uid.clone(),
            },
            GuiEvent::GroupMembersLoaded { group_id, members } => {
                WireEvent::GroupMembersLoaded {
                    group_id: group_id.clone(),
                    members: members.clone(),
                }
            }
            GuiEvent::FriendStatusChecked {
                user_id,
                status,
                online,
                is_oa,
            } => WireEvent::FriendStatusChecked {
                user_id: user_id.clone(),
                status: *status,
                online: online.clone(),
                is_oa: *is_oa,
            },
            GuiEvent::BoardPinsUpdated {
                thread_id,
                topics,
                error,
            } => WireEvent::BoardPinsUpdated {
                thread_id: thread_id.clone(),
                topics: topics.clone(),
                error: error.clone(),
            },
            GuiEvent::LinkPreviewReady(meta) => WireEvent::LinkPreviewReady(meta.clone()),
            GuiEvent::ComposerStickerSuggestions { keyword, items } => {
                WireEvent::ComposerStickerSuggestions {
                    keyword: keyword.clone(),
                    items: items.clone(),
                }
            }
            GuiEvent::StickerSuggestKeywordsLoaded(keywords) => {
                WireEvent::StickerSuggestKeywordsLoaded(keywords.clone())
            }
            GuiEvent::ArchivedChatStatusSynced {
                uin,
                activation_gen,
                enabled,
            } => WireEvent::ArchivedChatStatusSynced {
                uin: uin.clone(),
                activation_gen: *activation_gen,
                enabled: *enabled,
            },
            GuiEvent::ArchivedChatListSynced {
                uin,
                activation_gen,
                items,
                version,
            } => WireEvent::ArchivedChatListSynced {
                uin: uin.clone(),
                activation_gen: *activation_gen,
                items: items.clone(),
                version: *version,
            },
            GuiEvent::ScheduledListUpdated => WireEvent::ScheduledListUpdated,
            // In-process events (outside the M1 subset), enumerated so a
            // new `GuiEvent` variant forces a protocol review.
            GuiEvent::NotificationAuthorization { .. }
            | GuiEvent::BackupFileSelected { .. }
            | GuiEvent::BackupKeyRecovered { .. }
            | GuiEvent::BackupProgress { .. }
            | GuiEvent::BackupImportFinished { .. }
            | GuiEvent::OwnBackupImported { .. }
            | GuiEvent::ScreenshotCaptured { .. }
            | GuiEvent::LocalDataWiped
            | GuiEvent::SyncFinished { .. }
            | GuiEvent::UpdateCheckFinished { .. }
            | GuiEvent::UpdateDownloadStatus { .. }
            | GuiEvent::UpdateDownloadProgress { .. }
            | GuiEvent::UpdateAppliedAndRestarting(_)
            | GuiEvent::PinnedSnapshotSynced { .. }
            | GuiEvent::ThreadFlagReconciled { .. }
            | GuiEvent::ThreadFlagDropped { .. }
            | GuiEvent::PhoneSyncProgress { .. }
            | GuiEvent::PhoneSyncFinished { .. }
            | GuiEvent::PrintImageReady { .. }
            | GuiEvent::PrintImageFailed { .. }
            | GuiEvent::ImagePrintFinished { .. }
            | GuiEvent::PrintPageExported { .. }
            | GuiEvent::PhotoEditorSourceReady { .. }
            | GuiEvent::PhotoEditorSourceFailed { .. }
            | GuiEvent::BackgroundAccountActivity(_)
            | GuiEvent::AccountSwitched { .. }
            | GuiEvent::GroupNoteLoaded { .. }
            | GuiEvent::GroupNoteSaved { .. }
            | GuiEvent::GroupStatsReady { .. }
            | GuiEvent::ReminderListUpdated
            | GuiEvent::ScriptToast { .. }
            | GuiEvent::ScriptLogsUpdated { .. }
            | GuiEvent::GroupSummaryReady { .. }
            | GuiEvent::ThreadScriptsLoaded { .. }
            | GuiEvent::ThreadScriptSaved { .. }
            | GuiEvent::ThreadScriptRunResult { .. }
            | GuiEvent::SavedItemsLoaded { .. }
            | GuiEvent::DraftReminderCacheLoaded { .. }
            | GuiEvent::GroupPrivacyLoaded { .. }
            | GuiEvent::GroupPrivacySaved { .. }
            | GuiEvent::GroupWatchUpdated { .. }
            | GuiEvent::ReminderSaved { .. }
            | GuiEvent::SystemWakeDetected { .. }
            | GuiEvent::DaemonReconnected
            | GuiEvent::LockWatchdogTick
            | GuiEvent::SettingsPathPicked { .. }
            | GuiEvent::ForgotLockSignedOut => return None,
            #[cfg(windows)]
            GuiEvent::SettingsSaveFailed | GuiEvent::SettingsFlushed => return None,
        })
    }

    /// Owned counterpart of [`Self::from_gui_event`]: identical wire output,
    /// but the bulk payloads (thread lists, hydrated pages, friend/mute
    /// snapshots) are moved instead of cloned.
    ///
    /// The daemon bridge derives its snapshot-cache entry from the event by
    /// reference first, then hands the event over here, so the same thread
    /// payload is never copied into the cache and onto the wire queue. Small
    /// payloads keep the borrowing conversion below to avoid a second match
    /// arm for every scalar variant.
    pub fn from_gui_event_owned(ev: GuiEvent) -> Option<Self> {
        Some(match ev {
            GuiEvent::ThreadsUpdated {
                account,
                epoch,
                threads,
            } => WireEvent::Threads {
                kind: SnapshotKind::Normal,
                account,
                epoch,
                threads,
                name: String::new(),
                avatar: None,
                send2me_id: String::new(),
                is_logged_in: false,
                expired: false,
            },
            GuiEvent::LiveThreadsUpdated {
                account,
                epoch,
                threads,
            } => WireEvent::Threads {
                kind: SnapshotKind::Live,
                account,
                epoch,
                threads,
                name: String::new(),
                avatar: None,
                send2me_id: String::new(),
                is_logged_in: false,
                expired: false,
            },
            GuiEvent::SyncThreadsUpdated {
                account,
                epoch,
                threads,
            } => WireEvent::Threads {
                kind: SnapshotKind::Sync,
                account,
                epoch,
                threads,
                name: String::new(),
                avatar: None,
                send2me_id: String::new(),
                is_logged_in: false,
                expired: false,
            },
            GuiEvent::StartupThreadsLoaded {
                account,
                epoch,
                threads,
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
            } => WireEvent::Threads {
                kind: SnapshotKind::Startup,
                account,
                epoch,
                threads,
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
            },
            GuiEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
                user_initiated,
                window_edge_ts,
            } => WireEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
                user_initiated,
                window_edge_ts,
            },
            GuiEvent::LocalHistoryLoaded { request, thread } => WireEvent::LocalHistoryLoaded {
                request,
                thread: thread.map(Box::new),
            },
            GuiEvent::FriendsLoaded {
                account,
                epoch,
                ids,
            } => WireEvent::FriendsLoaded {
                account,
                epoch,
                ids: ids.into_iter().collect(),
            },
            GuiEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            } => WireEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            },
            GuiEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
                show_share_screen_btn,
            } => WireEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
                show_share_screen_btn,
            },
            GuiEvent::CallScreenShareChanged {
                sharing,
                self_sharing,
                sharer_uid,
                sharer_name,
                show_share_screen_btn,
                cam_enabled,
            } => WireEvent::CallScreenShareChanged {
                sharing,
                self_sharing,
                sharer_uid,
                sharer_name,
                show_share_screen_btn,
                cam_enabled,
            },
            GuiEvent::AttachmentSent { thread_id, msg } => WireEvent::AttachmentSent {
                thread_id,
                msg: Box::new(msg),
            },
            GuiEvent::CallVideoAu(job) => call_video_au_to_wire(&job)?,
            GuiEvent::CallParticipants(list) => WireEvent::CallParticipants(list),
            GuiEvent::TypingEventsReceived(events) => WireEvent::TypingEventsReceived(events),
            GuiEvent::SeenEventsReceived(events) => WireEvent::SeenEventsReceived(events),
            GuiEvent::MessageSearchResults { generation, hits } => {
                WireEvent::MessageSearchResults { generation, hits }
            }
            GuiEvent::SocialProfileLoaded(result) => WireEvent::SocialProfileLoaded { result },
            GuiEvent::SocialAvatarsLoaded(result) => WireEvent::SocialAvatarsLoaded { result },
            GuiEvent::SocialTimelineLoaded(result) => WireEvent::SocialTimelineLoaded { result },
            other => return Self::from_gui_event(&other),
        })
    }

    /// Convert a wire event back into an in-process GUI event.
    pub fn into_gui_event(self) -> GuiEvent {
        match self {
            WireEvent::Threads {
                kind,
                account,
                epoch,
                mut threads,
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
            } => {
                // `fresh`/`settings_fresh` are serde-skipped: Normal/Live
                // payloads carry the daemon's authoritative read cursors,
                // mute settings and reactions, so stamp them fresh. Sync and
                // Startup keep whatever they decoded with.
                if matches!(kind, SnapshotKind::Normal | SnapshotKind::Live) {
                    for thread in &mut threads {
                        thread.unread.fresh = true;
                        thread.unread.settings_fresh = true;
                        for msg in &mut thread.messages {
                            msg.reaction_snapshot_fresh = msg.reaction_snapshot;
                        }
                    }
                }
                match kind {
                    SnapshotKind::Normal => GuiEvent::ThreadsUpdated {
                        account,
                        epoch,
                        threads,
                    },
                    SnapshotKind::Live => GuiEvent::LiveThreadsUpdated {
                        account,
                        epoch,
                        threads,
                    },
                    SnapshotKind::Sync => GuiEvent::SyncThreadsUpdated {
                        account,
                        epoch,
                        threads,
                    },
                    SnapshotKind::Startup => GuiEvent::StartupThreadsLoaded {
                        account,
                        epoch,
                        threads,
                        name,
                        avatar,
                        send2me_id,
                        is_logged_in,
                        expired,
                    },
                }
            }
            WireEvent::FriendsLoaded {
                account,
                epoch,
                ids,
            } => GuiEvent::FriendsLoaded {
                account,
                epoch,
                ids: ids.into_iter().collect::<HashSet<String>>(),
            },
            WireEvent::RosterUpdated {
                account,
                epoch,
                added_friends,
                removed_friends,
                added_groups,
                removed_groups,
            } => GuiEvent::RosterUpdated {
                account,
                epoch,
                added_friends,
                removed_friends,
                added_groups,
                removed_groups,
            },
            WireEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            } => GuiEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            },
            WireEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
                user_initiated,
                window_edge_ts,
            } => GuiEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
                user_initiated,
                window_edge_ts,
            },
            WireEvent::LocalHistoryLoaded { request, thread } => GuiEvent::LocalHistoryLoaded {
                request,
                thread: thread.map(|t| *t),
            },
            WireEvent::LoginSuccess { name, uin, avatar } => {
                GuiEvent::LoginSuccess { name, uin, avatar }
            }
            WireEvent::LoginFailed(text) => GuiEvent::LoginFailed(text),
            WireEvent::AccountSwitchFailed(text) => GuiEvent::AccountSwitchFailed(text),
            WireEvent::SessionExpired(text) => GuiEvent::SessionExpired(text),
            WireEvent::SessionUnreachable(text) => GuiEvent::SessionUnreachable(text),
            WireEvent::LoggedOut => GuiEvent::LoggedOut,
            WireEvent::MessageSent {
                client_message_id,
                thread_id,
                text,
                msg_id,
            } => GuiEvent::MessageSent {
                client_message_id,
                thread_id,
                text,
                msg_id,
            },
            WireEvent::GifSent {
                client_message_id,
                thread_id,
                msg_id,
                gif_id,
                gif,
            } => GuiEvent::GifSent {
                client_message_id,
                thread_id,
                msg_id,
                gif_id,
                gif,
            },
            WireEvent::GifSearchResults {
                keyword,
                offset,
                items,
            } => GuiEvent::GifSearchResults {
                keyword,
                offset,
                items,
            },
            WireEvent::GifTrendingLoaded { offset, items } => {
                GuiEvent::GifTrendingLoaded { offset, items }
            }
            WireEvent::AttachmentSent { thread_id, msg } => GuiEvent::AttachmentSent {
                thread_id,
                msg: *msg,
            },
            WireEvent::SendFailed {
                thread_id,
                text,
                error,
                client_message_id,
            } => GuiEvent::SendFailed {
                thread_id,
                text,
                error,
                client_message_id,
            },
            WireEvent::MessageEdited {
                thread_id,
                old_msg_id,
                old_text,
                new_text,
                new_msg_id,
                new_ts,
            } => GuiEvent::MessageEdited {
                thread_id,
                old_msg_id,
                old_text,
                new_text,
                new_msg_id,
                new_ts,
            },
            WireEvent::MessageDeleted {
                thread_id,
                msg_id,
                ts,
            } => GuiEvent::MessageDeleted {
                thread_id,
                msg_id,
                ts,
            },
            WireEvent::MessageRecalled {
                thread_id,
                msg_id,
                ts,
            } => GuiEvent::MessageRecalled {
                thread_id,
                msg_id,
                ts,
            },
            WireEvent::StickerSent {
                client_message_id,
                thread_id,
                msg_id,
                sticker_id,
                cate_id,
                sticker_type,
            } => GuiEvent::StickerSent {
                client_message_id,
                thread_id,
                msg_id,
                sticker_id,
                cate_id,
                sticker_type,
            },
            WireEvent::Reacted {
                thread_id,
                msg_id,
                ts,
                reaction,
            } => GuiEvent::Reacted {
                thread_id,
                msg_id,
                ts,
                reaction,
            },
            WireEvent::StickerSearchResults { keyword, items } => {
                GuiEvent::StickerSearchResults { keyword, items }
            }
            WireEvent::MessageTranslated {
                thread_id,
                msg_id,
                result,
                generation,
            } => GuiEvent::MessageTranslated {
                thread_id,
                msg_id,
                result,
                generation,
            },
            WireEvent::PhoneLookupSuccess(result) => GuiEvent::PhoneLookupSuccess(result),
            WireEvent::PhoneLookupFailed(error) => GuiEvent::PhoneLookupFailed(error),
            WireEvent::StickerStoreLoaded(packs) => GuiEvent::StickerStoreLoaded(packs),
            WireEvent::StickerPackItemsLoaded {
                cate_id,
                name,
                items,
            } => GuiEvent::StickerPackItemsLoaded {
                cate_id,
                name,
                items,
            },
            WireEvent::ZInstantCardLoaded { msg_id, card } => {
                GuiEvent::ZInstantCardLoaded { msg_id, card }
            }
            WireEvent::MessagePinResult {
                thread_id,
                msg_id,
                pin,
                topic_id,
                error,
            } => GuiEvent::MessagePinResult {
                thread_id,
                msg_id,
                pin,
                topic_id,
                error,
            },
            WireEvent::FileDownloaded { result } => GuiEvent::FileDownloaded(result),
            WireEvent::VanishExpired {
                thread_id,
                expired_ids,
            } => GuiEvent::VanishExpired {
                thread_id,
                expired_ids,
            },
            WireEvent::ReactionEventsReceived(events) => {
                GuiEvent::ReactionEventsReceived(events)
            }
            WireEvent::VanishSettingChanged {
                thread_id,
                duration_sec,
                started_at_sec,
            } => GuiEvent::VanishSettingChanged {
                thread_id,
                duration_sec,
                started_at_sec,
            },
            WireEvent::MuteEventsReceived {
                account,
                epoch,
                events,
            } => GuiEvent::MuteEventsReceived {
                account,
                epoch,
                events,
            },
            WireEvent::ArchivedChatStatusUpdated {
                uin,
                activation_gen,
                enabled,
                previous,
                op_seq,
                error,
            } => GuiEvent::ArchivedChatStatusUpdated {
                uin,
                activation_gen,
                enabled,
                previous,
                op_seq,
                error,
            },
            WireEvent::ArchivedThreadUpdated {
                uin,
                activation_gen,
                thread_id,
                is_group,
                archived,
                previous_archived,
                op_seq,
                version,
                synced_snapshot,
                error,
            } => GuiEvent::ArchivedThreadUpdated {
                uin,
                activation_gen,
                thread_id,
                is_group,
                archived,
                previous_archived,
                op_seq,
                version,
                synced_snapshot,
                error,
            },
            WireEvent::GroupLeft {
                uin,
                activation_gen,
                group_id,
                success,
                error,
            } => GuiEvent::GroupLeft {
                uin,
                activation_gen,
                group_id,
                success,
                error,
            },
            WireEvent::ThreadDeleted {
                thread_id,
                is_group,
                error,
            } => GuiEvent::ThreadDeleted {
                thread_id,
                is_group,
                error,
            },
            WireEvent::ReminderDue(items) => GuiEvent::ReminderDue(items),
            WireEvent::TypingEventsReceived(events) => GuiEvent::TypingEventsReceived(events),
            WireEvent::SeenEventsReceived(events) => GuiEvent::SeenEventsReceived(events),
            WireEvent::MessageSearchResults { generation, hits } => {
                GuiEvent::MessageSearchResults { generation, hits }
            }
            WireEvent::StatusUpdate(text) => GuiEvent::StatusUpdate(text),
            WireEvent::Toast(text) => GuiEvent::Toast(text),
            WireEvent::RefreshFinished {
                threads,
                messages,
                errors,
                manual,
            } => GuiEvent::RefreshFinished {
                threads,
                messages,
                errors,
                manual,
            },
            WireEvent::HistoryReachedStart {
                thread_id,
                account_uin,
            } => GuiEvent::HistoryReachedStart {
                thread_id,
                account_uin,
            },
            WireEvent::HistoryLoadFinished {
                thread_id,
                account_uin,
                completed,
            } => GuiEvent::HistoryLoadFinished {
                thread_id,
                account_uin,
                completed,
            },
            WireEvent::HistoryStatusUpdate { text, account_uin } => {
                GuiEvent::HistoryStatusUpdate { text, account_uin }
            }
            WireEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
                show_share_screen_btn,
            } => GuiEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
                show_share_screen_btn,
            },
            WireEvent::CallScreenShareChanged {
                sharing,
                self_sharing,
                sharer_uid,
                sharer_name,
                show_share_screen_btn,
                cam_enabled,
            } => GuiEvent::CallScreenShareChanged {
                sharing,
                self_sharing,
                sharer_uid,
                sharer_name,
                show_share_screen_btn,
                cam_enabled,
            },
            WireEvent::CallStateChanged(text) => GuiEvent::CallStateChanged(text),
            WireEvent::CallRejected { code, reason } => GuiEvent::CallRejected { code, reason },
            WireEvent::CallVideoAu {
                stream_key,
                au_b64,
                keyframe,
                seq,
                ts,
            } => GuiEvent::CallVideoAu(crate::gui::CallVideoAu {
                au: crate::ipc::decode_call_au(&stream_key, &au_b64).unwrap_or_default(),
                stream_key,
                keyframe,
                seq,
                ts,
            }),
            WireEvent::CallParticipants(list) => GuiEvent::CallParticipants(list),
            WireEvent::DownloadProgress {
                id,
                name,
                downloaded,
                total,
                percent,
            } => GuiEvent::DownloadProgress {
                id,
                name,
                downloaded,
                total,
                percent,
            },
            WireEvent::DownloadFinished { id, outcome } => GuiEvent::DownloadFinished {
                id,
                outcome: outcome.into(),
            },
            WireEvent::ThreadMediaPageLoaded {
                request_seq,
                thread_id,
                category,
                page,
            } => GuiEvent::ThreadMediaPageLoaded {
                request_seq,
                thread_id,
                category,
                page,
            },
            WireEvent::DocPreviewReady {
                msg_id,
                text,
                thumb,
                total_pages,
                failed_pages,
                pages,
            } => GuiEvent::DocPreviewReady {
                msg_id,
                text,
                thumb: thumb
                    .and_then(|(rgba, width, height)| raw_rgba_color_image(&rgba, width, height)),
                total_pages,
                failed_pages,
                pages: pages
                    .into_iter()
                    .filter_map(|(index, rgba, width, height, png)| {
                        raw_rgba_color_image(&rgba, width, height)
                            .map(|image| (index, image, std::sync::Arc::new(png)))
                    })
                    .collect(),
            },
            WireEvent::DocPreviewFailed { msg_id, err } => GuiEvent::DocPreviewFailed { msg_id, err },
            WireEvent::ClipboardImageReady {
                path,
                width,
                height,
            } => GuiEvent::ClipboardImageReady {
                path,
                width,
                height,
            },
            WireEvent::ImageCopiedToClipboard { request_id, error } => {
                GuiEvent::ImageCopiedToClipboard {
                    request_id,
                    result: match error {
                        None => Ok(()),
                        Some(code) => Err(CopyImageError::from_wire_code(&code)),
                    },
                }
            }
            WireEvent::UploadProgress { progress } => GuiEvent::UploadProgress { progress },
            WireEvent::AttachmentsPrepared {
                items,
                truncated,
                rejections,
            } => GuiEvent::AttachmentsPrepared(super::attachments::PreparedBatch {
                items: items
                    .into_iter()
                    .map(|item| {
                        let preview = item.preview.and_then(|wire| {
                            let image = decode_wire_image(&wire)?;
                            let (w, h) = item.dims.unwrap_or((wire.width, wire.height));
                            Some((w, h, image))
                        });
                        super::attachments::PreparedAttachment {
                            path: item.path,
                            preview,
                        }
                    })
                    .collect(),
                truncated,
                rejected: rejections
                    .into_iter()
                    .map(|r| super::attachments::RejectedAttachment {
                        path: r.path,
                        reason: r.reason,
                    })
                    .collect(),
            }),
            WireEvent::ForwardFinished {
                target_name,
                error,
                sent,
                total,
            } => GuiEvent::ForwardFinished {
                target_name,
                error,
                sent,
                total,
            },
            WireEvent::DraftRestored {
                account,
                thread_id,
                text,
                reply_ref,
            } => GuiEvent::DraftRestored {
                account,
                thread_id,
                text,
                reply_ref,
            },
            WireEvent::MessageStarred {
                uin,
                epoch,
                thread_id,
                msg_id,
                starred,
                error,
            } => GuiEvent::MessageStarred {
                uin,
                epoch,
                thread_id,
                msg_id,
                starred,
                error,
            },
            WireEvent::ThreadSearchResults {
                thread_id,
                query,
                request_id,
                match_ids,
                truncated,
                error,
            } => GuiEvent::ThreadSearchResults {
                thread_id,
                query,
                request_id,
                match_ids,
                truncated,
                error,
            },
            WireEvent::PollDetailLoaded { poll_id, result } => {
                GuiEvent::PollDetailLoaded { poll_id, result }
            }
            WireEvent::PollVoted { poll_id, result } => GuiEvent::PollVoted { poll_id, result },
            WireEvent::PollCreated { thread_id, result } => {
                GuiEvent::PollCreated { thread_id, result }
            }
            WireEvent::PollShared { poll_id, result } => GuiEvent::PollShared { poll_id, result },
            WireEvent::PollLocked { poll_id, result } => GuiEvent::PollLocked { poll_id, result },
            WireEvent::PollOptionAdded { poll_id, result } => {
                GuiEvent::PollOptionAdded { poll_id, result }
            }
            WireEvent::QrReady {
                qr_image,
                qr_timeout,
            } => match raw_rgba_color_image(&qr_image.rgba, qr_image.width, qr_image.height) {
                Some(image) => GuiEvent::QrReady {
                    qr_login: crate::qr::QrLogin {
                        qr_timeout,
                        ..Default::default()
                    },
                    qr_image: image,
                },
                None => GuiEvent::QrFailed(
                    "Không thể tạo ảnh mã QR từ phản hồi máy chủ".to_string(),
                ),
            },
            WireEvent::QrScanned { name } => GuiEvent::QrScanned { name },
            WireEvent::QrFailed(err) => GuiEvent::QrFailed(err),
            WireEvent::MediaSaved { url, result } => GuiEvent::MediaSaved { url, result },
            WireEvent::StickerImageReady { key, image } => {
                match decode_wire_image(&image) {
                    Some(image) => GuiEvent::StickerImageReady { key, image },
                    None => GuiEvent::StickerImageFailed {
                        key,
                        permanent: true,
                    },
                }
            }
            WireEvent::StickerImageFailed { key, permanent } => {
                GuiEvent::StickerImageFailed { key, permanent }
            }
            WireEvent::BackupImageFetched {
                account_id,
                generation,
                key,
                image,
                error,
            } => {
                let result = if let Some(code) = error {
                    Err(BackupImageError::from_wire_code(&code))
                } else if let Some(image) = image.as_ref() {
                    match decode_wire_image(image) {
                        Some(image) => match backup_image_permit() {
                            Some(permit) => Ok((image, permit)),
                            None => Err(BackupImageError::Transient),
                        },
                        None => Err(BackupImageError::Permanent),
                    }
                } else {
                    Err(BackupImageError::Transient)
                };
                GuiEvent::BackupImageFetched {
                    scope: BackupMediaScope::from_wire(account_id, generation),
                    key,
                    result,
                }
            }
            WireEvent::MapImageReady { key, image } => match decode_wire_image(&image) {
                Some(image) => GuiEvent::MapImageReady { key, image },
                None => GuiEvent::MapImageFailed {
                    key,
                    error: "Dữ liệu ảnh bản đồ quá lớn".to_string(),
                },
            },
            WireEvent::MapImageFailed { key, error } => {
                GuiEvent::MapImageFailed { key, error }
            }
            WireEvent::MediaPageLoaded {
                request_id,
                rows,
                has_more,
                error,
            } => GuiEvent::MediaPageLoaded {
                request_id,
                rows,
                has_more,
                error,
            },
            WireEvent::ProxyUpdated { proxy_url, error } => match error {
                Some(error) => GuiEvent::ProxyUpdated(Err(error)),
                None => GuiEvent::ProxyUpdated(Ok(proxy_url.map(|url| url.0))),
            },
            WireEvent::SocialProfileLoaded { result } => GuiEvent::SocialProfileLoaded(result),
            WireEvent::SocialAvatarsLoaded { result } => GuiEvent::SocialAvatarsLoaded(result),
            WireEvent::SocialTimelineLoaded { result } => GuiEvent::SocialTimelineLoaded(result),
            WireEvent::QuoteSent {
                client_message_id,
                thread_id,
                text,
                msg_id,
                quoted,
            } => GuiEvent::QuoteSent {
                client_message_id,
                thread_id,
                text,
                msg_id,
                quoted,
            },
            WireEvent::ContactCardSent {
                client_message_id,
                thread_id,
                msg_id,
                contact_uid,
            } => GuiEvent::ContactCardSent {
                client_message_id,
                thread_id,
                msg_id,
                contact_uid,
            },
            WireEvent::GroupMembersLoaded { group_id, members } => {
                GuiEvent::GroupMembersLoaded { group_id, members }
            }
            WireEvent::FriendStatusChecked {
                user_id,
                status,
                online,
                is_oa,
            } => GuiEvent::FriendStatusChecked {
                user_id,
                status,
                online,
                is_oa,
            },
            WireEvent::BoardPinsUpdated {
                thread_id,
                topics,
                error,
            } => GuiEvent::BoardPinsUpdated {
                thread_id,
                topics,
                error,
            },
            WireEvent::LinkPreviewReady(meta) => GuiEvent::LinkPreviewReady(meta),
            WireEvent::ComposerStickerSuggestions { keyword, items } => {
                GuiEvent::ComposerStickerSuggestions { keyword, items }
            }
            WireEvent::StickerSuggestKeywordsLoaded(keywords) => {
                GuiEvent::StickerSuggestKeywordsLoaded(keywords)
            }
            WireEvent::ArchivedChatStatusSynced {
                uin,
                activation_gen,
                enabled,
            } => GuiEvent::ArchivedChatStatusSynced {
                uin,
                activation_gen,
                enabled,
            },
            WireEvent::ArchivedChatListSynced {
                uin,
                activation_gen,
                items,
                version,
            } => GuiEvent::ArchivedChatListSynced {
                uin,
                activation_gen,
                items,
                version,
            },
            WireEvent::ScheduledListUpdated => GuiEvent::ScheduledListUpdated,
        }
    }
}

pub fn worker_cmd_to_wire(cmd: &WorkerCmd) -> Option<WireCmd> {
    Some(match cmd {
        WorkerCmd::RefreshThreads => WireCmd::RefreshThreads { manual: false },
        WorkerCmd::RefreshThreadsManual => WireCmd::RefreshThreads { manual: true },
        WorkerCmd::LoadLocalHistory(request) => WireCmd::LoadLocalHistory {
            request: request.clone(),
        },
        WorkerCmd::LoadGroupHistory {
            group_id,
            is_group,
            have,
            user_initiated,
        } => WireCmd::LoadGroupHistory {
            group_id: group_id.clone(),
            is_group: *is_group,
            have: *have,
            user_initiated: *user_initiated,
        },
        WorkerCmd::LoadThreadMediaPage {
            thread_id,
            category,
            cursor,
            limit,
            request_seq,
        } => WireCmd::LoadThreadMediaPage {
            thread_id: thread_id.clone(),
            category: *category,
            cursor: cursor.clone(),
            limit: *limit,
            request_seq: *request_seq,
        },
        WorkerCmd::SearchThreadMessages {
            thread_id,
            query,
            request_id,
        } => WireCmd::SearchThreadMessages {
            thread_id: thread_id.clone(),
            query: query.clone(),
            request_id: *request_id,
        },
        WorkerCmd::SendMessage {
            to_id,
            text,
            is_group,
            client_message_id,
        } => WireCmd::SendMessage {
            to_id: to_id.clone(),
            text: text.clone(),
            is_group: *is_group,
            client_message_id: client_message_id.clone(),
        },
        WorkerCmd::SendGif {
            to_id,
            gif,
            is_group,
            client_message_id,
        } => WireCmd::SendGif {
            to_id: to_id.clone(),
            gif: gif.clone(),
            is_group: *is_group,
            client_message_id: client_message_id.clone(),
        },
        WorkerCmd::SearchGifs { keyword, offset } => WireCmd::SearchGifs {
            keyword: keyword.clone(),
            offset: *offset,
        },
        WorkerCmd::FetchGifTrending { offset } => WireCmd::FetchGifTrending { offset: *offset },
        WorkerCmd::Forward {
            target_id,
            target_is_group,
            msg,
            target_name,
        } => WireCmd::ForwardMany {
            target_id: target_id.clone(),
            target_is_group: *target_is_group,
            msgs: vec![msg.clone()],
            target_name: target_name.clone(),
        },
        WorkerCmd::ForwardMany {
            target_id,
            target_is_group,
            msgs,
            target_name,
        } => WireCmd::ForwardMany {
            target_id: target_id.clone(),
            target_is_group: *target_is_group,
            msgs: msgs.clone(),
            target_name: target_name.clone(),
        },
        WorkerCmd::LoadDraft { uin, thread_id } => WireCmd::LoadDraft {
            uin: uin.clone(),
            thread_id: thread_id.clone(),
        },
        WorkerCmd::SaveDraft {
            uin,
            thread_id,
            text,
            reply_ref,
        } => WireCmd::SaveDraft {
            uin: uin.clone(),
            thread_id: thread_id.clone(),
            text: text.clone(),
            reply_ref: reply_ref.clone(),
        },
        WorkerCmd::SetMessageStarred {
            uin,
            epoch,
            thread_id,
            msg_id,
            starred,
        } => WireCmd::SetMessageStarred {
            uin: uin.clone(),
            epoch: *epoch,
            thread_id: thread_id.clone(),
            msg_id: msg_id.clone(),
            starred: *starred,
        },
        WorkerCmd::CancelUploads => WireCmd::CancelUploads,
        WorkerCmd::PrepareAttachments { paths } => WireCmd::PrepareAttachments {
            paths: paths.clone(),
        },
        WorkerCmd::SendAttachments {
            to_id,
            is_group,
            items,
            caption,
            original_hd,
        } => WireCmd::SendAttachments {
            to_id: to_id.clone(),
            is_group: *is_group,
            items: items.clone(),
            caption: caption.clone(),
            original_hd: *original_hd,
        },
        WorkerCmd::SendSeen {
            thread_id,
            is_group,
            last_msg_id,
        } => WireCmd::SendSeen {
            thread_id: thread_id.clone(),
            last_msg_id: last_msg_id.clone(),
            is_group: *is_group,
        },
        WorkerCmd::SearchMessages { query, generation } => WireCmd::SearchMessages {
            query: query.clone(),
            generation: *generation,
        },
        WorkerCmd::Logout => WireCmd::Logout,
        WorkerCmd::SwitchAccount { target_uin } => WireCmd::SwitchAccount {
            target_uin: target_uin.clone(),
        },
        WorkerCmd::StartCall {
            partner_id,
            partner_name,
            partner_avatar,
            is_video,
            is_group,
        } => WireCmd::StartCall {
            partner_id: partner_id.clone(),
            partner_name: partner_name.clone(),
            partner_avatar: partner_avatar.clone(),
            is_video: *is_video,
            is_group: *is_group,
        },
        WorkerCmd::AnswerCall {
            accept,
            cam_start_off,
            call_id,
        } => WireCmd::AnswerCall {
            accept: *accept,
            cam_start_off: *cam_start_off,
            call_id: call_id.clone(),
        },
        WorkerCmd::EndCall => WireCmd::EndCall,
        WorkerCmd::InviteGroupCallMembers { user_ids } => WireCmd::InviteGroupCallMembers {
            user_ids: user_ids.clone(),
        },
        WorkerCmd::SetCallMediaState {
            is_on_mic,
            is_on_cam,
        } => WireCmd::SetCallMediaState {
            is_on_mic: *is_on_mic,
            is_on_cam: *is_on_cam,
        },
        WorkerCmd::HoldCall { hold } => WireCmd::HoldCall { hold: *hold },
        WorkerCmd::SetCallScreenShare { sharing, is_on_mic } => WireCmd::SetCallScreenShare {
            sharing: *sharing,
            is_on_mic: *is_on_mic,
        },
        WorkerCmd::SetCallDevices {
            mic,
            camera,
            speaker,
            gain,
            ns_enabled,
            adapt_enabled,
            aec_enabled,
            agc_enabled,
        } => WireCmd::SetCallDevices {
            mic: mic.clone(),
            camera: camera.clone(),
            speaker: speaker.clone(),
            gain: *gain,
            ns_enabled: *ns_enabled,
            adapt_enabled: *adapt_enabled,
            aec_enabled: *aec_enabled,
            agc_enabled: *agc_enabled,
        },
        WorkerCmd::CancelDownload { id } => WireCmd::CancelDownload { id: *id },
        WorkerCmd::FetchDocPreview {
            msg_id,
            url,
            file_name,
        } => WireCmd::FetchDocPreview {
            msg_id: msg_id.clone(),
            url: url.clone(),
            file_name: file_name.clone(),
        },
        WorkerCmd::ReadClipboardImage => WireCmd::ReadClipboardImage,
        WorkerCmd::CopyImageToClipboard { request_id, url } => WireCmd::CopyImageToClipboard {
            request_id: *request_id,
            url: url.clone(),
        },
        WorkerCmd::FetchStickerImage { key, url } => WireCmd::FetchStickerImage {
            key: key.clone(),
            url: url.clone(),
        },
        WorkerCmd::FetchBackupImage {
            scope,
            key,
            media_id,
        } => WireCmd::FetchBackupImage {
            account_id: scope.wire_account_id().to_string(),
            generation: scope.wire_generation(),
            key: key.clone(),
            media_id: media_id.clone(),
        },
        WorkerCmd::FetchMapPreview {
            key,
            lat,
            lon,
            zoom,
            width,
            height,
        } => WireCmd::FetchMapPreview {
            key: key.clone(),
            lat: *lat,
            lon: *lon,
            zoom: *zoom,
            width: *width,
            height: *height,
        },
        WorkerCmd::LoadMediaPage {
            request_id,
            thread_id,
            has,
            before,
            limit,
        } => WireCmd::LoadMediaPage {
            request_id: *request_id,
            thread_id: thread_id.clone(),
            has: has.clone(),
            before: before.clone(),
            limit: *limit,
        },
        WorkerCmd::FetchPoll { poll_id } => WireCmd::FetchPoll {
            poll_id: poll_id.clone(),
        },
        WorkerCmd::VotePoll {
            poll_id,
            option_ids,
        } => WireCmd::VotePoll {
            poll_id: poll_id.clone(),
            option_ids: option_ids.clone(),
        },
        WorkerCmd::CreatePoll { thread_id, draft } => WireCmd::CreatePoll {
            thread_id: thread_id.clone(),
            draft: draft.clone(),
        },
        WorkerCmd::SharePoll { poll_id } => WireCmd::SharePoll {
            poll_id: poll_id.clone(),
        },
        WorkerCmd::LockPoll { poll_id } => WireCmd::LockPoll {
            poll_id: poll_id.clone(),
        },
        WorkerCmd::AddPollOption {
            poll_id,
            content,
            voted_option_ids,
        } => WireCmd::AddPollOption {
            poll_id: poll_id.clone(),
            content: content.clone(),
            voted_option_ids: voted_option_ids.clone(),
        },
        WorkerCmd::SetProxy { proxy_url } => WireCmd::SetProxy {
            proxy_url: proxy_url.clone(),
        },
        WorkerCmd::RequestQr => WireCmd::RequestQr,
        WorkerCmd::LoginPassword { phone, pass } => WireCmd::LoginPassword {
            phone: phone.clone(),
            pass: pass.clone(),
        },
        WorkerCmd::EditMessageCommit {
            to_id,
            is_group,
            old_msg,
            new_text,
        } => WireCmd::EditMessageCommit {
            to_id: to_id.clone(),
            is_group: *is_group,
            old_msg: old_msg.clone(),
            new_text: new_text.clone(),
        },
        WorkerCmd::SaveMedia {
            url,
            file_name,
            download_dir,
            cached_path,
            backup_scope,
        } => WireCmd::SaveMedia {
            url: url.clone(),
            file_name: file_name.clone(),
            download_dir: download_dir.clone(),
            cached_path: cached_path.clone(),
            backup_account: backup_scope.account_id.clone(),
            backup_generation: backup_scope.generation,
        },
        WorkerCmd::React {
            to_id,
            is_group,
            msg,
            reaction,
        } => WireCmd::React {
            to_id: to_id.clone(),
            is_group: *is_group,
            msg: msg.clone(),
            reaction: reaction.clone(),
        },
        WorkerCmd::DeleteForMe {
            to_id,
            is_group,
            msg,
        } => WireCmd::DeleteForMe {
            to_id: to_id.clone(),
            is_group: *is_group,
            msg: msg.clone(),
        },
        WorkerCmd::RecallMessage {
            to_id,
            is_group,
            msg,
        } => WireCmd::RecallMessage {
            to_id: to_id.clone(),
            is_group: *is_group,
            msg: msg.clone(),
        },
        WorkerCmd::SendSticker {
            to_id,
            sticker_id,
            cate_id,
            sticker_type,
            is_group,
        } => WireCmd::SendSticker {
            to_id: to_id.clone(),
            sticker_id: *sticker_id,
            cate_id: *cate_id,
            sticker_type: *sticker_type,
            is_group: *is_group,
        },
        WorkerCmd::SearchStickers { keyword } => WireCmd::SearchStickers {
            keyword: keyword.clone(),
        },
        WorkerCmd::PinMessage {
            thread_id,
            is_group,
            msg,
            pin,
            topic_id,
        } => WireCmd::PinMessage {
            thread_id: thread_id.clone(),
            is_group: *is_group,
            msg: msg.clone(),
            pin: *pin,
            topic_id: topic_id.clone(),
        },
        WorkerCmd::DownloadFile {
            url,
            file_name,
            download_dir,
            backup_scope,
        } => WireCmd::DownloadFile {
            url: url.clone(),
            file_name: file_name.clone(),
            download_dir: download_dir.clone(),
            backup_account: backup_scope.account_id.clone(),
            backup_generation: backup_scope.generation,
        },
        WorkerCmd::TranslateMessage {
            thread_id,
            msg_id,
            text,
            target_lang,
            source_lang,
            generation,
        } => WireCmd::TranslateMessage {
            thread_id: thread_id.clone(),
            msg_id: msg_id.clone(),
            text: text.clone(),
            target_lang: target_lang.clone(),
            source_lang: source_lang.clone(),
            generation: *generation,
        },
        WorkerCmd::LookupPhone { phone } => WireCmd::LookupPhone { phone: phone.clone() },
        WorkerCmd::FetchStickerStore => WireCmd::FetchStickerStore,
        WorkerCmd::FetchStickerPack { cate_id, name } => WireCmd::FetchStickerPack {
            cate_id: *cate_id,
            name: name.clone(),
        },
        WorkerCmd::FetchZInstantCard {
            msg_id,
            url,
            base_card,
        } => WireCmd::FetchZInstantCard {
            msg_id: msg_id.clone(),
            url: url.clone(),
            base_card: base_card.clone(),
        },
        WorkerCmd::MuteThread {
            thread_id,
            is_group,
            duration_sec,
            mute,
        } => WireCmd::MuteThread {
            thread_id: thread_id.clone(),
            is_group: *is_group,
            duration_sec: *duration_sec,
            mute: *mute,
        },
        WorkerCmd::SetSplitPriorityInbox {
            uin,
            activation_gen,
            enabled,
            previous,
            op_seq,
        } => WireCmd::SetSplitPriorityInbox {
            uin: uin.clone(),
            activation_gen: *activation_gen,
            enabled: *enabled,
            previous: *previous,
            op_seq: *op_seq,
        },
        WorkerCmd::UpdateArchivedThread {
            uin,
            activation_gen,
            thread_id,
            is_group,
            archive,
            previous_archived,
            version,
            op_seq,
        } => WireCmd::UpdateArchivedThread {
            uin: uin.clone(),
            activation_gen: *activation_gen,
            thread_id: thread_id.clone(),
            is_group: *is_group,
            archive: *archive,
            previous_archived: *previous_archived,
            version: *version,
            op_seq: *op_seq,
        },
        WorkerCmd::SetThreadVanish {
            thread_id,
            duration_sec,
        } => WireCmd::SetThreadVanish {
            thread_id: thread_id.clone(),
            duration_sec: *duration_sec,
        },
        WorkerCmd::DeleteThread {
            thread_id,
            is_group,
            last_cli_msg_id,
        } => WireCmd::DeleteThread {
            thread_id: thread_id.clone(),
            is_group: *is_group,
            last_cli_msg_id: last_cli_msg_id.clone(),
        },
        WorkerCmd::LeaveGroup {
            uin,
            activation_gen,
            group_id,
            silent,
        } => WireCmd::LeaveGroup {
            uin: uin.clone(),
            activation_gen: *activation_gen,
            group_id: group_id.clone(),
            silent: *silent,
        },
        WorkerCmd::FetchSocialProfile { target_uid } => WireCmd::FetchSocialProfile {
            target_uid: target_uid.clone(),
        },
        WorkerCmd::FetchMySocialAvatars { page, count } => WireCmd::FetchMySocialAvatars {
            page: *page,
            count: *count,
        },
        WorkerCmd::FetchTimelineFeed {
            friend_uids,
            shared_media_by_uid,
        } => WireCmd::FetchTimelineFeed {
            friend_uids: friend_uids.clone(),
            shared_media_by_uid: shared_media_by_uid.clone(),
        },
        WorkerCmd::SendTyping {
            thread_id,
            is_group,
        } => WireCmd::SendTyping {
            thread_id: thread_id.clone(),
            is_group: *is_group,
        },
        WorkerCmd::SendVoice {
            to_id,
            is_group,
            voice_path,
            voice_dir,
            mime,
            duration_secs,
        } => WireCmd::SendVoice {
            to_id: to_id.clone(),
            is_group: *is_group,
            voice_path: voice_path.to_string_lossy().into_owned(),
            voice_dir: voice_dir
                .as_ref()
                .map(|dir| dir.to_string_lossy().into_owned()),
            mime: mime.clone(),
            duration_secs: *duration_secs,
        },
        WorkerCmd::SendQuote {
            to_id,
            text,
            quoted,
            is_group,
            client_message_id,
        } => WireCmd::SendQuote {
            to_id: to_id.clone(),
            text: text.clone(),
            quoted: quoted.clone(),
            is_group: *is_group,
            client_message_id: client_message_id.clone(),
        },
        WorkerCmd::SendContactCard {
            to_id,
            contact_uid,
            contact_name,
            is_group,
        } => WireCmd::SendContactCard {
            to_id: to_id.clone(),
            contact_uid: contact_uid.clone(),
            contact_name: contact_name.clone(),
            is_group: *is_group,
        },
        WorkerCmd::FetchGroupMembers { group_id } => WireCmd::FetchGroupMembers {
            group_id: group_id.clone(),
        },
        WorkerCmd::CheckFriendStatus { user_id } => WireCmd::CheckFriendStatus {
            user_id: user_id.clone(),
        },
        WorkerCmd::AddFriend {
            user_id,
            user_name,
        } => WireCmd::AddFriend {
            user_id: user_id.clone(),
            user_name: user_name.clone(),
        },
        WorkerCmd::AcceptFriend {
            user_id,
            user_name,
        } => WireCmd::AcceptFriend {
            user_id: user_id.clone(),
            user_name: user_name.clone(),
        },
        WorkerCmd::RejectFriend {
            user_id,
            user_name,
        } => WireCmd::RejectFriend {
            user_id: user_id.clone(),
            user_name: user_name.clone(),
        },
        WorkerCmd::UndoFriend {
            user_id,
            user_name,
        } => WireCmd::UndoFriend {
            user_id: user_id.clone(),
            user_name: user_name.clone(),
        },
        WorkerCmd::RefreshBoardPins {
            thread_id,
            is_group,
        } => WireCmd::RefreshBoardPins {
            thread_id: thread_id.clone(),
            is_group: *is_group,
        },
        WorkerCmd::ParseLinkPreview { url } => WireCmd::ParseLinkPreview { url: url.clone() },
        WorkerCmd::SuggestComposerStickers { keyword } => {
            WireCmd::SuggestComposerStickers {
                keyword: keyword.clone(),
            }
        }
        WorkerCmd::FetchVideoThumbnail { key, url } => WireCmd::FetchVideoThumbnail {
            key: key.clone(),
            url: url.clone(),
        },
        // In-process commands (outside the M1 allowlist), enumerated so a
        // new `WorkerCmd` variant forces a protocol review.
        WorkerCmd::PickDesktopBackup { .. }
        | WorkerCmd::RecoverDesktopBackupKey { .. }
        | WorkerCmd::ImportDesktopBackup { .. }
        | WorkerCmd::PickOwnBackupDest { .. }
        | WorkerCmd::ExportOwnBackup { .. }
        | WorkerCmd::PickOwnBackupSource { .. }
        | WorkerCmd::ImportOwnBackup { .. }
        | WorkerCmd::ReadNotificationAuthorization { .. }
        | WorkerCmd::RequestNotificationAuthorization { .. }
        | WorkerCmd::PollMessages { .. }
        | WorkerCmd::SyncHistory { .. }
        | WorkerCmd::FlushDrafts { .. }
        | WorkerCmd::PickAttachments { .. }
        | WorkerCmd::TriggerScreenshot
        | WorkerCmd::PersistThreads { .. }
        | WorkerCmd::CheckForUpdates { .. }
        | WorkerCmd::DownloadAndApplyUpdate { .. }
        | WorkerCmd::ForgetLockAndSignOutAll
        | WorkerCmd::WipeLocalData
        | WorkerCmd::PinThread { .. }
        | WorkerCmd::MarkThreadUnread { .. }
        | WorkerCmd::HideThread { .. }
        | WorkerCmd::SyncPhoneMessages { .. }
        | WorkerCmd::ConfirmSyncMsg { .. }
        | WorkerCmd::ResendPhoneSyncRequest { .. }
        | WorkerCmd::LoadPrintPreview { .. }
        | WorkerCmd::LoadPhotoEditorSource { .. }
        | WorkerCmd::ExecuteImagePrint { .. }
        | WorkerCmd::ExportPrintPagePng { .. } => return None,
    })
}

/// Translate a wire command back into a worker command for the daemon.
///
/// Returns `None` for [`WireCmd::SyncDaemonPrefs`]: there is no worker command
/// for it, so the bridge consumes that frame itself.
pub fn wire_cmd_to_worker(cmd: WireCmd) -> Option<WorkerCmd> {
    Some(match cmd {
        WireCmd::RefreshThreads { manual: true } => WorkerCmd::RefreshThreadsManual,
        WireCmd::RefreshThreads { manual: false } => WorkerCmd::RefreshThreads,
        WireCmd::LoadLocalHistory { request } => WorkerCmd::LoadLocalHistory(request),
        WireCmd::LoadGroupHistory {
            group_id,
            is_group,
            have,
            user_initiated,
        } => WorkerCmd::LoadGroupHistory {
            group_id,
            is_group,
            have,
            user_initiated,
        },
        WireCmd::LoadThreadMediaPage {
            thread_id,
            category,
            cursor,
            limit,
            request_seq,
        } => WorkerCmd::LoadThreadMediaPage {
            thread_id,
            category,
            cursor,
            limit,
            request_seq,
        },
        WireCmd::SearchThreadMessages {
            thread_id,
            query,
            request_id,
        } => WorkerCmd::SearchThreadMessages {
            thread_id,
            query,
            request_id,
        },
        WireCmd::SendMessage {
            to_id,
            text,
            is_group,
            client_message_id,
        } => WorkerCmd::SendMessage {
            to_id,
            text,
            is_group,
            client_message_id,
        },
        WireCmd::SendGif {
            to_id,
            gif,
            is_group,
            client_message_id,
        } => WorkerCmd::SendGif {
            to_id,
            gif,
            is_group,
            client_message_id,
        },
        WireCmd::SearchGifs { keyword, offset } => WorkerCmd::SearchGifs { keyword, offset },
        WireCmd::FetchGifTrending { offset } => WorkerCmd::FetchGifTrending { offset },
        WireCmd::ForwardMany {
            target_id,
            target_is_group,
            msgs,
            target_name,
        } => WorkerCmd::ForwardMany {
            target_id,
            target_is_group,
            msgs,
            target_name,
        },
        WireCmd::LoadDraft { uin, thread_id } => WorkerCmd::LoadDraft {
            uin,
            thread_id,
        },
        WireCmd::SaveDraft {
            uin,
            thread_id,
            text,
            reply_ref,
        } => WorkerCmd::SaveDraft {
            uin,
            thread_id,
            text,
            reply_ref,
        },
        WireCmd::SetMessageStarred {
            uin,
            epoch,
            thread_id,
            msg_id,
            starred,
        } => WorkerCmd::SetMessageStarred {
            uin,
            epoch,
            thread_id,
            msg_id,
            starred,
        },
        WireCmd::CancelUploads => WorkerCmd::CancelUploads,
        WireCmd::PrepareAttachments { paths } => WorkerCmd::PrepareAttachments { paths },
        WireCmd::SendAttachments {
            to_id,
            is_group,
            items,
            caption,
            original_hd,
        } => WorkerCmd::SendAttachments {
            to_id,
            is_group,
            items,
            caption,
            original_hd,
        },
        WireCmd::SendSeen {
            thread_id,
            last_msg_id,
            is_group,
        } => WorkerCmd::SendSeen {
            thread_id,
            is_group,
            last_msg_id,
        },
        WireCmd::SearchMessages { query, generation } => {
            WorkerCmd::SearchMessages { query, generation }
        },
        WireCmd::Logout => WorkerCmd::Logout,
        WireCmd::SwitchAccount { target_uin } => WorkerCmd::SwitchAccount { target_uin },
        WireCmd::StartCall {
            partner_id,
            partner_name,
            partner_avatar,
            is_video,
            is_group,
        } => WorkerCmd::StartCall {
            partner_id,
            partner_name,
            partner_avatar,
            is_video,
            is_group,
        },
        WireCmd::AnswerCall {
            accept,
            cam_start_off,
            call_id,
        } => WorkerCmd::AnswerCall {
            accept,
            cam_start_off,
            call_id,
        },
        WireCmd::EndCall => WorkerCmd::EndCall,
        WireCmd::InviteGroupCallMembers { user_ids } => {
            WorkerCmd::InviteGroupCallMembers { user_ids }
        }
        WireCmd::SetCallMediaState {
            is_on_mic,
            is_on_cam,
        } => WorkerCmd::SetCallMediaState {
            is_on_mic,
            is_on_cam,
        },
        WireCmd::HoldCall { hold } => WorkerCmd::HoldCall { hold },
        WireCmd::SetCallScreenShare { sharing, is_on_mic } => {
            WorkerCmd::SetCallScreenShare { sharing, is_on_mic }
        }
        WireCmd::SetCallDevices {
            mic,
            camera,
            speaker,
            gain,
            ns_enabled,
            adapt_enabled,
            aec_enabled,
            agc_enabled,
        } => WorkerCmd::SetCallDevices {
            mic,
            camera,
            speaker,
            gain,
            ns_enabled,
            adapt_enabled,
            aec_enabled,
            agc_enabled,
        },
        WireCmd::CancelDownload { id } => WorkerCmd::CancelDownload { id },
        WireCmd::FetchDocPreview {
            msg_id,
            url,
            file_name,
        } => WorkerCmd::FetchDocPreview {
            msg_id,
            url,
            file_name,
        },
        WireCmd::ReadClipboardImage => WorkerCmd::ReadClipboardImage,
        WireCmd::CopyImageToClipboard { request_id, url } => {
            WorkerCmd::CopyImageToClipboard { request_id, url }
        }
        WireCmd::FetchStickerImage { key, url } => WorkerCmd::FetchStickerImage { key, url },
        WireCmd::FetchBackupImage {
            account_id,
            generation,
            key,
            media_id,
        } => WorkerCmd::FetchBackupImage {
            scope: BackupMediaScope::from_wire(account_id, generation),
            key,
            media_id,
        },
        WireCmd::FetchMapPreview {
            key,
            lat,
            lon,
            zoom,
            width,
            height,
        } => WorkerCmd::FetchMapPreview {
            key,
            lat,
            lon,
            zoom,
            width,
            height,
        },
        WireCmd::LoadMediaPage {
            request_id,
            thread_id,
            has,
            before,
            limit,
        } => WorkerCmd::LoadMediaPage {
            request_id,
            thread_id,
            has,
            before,
            limit,
        },
        WireCmd::FetchPoll { poll_id } => WorkerCmd::FetchPoll { poll_id },
        WireCmd::VotePoll {
            poll_id,
            option_ids,
        } => WorkerCmd::VotePoll {
            poll_id,
            option_ids,
        },
        WireCmd::CreatePoll { thread_id, draft } => WorkerCmd::CreatePoll { thread_id, draft },
        WireCmd::SharePoll { poll_id } => WorkerCmd::SharePoll { poll_id },
        WireCmd::LockPoll { poll_id } => WorkerCmd::LockPoll { poll_id },
        WireCmd::AddPollOption {
            poll_id,
            content,
            voted_option_ids,
        } => WorkerCmd::AddPollOption {
            poll_id,
            content,
            voted_option_ids,
        },
        WireCmd::SetProxy { proxy_url } => WorkerCmd::SetProxy { proxy_url },
        WireCmd::RequestQr => WorkerCmd::RequestQr,
        WireCmd::LoginPassword { phone, pass } => WorkerCmd::LoginPassword { phone, pass },
        WireCmd::EditMessageCommit {
            to_id,
            is_group,
            old_msg,
            new_text,
        } => WorkerCmd::EditMessageCommit {
            to_id,
            is_group,
            old_msg,
            new_text,
        },
        WireCmd::SaveMedia {
            url,
            file_name,
            download_dir,
            cached_path,
            backup_account,
            backup_generation,
        } => WorkerCmd::SaveMedia {
            url,
            file_name,
            download_dir,
            cached_path,
            backup_scope: std::sync::Arc::new(super::BackupMediaScope {
                account_id: backup_account,
                generation: backup_generation,
                retired: std::sync::atomic::AtomicBool::new(false),
            }),
        },
        WireCmd::React {
            to_id,
            is_group,
            msg,
            reaction,
        } => WorkerCmd::React {
            to_id,
            is_group,
            msg,
            reaction,
        },
        WireCmd::DeleteForMe {
            to_id,
            is_group,
            msg,
        } => WorkerCmd::DeleteForMe {
            to_id,
            is_group,
            msg,
        },
        WireCmd::RecallMessage {
            to_id,
            is_group,
            msg,
        } => WorkerCmd::RecallMessage {
            to_id,
            is_group,
            msg,
        },
        WireCmd::SendSticker {
            to_id,
            sticker_id,
            cate_id,
            sticker_type,
            is_group,
        } => WorkerCmd::SendSticker {
            to_id,
            sticker_id,
            cate_id,
            sticker_type,
            is_group,
        },
        WireCmd::SearchStickers { keyword } => WorkerCmd::SearchStickers { keyword },
        WireCmd::TranslateMessage {
            thread_id,
            msg_id,
            text,
            target_lang,
            source_lang,
            generation,
        } => WorkerCmd::TranslateMessage {
            thread_id,
            msg_id,
            text,
            target_lang,
            source_lang,
            generation,
        },
        WireCmd::LookupPhone { phone } => WorkerCmd::LookupPhone { phone },
        WireCmd::FetchStickerStore => WorkerCmd::FetchStickerStore,
        WireCmd::FetchStickerPack { cate_id, name } => {
            WorkerCmd::FetchStickerPack { cate_id, name }
        }
        WireCmd::FetchZInstantCard {
            msg_id,
            url,
            base_card,
        } => WorkerCmd::FetchZInstantCard {
            msg_id,
            url,
            base_card,
        },
        WireCmd::PinMessage {
            thread_id,
            is_group,
            msg,
            pin,
            topic_id,
        } => WorkerCmd::PinMessage {
            thread_id,
            is_group,
            msg,
            pin,
            topic_id,
        },
        WireCmd::DownloadFile {
            url,
            file_name,
            download_dir,
            backup_account,
            backup_generation,
        } => WorkerCmd::DownloadFile {
            url,
            file_name,
            download_dir,
            backup_scope: std::sync::Arc::new(super::BackupMediaScope {
                account_id: backup_account,
                generation: backup_generation,
                retired: std::sync::atomic::AtomicBool::new(false),
            }),
        },
        WireCmd::MuteThread {
            thread_id,
            is_group,
            duration_sec,
            mute,
        } => WorkerCmd::MuteThread {
            thread_id,
            is_group,
            duration_sec,
            mute,
        },
        WireCmd::SetSplitPriorityInbox {
            uin,
            activation_gen,
            enabled,
            previous,
            op_seq,
        } => WorkerCmd::SetSplitPriorityInbox {
            uin,
            activation_gen,
            enabled,
            previous,
            op_seq,
        },
        WireCmd::UpdateArchivedThread {
            uin,
            activation_gen,
            thread_id,
            is_group,
            archive,
            previous_archived,
            version,
            op_seq,
        } => WorkerCmd::UpdateArchivedThread {
            uin,
            activation_gen,
            thread_id,
            is_group,
            archive,
            previous_archived,
            version,
            op_seq,
        },
        WireCmd::SetThreadVanish {
            thread_id,
            duration_sec,
        } => WorkerCmd::SetThreadVanish {
            thread_id,
            duration_sec,
        },
        WireCmd::DeleteThread {
            thread_id,
            is_group,
            last_cli_msg_id,
        } => WorkerCmd::DeleteThread {
            thread_id,
            is_group,
            last_cli_msg_id,
        },
        WireCmd::LeaveGroup {
            uin,
            activation_gen,
            group_id,
            silent,
        } => WorkerCmd::LeaveGroup {
            uin,
            activation_gen,
            group_id,
            silent,
        },
        WireCmd::FetchSocialProfile { target_uid } => {
            WorkerCmd::FetchSocialProfile { target_uid }
        }
        WireCmd::FetchMySocialAvatars { page, count } => {
            WorkerCmd::FetchMySocialAvatars { page, count }
        }
        WireCmd::FetchTimelineFeed {
            friend_uids,
            shared_media_by_uid,
        } => WorkerCmd::FetchTimelineFeed {
            friend_uids,
            shared_media_by_uid,
        },
        WireCmd::SendTyping {
            thread_id,
            is_group,
        } => WorkerCmd::SendTyping {
            thread_id,
            is_group,
        },
        WireCmd::SendVoice {
            to_id,
            is_group,
            voice_path,
            voice_dir,
            mime,
            duration_secs,
        } => WorkerCmd::SendVoice {
            to_id,
            is_group,
            voice_path: voice_path.into(),
            voice_dir: voice_dir.map(Into::into),
            mime,
            duration_secs,
        },
        WireCmd::SendQuote {
            to_id,
            text,
            quoted,
            is_group,
            client_message_id,
        } => WorkerCmd::SendQuote {
            to_id,
            text,
            quoted,
            is_group,
            client_message_id,
        },
        WireCmd::SendContactCard {
            to_id,
            contact_uid,
            contact_name,
            is_group,
        } => WorkerCmd::SendContactCard {
            to_id,
            contact_uid,
            contact_name,
            is_group,
        },
        WireCmd::FetchGroupMembers { group_id } => WorkerCmd::FetchGroupMembers { group_id },
        WireCmd::CheckFriendStatus { user_id } => WorkerCmd::CheckFriendStatus { user_id },
        WireCmd::AddFriend {
            user_id,
            user_name,
        } => WorkerCmd::AddFriend {
            user_id,
            user_name,
        },
        WireCmd::AcceptFriend {
            user_id,
            user_name,
        } => WorkerCmd::AcceptFriend {
            user_id,
            user_name,
        },
        WireCmd::RejectFriend {
            user_id,
            user_name,
        } => WorkerCmd::RejectFriend {
            user_id,
            user_name,
        },
        WireCmd::UndoFriend {
            user_id,
            user_name,
        } => WorkerCmd::UndoFriend {
            user_id,
            user_name,
        },
        WireCmd::RefreshBoardPins {
            thread_id,
            is_group,
        } => WorkerCmd::RefreshBoardPins {
            thread_id,
            is_group,
        },
        WireCmd::ParseLinkPreview { url } => WorkerCmd::ParseLinkPreview { url },
        WireCmd::SuggestComposerStickers { keyword } => {
            WorkerCmd::SuggestComposerStickers { keyword }
        }
        WireCmd::FetchVideoThumbnail { key, url } => WorkerCmd::FetchVideoThumbnail { key, url },
        WireCmd::SyncDaemonPrefs { .. } => return None,
    })
}
