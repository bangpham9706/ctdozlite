# MCP Server & REST API cho AI Agent (`ctdozlite`)

`ctdozlite` tích hợp sẵn một máy chủ **Model Context Protocol (MCP)** thuần Rust, hỗ trợ cả
**stdio JSON-RPC 2.0** (`--mcp`, kèm chế độ khóa theo hội thoại `--thread <ID>`) và
**HTTP / SSE / REST API cục bộ** (`--api-port <PORT>` + `--api-only`). AI Agent (Claude Desktop,
Cursor, Claude Code hoặc agent tự xây dựng) có thể dùng các công cụ Zalo của ứng dụng để đọc
hội thoại, tìm kiếm lịch sử, gửi hoặc hẹn giờ tin nhắn, quản lý quyền riêng tư và tự động trả lời.

> **Nguyên tắc chủ sở hữu phiên (owner process):** máy chủ MCP/REST chỉ chạy trong tiến trình
> đang giữ `Session` và tài khoản Zalo đang đăng nhập. Có hai cách hợp lệ:
> 1. **Độc lập:** `--mcp` (stdio), `--api-only` hoặc MCP qua HTTP. Tiến trình tự nạp
>    `session.json` và được miễn bước kiểm tra quyền sở hữu (ownership probe).
> 2. **Nhúng trong GUI/worker của tiến trình chủ sở hữu** (không phải remote viewer).
>
> Cửa sổ GUI đóng vai **remote viewer** (`remote=true`) không giữ `Session`, không giữ khóa và
> không được phục vụ MCP. Các công cụ cần phiên đăng nhập sẽ báo lỗi tiếng Việt rõ ràng ở đó
> thay vì lặng lẽ nạp bản sao `session.json` thứ hai.

---

## 1. Tổng quan kiến trúc

```
  AI Agent (Claude Desktop / Cursor / Claude Code / Custom Agent)
       │
       ├──[Stdio JSON-RPC 2.0]──► ctdozlite --mcp [--thread <THREAD_ID>] [--data-dir ...]
       │     (stdout: chỉ JSON-RPC thuần; toàn bộ log đi qua stderr)
       │
       └──[HTTP / SSE / REST 127.0.0.1:<PORT>]
             CTDOZLITE_API_TOKEN=... ctdozlite --api-port 17890 --api-only
             ├── POST /api/v1/mcp                  (JSON-RPC 2.0 qua HTTP)
             ├── POST /mcp · GET /mcp · DELETE /mcp (Streamable HTTP · SSE · thu hồi phiên)
             └── /api/v1/*                          (REST endpoints cho tích hợp HTTP)
                    │
                    ▼
             Tiến trình chủ sở hữu (headless hoặc nhúng trong GUI/worker chủ)
             ├── Session & Zalo WebSocket + Long-Poll
             ├── SQLite MessageStore (WAL, tách theo tài khoản)
             ├── Scheduler & Auto-Reply theo từng tài khoản
             └── Danh mục MCP tools / resources
```

- HTTP chỉ lắng nghe trên `127.0.0.1` (`--api-port` hoặc biến `CTDOZLITE_API_PORT`).
- Không có định tuyến IPC cho các công cụ MCP: agent nói chuyện trực tiếp với tiến trình chủ
  sở hữu, không đi qua daemon của một remote viewer.

---

## 2. Cấu hình nhanh cho AI Clients

### Claude Desktop (`claude_desktop_config.json`)

```json
{
  "mcpServers": {
    "ctdozlite": {
      "command": "/duong/dan/toi/ctdozlite",
      "args": ["--data-dir", "/duong/dan/du/lieu/ctdozlite", "--mcp"]
    }
  }
}
```

### Cursor (`.cursor/mcp.json`)

```json
{
  "mcpServers": {
    "zalo-ctdozlite": {
      "command": "/duong/dan/toi/ctdozlite",
      "args": ["--data-dir", "/duong/dan/du/lieu/ctdozlite", "--mcp"]
    }
  }
}
```

### Claude Code (`claude mcp add`)

```bash
claude mcp add ctdozlite -- /duong/dan/toi/ctdozlite --data-dir ~/.local/share/ctdozlite --mcp
```

### Giới hạn phạm vi vào một hội thoại

```bash
ctdozlite --data-dir ~/.local/share/ctdozlite --mcp --thread <THREAD_ID>
```

- Các công cụ theo hội thoại chỉ chấp nhận đúng `thread_id` đã khóa; hội thoại khác bị từ chối
  với lỗi `wrong_thread`.
- Các công cụ toàn cục (tìm kiếm tin nhắn toàn bộ lịch sử, cấu hình auto-reply) bị từ chối khi
  chạy bound mode.
