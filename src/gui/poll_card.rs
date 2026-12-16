//! Group poll card: question, options with counts and voters, and voting.
//!
//! The card is drawn under the newest message of a poll in the conversation, as Zalo Web
//! does (`re-notes/44_group_poll.md`). Network calls go through `WorkerCmd::FetchPoll`,
//! `WorkerCmd::VotePoll`, `WorkerCmd::CreatePoll`, `WorkerCmd::SharePoll`,
//! `WorkerCmd::LockPoll` and `WorkerCmd::AddPollOption`.

use super::*;
use crate::poll::{PollDetail, VoteBlock};

/// Per-poll UI state, keyed by poll id in `ZaloGuiApp::polls`.
#[derive(Debug, Default)]
pub(crate) struct PollCardState {
    pub(crate) detail: Option<PollDetail>,
    pub(crate) loading: bool,
    pub(crate) error: Option<String>,
    /// Selection being edited; `None` shows the user's current votes.
    pub(crate) draft: Option<Vec<i64>>,
    pub(crate) voting: bool,
    /// A share, close or add-option request is in flight for this poll.
    pub(crate) lifecycle_busy: bool,
    /// Newest poll event timestamp the loaded detail reflects. A newer vote or create event
    /// in the conversation triggers a refetch, which keeps counts live.
    pub(crate) seen_event_ts: i64,
}

impl PollCardState {
    /// The selection the card shows: the draft, else the user's votes.
    pub(crate) fn shown_selection(&self, my_uid: &str) -> Vec<i64> {
        match (&self.draft, &self.detail) {
            (Some(d), _) => d.clone(),
            (None, Some(detail)) => detail.my_choices(my_uid),
            (None, None) => Vec::new(),
        }
    }

    /// Whether the card needs a (re)fetch for a conversation whose newest event of this
    /// poll is at `latest_event_ts`.
    pub(crate) fn needs_fetch(&self, latest_event_ts: i64) -> bool {
        if self.loading || self.voting || self.lifecycle_busy {
            return false;
        }
        if self.detail.is_none() && self.error.is_none() {
            return true;
        }
        // After an error, only a newer poll event retries on its own; the card offers a
        // manual retry otherwise.
        latest_event_ts > self.seen_event_ts
    }
}

/// What the user did on a card this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PollCardAction {
    Fetch,
    Toggle(i64),
    Submit(Vec<i64>),
    CancelDraft,
    Share,
    Close,
    AddOption(String),
}

impl ZaloGuiApp {
    /// Apply one frame's poll card fetches and clicks: update state, then send the worker
    /// commands. `fetches` carries the newest event timestamp each fetch will reflect.
    pub(super) fn apply_poll_ui(
        &mut self,
        fetches: Vec<(String, i64)>,
        actions: Vec<(String, PollCardAction)>,
    ) {
        let send = |cmd: WorkerCmd| {
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(cmd);
            }
        };
        for (poll_id, ts) in fetches {
            let st = self.polls.entry(poll_id.clone()).or_default();
            st.loading = true;
            st.seen_event_ts = st.seen_event_ts.max(ts);
            send(WorkerCmd::FetchPoll { poll_id });
        }
        for (poll_id, action) in actions {
            let st = self.polls.entry(poll_id.clone()).or_default();
            match action {
                PollCardAction::Fetch => {
                    st.loading = true;
                    st.error = None;
                    send(WorkerCmd::FetchPoll { poll_id });
                }
                PollCardAction::Toggle(id) => {
                    let Some(detail) = st.detail.as_ref() else {
                        continue;
                    };
                    let multi = detail.allow_multi_choices;
                    let current = detail.my_choices(&self.user_uin);
                    let draft = st.draft.get_or_insert(current);
                    crate::poll::toggle_choice(draft, id, multi);
                }
                PollCardAction::Submit(option_ids) => {
                    st.voting = true;
                    send(WorkerCmd::VotePoll {
                        poll_id,
                        option_ids,
                    });
                }
                PollCardAction::CancelDraft => st.draft = None,
                PollCardAction::Share => {
                    st.lifecycle_busy = true;
                    send(WorkerCmd::SharePoll { poll_id });
                }
                PollCardAction::Close => {
                    st.lifecycle_busy = true;
                    send(WorkerCmd::LockPoll { poll_id });
                }
                PollCardAction::AddOption(content) => {
                    let (duplicate, voted_option_ids) = match st.detail.as_ref() {
                        Some(detail) => (
                            detail
                                .options
                                .iter()
                                .any(|o| o.content.trim().eq_ignore_ascii_case(content.trim())),
                            detail.my_choices(&self.user_uin),
                        ),
                        None => (false, Vec::new()),
                    };
                    let known = st.detail.is_some();
                    if duplicate {
                        let toast = "Phương án này đã tồn tại".to_string();
                        st.lifecycle_busy = false;
                        self.show_toast(toast);
                    } else if known {
                        st.lifecycle_busy = true;
                        send(WorkerCmd::AddPollOption {
                            poll_id,
                            content,
                            voted_option_ids,
                        });
                    }
                }
            }
        }
    }
}

