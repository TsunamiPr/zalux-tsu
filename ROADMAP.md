# Lộ trình phát triển Zalux (`ROADMAP.md`)

Tài liệu này tổng hợp các định hướng tính năng lớn dự kiến triển khai trên **Zalux (`zalux-r`)**, giúp cộng đồng người dùng theo dõi tiến độ và giúp cộng tác viên (contributors & AI agents) thống nhất kiến trúc, trải nghiệm trước khi bắt tay viết mã.

> **Đọc kèm trước khi gửi PR giao diện hoặc tính năng mới:**
> - [docs/DESIGN_PHILOSOPHY.md](docs/DESIGN_PHILOSOPHY.md) — Triết lý UI/UX, chuẩn chọn control và bố cục Settings.
> - [CONTRIBUTING.md](CONTRIBUTING.md) — Quy trình kiểm thử, tiêu chuẩn PR độc lập và ranh giới quyền riêng tư / chống lạm dụng.

---

## Nguyên tắc phối hợp theo Roadmap

1. **Thảo luận trước khi code (Discuss-First):** Với tính năng thuộc Roadmap hoặc có thay đổi UI/kiến trúc đáng kể, vui lòng trao đổi trong Issue liên quan để chốt hướng trước khi mở PR, tránh trùng lặp công sức giữa nhiều người.
2. **Mỗi PR giải quyết một mục tiêu độc lập (Atomic PR):** Không gộp nhiều tính năng không liên quan vào chung một PR.
3. **Đa nền tảng ngay từ thiết kế:** Mọi tính năng mới mặc định xây dựng qua lớp façade dùng chung cho **Linux · Windows · macOS**, không khoá cứng vào một hệ điều hành duy nhất.
4. **Local-first & Tôn trọng giới hạn nền tảng:** Dữ liệu cá nhân được lưu và mã hoá cục bộ trên máy người dùng; mọi tính năng phải tuân thủ tuyệt đối ranh giới quyền riêng tư và chống lạm dụng tại [CONTRIBUTING.md](CONTRIBUTING.md).

---

## Nền tảng UI dùng chung (Ưu tiên trước)

### 0. Bộ Control kéo thả dùng chung & Tái cấu trúc bố cục Settings

Trước khi mở rộng các mảng tính năng mới, Zalux chuẩn hoá hai nền tảng giao diện dùng chung:

- **Component thanh trượt kéo thả có nấc (Stepped Slider):** Thành phần thuần GPUI dùng chung cho mọi thiết lập dạng phần trăm (`%`) hoặc nhiều nấc liên tục (kéo thả mượt 120Hz, click nhảy mốc, hít theo nấc, hiển thị giá trị gọn và hỗ trợ đặt lại về mặc định) — thay thế các dãy nút `+ / −` thô hoặc nhiều nút phân đoạn chật chội. Áp dụng thống nhất cho *Thu phóng giao diện*, *Thông số hình nền / layer Theme*, *Âm lượng / Hiệu ứng*…
- **Tái cấu trúc bố cục Settings gọn — Chống "FOMO" & tránh cuộn dài:**
  - Giữ các màn hình Settings gọn trong tầm mắt theo đúng thứ bậc ưu tiên; không nhồi thêm dòng vào đầu tab `Chung` hay gắn nhãn phụ vào tiêu đề tab mỗi khi có tính năng mới.
  - Áp dụng phân tầng mở rộng (*Progressive Disclosure*): các nhóm cấu hình chuyên sâu hoặc thiết lập một lần (*Thu phóng & Hiển thị nâng cao*, *Kho Theme & Hình nền*, *Chụp màn hình & OCR*, *AI Agent Bridge*, *Quản lý khách hàng*) đi vào trang con (*sub-view*) hoặc nhánh chuyên biệt.

---

## Các trụ cột tính năng dự kiến