- Khi chưa có `session.json` trong `--data-dir`, hãy đăng nhập trước bằng GUI/TUI
  (`ctdozlite --tui --qr`) rồi mới khởi động MCP.

---

## 3. Chế độ HTTP, Streamable HTTP (`/mcp`) & SSE

Chạy headless trên `127.0.0.1` (bắt buộc có `--api-port <PORT>` hoặc `CTDOZLITE_API_PORT`, cùng
`CTDOZLITE_API_TOKEN`; thiếu token thì server từ chối khởi động):

```bash
export CTDOZLITE_API_TOKEN="mat-khau-api-cua-ban"
ctdozlite --data-dir ~/.local/share/ctdozlite --api-port 17890 --api-only
```

- **Xác thực Bearer Token:** mọi endpoint HTTP yêu cầu
  `Authorization: Bearer <token>`; thiếu hoặc sai trả `401 Unauthorized`. Token đọc từ
  `CTDOZLITE_API_TOKEN` và không bao giờ được ghi log.
- **Streamable HTTP & SSE:** `POST /mcp` (và `POST /api/v1/mcp`) nhận JSON-RPC 2.0;
  `GET /mcp` mở luồng Server-Sent Events cho sự kiện trực tiếp; `DELETE /mcp` thu hồi phiên.
- **Read-only:** khi bật `--mcp-read-only`, mọi công cụ ghi (gửi tin, đồng bộ, hẹn giờ,
  auto-reply, quyền riêng tư, xóa/thu hồi) và các thao tác ghi qua REST đều bị từ chối.
- **REST API cục bộ (`/api/v1/*`):** bảng route ổn định của bản này:

  | Phương thức & đường dẫn | Chức năng |
  | :--- | :--- |
  | `GET /health`, `GET /api/v1/status` | Trạng thái phiên đăng nhập và thống kê dữ liệu cục bộ |
  | `GET /api/v1/threads` | Danh sách hội thoại (hỗ trợ `?limit=`) |
  | `GET /api/v1/threads/{id}/messages` | Tin nhắn của hội thoại (mặc định `limit=100`) |
  | `GET /api/v1/search?q=...` | Tìm kiếm tin nhắn trong lịch sử cục bộ |
  | `POST /api/v1/messages/send` | Gửi tin nhắn |
  | `POST /api/v1/messages/schedule` | Hẹn giờ gửi tin nhắn |
  | `GET /api/v1/scheduled` | Danh sách tin nhắn đang chờ (`?thread_id=`) |
  | `DELETE /api/v1/scheduled/{id}` | Hủy một tin nhắn hẹn giờ |
  | `GET /api/v1/autoreply` · `POST /api/v1/autoreply` | Đọc / ghi quy tắc auto-reply |
  | `GET /api/v1/export` | Xuất dữ liệu tài khoản (threads, lịch hẹn, auto-reply) |
  | `POST /api/v1/mcp` | JSON-RPC 2.0 qua HTTP (cùng giao thức với stdio) |

  Route không tồn tại trả `404` kèm danh sách `available_endpoints`.

---

## 4. Cờ CLI & biến môi trường

| Cờ CLI | Biến môi trường | Mặc định | Tác dụng |
| :--- | :--- | :--- | :--- |
| `--mcp` | — | Tắt | Chạy MCP JSON-RPC 2.0 qua `stdin`/`stdout` (log sang `stderr`) |
| `--thread <ID>` | — | Không giới hạn | Khóa công cụ theo hội thoại vào một `thread_id` |
| `--api-port <PORT>` | `CTDOZLITE_API_PORT` | Tắt | Mở HTTP REST + MCP + SSE tại `127.0.0.1:<PORT>` |
| `--api-only` | — | Tắt | Chạy daemon headless, không mở GUI/TUI |
| `--mcp-read-only` | `CTDOZLITE_MCP_READ_ONLY` | `false` | Chặn mọi thao tác ghi/đồng bộ mạng của MCP và REST |
| `--mcp-no-bg-sync` | `CTDOZLITE_MCP_NO_BG_SYNC` | `false` | Tắt vòng đồng bộ nền khi chạy headless |
| `--mcp-allow-threads <CSV>` | `CTDOZLITE_MCP_ALLOW_THREADS` | Không giới hạn | Chỉ cho phép các `thread_id` trong danh sách |
| `--mcp-download-dir <PATH>` | `CTDOZLITE_MCP_DOWNLOAD_DIR` | `~/Downloads/Zalo Received Files` | Thư mục sandbox cho tệp tải về |
| `--mcp-upload-dir <PATHS>` | `CTDOZLITE_MCP_UPLOAD_DIRS` | **Rỗng (fail-closed)** | Các thư mục gốc được phép đọc `file_path` khi gửi tệp |
| — | `CTDOZLITE_API_TOKEN` | Bắt buộc cho HTTP | Token Bearer cho mọi endpoint HTTP |

