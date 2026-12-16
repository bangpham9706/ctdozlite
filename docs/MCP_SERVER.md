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
một token API; thiếu token thì server từ chối khởi động):

```bash
export CTDOZLITE_API_TOKEN="mat-khau-api-cua-ban"
ctdozlite --data-dir ~/.local/share/ctdozlite --api-port 17890 --api-only
```

- **Xác thực Bearer Token:** mọi endpoint HTTP yêu cầu
  `Authorization: Bearer <token>`; thiếu hoặc sai trả `401 Unauthorized`.
  Kiểm tra Bearer chạy trước cả preflight `OPTIONS`: request `OPTIONS` thiếu/sai token
  cũng trả `401`, chỉ preflight có Bearer hợp lệ mới trả `204`.
- **Nguồn token (theo thứ tự ưu tiên):**
  1. `CTDOZLITE_API_TOKEN` (giá trị đã cắt khoảng trắng, không rỗng).
  2. Tệp tại `CTDOZLITE_API_TOKEN_FILE` nếu biến này được đặt.
  3. Mặc định `$XDG_CONFIG_HOME/ctdozlite/api_token` khi `XDG_CONFIG_HOME` là đường dẫn
     tuyệt đối, ngược lại `~/.config/ctdozlite/api_token`.

  Tệp token phải là tệp thường, thuộc chủ sở hữu đang chạy tiến trình và không cho
  group/other đọc ghi (`0600`, ví dụ `chmod 600`), tối đa 4 KiB; token là dòng đầu tiên
  sau khi cắt khoảng trắng. Tệp sai quyền bị bỏ qua kèm một cảnh báo (không in nội dung)
  và MCP/REST tắt như khi thiếu token. Token không bao giờ được ghi log.
- **Vì sao có tệp token:** tiến trình daemon tự khởi động lúc đăng nhập không thể mang bí
  mật trong `.desktop` hay `environment.d`; tệp `0600` cho MCP/REST chạy headless sau khi
  khởi động lại máy mà không lộ token trong môi trường hay tệp cấu hình phiên.
- **Streamable HTTP & SSE — bắt tay phiên (`Mcp-Session-Id`):**
  1. Gửi `POST /mcp` (hoặc `POST /api/v1/mcp`) với một yêu cầu `initialize` mà chưa cần
     header phiên; máy chủ trả kết quả `initialize` kèm header phản hồi
     `Mcp-Session-Id` — client phải lưu giá trị này.
  2. Mọi `POST /mcp` không phải `initialize` sau đó phải gửi
     `Mcp-Session-Id: <giá trị đã lưu>`; thiếu header ở bước này trả `400`, phiên không
     tồn tại/đã bị thu hồi trả `404`.
  3. `GET /mcp` với cùng header mở luồng Server-Sent Events cho sự kiện trực tiếp;
     `GET /api/v1/mcp/events` là alias tương đương của luồng này. Thiếu header trả
     `400`, phiên không tồn tại trả `404`.
  4. `DELETE /mcp` (hoặc `DELETE /api/v1/mcp`) với cùng header sẽ thu hồi phiên và đóng
     luồng SSE; thiếu header trả `400`, phiên không tồn tại trả `404`.
- **Read-only:** khi bật `--mcp-read-only`, mọi công cụ ghi (gửi tin, đồng bộ, hẹn giờ,
  auto-reply, quyền riêng tư, xóa/thu hồi) và các thao tác ghi qua REST đều bị từ chối.
- **Phạm vi theo hội thoại qua REST:** ở bound mode (`--thread`), các route auto-reply
  (`GET|POST|DELETE /api/v1/autoreply`) và `GET /api/v1/export` bị từ chối vì là dữ liệu
  toàn cục; danh sách lịch hẹn và kết quả export được lọc theo thread được phép. Hủy một
  lịch hẹn chỉ thành công khi lịch hẹn đó thuộc thread được phép.