const CARD_MAX_W: f32 = 400.0;
const ROW_H: f32 = 34.0;
const VOTER_PREVIEW: usize = 3;

fn voter_line(uids: &[String], names: &HashMap<String, String>, my_uid: &str) -> String {
    let label = |uid: &String| -> String {
        if !my_uid.is_empty() && uid == my_uid {
            "Bạn".to_string()
        } else {
            names
                .get(uid)
                .cloned()
                .unwrap_or_else(|| "Thành viên".into())
        }
    };
    let shown: Vec<String> = uids.iter().take(VOTER_PREVIEW).map(label).collect();
    let rest = uids.len().saturating_sub(VOTER_PREVIEW);
    if rest > 0 {
        format!("{} và {rest} người khác", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

fn format_deadline(ms: i64) -> String {
    crate::clock::local_datetime(ms)
        .map(|t| t.format("%H:%M %d/%m/%Y").to_string())
        .unwrap_or_default()
}

/// Draw one poll card. `question_hint` comes from the event and is shown until the detail
/// arrives.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_poll_card(
    ui: &mut egui::Ui,
    question_hint: &str,
    state: Option<&PollCardState>,
    my_uid: &str,
    names: &HashMap<String, String>,
    pal: &ThemePalette,
    now_ms: i64,
) -> Option<PollCardAction> {
    let mut action = None;
    let avail_w = ui.available_width();
    let min_w = 160.0_f32.min(CARD_MAX_W);
    let max_w = CARD_MAX_W.max(min_w);
    let card_w = (avail_w - 24.0).clamp(min_w, max_w);
    ui.horizontal(|ui| {
        ui.add_space(((avail_w - card_w) * 0.5).max(0.0));
        egui::Frame::none()
            .fill(pal.bg_elevated)
            .stroke(Stroke::new(1.0_f32, pal.border))
            .rounding(Rounding::same(12.0))
            .inner_margin(Margin::same(12.0))
            .show(ui, |ui| {
                let inner_w = card_w - 24.0;
                ui.set_width(inner_w);
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("BÌNH CHỌN")
                            .size(10.5)
                            .strong()
                            .color(pal.text_muted),
                    );
                    let detail = state.and_then(|s| s.detail.as_ref());
                    let question = detail
                        .map(|d| d.question.as_str())
                        .filter(|q| !q.trim().is_empty())
                        .unwrap_or(question_hint);
                    ui.add(
                        egui::Label::new(
                            RichText::new(question.trim())
                                .size(14.5)
                                .strong()
                                .color(pal.text_primary),
                        )
                        .wrap(),
                    );
                    match (state, detail) {
                        (Some(st), Some(d)) => {
                            if let Some(a) =
                                render_poll_body(ui, d, st, my_uid, names, pal, now_ms, inner_w)
                            {
                                action = Some(a);
                            }
                        }
                        (Some(st), None) if st.loading => {
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    RichText::new("Đang tải bình chọn…")
                                        .size(12.5)
                                        .color(pal.text_secondary),
                                );
                            });
                        }
                        (Some(st), None) if st.error.is_some() => {
                            ui.add_space(6.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "Có lỗi xảy ra khi lấy thông tin bình chọn ({})",
                                        st.error.as_deref().unwrap_or_default()
                                    ))
                                    .size(12.5)
                                    .color(pal.danger_text),
                                )
                                .wrap(),
                            );
                            if ui
                                .button("Thử lại")
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                action = Some(PollCardAction::Fetch);
                            }
                        }
                        _ => {
                            ui.add_space(6.0);
                            ui.spinner();
                        }
                    }
                });
            });
    });
    action
}

