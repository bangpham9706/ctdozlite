//! Group polls: the poll a `group.poll` event points to, its detail, and vote state.
//!
//! Protocol evidence (endpoints, params, response fields) is in `re-notes/44_group_poll.md`.

use serde_json::{json, Value};

use crate::chat::ChatMessage;

/// Server error for a vote on a closed or locked poll (`STR_BLOCKED_POLL` in Zalo Web).
pub const ERR_POLL_BLOCKED: i64 = 166;

/// Server error for a create against a group the server rejects.
pub const ERR_POLL_INVALID_GROUP: i64 = 161;

/// The poll a `group.poll` message refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollRef {
    pub poll_id: String,
    /// `content.action`: `create`, `vote`, … (empty when the server sent none).
    pub action: String,
    /// `params.question`, shown until the detail arrives.
    pub question: String,
}

/// Read the poll id and action from a message's stored wire content.
///
/// Only `group.poll` rows qualify; `content` and `content.params` may each be a JSON object
/// or a JSON string.
pub fn poll_ref(msg: &ChatMessage) -> Option<PollRef> {
    if msg.wire_ref.original_type.as_ref().and_then(Value::as_str) != Some("group.poll") {
        return None;
    }
    poll_ref_from_content(msg.wire_ref.fields.get("content")?)
}

fn as_object(v: &Value) -> Option<Value> {
    match v {
        Value::Object(_) => Some(v.clone()),
        Value::String(s) if s.trim_start().starts_with('{') => serde_json::from_str(s).ok(),
        _ => None,
    }
}

fn id_string(v: &Value) -> Option<String> {
    let s = match v {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_string(),
        _ => return None,
    };
    (!s.is_empty() && s != "0").then_some(s)
}

/// [`poll_ref`] on a raw `content` value.
pub fn poll_ref_from_content(content: &Value) -> Option<PollRef> {
    let content = as_object(content)?;
    let params = content.get("params").and_then(as_object)?;
    let poll_id = params.get("pollId").and_then(id_string)?;
    let action = content
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let question = params
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    Some(PollRef {
        poll_id,
        action,
        question,
    })
}

/// One answer of a poll.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PollOption {
    pub id: i64,
    pub content: String,
    pub votes: i64,
    /// Whether the current user picked this option, as the server reports it.
    pub voted: bool,
    /// Voter uids; empty for anonymous polls.
    pub voters: Vec<String>,
}

/// A poll as `/api/poll/detail` returns it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PollDetail {
    pub poll_id: String,
    pub question: String,
    pub creator: String,
    pub options: Vec<PollOption>,
    pub joined: bool,
    pub closed: bool,
    pub allow_multi_choices: bool,
    /// Whether voters may add their own option to this poll.
    pub allow_add_new_option: bool,
    pub is_anonymous: bool,
    pub is_hide_vote_preview: bool,
    /// Group the poll belongs to, when the server sends it.
    pub group_id: String,
    /// `poll_type` from the server (`0` for a plain poll).
    pub poll_type: i64,
    /// Deadline in ms since the epoch; `0` means none.
    pub expired_time: i64,
    /// Distinct voters, when the server sends it.
    pub num_vote: Option<i64>,
}

fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn as_bool(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    }
}

fn parse_option(v: &Value) -> Option<PollOption> {
    let id = as_i64(v.get("option_id"))?;
    let voters = v
        .get("voters")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(id_string).collect())
        .unwrap_or_default();
    Some(PollOption {
        id,
        content: v
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        votes: as_i64(v.get("votes")).unwrap_or(0).max(0),
        voted: as_bool(v.get("voted")),
        voters,
    })
}