- **REST API cục bộ (`/api/v1/*`):** bảng route ổn định của bản này:

  | Phương thức & đường dẫn | Chức năng |
  | :--- | :--- |
  | `GET /health`, `GET /api/v1/health` (alias), `GET /api/v1/status` | Trạng thái phiên đăng nhập và thống kê dữ liệu cục bộ |
  | `GET /api/v1/threads` | Danh sách hội thoại (hỗ trợ `?limit=`) |
  | `GET /api/v1/threads/{id}/messages` | Tin nhắn của hội thoại (mặc định `limit=100`) |
  | `GET /api/v1/search?q=...` | Tìm kiếm tin nhắn trong lịch sử cục bộ |
  | `GET /api/v1/attachments` | Liệt kê đính kèm đã lưu (`thread_id`, `kind`, `limit`, `offset`) |
  | `GET /api/v1/events` | Sự kiện đã đệm trong event bus (`?since_cursor=`, `?limit=`) |
  | `POST /api/v1/messages/send` (alias `POST /api/v1/send`) | Gửi tin nhắn |
  | `POST /api/v1/messages/schedule` (alias `POST /api/v1/schedule`) | Hẹn giờ gửi tin nhắn |
  | `GET /api/v1/scheduled` | Danh sách tin nhắn đang chờ (`?thread_id=`) |
  | `DELETE /api/v1/scheduled/{id}` | Hủy một tin nhắn hẹn giờ (thao tác ghi) |
  | `GET /api/v1/autoreply` · `POST /api/v1/autoreply` | Đọc / ghi quy tắc auto-reply |
  | `DELETE /api/v1/autoreply` | Xóa toàn bộ quy tắc auto-reply (thao tác ghi) |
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
| — | `CTDOZLITE_API_TOKEN_FILE` | `$XDG_CONFIG_HOME/ctdozlite/api_token` hoặc `~/.config/ctdozlite/api_token` | Tệp token `0600` dùng khi `CTDOZLITE_API_TOKEN` trống |

Ghi chú an toàn:

- Upload mặc định bị khóa: mọi `file_path` bị từ chối cho tới khi cấu hình `--mcp-upload-dir`;
  các tệp nhạy cảm (`session.json`, `accounts/`, `*.db*`, `app_lock.json`, `*autoreply_rules*.json`)
  luôn bị chặn.
- Tải tệp chỉ ghi vào thư mục sandbox đã cấu hình; chương trình tự theo dõi redirect tối đa 5 lần tới các host vượt qua kiểm tra SSRF, nhưng DNS chỉ được kiểm tra trước khi kết nối và sẽ được phân giải lại lúc kết nối (rủi ro rebinding còn lại, được chấp nhận với URL không tin cậy ở chế độ unbound; host CDN Zalo tin cậy được giảm thiểu rủi ro này).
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

### Các công cụ mở rộng (18)

| Tool | Mô tả |
| :--- | :--- |
| `zalo_list_friends` | Liệt kê bạn bè Zalo (lọc theo tên/ID, tùy chọn làm mới từ máy chủ) |
| `zalo_list_groups` | Liệt kê nhóm chat đang tham gia |
| `zalo_get_group_info` | Thông tin một nhóm: tên, trưởng/phó nhóm, số thành viên, danh sách UID |
| `zalo_find_user_by_phone` | Tìm tài khoản Zalo theo số điện thoại |
| `zalo_get_user_status` | Trạng thái kết bạn và hoạt động gần đây của một người dùng |
| `zalo_manage_friend` | Gửi/chấp nhận/từ chối/hủy lời mời kết bạn |
| `zalo_sync_messages` | Đồng bộ tin nhắn mới nhất (hoặc sâu hơn cho một hội thoại) từ máy chủ vào SQLite |
| `zalo_manage_thread` | Ghim, tắt/bật thông báo, ẩn/hiện, đánh dấu đã xem/chưa đọc, đang nhập, xóa lịch sử hội thoại |
| `zalo_forward_message` | Chuyển tiếp một tin nhắn/nhãn dán đã lưu sang hội thoại khác |
| `zalo_react_message` | Thả cảm xúc vào một tin nhắn |
| `zalo_recall_message` | Thu hồi tin nhắn đã gửi cho mọi người |
| `zalo_delete_message` | Xóa tin nhắn (trên máy chủ Zalo và/hoặc SQLite cục bộ) |
| `zalo_search_stickers` | Tìm nhãn dán theo từ khóa tiếng Việt/Anh/emoji |
| `zalo_send_sticker` | Gửi một nhãn dán tới người dùng hoặc nhóm |
| `zalo_send_file` | Gửi ảnh/video/tập tin từ đường dẫn cục bộ đã cấu hình hoặc dữ liệu base64 |
| `zalo_list_attachments` | Liệt kê ảnh, tập tin, video, tin thoại và liên kết trong lịch sử đã lưu |
| `zalo_download_file` | Tải đính kèm về thư mục sandbox đã cấu hình (tùy chọn trả khối ảnh MCP/base64) |
| `zalo_manage_scheduled` | Xem danh sách hoặc hủy tin nhắn đang chờ gửi theo lịch hẹn |