#[allow(clippy::too_many_arguments)]
fn render_poll_body(
    ui: &mut egui::Ui,
    d: &PollDetail,
    st: &PollCardState,
    my_uid: &str,
    names: &HashMap<String, String>,
    pal: &ThemePalette,
    now_ms: i64,
    inner_w: f32,
) -> Option<PollCardAction> {
    let mut action = None;
    let mut flags: Vec<String> = Vec::new();
    if d.allow_multi_choices {
        flags.push("Chọn nhiều phương án".into());
    }
    if d.is_anonymous {
        flags.push("Bình chọn ẩn danh".into());
    }
    if d.expired_time > 0 {
        flags.push(format!("Kết thúc lúc {}", format_deadline(d.expired_time)));
    }
    if !flags.is_empty() {
        ui.label(
            RichText::new(flags.join(" · "))
                .size(11.5)
                .color(pal.text_muted),
        );
    }
    ui.add_space(8.0);

    let block = d.vote_block(my_uid, now_ms);
    let hidden = d.results_hidden(my_uid);
    let selection = st.shown_selection(my_uid);
    let max_votes = d.options.iter().map(|o| o.votes).max().unwrap_or(0).max(1);
    let can_click = block.is_none() && !st.voting;

    for opt in &d.options {
        let selected = selection.contains(&opt.id);
        let (rect, resp) = ui.allocate_exact_size(
            Vec2::new(inner_w, ROW_H),
            if can_click {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        let painter = ui.painter_at(rect);
        let rounding = Rounding::same(8.0);
        painter.rect_filled(rect, rounding, pal.bg_input_track);
        if !hidden && opt.votes > 0 {
            let frac = opt.votes as f32 / max_votes as f32;
            let mut fill = rect;
            fill.set_width((rect.width() * frac).max(8.0));
            painter.rect_filled(fill, rounding, pal.primary.gamma_multiply(0.22));
        }
        if selected || (resp.hovered() && can_click) {
            painter.rect_stroke(rect, rounding, Stroke::new(1.0_f32, pal.primary));
        }
        let mark_c = Pos2::new(rect.left() + 16.0, rect.center().y);
        let mark_r = 7.0;
        let mark_rect = Rect::from_center_size(mark_c, Vec2::splat(mark_r * 2.0));
        let mark_round = if d.allow_multi_choices {
            Rounding::same(3.0)
        } else {
            Rounding::same(mark_r)
        };
        if selected {
            painter.rect_filled(mark_rect, mark_round, pal.primary);
            draw_lucide_icon(&painter, mark_c, lucide::CHECK, 10.0, pal.primary_fg);
        } else {
            painter.rect_stroke(mark_rect, mark_round, Stroke::new(1.4_f32, pal.text_muted));
        }
        let count_text = if hidden {
            String::new()
        } else {
            opt.votes.to_string()
        };
        let count_w = if count_text.is_empty() { 0.0 } else { 34.0 };
        let text_left = rect.left() + 32.0;
        let text_w = (rect.right() - 10.0 - count_w - text_left).max(20.0);
        let galley = ui.fonts(|f| {
            f.layout(
                opt.content.clone(),
                FontId::proportional(13.0),
                pal.text_primary,
                text_w,
            )
        });
        let text_pos = Pos2::new(
            text_left,
            rect.center().y - galley.size().y.min(ROW_H) * 0.5,
        );
        painter.galley(text_pos, galley, pal.text_primary);
        if !count_text.is_empty() {
            painter.text(
                Pos2::new(rect.right() - 10.0, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                count_text,
                FontId::proportional(12.5),
                pal.text_secondary,
            );
        }
        let resp = if can_click {
            resp.on_hover_cursor(CursorIcon::PointingHand)
        } else {
            resp
        };
        if resp.clicked() {
            action = Some(PollCardAction::Toggle(opt.id));
        }
        if !hidden && !d.is_anonymous && !opt.voters.is_empty() {
            ui.add(
                egui::Label::new(
                    RichText::new(voter_line(&opt.voters, names, my_uid))
                        .size(11.0)
                        .color(pal.text_muted),
                )
                .wrap(),
            );
        }
        ui.add_space(5.0);
    }

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let voters = d.voter_count();
        let summary = if hidden {
            "Bình chọn để xem kết quả".to_string()
        } else if voters == 0 {
            "Chưa có ai bình chọn".to_string()
        } else {
            let total = d.vote_total();
            if d.allow_multi_choices && total != voters {
                format!("{voters} người bình chọn, {total} lượt bình chọn")
            } else {
                format!("{voters} người bình chọn")
            }
        };
        ui.label(RichText::new(summary).size(11.5).color(pal.text_secondary));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if st.voting {
                ui.spinner();
                return;
            }
            if let Some(b) = block {
                let icon = if b == VoteBlock::Closed {
                    lucide::LOCK
                } else {
                    lucide::CLOCK
                };
                ui.label(
                    RichText::new(format!("{icon} {}", b.label()))
                        .size(11.5)
                        .color(pal.text_muted),
                );
                return;
            }
            let current = d.my_choices(my_uid);
            let changed = crate::poll::selection_changed(&selection, &current);
            let label = if current.is_empty() {
                "Bình chọn"
            } else {
                "Đổi lựa chọn"
            };
            let btn =
                egui::Button::new(RichText::new(label).size(12.5).strong().color(if changed {
                    pal.primary_fg
                } else {
                    pal.text_muted
                }))
                .fill(if changed {
                    pal.primary
                } else {
                    pal.bg_input_track
                })
                .rounding(Rounding::same(8.0));
            if ui
                .add_enabled(changed, btn)
                .on_hover_cursor(CursorIcon::PointingHand)
                .clicked()
            {
                action = Some(PollCardAction::Submit(selection.clone()));
            }
            if st.draft.is_some() && changed && ui.small_button("Hủy").clicked() {
                action = Some(PollCardAction::CancelDraft);
            }
        });
    });
    if d.is_hide_vote_preview && block.is_none() {
        ui.label(
            RichText::new("Bạn không thể thay đổi lựa chọn sau khi bình chọn")
                .size(11.0)
                .color(pal.text_muted),
        );
    }
    if !d.closed && d.allow_add_new_option {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let key = Id::new(format!("poll_add_option_{}", d.poll_id));
            let mut text: String = ui
                .ctx()
                .data(|data| data.get_temp::<String>(key).unwrap_or_default());
            let edit = ui.add_enabled(
                !st.lifecycle_busy,
                egui::TextEdit::singleline(&mut text)
                    .hint_text("Thêm phương án mới")
                    .desired_width((inner_w - 92.0).max(80.0)),
            );
            let add_clicked = ui
                .add_enabled(!st.lifecycle_busy, egui::Button::new("Thêm"))
                .clicked();
            let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if (add_clicked || entered) && action.is_none() {
                let content = text.trim().to_string();
                ui.ctx()
                    .data_mut(|data| data.insert_temp(key, String::new()));
                if !content.is_empty() {
                    action = Some(PollCardAction::AddOption(content));
                }
            } else {
                ui.ctx().data_mut(|data| data.insert_temp(key, text));
            }
        });
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui
            .add_enabled(!st.lifecycle_busy, egui::Button::new("Chia sẻ"))
            .clicked()
            && action.is_none()
        {
            action = Some(PollCardAction::Share);
        }
        let is_creator = !my_uid.is_empty() && d.creator == my_uid;
        if is_creator && !d.closed {
            let confirm_key = Id::new(format!("poll_close_confirm_{}", d.poll_id));
            let confirming: bool = ui
                .ctx()
                .data(|data| data.get_temp::<bool>(confirm_key).unwrap_or_default());
            let label = if confirming {
                "Xác nhận đóng bình chọn"
            } else {
                "Đóng bình chọn"
            };
            if ui
                .add_enabled(!st.lifecycle_busy, egui::Button::new(label))
                .clicked()
            {
                if confirming {
                    ui.ctx()
                        .data_mut(|data| data.insert_temp(confirm_key, false));
                    if action.is_none() {
                        action = Some(PollCardAction::Close);
                    }
                } else {
                    ui.ctx()
                        .data_mut(|data| data.insert_temp(confirm_key, true));
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_secs(4));
                }
            }
        }
    });
    action
}