### 1. Chụp màn hình tích hợp & Chỉnh sửa nhanh tại chỗ
- **Liên quan:** [#17](https://github.com/todo-laterx/zalux-r/issues/17)
- **Mục tiêu:** Chụp nhanh vùng chọn, cửa sổ hoặc toàn màn hình trực tiếp từ Zalux (phím tắt toàn cục & nút nhanh trên thanh soạn tin), hỗ trợ đa nền tảng (Wayland Portal / X11, Windows Graphics Capture, macOS ScreenCaptureKit).
- **Chỉnh sửa tức thì ngay tại chỗ:** Vẽ mũi tên, khung nhấn mạnh, bút đánh dấu, làm mờ/che thông tin nhạy cảm, chèn ghi chú chữ ngắn ngay trên lớp chụp mà không cần mở công cụ ngoài.
- **Thao tác 1 chạm:** Gửi thẳng vào khung chat hiện tại, sao chép vào clipboard, lưu tệp, hoặc bấm **Quét chữ (OCR)** ngay trên ảnh vừa chụp.

---

### 2. OCR đa nền tảng hỗ trợ tốt tiếng Việt & Overlay chọn chữ trực tiếp
- **Liên quan:** [#17](https://github.com/todo-laterx/zalux-r/issues/17), PR [#102](https://github.com/todo-laterx/zalux-r/pull/102)
- **Kiến trúc chung 3 OS (100% cục bộ, không gửi ảnh lên cloud):**
  - Lớp façade thống nhất (`src/system/ocr.rs`) biên dịch trên mọi hệ điều hành, trả về cả nội dung văn bản lẫn **toạ độ từng dòng/vùng chữ (bounding boxes)**.
  - **macOS:** Apple Vision (`VNRecognizeTextRequest`, cấu hình `recognitionLanguages = ["vi-VN", "en-US"]`, bật `usesLanguageCorrection`, 0 MB tải thêm).
  - **Windows & Linux:** **PP-OCRv5 Mobile ONNX** (~15 MB, tải theo yêu cầu có xác thực `SHA-256`, chạy nền trên Tokio, không bắt người dùng cài Tesseract hay thư viện hệ thống ngoài).
- **Trải nghiệm thống nhất trên cả Lightbox xem ảnh lẫn ảnh chụp màn hình:** Bấm nút **Quét chữ** sẽ hiển thị toàn bộ phần chữ nhận diện được ngay trên ảnh, cho phép **sao chép toàn bộ** hoặc **bôi chọn từng đoạn** để copy.

---

### 3. Cầu nối AI Agent chủ động (Event-Driven MCP / Local Bridge)
- **Mục tiêu:** Khai thác dữ liệu cá nhân hợp lệ trên Zalux cho trợ lý AI (phục vụ nổi bật nhóm người dùng thường xuyên chăm sóc khách hàng, tổng hợp thông tin, theo dõi công việc) mà **không chỉ giới hạn ở gọi hàm (polling) thụ động**.
- **Mô hình Hybrid Local Bridge** (chỉ lắng nghe cục bộ `127.0.0.1` / Unix Socket / Named Pipe có xác thực token):
  - **Đẩy sự kiện chủ động (Push / Event Stream):** Thông báo theo thời gian thực khi có tin nhắn mới, phản hồi, tệp/ảnh mới (qua MCP notifications/subscriptions hoặc kênh Local WebSocket/Webhook) để AI Agent chủ động tiếp nhận và xử lý.
  - **Công cụ tương tác đầy đủ qua backend Zalux (MCP Tools):** Đọc lịch sử hội thoại, tìm kiếm FTS5, **xem và tải tệp / nhóm ảnh trực tiếp qua backend ứng dụng** (không lộ cookie/session cho Agent), gửi phản hồi, quản lý nhãn/ghi chú, thêm bạn theo quyền được cấp.
- **Kiểm soát dữ liệu & quyền chi tiết trong Settings (Mặc định TẮT — 100% Opt-in):**
  - **Phạm vi dữ liệu (Scope ACL):** Người dùng chủ động chọn cho phép Agent tiếp cận *Tất cả*, *Nhóm người dùng cụ thể*, *Hội thoại riêng (whitelist/nhãn)*, hoặc *Người lạ chưa quen biết*; **mặc định luôn chặn** hội thoại ẩn (PIN) và nội dung nhạy cảm.
  - **Phân tầng hành động:** *Chỉ đọc (Read-only)* → *Soạn nháp chờ người dùng duyệt* → *Cho phép phản hồi/tương tác chủ động* (kèm giới hạn tần suất cứng).
- **Ranh giới bắt buộc:** Chỉ phục vụ trợ lý cá nhân và chăm sóc khách hàng hợp lệ trên chính tài khoản đăng nhập; **tuyệt đối không** hỗ trợ gửi tin hàng loạt (broadcast), spam người lạ hay vượt thiết lập chặn của người khác.

---

### 4. Hệ thống Kho Theme nhiều Layer (Agent-Ready Theme System)
- **Liên quan:** [#81](https://github.com/todo-laterx/zalux-r/issues/81), PR [#106](https://github.com/todo-laterx/zalux-r/pull/106)
- **Kiến trúc đa lớp (Layered Theme):** Thay vì chỉ đổi bảng màu đơn giản hay lưu ảnh nền rời rạc, mỗi theme được định nghĩa rõ theo từng lớp hiển thị:
  - `background` (nền chung & nền riêng từng chat, kèm scrim bảo vệ độ tương phản chữ), `sidebar`, `rail`, `chatbox / composer`, `bubbles` (bong bóng tin nhắn), `avatar` (khung/viền trang trí), `sticker / decor`, và **hiệu ứng động theo ngữ cảnh** (kích hoạt tinh tế theo hover chuột, từ khóa nội dung chat hoặc chủ đề mùa lễ — dự kiến mở màn với **Theme Giáng sinh / Xmas**).
- **Kỷ luật hiệu năng GPUI:** Toàn bộ hiệu ứng tuân thủ `reduce_motion`, giới hạn bộ nhớ GPU texture atlas, tự tạm dừng khi cửa sổ ẩn/thu nhỏ để giữ mức RAM gọn và độ mượt 120Hz.
- **Bộ chuẩn & Script kiểm duyệt cho cộng đồng và AI Agent:**
  - Bộ tài liệu đặc tả `docs/THEME_SPEC.md` mô tả chuẩn cấu trúc thư mục, kích thước và cách ghép hình cho từng layer — giúp người dùng chỉ cần cung cấp bộ hình ghép nối để AI Agent tự dựng hoàn chỉnh gói theme.
  - **Script kiểm tra theme tự động:** Xác thực schema, độ tương phản chữ/nền, dung lượng/kích thước ảnh, giới hạn tài nguyên và an toàn đường dẫn trước khi cài đặt hoặc đóng góp vào Kho Theme.

---

### 5. Quản lý khách hàng (Mini-CRM), Giao việc & Tracking hằng ngày
- **Mục tiêu:** Biến Zalux thành không gian làm việc gọn nhẹ cho cá nhân kinh doanh và chăm sóc khách hàng, giúp theo dõi sát sao để **không bỏ lỡ cơ hội**.
- **Tính năng dự kiến (lưu cục bộ mã hoá trong SQLCipher):**
  - **Hồ sơ khách hàng & phân loại:** Gắn trạng thái chăm sóc (Mới / Đang trao đổi / Chờ phản hồi / Đã chốt), ghi chú riêng theo từng khách hoặc nhóm.
  - **Giao việc & nhắc hẹn từ tin nhắn:** Chuyển nhanh một tin nhắn bất kỳ thành đầu việc có hạn xử lý, người phụ trách và trạng thái hoàn thành.
  - **Bảng Tracking hằng ngày:** Tổng hợp việc đến hạn hôm nay và các hội thoại khách đang chờ phản hồi quá hạn; tích hợp tự nhiên với **Cầu nối AI Agent** (mục 3) để tự động tóm tắt và nhắc lịch chăm sóc.

---

### 6. Đa hồ sơ cô lập (Profile Sandbox — Cá nhân & Công việc)
- **Liên quan:** [#34](https://github.com/todo-laterx/zalux-r/issues/34)
- **Kiến trúc kỹ thuật (App-level Profile Sandbox đa nền tảng):**
  - Mỗi hồ sơ chạy dưới dạng một tiến trình độc lập (`zalux-r --profile <id>`) với thư mục dữ liệu cô lập hoàn toàn (`session`, `SQLCipher DB`, `settings`, `app-lock`, `imei`, `cache`), triệt tiêu 100% nguy cơ rò dữ liệu chéo giữa các tài khoản.
  - Khoá `single_instance` riêng theo từng hồ sơ và tách namespace khoá trong OS Keyring.
  - **Chia sẻ Mic & Camera không xung đột giữa các cửa sổ:** Chỉ mở thiết bị khi thực sự đang gọi hoặc kiểm tra thiết bị và giải phóng ngay khi kết thúc; có cơ chế điều phối khoá thiết bị cục bộ giữa các cửa sổ Zalux để báo bận hoặc chuyển đổi mượt thay vì xung đột/treo thiết bị (đặc biệt với V4L2/DirectShow độc quyền).
- **Trải nghiệm UI tự nhiên:**
  - Giữ **một icon System Tray gọn gàng như bình thường**; trong menu chuột phải của Tray (và menu Avatar) có mục **Tài khoản** để chuyển/hiện cửa sổ tương ứng và mục **Thêm tài khoản mới** để mở thêm cửa sổ độc lập, không vẽ thêm chi tiết rườm rà.
- **Ranh giới pháp lý & Anti-Abuse bắt buộc:**
  - **Giới hạn cứng tối đa 3 hồ sơ** phục vụ nhu cầu chính đáng (Cá nhân / Công việc).
  - **Không hỗ trợ** proxy riêng từng hồ sơ, giả mạo fingerprint thiết bị hay thao tác gửi tin/tự động hoá đồng loạt xuyên nhiều tài khoản; mỗi hồ sơ cô lập hoàn toàn quyền AI Agent Bridge (mặc định TẮT).

---

### 7. Sao lưu mã hoá chọn lọc & Đồng bộ Cloud bên thứ 3 (Zero-Knowledge)
- **Liên quan:** [#53](https://github.com/todo-laterx/zalux-r/issues/53), [#117](https://github.com/todo-laterx/zalux-r/issues/117)
- **Mục tiêu:** Chuyển toàn bộ lịch sử tin nhắn, ghi chú và tệp quan trọng sang máy khác hoặc đồng bộ giữa nhiều máy mà vẫn giữ trọn nguyên tắc **local-first / zero-knowledge** (Zalux không vận hành server lưu dữ liệu người dùng; kể cả bên thứ 3 cung cấp cloud cũng không đọc được nội dung).
- **Cơ chế mã hoá 2 lớp khi khôi phục trên máy mới (Đúng tài khoản + Đúng khoá khôi phục):**
  - Gói sao lưu được mã hoá streaming (**AES-256-GCM / XChaCha20-Poly1305**) bằng khoá dẫn xuất qua **Argon2id** từ **Mật khẩu sao lưu / Recovery Key** của người dùng, đồng thời gắn **`owner_uid` làm AAD (Authenticated Associated Data)** — tuyệt đối không dẫn xuất khoá chỉ từ `uid`, và **không bao giờ** sao lưu `session.json`, cookie hay mã khoá App Lock.
  - Khi khôi phục ở máy mới: người dùng đăng nhập QR vào **đúng tài khoản Zalo** trước → Zalux đối chiếu `owner_uid` khớp tuyệt đối (khác tài khoản sẽ từ chối ngay) → nhập Mật khẩu sao lưu / Recovery Key để giải mã nền trên Tokio, **hợp nhất thông minh (merge chống trùng `msg_id`)** không làm mất tin vừa phát sinh trên máy mới, rồi **tái mã hoá lại bằng OS Keyring riêng của máy mới**.
- **Lộ trình 2 giai đoạn:**
  1. **Giai đoạn 1 — Xuất/Nhập tệp sao lưu mã hoá chọn lọc (`.zalux-backup`):** Chụp nóng cơ sở dữ liệu nhất quán (`SQLite Online Backup` / `VACUUM INTO`); cho phép chọn lọc sao lưu chỉ tin nhắn + ghi chú/CRM hoặc kèm ảnh / video / tài liệu (lọc theo loại tệp hoặc loại trừ nhóm không cần thiết). Người dùng có thể trỏ thư mục đích vào Google Drive Desktop / OneDrive / iCloud / Syncthing để đồng bộ tức thì.
  2. **Giai đoạn 2 — Đồng bộ Cloud bên thứ 3 tích hợp (Incremental Sync):** Đồng bộ tăng dần theo phần thay đổi (*encrypted delta / chunked blobs*, không tải lại cả cơ sở dữ liệu) lên kho lưu trữ do chính người dùng sở hữu: **S3-compatible (Cloudflare R2, Backblaze B2, MinIO)**, **WebDAV (Nextcloud)**, **Google Drive (`appDataFolder`)** hoặc **OneDrive**.

---

## Hạng mục ổn định nền tảng song hành

- Ổn định chất lượng cuộc gọi thoại/video đa nền tảng ([#109](https://github.com/todo-laterx/zalux-r/issues/109)).
- Hoàn thiện trải nghiệm macOS (thông báo [#99](https://github.com/todo-laterx/zalux-r/issues/99), auto-update giữ 1 icon Dock [#78](https://github.com/todo-laterx/zalux-r/issues/78)) và Windows.
- Tăng cường bảo mật tại chỗ (sinh VietQR cục bộ bằng Rust, kiểm soát tải bản đồ ngoài).
