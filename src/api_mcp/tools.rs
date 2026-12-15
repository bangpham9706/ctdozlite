//! MCP tool catalog and execution.
//!
//! This is a wiring seam: `tools-port` owns the real tool bodies. The transport slice keeps
//! the stable tool definitions and the dispatch signatures the protocol layer calls.

use std::sync::Arc;

use serde_json::{json, Value};

use super::runtime::McpRuntime;

/// Normalized result of one tool call, shared by MCP and REST surfaces.
pub struct ToolResult {
    /// Whether the call failed.
    pub is_error: bool,
    /// Whether the failure was a profile-owner denial (mapped to RPC -32000 / HTTP 403).
    pub profile_access_denied: bool,
    /// Optional HTTP status override for the REST surface.
    pub http_status_override: Option<u16>,
    /// MCP content blocks.
    pub content: Vec<Value>,
    /// Structured payload used by REST and resource readers.
    pub json_payload: Value,
}

impl ToolResult {
    /// Build a successful result carrying one pretty-printed JSON text block.
    pub fn ok_json(payload: Value) -> Self {
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        Self {
            is_error: false,
            profile_access_denied: false,
            http_status_override: None,
            content: vec![json!({ "type": "text", "text": text })],
            json_payload: payload,
        }
    }

    /// Build a failed result carrying a Vietnamese error message.
    pub fn err(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            is_error: true,
            profile_access_denied: false,
            http_status_override: None,
            content: vec![json!({ "type": "text", "text": message })],
            json_payload: json!({ "error": message }),
        }
    }
}

fn tool_def(name: &str, description: &str, input_schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
    })
}

/// Return the MCP tool definitions advertised by `tools/list`.
///
/// The eight legacy tools keep their exact names, schemas, and descriptions; `tools-port`
/// appends the ported PR catalog.
pub fn list_tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "zalo_status",
            "Kiểm tra trạng thái phiên đăng nhập ctdozlite và thống kê dữ liệu cục bộ",
            json!({ "type": "object", "properties": {} }),
        ),
        tool_def(
            "zalo_list_threads",
            "Liệt kê danh sách hội thoại (cá nhân, nhóm, Cloud của tôi)",
            json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "Số hội thoại tối đa (mặc định 50)" }
                }
            }),
        ),
        tool_def(
            "zalo_get_messages",
            "Đọc lịch sử tin nhắn của một hội thoại từ cơ sở dữ liệu cục bộ",
            json!({
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string", "description": "ID hội thoại hoặc nhóm" },
                    "limit": { "type": "integer", "description": "Số tin nhắn gần nhất (mặc định 50)" }
                },
                "required": ["thread_id"]
            }),
        ),
        tool_def(
            "zalo_search_messages",
            "Tìm kiếm tin nhắn theo từ khóa trên toàn bộ lịch sử lưu trữ",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Từ khóa cần tìm" },
                    "limit": { "type": "integer", "description": "Số kết quả tối đa (mặc định 50)" }
                },
                "required": ["query"]
            }),
        ),
        tool_def(
            "zalo_send_message",
            "Gửi tin nhắn văn bản tới người dùng hoặc nhóm Zalo",
            json!({
                "type": "object",
                "properties": {
                    "to_id": { "type": "string", "description": "ID người nhận hoặc nhóm" },
                    "text": { "type": "string", "description": "Nội dung tin nhắn" },
                    "is_group": { "type": "boolean", "description": "true nếu gửi vào nhóm" }
                },
                "required": ["to_id", "text"]
            }),
        ),
        tool_def(
            "zalo_schedule_message",
            "Hẹn giờ gửi tin nhắn vào một thời điểm trong tương lai",
            json!({
                "type": "object",
                "properties": {
                    "to_id": { "type": "string", "description": "ID người nhận hoặc nhóm" },
                    "thread_name": { "type": "string", "description": "Tên hiển thị của hội thoại" },
                    "text": { "type": "string", "description": "Nội dung tin nhắn" },
                    "when": { "type": "string", "description": "Thời점 phát tin: +15m, +2h, HH:MM, hoặc YYYY-MM-DD HH:MM" },
                    "is_group": { "type": "boolean", "description": "true nếu gửi vào nhóm" }
                },
                "required": ["to_id", "text", "when"]
            }),
        ),
        tool_def(
            "zalo_privacy",
            "Xem hoặc bật/tắt quyền LLM đọc ảnh/file của 1 thread (mặc định TẮT)",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "description": "'status', 'on', hoặc 'off'" },
                    "thread_id": { "type": "string", "description": "ID hội thoại" }
                },
                "required": ["action", "thread_id"]
            }),
        ),
        tool_def(
            "zalo_configure_autoreply",
            "Xem hoặc thêm quy tắc tự động trả lời tin nhắn theo từ khóa",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "description": "'list', 'add', hoặc 'clear'" },
                    "keyword": { "type": "string", "description": "Từ khóa kích hoạt (khi action='add')" },
                    "reply_text": { "type": "string", "description": "Nội dung tự động trả lời (khi action='add')" },
                    "match_mode": { "type": "string", "description": "'contains', 'exact', hoặc 'prefix'" }
                },
                "required": ["action"]
            }),
        ),
    ]
}

/// Execute one MCP tool call.
///
/// Seam: `tools-port` replaces this body with the ported PR catalog. Until then every call
/// returns an honest Vietnamese not-available error instead of fabricated success.
pub async fn execute_tool(runtime: &Arc<McpRuntime>, name: &str, args: &Value) -> ToolResult {
    let _ = (runtime, args);
    ToolResult::err(format!(
        "Công cụ MCP '{name}' chưa khả dụng trong bản dựng này"
    ))
}