/// Draft held while the poll creation modal is open.
pub(crate) struct PollCreateDraftState {
    pub(crate) thread_id: String,
    pub(crate) question: String,
    pub(crate) options: Vec<String>,
    pub(crate) allow_multi_choices: bool,
    pub(crate) allow_add_new_option: bool,
    pub(crate) is_anonymous: bool,
    pub(crate) is_hide_vote_preview: bool,
    /// Epoch-ms deadline text; empty means no deadline.
    pub(crate) deadline_text: String,
    pub(crate) sending: bool,
    pub(crate) error: Option<String>,
}

impl PollCreateDraftState {
    /// A blank draft for `thread_id` with two empty option rows.
    pub(crate) fn new(thread_id: String) -> Self {
        Self {
            thread_id,
            question: String::new(),
            options: vec![String::new(), String::new()],
            allow_multi_choices: true,
            allow_add_new_option: true,
            is_anonymous: false,
            is_hide_vote_preview: false,
            deadline_text: String::new(),
            sending: false,
            error: None,
        }
    }
}

impl ZaloGuiApp {
    /// Poll creation modal, opened from the composer attach menu in group threads.
    pub(super) fn render_poll_create_modal(&mut self, ctx: &egui::Context, pal: &ThemePalette) {
        if self.poll_create_draft.is_none() {
            return;
        }
        let sending_now = self.poll_create_draft.as_ref().is_some_and(|d| d.sending);
        if ctx.input(|i| i.key_pressed(Key::Escape)) && !sending_now {
            self.poll_create_draft = None;
            return;
        }
        let mut open = true;
        let mut remove_idx: Option<usize> = None;
        let mut submit = false;
        let screen = ctx.screen_rect();
        let card_w = (screen.width() - 48.0).clamp(340.0, 480.0);
        egui::Window::new("Tạo bình chọn")
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(card_w, 0.0))
            .frame(
                egui::Frame::none()
                    .fill(pal.bg_elevated)
                    .rounding(Rounding::same(12.0))
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .inner_margin(Margin::same(18.0)),
            )
            .show(ctx, |ui| {
                let Some(draft) = self.poll_create_draft.as_mut() else {
                    return;
                };
                ui.set_enabled(!draft.sending);
                ui.set_width((card_w - 36.0).max(200.0));
                ui.label(
                    RichText::new("Câu hỏi")
                        .size(12.5)
                        .strong()
                        .color(pal.text_primary),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut draft.question)
                        .hint_text("Nhập câu hỏi bình chọn")
                        .desired_width((card_w - 36.0).max(200.0)),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Phương án")
                        .size(12.5)
                        .strong()
                        .color(pal.text_primary),
                );
                let options_len = draft.options.len();
                for (idx, opt) in draft.options.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(opt)
                                .hint_text(format!("Phương án {}", idx + 1))
                                .desired_width((card_w - 110.0).max(140.0)),
                        );
                        if options_len > 2 && ui.small_button("Xóa").clicked() {
                            remove_idx = Some(idx);
                        }
                    });
                }
                if draft.options.len() < 30 && ui.button("Thêm phương án").clicked() {
                    draft.options.push(String::new());
                }
                ui.add_space(8.0);
                if draft.is_hide_vote_preview {
                    draft.allow_add_new_option = false;
                }
                ui.checkbox(&mut draft.allow_multi_choices, "Cho chọn nhiều phương án");
                ui.checkbox(
                    &mut draft.allow_add_new_option,
                    "Cho phép thêm phương án mới",
                );
                ui.checkbox(&mut draft.is_anonymous, "Bình chọn ẩn danh");
                ui.checkbox(
                    &mut draft.is_hide_vote_preview,
                    "Ẩn kết quả đến khi bình chọn",
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Hạn kết thúc (ms epoch, để trống nếu không giới hạn)")
                        .size(12.0)
                        .color(pal.text_secondary),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut draft.deadline_text)
                        .hint_text("Ví dụ: 1735689600000")
                        .desired_width((card_w - 36.0).max(200.0)),
                );
                if let Some(err) = &draft.error {
                    ui.add_space(6.0);
                    ui.label(RichText::new(err.clone()).size(12.5).color(pal.danger_text));
                }
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if draft.sending {
                        ui.spinner();
                        ui.label(
                            RichText::new("Đang tạo bình chọn…")
                                .size(12.5)
                                .color(pal.text_secondary),
                        );
                    } else if ui.button("Tạo bình chọn").clicked() {
                        submit = true;
                    }
                });
            });
        if let Some(idx) = remove_idx {
            if let Some(draft) = self.poll_create_draft.as_mut() {
                if draft.options.len() > 2 && idx < draft.options.len() {
                    draft.options.remove(idx);
                }
            }
        }
        if submit {
            let outcome: Result<crate::poll::PollCreateDraft, String> = {
                let Some(draft) = self.poll_create_draft.as_mut() else {
                    return;
                };
                let deadline_text = draft.deadline_text.trim().to_string();
                let expired_time = if deadline_text.is_empty() {
                    Ok(0)
                } else {
                    deadline_text
                        .parse::<i64>()
                        .map_err(|_| "Hạn kết thúc không hợp lệ (nhập số ms epoch)".to_string())
                };
                expired_time.and_then(|expired_time| {
                    let raw = crate::poll::PollCreateDraft {
                        question: draft.question.clone(),
                        options: draft.options.clone(),
                        allow_multi_choices: draft.allow_multi_choices,
                        allow_add_new_option: draft.allow_add_new_option,
                        is_anonymous: draft.is_anonymous,
                        is_hide_vote_preview: draft.is_hide_vote_preview,
                        expired_time,
                    };
                    let now_ms = crate::login::unix_now().saturating_mul(1000);
                    crate::poll::validate_poll_create(&raw, now_ms)
                })
            };
            match outcome {
                Ok(normalized) => {
                    if let Some(draft) = self.poll_create_draft.as_mut() {
                        draft.sending = true;
                        draft.error = None;
                        let thread_id = draft.thread_id.clone();
                        if let Some(tx) = WORKER_TX.get() {
                            let _ = tx.send(WorkerCmd::CreatePoll {
                                thread_id,
                                draft: normalized,
                            });
                        }
                    }
                }
                Err(e) => {
                    if let Some(draft) = self.poll_create_draft.as_mut() {
                        draft.error = Some(e);
                    }
                }
            }
        }
        if !open {
            self.poll_create_draft = None;
        }
    }
}