/// Unwrap a decrypted poll response to its `data` object.
///
/// # Errors
/// Returns a Vietnamese message when `error_code` is non-zero (code `166` is a closed or
/// locked poll) or when `data` is missing.
pub fn poll_response_data(resp: &Value) -> anyhow::Result<Value> {
    let code = resp.get("error_code").and_then(Value::as_i64).unwrap_or(0);
    if code == ERR_POLL_BLOCKED {
        anyhow::bail!("Bình chọn đã bị khóa");
    }
    if code == ERR_POLL_INVALID_GROUP {
        anyhow::bail!("Nhóm không hợp lệ (mã lỗi 161)");
    }
    if code != 0 {
        let msg = resp
            .get("error_message")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .unwrap_or("yêu cầu bình chọn bị từ chối");
        anyhow::bail!("mã lỗi {code}: {msg}");
    }
    resp.get("data")
        .and_then(as_object)
        .ok_or_else(|| anyhow::anyhow!("phản hồi bình chọn không có dữ liệu"))
}

/// Parse a decrypted `/api/poll/detail` response.
///
/// # Errors
/// See [`poll_response_data`]; also fails when `data` has no options.
pub fn parse_poll_detail(resp: &Value) -> anyhow::Result<PollDetail> {
    let data = poll_response_data(resp)?;
    let options = parse_options(&data)
        .ok_or_else(|| anyhow::anyhow!("phản hồi bình chọn không có phương án"))?;
    Ok(PollDetail {
        poll_id: data.get("poll_id").and_then(id_string).unwrap_or_default(),
        question: data
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        creator: data.get("creator").and_then(id_string).unwrap_or_default(),
        options,
        joined: as_bool(data.get("joined")),
        closed: as_bool(data.get("closed")),
        allow_multi_choices: as_bool(data.get("allow_multi_choices")),
        allow_add_new_option: as_bool(data.get("allow_add_new_option")),
        is_anonymous: as_bool(data.get("is_anonymous")),
        is_hide_vote_preview: as_bool(data.get("is_hide_vote_preview")),
        group_id: data.get("group_id").and_then(id_string).unwrap_or_default(),
        poll_type: as_i64(data.get("poll_type")).unwrap_or(0),
        expired_time: as_i64(data.get("expired_time")).unwrap_or(0),
        num_vote: as_i64(data.get("num_vote")),
    })
}

/// Options from a response `data` object (`/api/poll/vote` answers with these only).
pub fn parse_options(data: &Value) -> Option<Vec<PollOption>> {
    let list = data.get("options")?.as_array()?;
    Some(list.iter().filter_map(parse_option).collect())
}

/// `getPollDetail` params: `{poll_id, imei}`.
pub fn detail_params(poll_id: &str, imei: &str) -> Value {
    json!({ "poll_id": poll_id_value(poll_id), "imei": imei })
}

/// `vote` params: `{poll_id, option_ids, imei}`; `option_ids` is a plain array.
pub fn vote_params(poll_id: &str, option_ids: &[i64], imei: &str) -> Value {
    json!({ "poll_id": poll_id_value(poll_id), "option_ids": option_ids, "imei": imei })
}

/// Draft of a new poll, before params are built.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PollCreateDraft {
    pub question: String,
    pub options: Vec<String>,
    pub allow_multi_choices: bool,
    pub allow_add_new_option: bool,
    pub is_anonymous: bool,
    pub is_hide_vote_preview: bool,
    /// Deadline in ms since the epoch; `0` means none.
    pub expired_time: i64,
}

/// Normalise a create draft, or explain in Vietnamese why it cannot be sent.
///
/// Trims the question and options, drops empty and duplicate options, forces
/// `allow_add_new_option` off for hide-preview polls, and requires a deadline of
/// `0` (none) or a time after `now_ms`.
///
/// # Errors
/// Returns a user-facing Vietnamese message: empty or overlong question, fewer than
/// two or more than thirty options, or a deadline that is not in the future.
pub fn validate_poll_create(
    draft: &PollCreateDraft,
    now_ms: i64,
) -> Result<PollCreateDraft, String> {
    let question = draft.question.trim().to_string();
    if question.is_empty() {
        return Err("Câu hỏi bình chọn không được để trống".into());
    }
    if question.chars().count() > 200 {
        return Err("Câu hỏi bình chọn tối đa 200 ký tự".into());
    }
    let mut options: Vec<String> = Vec::new();
    for raw in &draft.options {
        let opt = raw.trim().to_string();
        if !opt.is_empty() && !options.contains(&opt) {
            options.push(opt);
        }
    }
    if options.len() < 2 {
        return Err("Bình chọn cần ít nhất 2 phương án".into());
    }
    if options.len() > 30 {
        return Err("Bình chọn tối đa 30 phương án".into());
    }
    if draft.expired_time != 0 && draft.expired_time <= now_ms {
        return Err("Hạn kết thúc phải ở thời điểm trong tương lai".into());
    }
    Ok(PollCreateDraft {
        question,
        options,
        allow_multi_choices: draft.allow_multi_choices,
        allow_add_new_option: draft.allow_add_new_option && !draft.is_hide_vote_preview,
        is_anonymous: draft.is_anonymous,
        is_hide_vote_preview: draft.is_hide_vote_preview,
        expired_time: draft.expired_time,
    })
}