Ghi chú an toàn:

- Upload mặc định bị khóa: mọi `file_path` bị từ chối cho tới khi cấu hình `--mcp-upload-dir`;
  các tệp nhạy cảm (`session.json`, `accounts/`, `*.db*`, `app_lock.json`, `*autoreply_rules*.json`)
  luôn bị chặn.
- Tải tệp chỉ ghi vào thư mục sandbox đã cấu hình và không tự động theo redirect ra ngoài host Zalo tin cậy.
- Không đưa token, cookie, `zpw_sek`, `zpw_enk` hay nội dung `session.json` vào prompt, log hay kho mã nguồn.

---

## 5. Danh mục MCP Tools

### Các công cụ ổn định (luôn có)

| Tool | Mô tả |
| :--- | :--- |
| `zalo_status` | Trạng thái đăng nhập, số hội thoại trong SQLite và số lịch hẹn chờ |
| `zalo_list_threads` | Liệt kê hội thoại cá nhân, nhóm, Cloud của tôi (`limit`) |
| `zalo_get_messages` | Đọc tin nhắn một hội thoại từ SQLite (`thread_id`, `limit`) |
| `zalo_search_messages` | Tìm kiếm tin nhắn toàn bộ lịch sử lưu trữ (`query`, `limit`) |
| `zalo_send_message` | Gửi tin nhắn văn bản (`to_id`, `text`, `is_group`) |
| `zalo_schedule_message` | Hẹn giờ gửi (`to_id`, `text`, `when`, `thread_name`, `is_group`) |
| `zalo_privacy` | Xem/bật/tắt quyền LLM đọc ảnh/file của một hội thoại (`action`, `thread_id`) |
| `zalo_configure_autoreply` | Xem/thêm/xóa quy tắc auto-reply (`action`, `keyword`, `reply_text`, `match_mode`) |

### Các nhóm công cụ được mở rộng

Bản port bổ sung thêm công cụ theo các nhóm sau (transport, tools và runtime hợp nhất):

- **Hội thoại / tin nhắn / danh bạ / tìm kiếm / tệp / đính kèm / quyền riêng tư / hẹn giờ**:
  mở rộng danh mục trên nền các API `chat`, `store`, `scheduler`, `media`, `session` hiện có.
- **Gọi thoại / video (headless)**: thao tác qua `CallBridge` của tiến trình chủ sở hữu; khi
  không có bridge (ví dụ tiến trình `--mcp` độc lập) công cụ trả lỗi tiếng Việt "không khả dụng",
  không bao giờ giả lập thành công và không mở cửa sổ GUI.
- **Sự kiện trực tiếp**: đẩy sự kiện theo cơ chế SSE/event bus cho client đang kết nối.

Mọi công cụ thay đổi dữ liệu đều tuân theo `--mcp-read-only`; công cụ theo hội thoại tuân theo
`--thread`; truy cập SQLite đi qua kiểm tra chủ sở hữu profile của tài khoản.

---

## 6. MCP Resources

Các tài nguyên tĩnh ổn định (`resources/list`, `resources/read`):

| URI | Nội dung |
| :--- | :--- |
| `zalo://threads` | Danh sách hội thoại đã lưu (mảng JSON; rỗng khi chưa có dữ liệu) |
| `zalo://scheduled` | Tin nhắn hẹn giờ đang chờ |
| `zalo://autoreply` | Quy tắc tự động trả lời hiện tại |

URI không xác định trả nội dung lỗi dạng văn bản thay vì làm sập server.

---

## 7. Giao thức JSON-RPC 2.0

- `initialize` trả `protocolVersion: "2024-11-05"`, `serverInfo.name: "ctdozlite-mcp"` và
  capabilities `tools`/`resources` (`listChanged: false`).
- `ping` trả `{}`.
- Notification (không có `id`) không bao giờ nhận phản hồi.
- Lỗi JSON đầu vào trả `-32700`; phương thức không hỗ trợ trả `-32601`.
- Kết quả `tools/call` giữ envelope cũ: `result.isError` (boolean) + `result.content[]`
  (`type: "text"`, nội dung JSON).

Ví dụ gọi `zalo_status`:

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"zalo_status","arguments":{}}}
```

---

## 8. Kiểm thử & xác minh

- `tests/mcp_unit_regressions.rs` kiểm tra giao thức MCP, tài nguyên và các hàm auto-reply qua API công khai.
- `tests/mcp_integration.rs` kiểm tra stdio binary, bound mode, privacy và xác thực HTTP.
- `tests/api_mcp_regressions.rs` giữ các hồi quy REST/MCP hiện có.

Chạy toàn bộ:

```bash
cargo test --locked
```