### Công cụ gọi thoại/video (11)

Thao tác qua `CallBridge` của tiến trình chủ sở hữu; khi không có bridge (ví dụ tiến trình
`--mcp` độc lập) công cụ trả lỗi tiếng Việt "không khả dụng", không bao giờ giả lập thành
công và không mở cửa sổ GUI. Riêng `zalo_call_audio` và `zalo_call_virtual_media` là stub
chưa hỗ trợ: chúng trả lỗi "chưa hỗ trợ" ngay cả khi tiến trình có `CallBridge`, vì chưa có
API điều khiển âm thanh/nguồn media ảo tương ứng trên bridge.

Bốn công cụ đọc trạng thái chỉ đọc được thêm trong bản này:

- `zalo_call_log_tail`, `zalo_call_codecs` và `zalo_call_media_stats` đọc tệp `voip.log`
  (đường dẫn `ZALO_VOIP_LOG`, mặc định `./voip.log`) với đuôi tối đa 256 KiB, giới hạn số
  dòng và che token/khóa/cookie/session/JWT/chuỗi mã hóa dài trước khi trả về.
- `zalo_call_state` (mã cuộc gọi, trạng thái, chiều, người gọi, video/nhóm, camera, codec)
  đóng an toàn với lỗi "chưa hỗ trợ" kèm `requested_api` vì `CallBridge` chưa có API truy
  vấn trạng thái cuộc gọi đang hoạt động.
- Ở chế độ `--thread` / `--mcp-allow-threads`, cả bốn công cụ bị từ chối khi chưa xác định
  được hội thoại của cuộc gọi đang hoạt động (cùng lý do với các công cụ thao tác cuộc gọi).

| Tool | Mô tả |
| :--- | :--- |
| `zalo_call_make` | Bắt đầu cuộc gọi thoại/video tới một người hoặc nhóm |
| `zalo_call_answer` | Chấp nhận hoặc từ chối cuộc gọi đến |
| `zalo_call_media` | Bật/tắt micro và camera trong cuộc gọi đang diễn ra |
| `zalo_call_invite` | Mời thêm thành viên vào cuộc gọi nhóm |
| `zalo_call_end` | Kết thúc hoặc hủy cuộc gọi hiện tại |
| `zalo_call_audio` | Phát/thu âm thanh cuộc gọi (chưa hỗ trợ — thiếu API CallBridge âm thanh) |
| `zalo_call_virtual_media` | Nguồn camera/micro ảo (chưa hỗ trợ — thiếu API CallBridge media ảo) |
| `zalo_call_state` | Trạng thái cuộc gọi đang hoạt động (chưa hỗ trợ — thiếu API truy vấn CallBridge) |
| `zalo_call_codecs` | Codec và payload type đã thương lượng, đọc từ dòng `SIG` gần nhất trong `voip.log` |
| `zalo_call_media_stats` | Thống kê media theo luồng RTP và khối báo cáo RTCP từ `voip.log` |
| `zalo_call_log_tail` | Đuôi `voip.log` đã giới hạn, lọc theo thẻ và che thông tin bí mật (`limit`, `tags`) |

### Công cụ phiên và sự kiện (6)

Nhóm này nằm cùng danh mục `tools/list` (tổng danh mục là 43 công cụ: 8 ổn định + 18 mở
rộng + 11 gọi + 6 phiên/sự kiện):