/// `createPoll` params (cmd `12080`); `group_id` is the cleaned grid and `src` is `CHAT_BAR`.
pub fn create_params(group_id: &str, draft: &PollCreateDraft, imei: &str) -> Value {
    json!({
        "group_id": group_id,
        "question": draft.question,
        "options": draft.options,
        "allow_multi_choices": draft.allow_multi_choices,
        "allow_add_new_option": draft.allow_add_new_option,
        "is_anonymous": draft.is_anonymous,
        "is_hide_vote_preview": draft.is_hide_vote_preview,
        "poll_type": 0,
        "expired_time": draft.expired_time,
        "pinAct": 0,
        "src": 1,
        "imei": imei,
    })
}

/// `addOption` params (cmd `12083`): `new_options` is a JSON string and no `imei` is sent.
pub fn add_option_params(poll_id: &str, content: &str, voted_option_ids: &[i64]) -> Value {
    let new_options = json!([{ "content": content, "voted": false }]).to_string();
    json!({
        "poll_id": poll_id_value(poll_id),
        "new_options": new_options,
        "voted_option_ids": voted_option_ids,
    })
}

/// `sharePoll` params (cmd `12085`): `{poll_id, imei}`.
pub fn share_params(poll_id: &str, imei: &str) -> Value {
    json!({ "poll_id": poll_id_value(poll_id), "imei": imei })
}

/// `lockPoll` params (cmd `12089`): `{poll_id, imei}`.
pub fn end_params(poll_id: &str, imei: &str) -> Value {
    json!({ "poll_id": poll_id_value(poll_id), "imei": imei })
}

/// The web client sends the numeric `pollId` from the event unchanged.
fn poll_id_value(poll_id: &str) -> Value {
    poll_id
        .trim()
        .parse::<i64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::from(poll_id.trim()))
}

/// Why the user cannot vote right now, if anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoteBlock {
    Closed,
    Expired,
    /// "Hide results until voted" polls cannot be changed after voting.
    Final,
}

impl VoteBlock {
    /// User-facing reason.
    pub fn label(self) -> &'static str {
        match self {
            Self::Closed => "Bình chọn đã đóng",
            Self::Expired => "Bình chọn đã hết hạn",
            Self::Final => "Không thể thay đổi bình chọn",
        }
    }
}

impl PollDetail {
    /// Option ids the user has picked: `my_uid` among the voters, or the server's `voted`
    /// flag when the voter list is withheld (anonymous polls).
    pub fn my_choices(&self, my_uid: &str) -> Vec<i64> {
        self.options
            .iter()
            .filter(|o| {
                (!my_uid.is_empty() && o.voters.iter().any(|v| v == my_uid))
                    || (o.voted && o.voters.is_empty())
            })
            .map(|o| o.id)
            .collect()
    }

    /// Distinct voters: `num_vote`, else the union of the voter lists.
    pub fn voter_count(&self) -> i64 {
        if let Some(n) = self.num_vote.filter(|n| *n > 0) {
            return n;
        }
        let mut uids: Vec<&str> = self
            .options
            .iter()
            .flat_map(|o| o.voters.iter().map(String::as_str))
            .collect();
        uids.sort_unstable();
        uids.dedup();
        uids.len() as i64
    }

