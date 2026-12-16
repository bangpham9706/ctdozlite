# Changelog

Mọi thay đổi đáng chú ý của `ctdozlite` được ghi nhận tại tệp này theo chuẩn [Keep a Changelog](https://keepachangelog.com/vi/1.1.0/) và [Semantic Versioning](https://semver.org/).
Xem thêm quy ước tại [ADR 0003 — Chính sách Changelog & Release Notes](docs/adr/0003-changelog-policy.md).

## [Unreleased]

### Sửa lỗi

- **Chế độ giao diện "Hệ thống" không còn luôn mặc định Tối trên Linux** (`src/os_theme.rs`, `src/gui.rs`, `src/main.rs`): khi winit không báo theme cho cửa sổ (X11 trả `None`, Wayland chỉ phản chiếu theme do ứng dụng yêu cầu và không phát sự kiện `ThemeChanged`), "Hệ thống" giờ đọc tuỳ chọn màu theo đúng thứ tự ưu tiên của mã nguồn: biến `GTK_THEME` (khi được đặt), rồi `org.gnome.desktop.interface color-scheme`, dự phòng `gtk-theme`. Ngoài GNOME chỉ `GTK_THEME` được tin dùng vì schema GNOME có thể tồn tại mà không phản ánh theme đang dùng. Trên GNOME, giao diện theo đúng cài đặt Sáng/Tối và tự cập nhật khi đổi; vòng theo dõi chỉ chạy khi đang ở chế độ "Hệ thống", nên "Sáng" / "Tối" vẫn ép buộc như trước mà không gọi `gsettings` mỗi giây.
- **Thông báo trên Linux gom đúng một nhóm theo ứng dụng** (`src/os_notify.rs`, `src/updater.rs`, `src/main.rs`): trước đây mỗi thông báo mở một tiến trình `notify-send` riêng nên GNOME coi mỗi thông báo là một nhóm và không hiển thị biểu tượng ứng dụng. Ứng dụng nay tự gửi `org.freedesktop.Notifications.Notify` qua D-Bus, nên thông báo chat lẫn thông báo cập nhật đều nằm chung một thẻ `ctdozlite` kèm biểu tượng và avatar đã cache. Khi không kết nối được phiên D-Bus, `notify-send` vẫn được dùng làm phương án dự phòng.

## [0.1.9-beta.3] - 2026-12-18

> **Bản thử nghiệm (Pre-release / Beta 3):** Bổ sung sao chép ảnh bitmap/PNG ra clipboard (`#306`), lưới album ảnh + lưu tất cả + chống giật `ImageViewer` (`#280`), hiện avatar cache trên thông báo desktop Linux (`#313`), chuyển đổi ngôn ngữ Tiếng Việt / English bền vững (`#261`), sửa căn lề thẻ OA (`#309`), sửa hiển thị tên người gửi nhóm, chẩn đoán OpenGL/Win32 SEH (`#314`), hardening đồng bộ và sửa mở lại cửa sổ từ system tray Linux (`#316`). Bản này **không tự động nhắc cập nhật** cho người dùng kênh ổn định (`0.1.8`).

### Tính năng mới & Cải tiến

- **Sao chép dữ liệu hình ảnh trực tiếp vào clipboard (`#306`):** Hỗ trợ mục **"Sao chép hình ảnh"** trong menu chuột phải, phím tắt **`Ctrl+C`** trong `ImageViewer`, tách rõ nút **"Sao chép ảnh"** và **"Sao chép link"**, đồng thời giải mã off-UI-thread để ghi cả **PNG** lẫn **32-bit DIB** trên Windows và **PNG** trên macOS/Linux.
- **Lưới album ảnh (Photo Album Mosaic) & chống giật `ImageViewer` (`#280`):** Gom nhóm ảnh album gọn đẹp kèm nút **Lưu toàn bộ album** vào thư mục con theo tên hội thoại & thời gian tải, cuộn nhảy chính xác tới từng ảnh trong album khi bấm trích dẫn và bảo vệ texture đang xem khỏi bị LRU đẩy sớm.
- **Hiện avatar đã cache trên thông báo desktop Linux ([PR #313](https://github.com/ctdoteam1110/ctdozlite/pull/313)):** Gắn đường dẫn tuyệt đối tệp avatar đã cache cho thông báo tin nhắn mới và phản hồi cảm xúc.
- **Biểu tượng ứng dụng & badge chưa đọc vector SVG:** Render sắc nét biểu tượng ứng dụng và khay hệ thống từ nguồn SVG đa kích thước.

### Sửa lỗi

- **Chuyển ngôn ngữ hiển thị Tiếng Việt / English (`#261`):** Lưu ngay lựa chọn ngôn ngữ vào `app_settings.json` qua các lần khởi động lại và bản địa hóa trực tiếp Cài đặt, thanh điều hướng, tìm kiếm/bộ lọc hội thoại, menu hồ sơ, popover đồng bộ và khung soạn tin.
- **Sửa thẻ OA & bong bóng tin nhắn bị lệch/cắt mép trái (`#309`):** Khóa chặt chiều rộng `render_clamped_centered_banner` và giữ tỷ lệ sàn responsive ở `render_chat_bubble` trên khung chat hẹp.
- **Hiển thị đúng tên người gửi trong nhóm:** Ngăn hiển thị chuỗi global ID thô ở danh sách hội thoại/trích dẫn và tự sửa các bản ghi DB cũ bị nhiễm global ID.
- **Chẩn đoán lỗi khởi chạy GUI & hardening đồng bộ (`#314`):** Bổ sung hộp thoại hướng dẫn tiếng Việt cho lỗi thiếu OpenGL 2.0+ (driver GPU / Mesa3D / `--tui`) trên Windows, ghi nhận mã lỗi Win32 SEH vào `crash.log`, tăng kích thước stack Windows lên `8 MB` và gia cố luồng đồng bộ lịch sử.
- **Mở lại / đưa cửa sổ lên từ system tray trên Linux X11 & Wayland ([PR #316](https://github.com/ctdoteam1110/ctdozlite/pull/316)):** Sử dụng `xdg_activation_v1` kèm token từ `ksni` để đưa cửa sổ lên trước trên Wayland/X11 (liên quan `#310`).

### Cảm ơn đóng góp

Cảm ơn [@bangpham9706](https://github.com/bangpham9706) ([PR #313](https://github.com/ctdoteam1110/ctdozlite/pull/313), [PR #316](https://github.com/ctdoteam1110/ctdozlite/pull/316)) cùng các bạn [@thanhlouis](https://github.com/thanhlouis) (`#306`), [@Lexus101987](https://github.com/Lexus101987) (`#261`), [@tunkyothedev](https://github.com/tunkyothedev) (`#309`, `#310`) và [@atoneusmax](https://github.com/atoneusmax) (`#314`) đã đóng góp & báo lỗi.

## [0.1.9-beta.2] - 2026-12-16

> **Bản thử nghiệm (Pre-release / Beta 2):** Bổ sung tính năng tin nhắn thoại native hoàn chỉnh (`#285`), khắc phục loạt lỗi Windows (`#301`–`#304`), sửa cuộn zoom ảnh (`#282`) và tiếp nối giao diện Cài đặt / Nhãn dán nổi từ `v0.1.9-beta`. Bản này **không tự động nhắc cập nhật** cho người dùng kênh ổn định (`0.1.8`).

### Tính năng mới & Cải tiến

- **Tin nhắn thoại (Voice) native hoàn chỉnh (`#285`):** Hỗ trợ ghi âm kèm thanh mức âm thanh trực tiếp, gửi tin nhắn thoại ngay trong khung chat, phát lại có thanh tiến độ + chọn tốc độ (`1x` / `1.5x` / `2x`), đồng thời phân loại và phục hồi chính xác tin nhắn thoại đến từ Zalo chính thức (`f2-voice-aac-dl`, không còn hiển thị nhầm `"Video"` kèm đường dẫn thô).
- **Zoom trình xem ảnh chuẩn `±25%` mỗi nấc cuộn (`#282`):** Đọc thuần `raw_scroll_delta.y` kèm bộ tích lũy mượt cho trackpad (reset phần dư khi chạm biên `25%`–`800%`), khớp chính xác với nút `+/-` trên thanh công cụ.
- **Ghi danh cộng đồng (`124+` thành viên):** Cập nhật Bảng vàng Contributors ([contributors.html](https://ctdozlite.ctdo.net/contributors.html)) và README đa ngôn ngữ.

### Sửa lỗi

- **Thông báo góc khi thu xuống khay hệ thống Windows (`#301`):** Giữ nguyên tên người gửi, nội dung tin nhắn và ảnh đại diện trên popup thông báo góc khi cửa sổ chính thu gọn về system tray (vẫn tuân thủ chế độ ẩn nội dung khi khóa ứng dụng).
- **Trạng thái mic người gọi trong cuộc gọi (`#302`):** Khắc phục lỗi hiển thị ngược giữa trạng thái bật và tắt mic của đối phương.
- **Khử nháy khung đen / viền trắng trên Windows 11 (`#303`):** Chặn `WM_ERASEBKGND` / `WM_NCACTIVATE` trong `win32_frameless` và đồng bộ `clear_color` theo giao diện hiện tại.
- **Đồng bộ trạng thái đã đọc theo thời gian thực (`#304`):** Xử lý đúng sự kiện `502`/`522`/`504`/`524` và payload `seenv2` để tự động xóa chấm chưa đọc ngay khi người dùng đọc tin trên Zalo chính thức.

### Cảm ơn đóng góp

Cảm ơn [@teexiii](https://github.com/teexiii) ([PR #282](https://github.com/ctdoteam1110/ctdozlite/pull/282)) cùng cộng đồng báo lỗi & kiểm thử cho các issue `#285`, `#301`, `#302`, `#303`, `#304`.

## [0.1.9-beta] - 2026-12-15

> **Bản thử nghiệm (Pre-release / Beta):** Phát hành cho người dùng bật kênh cập nhật Beta để trải nghiệm sớm giao diện Cài đặt mới, bộ chọn Nhãn dán/Emoji nổi và sửa bố cục khung chat. Bản này **không tự động nhắc cập nhật** cho người dùng bản ổn định (`0.1.8`).

### Điểm nhấn giao diện & trải nghiệm (UI / UX)

- **Làm mới giao diện Cài đặt** (`src/gui/modals.rs`, `src/gui/app_lock_ui.rs`, `src/gui/theme.rs`): Bố cục nhóm thẻ (grouped cards) đồng nhất Dark/Light Mode, thanh kéo tùy chỉnh gọn gàng (`settings_slider_row`), công tắc gạt & đường phân tách rõ ràng, cùng tối ưu bố cục Khóa PIN 4 số trong Cài đặt.
- **Bộ chọn Nhãn dán & Emoji nổi theo phong cách Zalo PC** (`src/gui/stickers.rs`, `src/gui.rs`, `src/gui/workspace.rs`): Chuyển từ ngăn kéo cố định sang popover nổi (`egui::Area`) với thanh đầu 1 hàng (`Sticker` / `Emoji` / `Kho`), tìm kiếm nhãn dán tích hợp, lưới 4/6 cột giữ tỉ lệ khung hình có chế độ mở rộng, tab Emoji Twemoji theo danh mục, thanh dock thumbnail bộ nhãn dán có nút `<`/`>`/`+`, và thanh gợi ý sticker theo ngữ cảnh (`Gợi ý`) tinh gọn.

### Sửa lỗi

- **Sửa triệt để lỗi cắt mép phải & sát mép dưới khung nhập liệu** (`src/gui/workspace.rs`): Cách ly vùng cuộn tin nhắn (`chat_scroll_host`) để tin nhắn rộng không làm phình `ui.available_width()` của `CentralPanel`, chuẩn hóa ngân sách bề rộng (`compute_composer_layout`) & chiều cao cơ sở (`COMPOSER_BASE_HEIGHT = 118.0`), cho phép thanh công cụ Row 1 tự xuống dòng trên cửa sổ hẹp (`horizontal_wrapped`) và bổ sung unit test hồi quy (`composer_layout_tests`, `sticker_popover_layout_tests`).

## [0.1.8] - 2026-12-15

### Điểm nổi bật & Tính năng mới

- **Nâng cấp toàn diện gọi thoại & gọi video (Call / Video Call):** Giải mã video nhận & PIP bằng OpenH264 native (hỗ trợ dọc tới 1080p, tự khôi phục IDR đầu tiên), tối ưu truyền webcam `640×480 @ 24fps` độ trễ thấp với `OutboundVideoQueue` FIFO trong từng GOP, bổ sung Audio RTCP `SR + SDES`, TWCC feedback, Audio/Video NACK retransmission, Opus in-band FEC, sửa trễ âm thanh TX/RX và ẩn nhật ký `[call]` / `call_trace.log` ở Production Mode.
- **In ảnh trực tiếp ngay trong ứng dụng (`#277`):** Cửa sổ in ảnh native chuyên biệt hỗ trợ xem trước trực tiếp (WYSIWYG), xoay/lật, ước tính DPI, 8 khổ giấy, lưới `1`/`2`/`4`/`9` ảnh, 3 chế độ màu (gồm chế độ Tài liệu làm trắng nền), xuất PNG và gửi lệnh trực tiếp qua Win32 GDI (Windows) / CUPS `lp` (macOS & Linux).

### Sửa lỗi & Ổn định sau bản beta

- **Hợp nhất chuẩn mã nhóm (`group_wire_id`):** Tự động chuẩn hóa định danh nhóm và di chuyển các bản ghi trùng tiền tố `g<gid>` ([PR #296](https://github.com/ctdoteam1110/ctdozlite/pull/296) bởi `@cypherdo37`, xử lý `#287`).
- **Phục hồi WebSocket Sync V2 & chống lặp lỗi `502`:** Khôi phục luồng kết nối Sync V2 sau ngắt mạng và loại bỏ thông báo lỗi `502` lặp lại ([PR #295](https://github.com/ctdoteam1110/ctdozlite/pull/295) bởi `@cuongdm75`).
- **Khôi phục lịch sử nhóm sau khởi động lại:** Hiển thị đầy đủ lịch sử tin nhắn nhóm đã lưu sau khi đóng/mở lại ứng dụng ([PR #264](https://github.com/ctdoteam1110/ctdozlite/pull/264) bởi `@ziq3`).
- **Giữ yên vị trí cuộn khung chat:** Không bị nhảy vị trí đọc khi gộp thêm tin nhắn mới hoặc tải thêm lịch sử cũ ([PR #270](https://github.com/ctdoteam1110/ctdozlite/pull/270) bởi `@ziq3`).
- **Giữ nguyên ngắt dòng trong tin nhắn văn bản thuần:** Hiển thị đúng các dòng xuống hàng trong bong bóng chat ([PR #292](https://github.com/ctdoteam1110/ctdozlite/pull/292) bởi `@teexiii`, xử lý `#291`).
- **Chọn thư mục trong Cài đặt không đơ giao diện:** Chuyển hộp thoại chọn thư mục lưu trữ/tải về ra luồng nền ([PR #283](https://github.com/ctdoteam1110/ctdozlite/pull/283) bởi `@thanhtrieunguyen`).
- **Đồng bộ album, bảo mật URL & kiểm chứng hệ thống:** Bảo toàn `media_group`/`media_size` khi đồng bộ album, failover máy chủ QR + che `computer_name` trong `redact_url`, sửa đọc body HTTP phân mảnh ở REST/MCP server, mở rộng bộ kiểm tra invariants `R9`–`R12` và bổ sung kiểm thử rollback cho trình tự cập nhật ([PR #294](https://github.com/ctdoteam1110/ctdozlite/pull/294), [PR #297](https://github.com/ctdoteam1110/ctdozlite/pull/297), [PR #300](https://github.com/ctdoteam1110/ctdozlite/pull/300)).

### Cảm ơn đóng góp

Cảm ơn [@cypherdo37](https://github.com/cypherdo37) ([PR #294](https://github.com/ctdoteam1110/ctdozlite/pull/294), [PR #296](https://github.com/ctdoteam1110/ctdozlite/pull/296), [PR #297](https://github.com/ctdoteam1110/ctdozlite/pull/297), [PR #300](https://github.com/ctdoteam1110/ctdozlite/pull/300)), [@cuongdm75](https://github.com/cuongdm75) ([PR #295](https://github.com/ctdoteam1110/ctdozlite/pull/295)), [@ziq3](https://github.com/ziq3) ([PR #264](https://github.com/ctdoteam1110/ctdozlite/pull/264), [PR #270](https://github.com/ctdoteam1110/ctdozlite/pull/270)), [@teexiii](https://github.com/teexiii) ([PR #292](https://github.com/ctdoteam1110/ctdozlite/pull/292)) và [@thanhtrieunguyen](https://github.com/thanhtrieunguyen) ([PR #283](https://github.com/ctdoteam1110/ctdozlite/pull/283)) đã đóng góp mã nguồn và kiểm thử cho bản phát hành `v0.1.8`.

## [0.1.8-beta] - 2026-12-12

> **Bản thử nghiệm (Pre-release / Beta):** Phát hành cho người dùng bật kênh cập nhật Beta hoặc muốn trải nghiệm sớm đợt nâng cấp lớn phần gọi thoại/gọi video. Bản này **không tự động nhắc cập nhật** cho người dùng bản ổn định (`0.1.7`).

### Điểm nhấn quan trọng — Cải thiện rất lớn phần gọi thoại & gọi video (Call / Video Call)

- **Giải mã video nhận & Local Preview bằng OpenH264 native** (`crates/native-video-codec`, `crates/native-video-ingress`, `src/media.rs`): Loại bỏ tiến trình phụ `ffmpeg` cho chiều nhận và khung PIP xem trước nội bộ; giải mã trực tiếp ở độ phân giải gốc phía gửi (hỗ trợ video dọc portrait lên tới 1080p và đầy đủ hệ màu mobile BT.601/BT.709 full/limited) kèm tự khôi phục ngay gói IDR đầu tiên khi mất gói mạng.
- **Tối ưu triệt để độ mượt, tốc độ phản hồi & chất lượng hình ảnh chiều gửi PC → Điện thoại** (`src/media.rs`): Bổ sung `OutboundVideoQueue` bảo toàn thứ tự P-frame strict FIFO trong từng GOP (chỉ nhảy tới IDR mới hơn khi có backlog, triệt tiêu lỗi rớt P-frame giữa GOP từng gây bão `PSFB/PLI`), gửi frame webcam ngay lập tức không bị mốc 41ms kìm, bật cờ độ trễ thấp cho FFmpeg (`-fflags nobuffer -flags low_delay -flush_packets 1`), nâng cấu hình webcam từ `320×240 @ 15fps` lên `640×480 @ 24fps` (`-preset veryfast -tune zerolatency`, `750k / maxrate 950k / bufsize 380k`, `keyint=24`), hạ `RTP_MAX_PAYLOAD = 1140` và nâng `VIDEO_REMB_BITRATE_BPS` lên `2.5 Mbps`.
- **Ổn định đường truyền âm thanh, hết trễ tiếng & hết cảnh báo "Đường truyền không ổn định"** (`src/media.rs`): Bổ sung Audio RTCP `SR + SDES` mỗi 1 giây, tính interarrival jitter theo chuẩn RFC 3550, gắn RTP TWCC header extension (ID 5) + gửi phản hồi `TWCC feedback` mỗi 200ms, bật Opus in-band FEC (`24 kbps`, `10%` loss), sửa triệt để trễ âm thanh TX/RX và triển khai bộ đệm phát lại **NACK retransmission** cho cả kênh **Audio** (`128` gói) lẫn **Video** (`256` gói, `outer=0x0f`).
- **Giao diện cuộc gọi & Bảo mật log ở Production Mode** (`src/gui/modals.rs`, `src/gui.rs`, `src/call.rs`): Tinh chỉnh bố cục thanh trên / cột nút cuộc gọi đến / panel dưới của cửa sổ cuộc gọi và ẩn hoàn toàn nhật ký `[call]` / `call_trace.log` khi chạy Production Mode (chỉ bật khi chạy `--dev` hoặc đặt `ZALO_CALL_TRACE=1`).

### Sửa lỗi & Cải tiến khác

- **In ảnh trực tiếp ngay trong ứng dụng (`#277`)** (`src/image_print.rs`, `src/gui/modals.rs`, `src/gui/worker.rs`, `src/gui/messages.rs`, `src/gui.rs`): Bổ sung cửa sổ in ảnh native riêng biệt (`zalo_dedicated_image_print_window`) mở từ nút `In` / `Ctrl+P` trong trình xem ảnh hoặc menu chuột phải trên ảnh chat, album ảnh, tệp ảnh và thẻ ảnh. Hỗ trợ xem trước trực tiếp (WYSIWYG), xoay/lật ảnh, ước tính độ phân giải in thực tế (`DPI`), hiển thị trạng thái máy in (mặc định / ngoại tuyến), 8 khổ giấy (`A4`, `A5`, `A6`, `A3`, `B5`, `Letter`, `10×15`, `13×18`), hướng giấy (`Tự động` / `Dọc` / `Ngang`), 3 chế độ màu (`In màu`, `Đen trắng`, `Tài liệu` tự làm trắng nền giấy & rõ nét chữ), xếp nhiều ảnh trên trang (`1` / `2` / `4` / `9` ảnh), `Vừa khung` / `Phủ kín`, 4 mức lề (`0` / `5` / `10` / `15` mm), thu phóng `25%–200%`, vị trí căn trang, chất lượng in (`Nháp` / `Tiêu chuẩn` / `Cao`), kẻ viền cắt ảnh, xuất trang in PNG (`Lưu PNG`) và gửi lệnh trực tiếp qua Win32 GDI (Windows) / CUPS `lp` (macOS & Linux).
- **Đồng bộ lịch sử & Album ảnh** (`src/sync_proto.rs`, `src/chat.rs`, `src/store.rs`, `src/gui/workspace.rs`, `src/gui/modals.rs`): Bảo toàn `media_group` và `media_size` khi giải mã Sync V2 / gộp hội thoại, chống ghép nhầm các tin nhắn ảnh/media khác `msg_id` khi hydrate SQLite, và bổ sung popover/tooltip Trung tâm đồng bộ trực tiếp trên thanh bên.
- **Đăng nhập QR & che thông tin nhạy cảm** (`src/qr.rs`, `src/session.rs`): Bổ sung failover qua các máy chủ đăng nhập và retry khi lỗi mạng tạm thời kèm thông báo tiếng Việt rõ ràng; che thêm tham số `computer_name` trong `redact_url`.
- **Local REST/MCP HTTP Server & An toàn GUI** (`src/api_mcp.rs`, `src/gui/poll_card.rs`): Sửa lỗi mất body JSON khi TCP gửi phân mảnh header/body trong `read_http_request` (đọc đủ `Content-Length`, giới hạn `64 KiB`, trả `400`/`413`) và loại bỏ `.expect()` / siết `.clamp()` an toàn trong `poll_card.rs`.

## [0.1.7] - 2026-12-12

### Điểm nổi bật & Tính năng mới

- **Đồng bộ lịch sử điện thoại Pure-Rust Phone Sync V2** ([PR #274](https://github.com/ctdoteam1110/ctdozlite/pull/274) bởi `@Keinamvy`): Triển khai trọn vẹn bộ mã hóa (`src/sync_v2_crypto.rs`), giải mã protobuf/chuẩn hóa (`src/sync_proto.rs`), máy trạng thái phiên (`src/sync_state.rs`) và gia cố Sync V1 hoàn toàn bằng Rust — không còn yêu cầu Wasmtime mặc định.
- **Trình xem trước tệp đa định dạng thuần Rust ngay trong app** (40+ định dạng): rasterize PDF trực tiếp bằng `hayro` (không cần PowerShell/WinRT), SVG/SVGZ bằng `resvg`, slide/Word trực quan (LibreOffice → `hayro` + fallback thumbnail OOXML), xem cây thư mục tệp nén (`.zip`, `.tar`, `.tgz`, `.tzst`, `.gz`, `.zst`) và xem mã nguồn/JSON/YAML/log có đánh số dòng & tô màu cú pháp.
- **Thẻ OA giàu nội dung (`ZInstant`) & đồng bộ Business Box:** Cải thiện hiển thị ảnh bìa, thẻ hành động OA và hiển thị đầy đủ các Official Account trong danh sách hội thoại.
- **Đồng bộ tắt thông báo hai chiều** theo chuẩn Zalo PC ([PR #269](https://github.com/ctdoteam1110/ctdozlite/pull/269) bởi `@thanhtrieunguyen`) và **lưu toàn bộ tệp tải về đúng thư mục `download_dir` đã cấu hình** ([PR #275](https://github.com/ctdoteam1110/ctdozlite/pull/275) bởi `@thanhtrieunguyen`).
- **Làm mờ mã QR hết hạn & kênh cập nhật Beta tự chọn:** Làm mờ mã QR khi hết hạn để tránh quét nhầm trên màn hình đăng nhập; hỗ trợ bật/tắt nhận bản thử nghiệm (`receive_beta_updates`) trong Cài đặt.

### Bảo mật & Cô lập dữ liệu đa tài khoản

- **Mã hoá phiên đăng nhập cục bộ (`session_vault`):** Bảo vệ thông tin phiên bằng DPAPI trên Windows và khóa theo máy/người dùng trên macOS/Linux thay vì lưu JSON thuần.
- **SQLite schema v8 + JSON tóm tắt & cô lập đa tài khoản:** Thêm bảng `storage_meta` khóa chủ sở hữu theo UIN (`ensure_storage_owner`), cột `cli_msg_id` cùng bước tự chữa bản ghi trùng và lỗi `sender_id`/`sender_name`, chuyển `accounts/<uin>_threads.json` sang dạng tóm tắt (`messages: []`), gắn `(account, epoch)` cho toàn bộ GUI/worker events, tuần tự hóa ghi nền FIFO và tách cấu hình ghim/tắt thông báo/ẩn/nhãn/thư mục hội thoại theo từng tài khoản.

### Sửa lỗi & Tối ưu RAM / CPU / Đa nền tảng

- **Sửa dán ảnh clipboard trên macOS** ([PR #273](https://github.com/ctdoteam1110/ctdozlite/pull/273) bởi `@NguyenThoaizippro`): Hỗ trợ phím tắt `Cmd+V` (`modifiers.command || modifiers.ctrl || modifiers.mac_cmd`) và trích xuất ảnh từ `NSImage` / `NSBitmapImageRep` pasteboard (ảnh chụp màn hình, TIFF, JPEG → PNG) qua AppKit JXA kèm unit test hồi quy.
- **Giảm RAM hoạt động xuống ~97 MB Working Set** (`< 100 MB`, tiết kiệm >94% so với Electron) nhờ nén nội dung lạnh bằng Zstd level 9 (`src/mem_compact.rs`), siết ngân sách `texture_lru` (`24 MB` active / `4 MB` tray), tự động dọn `cache/` giới hạn `64 MB`, siết `PRAGMA cache_size = -2000` và gọi OS working-set trim.
- Sửa bố cục danh sách tài khoản đã lưu trên màn hình đăng nhập, thẻ cuộc gọi, nhãn `Bạn bè`, thông báo Toast góc trên-phải và dọn gọn kho mã nguồn (`web-bundle/`, gom `re-notes/` vào `docs/re-notes/`).

### Cảm ơn đóng góp

Cảm ơn [@Keinamvy](https://github.com/Keinamvy) ([PR #274](https://github.com/ctdoteam1110/ctdozlite/pull/274)), [@NguyenThoaizippro](https://github.com/NguyenThoaizippro) ([PR #273](https://github.com/ctdoteam1110/ctdozlite/pull/273)) và [@thanhtrieunguyen](https://github.com/thanhtrieunguyen) ([PR #269](https://github.com/ctdoteam1110/ctdozlite/pull/269), [PR #275](https://github.com/ctdoteam1110/ctdozlite/pull/275)) đã đóng góp mã nguồn và kiểm thử cho bản phát hành `v0.1.7`.

## [0.1.7-beta] - 2026-12-11

> **Bản thử nghiệm (Pre-release / Beta):** Phát hành cho người dùng muốn trải nghiệm sớm các tối ưu RAM, bảo mật và trình xem trước tài liệu mới. Bản này **không tự động nhắc cập nhật** cho người dùng bản ổn định (`0.1.6`).

### Bảo mật

- Mã hoá lưu trữ phiên đăng nhập cục bộ bằng `session_vault` (DPAPI trên Windows, khóa theo máy/người dùng trên macOS/Linux) thay vì lưu JSON thuần dễ bị đánh cắp.

### Tối ưu RAM, CPU & Ổ cứng

- Giảm RAM hoạt động xuống **< 150 MB** (thực tế ~97 MB Working Set) nhờ nén trang xem trước bằng PNG trong `BoundedCache`, chỉ nạp texture GPU khi mở modal và xả ngay khi đóng, siết ngân sách `texture_lru` (`24 MB` active / `4 MB` tray), xả module JIT `wasmtime` khi nhàn rỗi, siết `PRAGMA cache_size = -2000`, tự động dọn ổ đĩa `cache/` giới hạn `64 MB` theo LRU và gọi OS working-set trim (`SetProcessWorkingSetSize` / `malloc_trim`).
- Nén nội dung lạnh bằng Zstd level 9 kèm từ điển giao thức Zalo (`src/mem_compact.rs`).

### Tính năng mới & Giao diện

- **Trình xem trước tệp đa định dạng thuần Rust ngay trong app** (40+ định dạng): rasterize PDF trực tiếp bằng `hayro` (không cần PowerShell/WinRT), SVG/SVGZ bằng `resvg`, slide/Word trực quan (LibreOffice → `hayro` + fallback thumbnail OOXML), xem cây thư mục tệp nén (`.zip`, `.tar`, `.tgz`, `.tzst`, `.gz`, `.zst`), xem mã nguồn/JSON/YAML/log có đánh số dòng & tô màu cú pháp.
- Sửa bố cục thẻ cuộc gọi (`Đã hủy cuộc gọi` không còn bị cắt mép phải), sửa viền nhãn `Bạn bè` trên header chat, chuyển Toast thông báo lên góc trên-phải kèm nút đóng `✕` và màu trạng thái ngữ nghĩa (không còn đè nút Gửi), sửa đồng bộ tên ứng dụng `Đăng nhập ctdozlite`, và khắc phục hàng loạt lỗi giao diện/UX khác.
- Tích hợp đồng bộ tắt thông báo hai chiều theo chuẩn Zalo PC ([PR #269](https://github.com/ctdoteam1110/ctdozlite/pull/269)) và lưu toàn bộ tải về đúng thư mục `download_dir` đã cấu hình ([PR #275](https://github.com/ctdoteam1110/ctdozlite/pull/275)).
- Dọn gọn kho mã nguồn (gỡ `web-bundle/`, `design-system/`, gom `re-notes/` vào `docs/re-notes/`).

## [0.1.6] - 2026-12-08

### Tính năng mới

- Nhập bản sao lưu cục bộ từ Zalo Desktop (`V2` archive) kèm khôi phục khóa tài khoản và media đính kèm ([PR #255](https://github.com/ctdoteam1110/ctdozlite/pull/255) bởi `@Leoaxo098`).
- Đồng bộ hai chiều hộp thư **Ưu tiên / Khác** ([PR #260](https://github.com/ctdoteam1110/ctdozlite/pull/260) bởi `@thanhtrieunguyen`).
- Hiển thị bản đồ trực tiếp trong tin nhắn chia sẻ vị trí ([PR #253](https://github.com/ctdoteam1110/ctdozlite/pull/253) bởi `@cuongdm75`).
- Hỗ trợ thu nhỏ xuống khay hệ thống (Minimize to Tray) ([PR #247](https://github.com/ctdoteam1110/ctdozlite/pull/247) bởi `@cuongdm75`) và tách mô-đun giải mã / thu nhận video native ([PR #225](https://github.com/ctdoteam1110/ctdozlite/pull/225), [PR #237](https://github.com/ctdoteam1110/ctdozlite/pull/237) bởi `@Leoaxo098`).

### Sửa lỗi & Tối ưu

- Sửa 5 lỗi giao diện, media và RAM khởi động ([#215](https://github.com/ctdoteam1110/ctdozlite/issues/215), [#216](https://github.com/ctdoteam1110/ctdozlite/issues/216), [#217](https://github.com/ctdoteam1110/ctdozlite/issues/217), [#218](https://github.com/ctdoteam1110/ctdozlite/issues/218), [#245](https://github.com/ctdoteam1110/ctdozlite/issues/245), [PR #271](https://github.com/ctdoteam1110/ctdozlite/pull/271)): bỏ spinner đè chữ trên thanh tiến trình, bỏ vạch dọc thừa/chấm tròn kép ở Toast, sửa deadlock pipe `ffmpeg` và bổ sung trạng thái lỗi + nút Thử lại cho trình xem ảnh, sửa hitbox/con trỏ bàn tay cho toàn bộ dòng bấm được, nạp tóm tắt hội thoại bất đồng bộ + phân trang lịch sử SQLite theo từng hội thoại và thêm disk cache PNG + giới hạn stream 32 MiB cho thumbnail video.
- Sửa lỗi phân trang tải tin nhắn cũ ([PR #248](https://github.com/ctdoteam1110/ctdozlite/pull/248) bởi `@cuongdm75`), stream tải tệp đính kèm + giới hạn giải nén gói đồng bộ + chống dán trùng clipboard ([PR #254](https://github.com/ctdoteam1110/ctdozlite/pull/254)), giới hạn giải nén ZIP khi xem trước tài liệu Office ([PR #249](https://github.com/ctdoteam1110/ctdozlite/pull/249) bởi `@Leoaxo098`), sửa khởi chạy sau khi cài bằng quyền Administrator trên Windows ([PR #256](https://github.com/ctdoteam1110/ctdozlite/pull/256) bởi `@Leoaxo098`), sửa nhập tiếng Việt IME không preedit trên Linux ([PR #258](https://github.com/ctdoteam1110/ctdozlite/pull/258) bởi `@nguyenphivn`), sửa nhận diện phần mở rộng tệp kèm hậu tố dung lượng ([PR #259](https://github.com/ctdoteam1110/ctdozlite/pull/259)), và sửa cập nhật AppImage trên Linux thay thế đúng file thay vì điểm gắn FUSE ([PR #243](https://github.com/ctdoteam1110/ctdozlite/pull/243) bởi `@ziq3`).

### Lưu ý & Giới hạn còn lại

- **Lưu ý về ảnh cũ:** Một số hình ảnh quá 14 ngày sẽ bị xoá khỏi CDN tạm của Zalo (Temp Server trả HTTP `404`). Các ảnh đã hết hạn trên CDN chỉ xem lại được nếu đã lưu cục bộ trước đó, khôi phục qua tính năng nhập bản sao lưu Zalo Desktop hoặc qua zCloud.
- Chờ các lượt tải đang chạy kết thúc trước khi đổi thư mục lưu trữ.

Cảm ơn `@Leoaxo098`, `@cuongdm75`, `@thanhtrieunguyen`, `@nguyenphivn`, `@ziq3` và `@Trinity030-dev` đã đóng góp mã nguồn và báo lỗi chi tiết.

## [0.1.5] - 2026-12-01

### Thay đổi

- Tái cấu trúc phần lớn ứng dụng. Các mô-đun GUI, TUI, xử lý tin nhắn, worker, đồng bộ lịch sử, tài khoản và lưu trữ đều được chỉnh sửa đáng kể.
- Sync V2 tái sử dụng module WASM đã biên dịch giữa các batch. Sync V1 phân biệt trạng thái điện thoại với lỗi đồng bộ. App giữ thêm URL ảnh gốc khi dữ liệu đồng bộ cung cấp.
- Trên Windows, mở lại cửa sổ đang chạy khi dùng cùng thư mục dữ liệu và ẩn thanh cửa sổ bị sót khi thu xuống khay ([PR #228](https://github.com/ctdoteam1110/ctdozlite/pull/228)).

### Sửa lỗi

- Bắt buộc SHA-256 hợp lệ và khớp trước khi cài cập nhật ([#232](https://github.com/ctdoteam1110/ctdozlite/issues/232)).
- REST/MCP qua HTTP yêu cầu `CTDOZLITE_API_TOKEN` khi khởi động. Client gửi token qua header `Authorization: Bearer <token>`.
- Báo lỗi nếu xóa tài khoản lưu không hoàn tất, giữ dữ liệu nguồn khi sao chép thư mục lưu trữ thất bại và tránh ghi đè khi tải file đính kèm trùng tên.
- Khôi phục tin hẹn giờ bị kẹt ở trạng thái đang gửi để người dùng kiểm tra. REST/MCP động chọn cơ sở dữ liệu theo tài khoản của phiên hiện tại.

### Giới hạn còn lại

- Ảnh cũ có thể không hiển thị nếu các URL đã lưu trả HTTP `404`. Chưa xác nhận phục hồi ảnh đầy đủ như Zalo PC.
- Chờ các lượt tải đang chạy kết thúc trước khi đổi thư mục lưu trữ. Tải file đính kèm lớn vẫn có thể dùng nhiều RAM.

Cảm ơn [@Trinity030-dev](https://github.com/Trinity030-dev) vì các báo cáo chi tiết về cập nhật, lưu trữ, tải tệp và cách ly tài khoản.

## [0.1.4] - 2026-11-28

### Added (Tính năng mới & Đóng góp cộng đồng)
- **Khóa ứng dụng bằng mã PIN 4 số (App Lock) (`src/app_lock.rs`, `src/gui/app_lock_ui.rs`, [#110](https://github.com/ctdoteam1110/ctdozlite/issues/110), [#211](https://github.com/ctdoteam1110/ctdozlite/issues/211)):** Bổ sung màn hình khóa PIN 4 số, modal thiết lập nhanh, nút khóa nhanh trên thanh tiêu đề (`Ctrl+L`), tự khóa khi rảnh/ngủ máy, ẩn nội dung thông báo khi khóa, cách ly cuộc gọi đến và sửa con trỏ nhập nhanh 4 ô PIN.
- **Trình quản lý bộ nhớ 3 tầng (Storage Manager) (`src/storage_manager.rs`, `src/gui/modals.rs`):** Quét và phân tách dung lượng dữ liệu gốc, media, bộ đệm và tệp hệ thống; hỗ trợ dọn dẹp an toàn và di chuyển thư mục lưu trữ (`relocate_storage_root`), đồng thời chuyển toàn bộ bộ kiểm thử ra khỏi `src/` vào thư mục `tests/`.
- **Chế độ thu gọn xuống khay hệ thống Windows (Close-to-Tray) ([PR #213](https://github.com/ctdoteam1110/ctdozlite/pull/213) bởi @Leoaxo098):** Cho phép đóng cửa sổ thu gọn xuống khay hệ thống Windows kèm thông báo tray tuân thủ chế độ ẩn nội dung, đồng thời sửa lỗi lưu `app_settings.json` trước khi đăng nhập.
- **Nút thả tim nhanh (`❤️`) & Tô sáng `@mention` chính xác theo UTF-16 ([PR #174](https://github.com/ctdoteam1110/ctdozlite/pull/174) bởi @minhngoc2512):** Thêm nút thả tim nhanh trực tiếp trên thanh hover tin nhắn; đọc chính xác vị trí `pos`/`len` UTF-16 từ metadata kèm kiểm tra ranh giới từ (`@An` không tô nhầm `@Anh`) và giữ fallback 5 từ tiếng Việt.
- **Chặn mở trùng cửa sổ theo thư mục dữ liệu ([PR #182](https://github.com/ctdoteam1110/ctdozlite/pull/182) bởi @minhngoc2512):** Đảm bảo mỗi thư mục dữ liệu chỉ chạy một tiến trình GUI duy nhất trên Linux/macOS và tự bật lại cửa sổ đang mở.

### Fixed (Sửa lỗi & Ổn định giao diện / đa nền tảng)
- **Giữ nguyên kích thước & tỷ lệ media khi đang tải + Vanish Tombstone ([PR #192](https://github.com/ctdoteam1110/ctdozlite/pull/192) bởi @minhngoc2512):** Lưu `media_size` vào SQLite, giữ chỗ đúng tỷ lệ cho ảnh/video/sticker/link để triệt tiêu nhảy thanh cuộn khi tải ảnh, và gia cố `VANISH_TOMBSTONE_JSON` cho tin nhắn tự xóa.
- **Sửa lỗi đa nền tảng Linux/macOS ([PR #207](https://github.com/ctdoteam1110/ctdozlite/pull/207), [PR #208](https://github.com/ctdoteam1110/ctdozlite/pull/208) bởi @ziq3):** Thoát ứng dụng sạch khi đóng cửa sổ trên Linux Wayland thay vì ẩn mất cửa sổ; chỉ hiển thị corner popup tùy chỉnh trên Windows để Linux/macOS dùng thông báo gốc hệ điều hành.
- **Triệt tiêu treo/giật giao diện & sửa lỗi hiển thị ([#156](https://github.com/ctdoteam1110/ctdozlite/issues/156), [#203](https://github.com/ctdoteam1110/ctdozlite/issues/203), [#205](https://github.com/ctdoteam1110/ctdozlite/issues/205), [#206](https://github.com/ctdoteam1110/ctdozlite/issues/206)):** Khắc phục deadlock khi double-click trả lời tin nhắn, lỗi menu chuột phải, nhấp nháy cuộn khung chat & texture thrashing; giữ đúng tỷ lệ ảnh và tên tác giả ở Nhật ký/Feed; hiển thị rõ nhãn trích dẫn ảnh/media; chuẩn hóa ID tắt thông báo nhóm; sửa tìm FFmpeg Windows & bảo vệ texture video cuộc gọi.

### Vinh danh đóng góp mới trong v0.1.4
- **@minhngoc2512:** [PR #192](https://github.com/ctdoteam1110/ctdozlite/pull/192) (giữ kích thước media & vanish tombstone), [PR #174](https://github.com/ctdoteam1110/ctdozlite/pull/174) (nút thả tim nhanh & `@mention` UTF-16), [PR #182](https://github.com/ctdoteam1110/ctdozlite/pull/182) (single-instance GUI).
- **@Leoaxo098:** [PR #213](https://github.com/ctdoteam1110/ctdozlite/pull/213) (Windows close-to-tray & pre-login settings), [PR #212](https://github.com/ctdoteam1110/ctdozlite/pull/212) (báo cáo & đề xuất sửa nhảy cuộn ảnh).
- **@ziq3:** [PR #207](https://github.com/ctdoteam1110/ctdozlite/pull/207) (Wayland quit-on-close), [PR #208](https://github.com/ctdoteam1110/ctdozlite/pull/208) (corner popup Windows-only), [PR #209](https://github.com/ctdoteam1110/ctdozlite/pull/209) (phát hiện deadlock double-click reply).

## [0.1.3] - 2026-11-23

### Added (Tính năng mới & Cộng đồng PRs)
- **Dual Sync di động iOS V2 + tự động chuyển Android V1 (`src/history_sync.rs`, `src/socket.rs`, `src/chat.rs`, [#155](https://github.com/ctdoteam1110/ctdozlite/issues/155), [#200](https://github.com/ctdoteam1110/ctdozlite/issues/200)):** Thử Sync V2 (`cmd 590`) trước và thăm dò 5,5 giây; nếu điện thoại Android không phản hồi sẽ tự động dọn phiên V2 (`cmd 591`) và kích hoạt Sync V1 (`pull_mobile_msg` `cmd 12000`). Đệm tối đa 32 khung WebSocket gửi đi trước khi `authed` hoàn tất (khắc phục lỗi vừa mở app bấm Đồng bộ bị rơi mất gói `cmd 590` và kẹt ở 10%), đồng thời loại bỏ lời gọi HTTP `12888` cũ không còn dùng ở Zalo PC.
- **Tích hợp 17 PR cộng đồng & cải tiến nền tảng từ `main`:**
  - **Linux XDG Data Dir & Tray Icon ([PR #168](https://github.com/ctdoteam1110/ctdozlite/pull/168), [PR #166](https://github.com/ctdoteam1110/ctdozlite/pull/166) bởi @minhngoc2512):** Lưu dữ liệu nhất quán tại `$XDG_DATA_HOME/ctdozlite` kèm di trú tự động; thêm biểu tượng khay hệ thống (StatusNotifierItem via `ksni`) hiển thị chấm đỏ chưa đọc và đóng xuống khay nền.
  - **Bình chọn nhóm (Group Polls) ([PR #193](https://github.com/ctdoteam1110/ctdozlite/pull/193)):** Hiển thị thẻ bình chọn nhóm trực tiếp và cho phép bầu chọn ngay trong ứng dụng.
  - **Emoji màu Twemoji & Font Open Sans ([PR #189](https://github.com/ctdoteam1110/ctdozlite/pull/189), [PR #180](https://github.com/ctdoteam1110/ctdozlite/pull/180)):** Nhúng gói Twemoji (`twemoji72.pack`), `NotoEmoji` và tùy chọn font `Open Sans`.
  - **Lưu ảnh/video về thư mục Downloads & Trình duyệt ảnh hội thoại ([PR #167](https://github.com/ctdoteam1110/ctdozlite/pull/167), [PR #177](https://github.com/ctdoteam1110/ctdozlite/pull/177)):** Tải trực tiếp ảnh/video vào thư mục `Downloads` hệ điều hành và xem duyệt toàn bộ ảnh trong cuộc trò chuyện qua `ImageViewerModal`.
  - **Dán ảnh `Ctrl+V` (`vendor/egui-winit`, [PR #165](https://github.com/ctdoteam1110/ctdozlite/pull/165))**, **Khử răng cưa avatar tròn & emoticon `/-code` ([PR #169](https://github.com/ctdoteam1110/ctdozlite/pull/169))**, **Menu chuột phải không viền & danh sách hội thoại gọn ([PR #173](https://github.com/ctdoteam1110/ctdozlite/pull/173))**, **Báo trạng thái đồng bộ chưa đầy đủ ([PR #162](https://github.com/ctdoteam1110/ctdozlite/pull/162) bởi @NamGTitm)**, **Gửi ID thật khi thả cảm xúc/trả lời trích dẫn ([PR #171](https://github.com/ctdoteam1110/ctdozlite/pull/171), [PR #190](https://github.com/ctdoteam1110/ctdozlite/pull/190))**, **Phân loại tệp âm thanh theo phần mở rộng ([PR #191](https://github.com/ctdoteam1110/ctdozlite/pull/191))**, **Tô sáng mention chính xác ([PR #161](https://github.com/ctdoteam1110/ctdozlite/pull/161))**, **Giới hạn nội dung popup thông báo ([PR #176](https://github.com/ctdoteam1110/ctdozlite/pull/176))** và **Chặn phát lại banner reaction cũ khi mở app ([PR #154](https://github.com/ctdoteam1110/ctdozlite/pull/154))**.

### Fixed (Sửa lỗi, Tối ưu RAM & CI/CD)
- **Tối ưu RAM, CPU & giảm luồng hệ thống ([#183](https://github.com/ctdoteam1110/ctdozlite/issues/183)):** Bảo vệ các texture đang hiển thị trên khung hình (`ResourceLru::insert_protecting` ngân sách 64 MB kết hợp `FRAME_TOUCHED_TEXTURES`), giới hạn kích thước giải mã ảnh (`target_decode_max_dim`: avatar `128px`, ảnh thường `720px`, HD `2048px`) và số tác vụ tải sticker đồng thời (`Semaphore(4)`), loại bỏ Tokio runtime thừa ở chế độ GUI (giảm ~39% số thread), đồng thời ghi `UNEXPECTED_EXIT` & stacktrace vào `crash.log`.
- **Mở Cài đặt tức thì không khựng (`src/media.rs`, `src/gui/modals.rs`, `src/gui/workspace.rs`):** Dò thiết bị micro/camera chạy nền không chặn UI (`list_media_devices_nonblocking`), loại bỏ thao tác chụp màn hình + làm mờ CPU đồng bộ khi mở Cài đặt, và sửa lỗi không mở được Cài đặt khi đang ở tab Danh bạ.
- **Sửa lỗi người dùng báo cáo & ổn định dữ liệu (`src/account_manager.rs`, `src/chat.rs`, `src/gui/worker.rs`):** Sửa lỗi bật/tắt thông báo hội thoại ([#199](https://github.com/ctdoteam1110/ctdozlite/issues/199)), gửi ảnh trong Mini App ([#196](https://github.com/ctdoteam1110/ctdozlite/issues/196)), thu hồi tin nhắn gửi đi, và cô lập snapshot đa tài khoản theo UIN.
- **Sửa lỗi Windows CI test & tối ưu pipeline CI/CD (`src/data_dir.rs`, `scripts/check_invariants.py`, `.github/workflows/ci-release.yml`):** Xử lý đúng đường dẫn POSIX `/data/xdg` trong unit test `data_dir` trên Windows, bổ sung cổng kiểm tra invariant `scripts/check_invariants.py`, thêm `concurrency` và gác cổng `needs: [prepare, test]` trước các job đóng gói đa nền tảng.

### Vinh danh đóng góp mới trong v0.1.3
- **@minhngoc2512:** Đóng góp loạt PR cải thiện Linux XDG data dir & tray icon (#166, #168), lưu ảnh/video Downloads (#167), trình duyệt ảnh (#177), avatar/emoticon (#169), UI menu/settings (#173), emoji màu (#189), Open Sans (#180), bình chọn nhóm (#193) và nhiều bản vá giao thức/UI khác.
- **@NamGTitm:** [PR #162](https://github.com/ctdoteam1110/ctdozlite/pull/162) (báo trạng thái đồng bộ lịch sử chưa đầy đủ).

## [0.1.2] - 2026-11-16

### Added (Tính năng mới & Cập nhật)
- **Đồng bộ tin nhắn Sync V2 di động tối ưu (`src/chat.rs`, `src/gui/modals.rs`):** Truyền `tempKey` quét mã QR vào gói `cmd 590` và kích hoạt song song phiên HTTP `cmd 12888`; thanh tiến trình đồng bộ hiển thị trực quan phần trăm `%`, trạng thái giải mã gói tin từ điện thoại và văn bản hướng dẫn rõ ràng.
- **Thẻ cuộc gọi chuyên nghiệp (Call Cards) (`src/history.rs`, `src/gui/messages.rs`):** Chuẩn hóa toàn bộ tin nhắn cuộc gọi thoại/video thành thẻ cuộc gọi có icon trực quan, phân biệt chiều cuộc gọi (đến, đi, nhỡ, đã hủy), thời lượng hiển thị chi tiết (ví dụ: `0 phút 20 giây`) và nút "Gọi lại".
- **Căn lề Album ảnh chuẩn xác (`src/gui/messages.rs`):** Khắc phục triệt để lỗi bong bóng lưới album ảnh gửi đi bị lệch giữa, tự động tính toán chính xác bề rộng hiển thị (`album_rendered_width`) và bám sát mép phải (flush right) đồng bộ với giao diện chung.
- **Gửi nhiều tệp và album ảnh dạng lưới ([PR #127](https://github.com/ctdoteam1110/ctdozlite/pull/127) bởi @gr219):** Hỗ trợ đính kèm nhiều tệp/thư mục, gom ảnh gửi đi thành album `groupLayoutId` và hiển thị lưới 2–3 cột gọn gàng trong bong bóng chat.
- **Tải Sync V2 WASM trực tiếp từ Zalo PC app.asar ([PR #145](https://github.com/ctdoteam1110/ctdozlite/pull/145) bởi @gr219):** Tự động phát hiện và trích xuất `libzproto_wasm` từ Zalo PC cài sẵn trên máy mà không cần tải thêm bên ngoài.
- **Console TUI Workspace & LLM Agent Loop ([PR #137](https://github.com/ctdoteam1110/ctdozlite/pull/137), [PR #144](https://github.com/ctdoteam1110/ctdozlite/pull/144) bởi @hoanglong149):** Mở rộng giao diện dòng lệnh TUI, tích hợp nhà cung cấp LLM, vòng lặp Agent tự động, khóa luồng MCP và cổng bảo mật riêng tư.
- **Cầu nối 2 chiều Telegram ↔ Zalo ([PR #143](https://github.com/ctdoteam1110/ctdozlite/pull/143) bởi @hoanglong149):** Hỗ trợ relay tin nhắn văn bản giữa Telegram bot và Zalo hội thoại kèm bộ đệm hạn ngạch LRU và cơ chế chống dội tin (echo-guard).
- **Trình chuyển đổi đa tài khoản nhanh (Multi-Account Switcher) ([PR #142](https://github.com/ctdoteam1110/ctdozlite/pull/142) bởi @ducseul):** Cho phép xem danh sách, chuyển đổi tức thì và quản lý phiên của nhiều tài khoản Zalo lưu trên máy.
- **Thiết kế lại Card tệp đính kèm & Tối ưu phát video ([PR #148](https://github.com/ctdoteam1110/ctdozlite/pull/148) bởi @Fin12n):** Giao diện thẻ tệp hiện đại, xử lý mượt mà luồng phát video và tinh chỉnh trải nghiệm xem trước tệp.
- **Xem trước tài liệu trong ứng dụng (`src/doc_preview.rs`):** Hỗ trợ đọc nhanh nội dung docx, xlsx, pptx, pdf, txt, csv, md ngay trong bong bóng chat.
- **Thư mục dữ liệu chuẩn macOS & Hoàn thiện CI/CD Cross-Platform (`tests/data_directory_cli.rs`, `.github/workflows/ci-release.yml`):** Tuân thủ đường dẫn dữ liệu chuẩn `Application Support/ctdozlite` trên macOS, đảm bảo toàn bộ pipeline build và kiểm thử đa nền tảng (Linux, Windows, macOS) chạy hoàn toàn 100% xanh.

### Fixed (Sửa lỗi & Tối ưu hiệu năng)
- **Sửa lỗi hiển thị chuỗi thời lượng số trần trên tin nhắn cuộc gọi cũ:** Nâng cấp migration cơ sở dữ liệu SQLite cục bộ để chuẩn hóa các tin nhắn lưu dạng chuỗi thô (`0:18`, `0:28`, ...) về định dạng tin nhắn cuộc gọi chuẩn kèm metadata.
- **Giảm tải CPU 100% khi chạy nền ([PR #136](https://github.com/ctdoteam1110/ctdozlite/pull/136) bởi @hoanglong149):** Khống chế chu kỳ vẽ lại poll-driven layout, lưu bộ đệm lọc/sắp xếp danh sách sidebar giúp ứng dụng hoạt động êm ái, tiết kiệm pin.
- **Bảo toàn URL khi chuyển tiếp liên kết Rich Link ([PR #134](https://github.com/ctdoteam1110/ctdozlite/pull/134) bởi @cuongdm75):** Đảm bảo giữ nguyên fallback văn bản chứa liên kết gốc khi chuyển tiếp tin nhắn preview sang người nhận khác.
- **Cải tiến dán nhiều tệp từ clipboard:** Dán cộng dồn tệp vào hàng chờ thay vì ghi đè, hỗ trợ trọn vẹn danh sách tệp từ File Explorer, macOS Finder và Linux file manager.

### Vinh danh đóng góp từ Cộng đồng & Tác giả (Authors & Contributors)
- **Đồng tác giả (Authors):** TIPC1110 (`tienichpc1110@gmail.com`) & Đỗ Thành ([@thanhdo1110](https://github.com/thanhdo1110)).
- **Cộng đồng đóng góp PRs xuất sắc cho v0.1.2:**
  - **@hoanglong149:** [PR #136](https://github.com/ctdoteam1110/ctdozlite/pull/136) (tối ưu CPU idle), [PR #137](https://github.com/ctdoteam1110/ctdozlite/pull/137) & [PR #144](https://github.com/ctdoteam1110/ctdozlite/pull/144) (Console TUI + LLM Agent Workspace), [PR #143](https://github.com/ctdoteam1110/ctdozlite/pull/143) (Telegram ↔ Zalo bridge).
  - **@gr219:** [PR #127](https://github.com/ctdoteam1110/ctdozlite/pull/127) (Đính kèm nhiều tệp & Album ảnh dạng lưới), [PR #145](https://github.com/ctdoteam1110/ctdozlite/pull/145) (Trích xuất Sync v2 WASM từ Zalo app.asar).
  - **@Fin12n:** [PR #148](https://github.com/ctdoteam1110/ctdozlite/pull/148) (Redesign file card UI, video playback & sync polish).
  - **@ducseul:** [PR #142](https://github.com/ctdoteam1110/ctdozlite/pull/142) (Multi-account switcher UI & account management).
  - **@cuongdm75:** [PR #134](https://github.com/ctdoteam1110/ctdozlite/pull/134) (Preserve URL on rich link forward fallback).
  - **@nguyenhoclaptrinh, @ziq3, @Leoaxo098:** Nghiên cứu và đề xuất vá lỗi Sync V2 mobile handshake, Windows console flash và reaction banner replay.

## [0.1.0] - 2026-11-09

### Added (Tính năng mới & Cập nhật)
- **Đồng bộ tin nhắn Sync v2 di động bằng Wasmtime (`src/zproto_host.rs`, `src/history_sync.rs`):** Nhúng trực tiếp engine WASM `libzproto_wasm` của Zalo PC thông qua runtime Wasmtime thuần Rust, loại bỏ hoàn toàn việc phụ thuộc vào Node.js bên ngoài khi thực hiện đồng bộ tin nhắn từ thiết bị di động (hỗ trợ bắt tay Curve25519/X25519, giải mã session key và streaming gói tin).
- **Giao thức ghim và bỏ ghim tin nhắn qua API máy chủ (`src/chat.rs`, `src/endpoints.rs`):** Tích hợp reverse-engineering các endpoint bảng tin Zalo (`friendboard-wpa` cho chat 1-1 và `groupboard-wpa` cho nhóm), cấu trúc hóa dữ liệu `MSG_TOPIC` với đầy đủ định danh tin nhắn (`global_msg_id`, `client_msg_id`).
- **Ghi nhận đóng góp từ cộng đồng:** Bổ sung các đóng góp tiêu biểu từ @gr219 (xử lý `file_done`, spawn helper ETXTBSY), @Leoaxo098 (khóa composer nhóm bị giới hạn), và @hoanglong149 (nghiên cứu WASM Sync v2) vào danh sách vinh danh và cập nhật quy mô codebase lên hơn 73.300+ dòng.

### Fixed (Sửa lỗi & Tinh chỉnh giao diện)
- **Sửa lỗi gửi lại thông báo và đếm lại tin nhắn chưa đọc khi mở lại ứng dụng ([#122](https://github.com/ctdoteam1110/ctdozlite/issues/122)):** Khi khởi động ứng dụng, nạp trực tiếp điểm đọc từ đúng cơ sở dữ liệu tài khoản (`accounts/<uin>_history.db`) thay vì file mặc định. Bổ sung bộ lọc so sánh `last_seen_id` khi đồng bộ nền để không bao giờ đếm lại các tin nhắn đã đọc thành tin chưa đọc.
- **Tối ưu hóa layout Responsive & ngăn vỡ khung chat trên màn hình nhỏ ([#123](https://github.com/ctdoteam1110/ctdozlite/issues/123)):** Khôi phục các điểm ngắt responsive (`is_compact_w`, `is_narrow_w`), tự động ẩn thanh thông tin drawer bên phải khi cửa sổ quá hẹp. Cho phép co giãn sidebar hội thoại linh hoạt theo tỷ lệ (tối đa 42% chiều rộng màn hình). Thêm cơ chế `.truncate()` ở tiêu đề chat để ngăn tràn chữ đè lên cụm nút gọi điện/video.
- **Ẩn các liên hệ chưa có tin nhắn trong danh sách chat chính:** Chỉ hiển thị những người dùng đã có phát sinh tin nhắn qua lại trong danh sách hội thoại bên trái (chuẩn hành vi Zalo gốc), ẩn các tài khoản danh bạ trống giúp sidebar gọn gàng hơn.
- **Sửa lỗi ký tự ô vuông (Tofu) và thiết kế lại popup thông báo:** Thay thế toàn bộ ký tự Unicode checkmark `✓` và dấu đóng `✕` không được font hỗ trợ bằng icon vector Lucide (`lucide::CHECK`, `lucide::X`). Mở rộng kích thước, padding và chiều cao thanh nhập liệu trong popup thông báo nổi góc màn hình.
- **Hợp nhất cảm xúc tin nhắn (Reaction):** Gộp các phản ứng cùng loại emoji thành một biểu tượng duy nhất kèm số lượng tổng, bổ sung hộp thoại chi tiết xem danh sách người thả cảm xúc.

## [0.0.9] - 2026-11-08

### Added (Tính năng mới & Cập nhật)
- **Họp nhóm Zavi trực tiếp (`src/call.rs`, `src/gui/workspace.rs`):** Tích hợp nút gọi nhóm "Họp Zavi" trên header thanh công cụ nhóm, hỗ trợ báo hiệu và kết nối luồng hội nghị đa điểm Zavi.
- **Popup thông báo nổi góc màn hình (Corner Notification) & Âm thanh báo (`src/gui/modals.rs`, `src/media.rs`):** Hiển thị thẻ thông báo tin nhắn mới ngoài desktop kèm nút mở chat nhanh, trả lời trực tiếp từ thông báo và phát âm thanh chuông báo tin nhắn (`play_notification_chime`).
- **Nút cuộn nhanh xuống tin nhắn mới nhất (`src/gui/workspace.rs`):** Tự động hiển thị nút mũi tên trôi ở góc dưới bên phải khung chat khi cuộn lên xem tin nhắn cũ, bấm để nhảy tức thì về tin nhắn mới nhất và triệt tiêu hiện tượng giật hình (flicker).
- **Hỗ trợ ghim tin nhắn cá nhân và đánh dấu sao cục bộ:** Bổ sung trường `is_pinned`, `is_starred` trong bong bóng tin nhắn và thanh thông báo tin ghim ở đầu cuộc trò chuyện.

### Fixed (Sửa lỗi)
- **Sửa lỗi đơ cuộc gọi video (Video call freeze):** Tinh chỉnh tiến trình bắt tay ZRTP và bộ đệm RTP/RTCP của luồng webcam/video, tự động đóng màn hình gọi khi đối phương đã nghe máy ở thiết bị khác.
- **Bảo mật & Tránh lộ tên file tạm:** Sửa lỗi đặt tên ảnh dán từ clipboard (`clip_preview_*`), ngăn ngừa rủi ro SSRF và loại trừ tệp lưu khóa riêng tư `sync_v2_keys.json` khỏi kho Git.
- **Tập tin đính kèm bất đồng bộ ([#85](https://github.com/ctdoteam1110/ctdozlite/issues/85)):** Đợi tín hiệu `file_done` trước khi hoàn tất gửi tệp đính kèm lớn, khắc phục lỗi HTTP 405 trên nút kẹp giấy.

## [0.0.8] - 2026-11-04

### Added (Tính năng mới & Cập nhật)
- **Hoàn thiện đồng bộ dữ liệu di động Android (`src/history_sync.rs`):** Hỗ trợ giải nén và giải mã toàn diện các tệp container `.db.crypt` (RSA 2048 + AES-256-CBC + LZMA2) từ bản sao lưu Zalo Android.
- **Nghiên cứu & Bắt tay Sync v2 iOS (Curve25519 / X25519 Double-Ratchet):** Triển khai giao thức bắt tay trao đổi khóa phiên cho việc đồng bộ từ thiết bị Apple iOS.
- **Quản lý đa tài khoản (Multi-Profile) (`src/account_manager.rs`):** Cho phép lưu trữ và chuyển đổi nhanh giữa nhiều tài khoản Zalo trên cùng một máy, lưu cơ sở dữ liệu tách biệt theo định danh (`accounts/<uin>_history.db`).
- **Xem Nhật ký mạng xã hội Zalo (`src/feed.rs`, `src/bin/view_feed.rs`):** Hỗ trợ nạp và đọc bảng tin nhật ký bạn bè từ cache SQLite cục bộ.

### Fixed (Sửa lỗi)
- **Khóa ô nhập liệu khi bị chặn chat trong nhóm ([#97](https://github.com/ctdoteam1110/ctdozlite/issues/97)):** Nhận diện cờ `posting_restricted` từ cấu hình nhóm Zalo và vô hiệu hóa thanh soạn thảo đối với thành viên không có quyền nhắn tin.
- **Tối ưu hóa khởi động với lịch sử chat lớn ([#44](https://github.com/ctdoteam1110/ctdozlite/issues/44)):** Tăng tốc mở ứng dụng bằng cơ chế nạp lịch sử phân trang `PRELOAD_MSGS` thay vì nạp toàn bộ tin nhắn vào RAM.

## [0.0.7] - 2026-11-03

### Fixed (Sửa lỗi & Tinh chỉnh giao diện)
- **Sửa lỗi gõ tiếng Việt Telex trên macOS bị nuốt dấu cách & lỗi phím Enter ([#71](https://github.com/ctdoteam1110/ctdozlite/issues/71)):** Bảo toàn ký tự khoảng trắng (`" "`) trong sự kiện `Event::Ime(ImeEvent::Commit(" "))` của macOS NSTextInputClient/egui trước đây bị lọc nhầm bởi `.is_empty()`, đồng thời gắn cờ `ime_Preedit_active` để phím `Enter` chỉ xác nhận từ đang gõ dấu thay vì gửi tin nhắn sớm.
- **Hiển thị trực tiếp ảnh trong hội thoại & Trình xem ảnh tích hợp ([#72](https://github.com/ctdoteam1110/ctdozlite/issues/72)):** Phóng to khung hiển thị ảnh trực tiếp trong bong bóng chat lên tối đa `340x320`, tự động ẩn chuỗi URL CDN thô (`https://...zdn.vn/...`) khi đã có ảnh đính kèm, và chuyển toàn bộ thao tác bấm vào ảnh hoặc liên kết ảnh sang mở `ImageViewerModal` ngay trong ứng dụng (hỗ trợ phóng to/thu nhỏ, sao chép ảnh vào clipboard và lưu về máy).
- **Tự động kích hoạt đồng bộ tin nhắn từ điện thoại ngay khi đăng nhập ([#73](https://github.com/ctdoteam1110/ctdozlite/issues/73)):** Tự động khởi chạy đồng bộ lịch sử đám mây kèm gửi gói yêu cầu WebSocket `cmd 12000` & `cmd 12888` tới điện thoại ngay sau khi đăng nhập QR/Mật khẩu hoặc khôi phục phiên mà không cần bấm nút thủ công.
- **Tải tệp đính kèm trực tiếp & giữ nguyên tên file gốc của người gửi ([#74](https://github.com/ctdoteam1110/ctdozlite/issues/74)):** Sửa thứ tự trích xuất tên tệp trong `parse_chat_message` (`src/chat.rs`) ưu tiên trường `title` trước `href` để không bao giờ lấy nhầm đường dẫn endpoint `renewMedia.doc` của Zalo CDN, đồng thời tải trực tiếp tệp về thư mục `Downloads` với đúng tên gốc của người gửi thay vì mở trình duyệt ngoài.

## [0.0.6] - 2026-11-02

### Added (Tính năng mới & Cập nhật)
- **Trang Danh bạ chuẩn Zalo PC (`src/gui/modals.rs`, `src/gui/workspace.rs`):** Hợp nhất hai nút Cá nhân và Nhóm chat trên thanh điều hướng trái thành mục **Danh bạ** duy nhất với 4 phân mục chuẩn Zalo Desktop (*Danh sách bạn bè*, *Danh sách nhóm và cộng đồng*, *Lời mời kết bạn*, *Lời mời vào nhóm và cộng đồng*), hỗ trợ gom nhóm theo chữ cái đầu (`A–Z`), tìm kiếm và lọc nhanh.
- **Khôi phục gói nhãn dán động "Mèo Ami Bụng Bự (GIF)" (`src/gui/stickers.rs`, `src/assets/ami_fat_cat/`):** Tích hợp bộ 15 sticker GIF động trong bảng chọn nhãn dán và hỗ trợ gửi/hiển thị trực tiếp dưới dạng ảnh động mượt mà.
- **Hiển thị văn bản định dạng giàu (Markdown & Zalo RTF `textProperties`) (`src/chat.rs`, `src/gui/messages.rs`):** Giải mã định dạng `styles` trong `params.textProperties` của Zalo PC/Mobile và hỗ trợ hiển thị trực tiếp **in đậm**, *in nghiêng*, ~~gạch ngang~~, `inline code`, khối mã (`code block`), trích dẫn (`blockquote`), tiêu đề và danh sách ngay trong bong bóng tin nhắn.
- **Đồng bộ trạng thái tắt thông báo (Mute) hai chiều ([#67](https://github.com/ctdoteam1110/ctdozlite/issues/67)), Đồng bộ tin nhắn từ điện thoại ([#68](https://github.com/ctdoteam1110/ctdozlite/issues/68)) & Hỗ trợ Đa tài khoản / Proxy ([#64](https://github.com/ctdoteam1110/ctdozlite/issues/64)).**

### Fixed (Sửa lỗi & Tinh chỉnh giao diện)
- **Cải tiến khung nhập tin nhắn đa dòng (`src/gui/workspace.rs`):** Tự động mở rộng chiều cao từ 1 lên tối đa 5 dòng (`34px` → `114px`) khi nhấn `Shift + Enter`, từ dòng thứ 6 trở đi tự cuộn dọc bên trong và khóa cứng chiều ngang để không bao giờ đẩy lệch cụm nút `🕒` và `Gửi`.
- **Thiết kế lại hộp thoại Hẹn giờ gửi tin nhắn & Nhắc hẹn (`src/gui/modals.rs`):** Chuyển sang thẻ nổi bo góc hiện đại có màn mờ nền (`backdrop`), lưới 4 nút chọn nhanh cân đối và băng thông báo vàng hổ phách độ tương phản cao.

## [0.0.5] - 2026-11-02

### Fixed (Sửa lỗi)
- **Sửa triệt để lỗi gộp nhầm/nhảy sai hội thoại khi tên Zalo trùng nhau ([#63](https://github.com/ctdoteam1110/ctdozlite/issues/63)):** Tách biệt hoàn toàn định danh theo `thread_id` thực tế trong `threads_represent_same_contact` (`src/chat.rs`), khôi phục lựa chọn hội thoại theo `t.id == prev.id` (`src/gui.rs`), giới hạn ánh xạ tên trong SQLite `hydrate_threads` (`src/store.rs`) chỉ cho `"Cloud của tôi"`, và ưu tiên `partner_id` khi tra cứu avatar cuộc gọi.
- **Sửa lỗi khởi tạo & kiểm tra gói cài đặt macOS native helpers ([#58](https://github.com/ctdoteam1110/ctdozlite/issues/58), [#20](https://github.com/ctdoteam1110/ctdozlite/issues/20)):** Xác thực kiến trúc `arm64`/`x86_64`/Universal và chữ ký ad-hoc cho `ctdozlite.app` trước khi đóng gói `.dmg`.
- **Mạng & Failover đa máy chủ tự động ([#27](https://github.com/ctdoteam1110/ctdozlite/issues/27)):** Tự động chuyển tiếp qua danh sách máy chủ dự phòng cho từng dịch vụ (`friend`, `group`, `group_poll`, `chat`, `msg`, `conversation`, `profile`) khi gặp lỗi kết nối hoặc HTTP 404/5xx.
- **Làm mới hội thoại minh bạch ([#23](https://github.com/ctdoteam1110/ctdozlite/issues/23)):** Đổi nhãn nút "Đã đồng bộ đám mây" trong hồ sơ thành "Làm mới hội thoại" và hiển thị chính xác số hội thoại/tin nhắn mới hoặc thông báo lỗi mạng thực tế.

### Added (Tính năng mới & Cập nhật)
- **Tự động kiểm tra, thông báo & cập nhật trực tiếp qua GitHub Releases API:** Tự động truy vấn `https://api.github.com/repos/ctdoteam1110/ctdozlite/releases/latest` khi khởi động và định kỳ mỗi 30 phút, gửi thông báo hệ điều hành (macOS Notification Center / Linux `notify-send` / Windows PowerShell toast), hiển thị thanh thông báo nổi và hộp thoại chi tiết danh sách sửa lỗi/cập nhật kèm nút **Cập nhật tự động ngay** (xác thực `SHA256SUMS.txt` + chữ ký số).
- **Hẹn giờ gửi tin nhắn & Nhắc hẹn ([#38](https://github.com/ctdoteam1110/ctdozlite/issues/38), [#24](https://github.com/ctdoteam1110/ctdozlite/issues/24)):** Bổ sung bảng `scheduled_messages` trong SQLite, bộ điều phối nền kiểm tra mỗi 2 giây trong worker, nút `🕒` cạnh ô nhập tin nhắn và hộp thoại quản lý tin nhắn hẹn giờ (`+15m`, `+1h`, `18:00 hôm nay`, `08:00 ngày mai` hoặc `YYYY-MM-DD HH:MM`).
- **REST API, MCP Server & Auto-Reply ([#35](https://github.com/ctdoteam1110/ctdozlite/issues/35)):**
  - Máy chủ MCP chuẩn JSON-RPC 2.0 qua `--mcp` (stdio) và `POST /api/v1/mcp` (`list_threads`, `get_messages`, `search_messages`, `send_message`, `schedule_message`, `list_scheduled`, `cancel_scheduled`, `list_autoreply_rules`).
  - Máy chủ HTTP REST API cục bộ (`127.0.0.1`) qua `--api-port <PORT>` hoặc `CTDOZLITE_API_PORT`.
  - Bộ quy tắc tự động trả lời (`autoreply_rules.json`) quản lý trực tiếp trong **Cài đặt → Tiện ích**.
- **Nhập (Migrate) lịch sử tin nhắn từ thư mục/máy khác ([#9](https://github.com/ctdoteam1110/ctdozlite/issues/9)):** Hỗ trợ gộp dữ liệu lịch sử từ file `.db`/`.sqlite`, `.json`/`.jsonl` hoặc toàn bộ thư mục vào `zalo_history.db` một cách idempotent.
- **Tùy biến Theme & Sticker Pack bằng JSON ([#7](https://github.com/ctdoteam1110/ctdozlite/issues/7)):** Hỗ trợ xuất/nạp bảng màu `theme.json` và bộ nhãn dán `custom_stickers.json` ngay trong **Cài đặt → Giao diện**.
- **Menu chuột phải quản lý hội thoại ([#5](https://github.com/ctdoteam1110/ctdozlite/issues/5), [#24](https://github.com/ctdoteam1110/ctdozlite/issues/24)):** Hỗ trợ Ghim/Bỏ ghim, Tắt/Bật thông báo, Ẩn/Hiện hội thoại, Hẹn giờ gửi tin nhắn và Xoá lịch sử cuộc trò chuyện.
- **Đóng gói cục bộ ([#15](https://github.com/ctdoteam1110/ctdozlite/issues/15)), Phân loại Release Notes ([#14](https://github.com/ctdoteam1110/ctdozlite/issues/14)) & Tối ưu CI ([#17](https://github.com/ctdoteam1110/ctdozlite/issues/17), [#13](https://github.com/ctdoteam1110/ctdozlite/issues/13), [#12](https://github.com/ctdoteam1110/ctdozlite/issues/12), [#10](https://github.com/ctdoteam1110/ctdozlite/issues/10)):** Thêm `packaging/package-local.sh`, `packaging/package-local.ps1`, `.github/release.yml`, manifest `latest.json` kèm SHA-256 và bộ test giao thức giải mã (`#19`, `#16`).

## [0.0.3] - 2026-04-19

### Added
- Đồng bộ lịch sử phân trang có lưu trạng thái (`src/history_sync.rs`) và giải mã gói sao lưu lịch sử Zalo PC (`src/history_backup.rs`).
- Trình tự cập nhật an toàn có kiểm tra mã băm SHA-256 và chữ ký tệp thực thi (`src/updater.rs`).
- Hỗ trợ tùy chọn `--data-dir` và biến môi trường `CTDOZLITE_DATA_DIR` (`src/paths.rs`).