| Tool | Mô tả |
| :--- | :--- |
| `zalo_validate_session` | Kiểm tra phiên Zalo còn hợp lệ hay đã hết hạn, không gửi tin nhắn |
| `zalo_login_qr_start` | Tạo mã QR đăng nhập Zalo mới và trả ảnh PNG (khối image MCP) để quét trên điện thoại |
| `zalo_login_qr_complete` | Chờ quét và xác nhận mã QR từ `zalo_login_qr_start` để hoàn tất đăng nhập và lưu `session.json` |
| `zalo_accounts` | Liệt kê/chuyển tài khoản đã lưu của tiến trình chủ sở hữu |
| `zalo_get_events` | Đọc các sự kiện đã đệm trong event bus theo `since_cursor`/`limit` |
| `zalo_wait_for_events` | Chờ tối đa timeout để có sự kiện mới rồi trả về cùng lúc |

Mọi công cụ thay đổi dữ liệu đều tuân theo `--mcp-read-only`; công cụ theo hội thoại tuân theo
`--thread`; truy cập SQLite đi qua kiểm tra chủ sở hữu profile của tài khoản. Các sự kiện
đọc qua `zalo_get_events`/`zalo_wait_for_events` và luồng SSE chỉ gồm sự kiện tiến trình chủ
đã phát vào event bus (ví dụ cập nhật cuộc gọi, lịch hẹn, auto-reply từ các thao tác MCP/REST
trực tiếp); sự kiện tin nhắn đến trực tiếp từ đồng bộ nền chưa khả dụng trên bản này (xem
mục 7) — các công cụ chỉ trả dữ liệu đã có tại thời điểm gọi, không hứa thông báo tức thời.

### Dùng các công cụ call từ opencode

Khai báo `ctdozlite` là MCP server cục bộ trong `opencode.json(c)` (chi tiết trường:
<https://opencode.ai/docs/mcp-servers>):

```jsonc
{
  "mcp": {
    "servers": {
      "ctdozlite": {
        "type": "local",
        "command": ["ctdozlite", "--data-dir", "/duong/dan/du/lieu", "--mcp"]
      }
    }
  }
}
```

opencode đặt tên công cụ theo dạng `<server>_<tool>` (ví dụ `ctdozlite_zalo_call_log_tail`);
dưới Code Mode gọi qua `tools.ctdozlite.zalo_call_log_tail({ limit: 80, tags: ["SIG", "STAT"] })`.
Cùng lời gọi qua JSON-RPC:

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"zalo_call_log_tail","arguments":{"limit":80,"tags":["SIG","STAT"]}}}
```

Các công cụ thao tác cuộc gọi chỉ chạy khi MCP ở trong tiến trình GUI/worker đang sở hữu
phiên Zalo; chạy `--mcp` độc lập thì chúng báo "không khả dụng". `zalo_call_state` không đọc
được trạng thái thật: khi có `CallBridge` nó vẫn trả "chưa hỗ trợ" kèm `requested_api` (bridge
chỉ có lệnh gửi đi, chưa có API đọc trạng thái), khi không có bridge thì báo "không khả dụng".
Các công cụ đọc `voip.log` tìm tệp theo thư mục làm việc của tiến trình MCP (hoặc `ZALO_VOIP_LOG`).

---

## 6. MCP Resources, Templates, Prompts và Logging

Các tài nguyên tĩnh ổn định (`resources/list`, `resources/read`) — đủ 5 URI:

| URI | Nội dung |
| :--- | :--- |
| `zalo://threads` | Danh sách hội thoại đã lưu (mảng JSON; rỗng khi chưa có dữ liệu) |
| `zalo://scheduled` | Tin nhắn hẹn giờ đang chờ |
| `zalo://autoreply` | Quy tắc tự động trả lời hiện tại (file theo tài khoản, nối tiếp `./autoreply_rules.json` khi file tài khoản chưa có; bị từ chối ở bound mode) |
| `zalo://status` | Trạng thái đăng nhập, thống kê SQLite và lịch hẹn chờ (như `zalo_status`) |
| `zalo://inbox/events` | Sự kiện mới nhất trong event bus (`latest_cursor`, `count`, mảng `events` đã lọc theo phạm vi thread) |