    /// Total votes across options.
    pub fn vote_total(&self) -> i64 {
        self.options.iter().map(|o| o.votes).sum()
    }

    /// Results stay hidden for "hide results until voted" polls the user has not joined.
    pub fn results_hidden(&self, my_uid: &str) -> bool {
        self.is_hide_vote_preview && !self.joined && self.my_choices(my_uid).is_empty()
    }

    /// `None` when the user may vote (or change their vote) at `now_ms`.
    pub fn vote_block(&self, my_uid: &str, now_ms: i64) -> Option<VoteBlock> {
        if self.closed {
            return Some(VoteBlock::Closed);
        }
        if self.expired_time > 0 && self.expired_time < now_ms {
            return Some(VoteBlock::Expired);
        }
        if self.is_hide_vote_preview && !self.my_choices(my_uid).is_empty() {
            return Some(VoteBlock::Final);
        }
        None
    }

    /// Replace the options with a vote reply's, marking the poll as joined.
    pub fn apply_vote_reply(&mut self, options: Vec<PollOption>) {
        if !options.is_empty() {
            self.options = options;
        }
        self.joined = true;
    }
}

/// Toggle `id` in a pending selection, honouring single-choice polls.
pub fn toggle_choice(selection: &mut Vec<i64>, id: i64, multi: bool) {
    if let Some(pos) = selection.iter().position(|x| *x == id) {
        selection.remove(pos);
    } else if multi {
        selection.push(id);
    } else {
        selection.clear();
        selection.push(id);
    }
}

/// Whether `selection` differs from `current` as a set.
pub fn selection_changed(selection: &[i64], current: &[i64]) -> bool {
    let mut a = selection.to_vec();
    let mut b = current.to_vec();
    a.sort_unstable();
    a.dedup();
    b.sort_unstable();
    b.dedup();
    a != b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(question: &str, options: &[&str]) -> PollCreateDraft {
        PollCreateDraft {
            question: question.to_string(),
            options: options.iter().map(|o| o.to_string()).collect(),
            allow_multi_choices: true,
            allow_add_new_option: true,
            is_anonymous: false,
            is_hide_vote_preview: false,
            expired_time: 0,
        }
    }

    #[test]
    fn create_params_exact_shape() {
        let mut d = draft(" Hỏi gì? ", &["Có", "Không"]);
        d.expired_time = 1_700_000_000_000;
        let v = create_params("12345", &d, "imei-xyz");
        let obj = v.as_object().expect("params object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "allow_add_new_option",
                "allow_multi_choices",
                "expired_time",
                "group_id",
                "imei",
                "is_anonymous",
                "is_hide_vote_preview",
                "options",
                "pinAct",
                "poll_type",
                "question",
                "src",
            ]
        );
        assert_eq!(v["group_id"], json!("12345"));
        assert_eq!(v["imei"], json!("imei-xyz"));
        assert_eq!(v["poll_type"], json!(0));
        assert_eq!(v["src"], json!(1));
        assert_eq!(v["pinAct"], json!(0));
        assert!(v["pinAct"].is_number());
        assert_eq!(v["expired_time"], json!(1_700_000_000_000_i64));
        assert_eq!(v["options"], json!(["Có", "Không"]));
        assert_eq!(v["allow_multi_choices"], json!(true));
    }

    #[test]
    fn add_option_params_has_string_new_options_and_no_imei() {
        let v = add_option_params("987", "Phương án mới", &[3, 5]);
        let obj = v.as_object().expect("params object");
        assert_eq!(obj.len(), 3);
        assert!(!obj.contains_key("imei"));
        assert!(!obj.contains_key("group_id"));
        assert_eq!(v["poll_id"], json!(987));
        assert_eq!(v["voted_option_ids"], json!([3, 5]));
        let raw = v["new_options"].as_str().expect("new_options is a string");
        let parsed: Value = serde_json::from_str(raw).expect("new_options parses");
        assert_eq!(
            parsed,
            json!([{ "content": "Phương án mới", "voted": false }])
        );
    }

    #[test]
    fn share_and_end_params_are_poll_id_and_imei_only() {
        for v in [share_params("42", "imei-1"), end_params("42", "imei-1")] {
            let obj = v.as_object().expect("params object");
            assert_eq!(obj.len(), 2);
            assert_eq!(v["poll_id"], json!(42));
            assert_eq!(v["imei"], json!("imei-1"));
        }
    }

    #[test]
    fn parse_poll_detail_create_response_shape() {
        let resp = json!({
            "error_code": 0,
            "data": {
                "poll_id": 1001,
                "creator": "user-1",
                "question": "Đi đâu?",
                "group_id": "555",
                "options": [
                    { "option_id": 1, "content": "Đà Lạt", "votes": 0, "voted": false, "voters": [] },
                    { "option_id": 2, "content": "Huế", "votes": 0, "voted": false, "voters": [] }
                ],
                "joined": true,
                "closed": false,
                "allow_multi_choices": true,
                "allow_add_new_option": true,
                "is_anonymous": false,
                "is_hide_vote_preview": false,
                "poll_type": 0,
                "expired_time": 0,
                "num_vote": 0
            }
        });
        let d = parse_poll_detail(&resp).expect("detail parses");
        assert_eq!(d.poll_id, "1001");
        assert_eq!(d.creator, "user-1");
        assert_eq!(d.question, "Đi đâu?");
        assert_eq!(d.group_id, "555");
        assert_eq!(d.poll_type, 0);
        assert!(d.allow_add_new_option);
        assert!(d.allow_multi_choices);
        assert_eq!(d.options.len(), 2);
        assert_eq!(d.options[0].content, "Đà Lạt");
    }

    #[test]
    fn validate_poll_create_trims_and_dedupes() {
        let now = 1_700_000_000_000_i64;
        let d = draft("  Hỏi?  ", &["  Có ", "Không", "Có", "", "  "]);
        let ok = validate_poll_create(&d, now).expect("valid draft");
        assert_eq!(ok.question, "Hỏi?");
        assert_eq!(ok.options, ["Có", "Không"]);
        assert!(ok.allow_add_new_option);
    }

    #[test]
    fn validate_poll_create_rejects_bad_drafts() {
        let now = 1_700_000_000_000_i64;
        assert!(validate_poll_create(&draft("   ", &["A", "B"]), now).is_err());
        let long_q = "x".repeat(201);
        assert!(validate_poll_create(&draft(&long_q, &["A", "B"]), now).is_err());
        assert!(validate_poll_create(&draft("H?", &["A"]), now).is_err());
        assert!(validate_poll_create(&draft("H?", &["A", "A"]), now).is_err());
        let many: Vec<String> = (0..31).map(|i| format!("opt{i}")).collect();
        let many_refs: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(validate_poll_create(&draft("H?", &many_refs), now).is_err());
        let thirty_refs: Vec<&str> = many_refs[..30].to_vec();
        assert!(validate_poll_create(&draft("H?", &thirty_refs), now).is_ok());
        let mut past = draft("H?", &["A", "B"]);
        past.expired_time = now - 1;
        assert!(validate_poll_create(&past, now).is_err());
        let mut future = draft("H?", &["A", "B"]);
        future.expired_time = now + 60_000;
        assert!(validate_poll_create(&future, now).is_ok());
        let mut at_now = draft("H?", &["A", "B"]);
        at_now.expired_time = now;
        assert!(validate_poll_create(&at_now, now).is_err());
    }

    #[test]
    fn validate_poll_create_hide_preview_forces_add_off() {
        let now = 1_700_000_000_000_i64;
        let mut d = draft("H?", &["A", "B"]);
        d.is_hide_vote_preview = true;
        let ok = validate_poll_create(&d, now).expect("valid draft");
        assert!(ok.is_hide_vote_preview);
        assert!(!ok.allow_add_new_option);
    }

    #[test]
    fn poll_response_data_invalid_group_code() {
        let resp = json!({ "error_code": 161, "error_message": "bad group" });
        let err = poll_response_data(&resp).expect_err("161 rejected");
        assert!(err.to_string().contains("161"), "{err}");
    }
}