URI không xác định trả nội dung lỗi dạng văn bản `{"error":"Unknown resource URI: <uri>"}`
thay vì làm sập server.

**Resource templates** (`resources/templates/list`) — cả hai template đều đọc được thật:

| Template | Nội dung |
| :--- | :--- |
| `zalo://threads/{thread_id}/messages` | Tin nhắn gần nhất của hội thoại từ SQLite (`?limit=`, `?is_group=`) |
| `zalo://threads/{thread_id}/attachments` | Đính kèm của hội thoại qua cùng seam liệt kê với `zalo_list_attachments` (`?limit=`, `?is_group=`) |

**Prompts** (`prompts/list`, `prompts/get`) — 4 prompt:

- `zalo_summarize_thread`: tóm tắt nội dung, quyết định và việc cần làm của một hội thoại.
- `zalo_draft_reply`: soạn thảo phương án trả lời theo ngữ cảnh và giọng điệu mong muốn.
- `zalo_search_and_answer`: tìm kiếm lịch sử theo khóa rồi tổng hợp câu trả lời kèm nguồn.
- `zalo_triage_unread`: phân loại mức ưu tiên các hội thoại chưa đọc/gần đây.

**Đăng ký nhận cập nhật & logging:** `initialize` quảng bá `resources.subscribe: true`;
`resources/subscribe`/`resources/unsubscribe` nhận các URI tĩnh trên và template theo
thread (URI ngoài phạm vi bound/allow hoặc `zalo://autoreply` ở bound mode bị từ chối),
luồng SSE phát `notifications/resources/updated` khi dữ liệu liên quan đổi.
`logging/setLevel` đặt mức log (`debug`, `info`, `notice`, `warning`, `error`, `critical`,
`alert`, `emergency`) cho các notification log trên luồng SSE.

---

## 7. Giao thức JSON-RPC 2.0

- `initialize` trả `protocolVersion: "2024-11-05"`, `serverInfo.name: "ctdozlite-mcp"` và
  capabilities `tools`, `resources` (`subscribe: true`, `listChanged: false`), `prompts`
  (`listChanged: false`) và `logging`.
- `ping` trả `{}`.
- Notification không bao giờ nhận phản hồi: một thông điệp là notification khi không có
  `id`, hoặc khi `method` bắt đầu bằng `notifications/` (kể cả khi có `id`/`id: null`).
- Lỗi JSON đầu vào trả `-32700`; phương thức không hỗ trợ trả `-32601`; tham số không hợp
  lệ trả `-32602`; truy cập hồ sơ SQLite của tài khoản khác/chưa đăng nhập trả `-32000`.
- **App Lock:** khi ứng dụng đang khóa bằng PIN, `tools/call`, `resources/read`,
  `resources/subscribe` và `prompts/get` trả lỗi `-32001` (luồng SSE qua HTTP cũng bị
  đóng/từ chối khởi tạo khi đang khóa).
- Kết quả `tools/call` giữ envelope cũ: `result.isError` (boolean) + `result.content[]`
  (`type: "text"`, nội dung JSON).
- **Sự kiện trực tiếp có giới hạn trên bản này:** các điểm cuối sự kiện
  (`GET /api/v1/events`, luồng SSE `/mcp`, `zalo_get_events`/`zalo_wait_for_events` sau khi
  hợp nhất) chỉ phát các sự kiện tiến trình chủ đã phát vào event bus — ví dụ cập nhật
  cuộc gọi và thay đổi lịch hẹn/auto-reply do thao tác MCP/REST trực tiếp. Sự kiện tin
  nhắn đến theo thời gian thực chưa chạy được vì các API đồng bộ nền cơ sở (WebSocket/
  polling push vào event bus) chưa có trên bản này; các lệnh gọi công cụ trực tiếp vẫn
  trả lời bình thường. Tài liệu này không hứa khả năng thông báo tin nhắn tức thời cho
  tới khi đồng bộ nền sẵn sàng.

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
