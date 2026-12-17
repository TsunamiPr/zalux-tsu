# Zalux (`zalux-r`)

> **Ứng dụng nhắn tin & gọi điện máy tính viết thuần Rust trên GPUI.**  
> Không Electron · Không WebView · Một tệp thực thi gọn nhẹ cho **Windows · macOS · Linux**.

[**Trang giới thiệu**](https://todo-laterx.github.io/zalux-r/) · [**Tải về bản mới nhất**](https://github.com/todo-laterx/zalux-r/releases/latest) · [**Ghi chú phát hành**](https://github.com/todo-laterx/zalux-r/releases) · [**Lộ trình (Roadmap)**](ROADMAP.md) · [**Triết lý UI/UX**](docs/DESIGN_PHILOSOPHY.md)

Zalux được xây dựng từ gốc bằng **Rust** và **GPUI** (engine dựng giao diện GPU của Zed), biên dịch thẳng xuống API đồ họa gốc của từng hệ điều hành (**DirectX** trên Windows, **Metal** trên macOS, **Vulkan** trên Linux) để giữ giao diện mượt mà, đầy đủ tính năng làm việc hằng ngày mà không gánh thêm lớp trình duyệt nhúng cồng kềnh.

---

## Điểm nổi bật

- **Nhẹ gánh tài nguyên, giao diện tinh gọn 120Hz:** Khoảng **~270 MB RAM** ngay cả với kho lịch sử & media lớn (nhẹ hơn ~6× so với mức 1.5–1.8 GB ở app Electron), hỗ trợ theme **Sáng**, **Tối**, **Theo hệ thống**, **đổi màu chủ đạo (Primary)** toàn ứng dụng, tay nắm thu gọn Sidebar dạng **giọt nước Slime hữu cơ** kèm bong bóng xem nhanh tin chưa đọc.
- **Nghe gọi đầy đủ 1:1 & họp nhóm:** Engine gọi thoại/video viết thuần Rust (Opus, H.264, SRTP/Zavi SFU) hỗ trợ gọi 1:1, họp nhóm, **chia sẻ màn hình**, âm thanh trực tiếp qua hệ thống (PipeWire / WASAPI / CoreAudio) và khung trả lời nhanh ngay khi từ chối cuộc gọi.
- **Nhắn tin & làm việc trọn vẹn:**
  - Định dạng văn bản phong phú (`Aa` / ZStyle, hỗ trợ **danh sách bullet / đánh số đa cấp** `Tab` / `Shift+Tab`, dán HTML/Markdown giữ định dạng, tách tự động tin nhắn dài vượt giới hạn giao thức).
  - Hiển thị **emoji sprite Zalo inline** ngay khi soạn tin, **badge `@` xanh** khi được nhắc tên ở hội thoại chưa đọc, **bình chọn nhóm (Poll)** có nhân bản nhanh, nhắc hẹn, thẻ OA/ZNS v2 & VietQR.
  - Gom cụm ảnh/video + **Lightbox** toàn màn hình (thu phóng, xoay, dải thumbnail), **lưu từng ảnh riêng hoặc tải cả cụm vào một thư mục** kèm mở nhanh thư mục và nút tải lại khi video lỗi.
- **Bảo mật, khoá ứng dụng & quyền riêng tư tại chỗ:**
  - **Khoá ứng dụng (App Lock)** giao diện *Centered Glass Card* dùng mã PIN 6 số (Argon2id) kết hợp **xác thực hệ điều hành** (Touch ID / Windows Hello / PolicyKit), tự khoá khi nhàn rỗi (`Ctrl+L` / `Cmd+L`) và ẩn nội dung thông báo khi đang khoá.
  - Chặn gửi trạng thái *Đang soạn tin*, *Đã nhận*, *Đã xem*; lưu lại **tin nhắn đã thu hồi** và thùng rác ngay trên thanh điều hướng.
  - Ẩn hội thoại bảo vệ bằng **mã PIN 4 số (Argon2id)**, mở khoá trực tiếp từ ô tìm kiếm.
  - Mã hoá cục bộ bằng **SQLCipher AES-256** kết hợp khoá chủ lưu trong **OS Keyring** (Secret Service / Windows Credential Manager / Apple Keychain), tìm kiếm ngoại tuyến **FTS5 tiếng Việt không dấu < 50 ms**.
- **Bộ tiện ích thực tế & tự cập nhật:**
  - **Quản lý dữ liệu & dung lượng:** Phân tách rõ tệp hội thoại, cache ảnh xem trước và cơ sở dữ liệu tin nhắn; dọn sạch bộ đệm không mất lịch sử.
  - **Quản lý bạn bè & tương tác:** Lọc bạn bè 0 tin nhắn / ít tương tác / theo nhãn để dọn gọn danh bạ.
  - **Đồng bộ lịch sử từ điện thoại:** Quy trình 3 bước rõ ràng, đồng bộ hàng trăm hội thoại trong một phiên.
  - **Tự động cập nhật:** Kiểm tra bản mới từ GitHub Releases ngay trong mục *Hệ thống*, xác thực **SHA-256 + Ed25519** trước khi cài.

> Xem các tính năng đang và sắp phát triển (Chụp màn hình & chỉnh sửa tại chỗ, OCR đa nền tảng, AI Agent Bridge chủ động, Kho Theme nhiều layer, Mini-CRM/Tracking, Đa hồ sơ cô lập…) tại [**ROADMAP.md**](ROADMAP.md).

---

## Tải về đa nền tảng

Tải trực tiếp tại trang [**GitHub Releases**](https://github.com/todo-laterx/zalux-r/releases/latest) hoặc trên [**trang chủ Zalux**](https://todo-laterx.github.io/zalux-r/#download):

| Hệ điều hành | Đồ họa GPU | Gói cài đặt | Tự động cập nhật |
|---|---|---|---|
| **Windows** (10 1903+ / 11 x64) | DirectX GPUI | `Zalux-Setup-x64.exe` (Cài đặt) · `zalux-r-windows-x64.zip` (Portable) | Hỗ trợ trực tiếp |
| **macOS** (Apple Silicon & Intel) | Metal GPUI | `Zalux-macos-arm64.dmg` · `Zalux-macos-x64.dmg` · `.app.tar.gz` | Hỗ trợ trực tiếp |
| **Linux** (x86_64 · Wayland & X11) | Vulkan GPUI | `Zalux-*-x86_64.AppImage` · `.deb` (Ubuntu/Debian) · `.rpm` (Fedora) | Hỗ trợ trực tiếp trên `.AppImage` |

> **Linux gặp màn hình đen?** Thoát hẳn Zalux từ khay hệ thống rồi thử `zalux-r --lavapipe` (với AppImage, thêm `--lavapipe` sau tên tệp). Chế độ này cần Mesa Lavapipe và có thể dùng nhiều CPU hơn. Mở lại như bình thường để dùng GPU. Nếu đã đặt `VK_DRIVER_FILES` hoặc `VK_ICD_FILENAMES`, Zalux giữ cấu hình đó.

> **Lưu ý Windows:** Zalux yêu cầu tối thiểu **Windows 10 phiên bản 1903 (build 18362)** trở lên (hoặc Windows 11 x64) do GPUI sử dụng API DPI `GetSystemMetricsForDpi` (từ Windows 10 1607) và thư viện ICU tích hợp sẵn của hệ điều hành (từ 1903). Các bản đời cũ hơn như Windows 10 LTSC 2015 (1507) hiện chưa được hỗ trợ.

---

## Cấu trúc dự án

```text
src/                       Giao diện GPUI, AppStore, tích hợp hệ thống & auto-updater
  src/main.rs              Khởi chạy GPUI + Tokio, quản lý cửa sổ chính & cửa sổ gọi
  src/app/                 AppStore, event pump realtime, actions (chat/social/media/call/updater)
  src/ui/                  Thành phần giao diện thuần GPUI (rail, sidebar, chat, composer, settings…)
  src/system/              System tray, dock badge, thông báo, âm thanh, window_state, updater
crates/
  crates/zalo-core/        Giao thức lõi: login QR, mã hóa, HTTP envelope, WS, sync-v2, call
  crates/zalo-app/         AppCore, SQLCipher + FTS5, realtime, sync, call 1:1 & nhóm, media
  crates/zalo-media/       Codec & thiết bị âm thanh/hình ảnh (Opus, H.264, PipeWire/cpal)
scripts/                   Đóng gói Linux (.AppImage/.deb/.rpm) & sinh latest.json có ký Ed25519
docs/                      Triết lý UI/UX (DESIGN_PHILOSOPHY.md), đóng gói (PACKAGING.md) & trang giới thiệu (site/)
ROADMAP.md                 Lộ trình các tính năng dự kiến & hướng kiến trúc chung
```

Tất cả crate nằm trọn trong workspace này, không phụ thuộc kho mã ngoài.

---

## Tự biên dịch & kiểm thử

```bash
# Chạy chế độ phát triển
cargo run

# Kiểm tra biên dịch, clippy và toàn bộ unit test
cargo check
cargo test
cargo test -p zalo-app
cargo clippy --bin zalux-r -- -D clippy::correctness -D clippy::let_underscore_future
```

Xem chi tiết thư viện hệ thống và cách đóng gói từng nền tảng tại [docs/PACKAGING.md](docs/PACKAGING.md).

---

## Phát hành & Tự cập nhật (Auto-Update)

Khi push tag `v*` (ví dụ `v1.0.0`), workflow [.github/workflows/release.yml](.github/workflows/release.yml) tự động biên dịch cho Linux, Windows và macOS, sinh `latest.json` + `SHA256SUMS.txt` qua [scripts/generate-latest-json.py](scripts/generate-latest-json.py) và xuất bản GitHub Release.

Để bật xác thực chữ ký số **Ed25519**, cấu hình 2 GitHub Secrets trong repo:
- `UPDATER_SIGNING_KEY`: khóa bí mật Ed25519 (seed 32 byte Base64 hoặc PEM) dùng để ký mã SHA-256 trong `latest.json`.
- `UPDATER_PUBLIC_KEY`: khóa công khai Ed25519 (32 byte Base64) được nhúng vào binary qua biến môi trường biên dịch `ZALUX_UPDATER_PUBKEY`.

---

## Giấy phép, Nhãn hiệu & Đóng góp

- **Mã nguồn mở:** Phát hành theo giấy phép **GNU GPL v3.0 (`GPL-3.0-only`)** — xem [LICENSE](LICENSE). Bạn có thể tự do xem mã nguồn, tự biên dịch, kiểm chứng bảo mật và đóng góp; mọi bản phân phối lại có sửa đổi đều phải giữ mở mã nguồn theo cùng giấy phép.
- **Nhãn hiệu:** Tên gọi **"Zalux"** và biểu trưng chính thức được bảo vệ theo [TRADEMARK.md](TRADEMARK.md). Các bản fork công khai có thay đổi hành vi cần đổi tên và icon riêng để tránh gây nhầm lẫn.
- **Đóng góp, Lộ trình & Bảo mật:** Xem [ROADMAP.md](ROADMAP.md), [docs/DESIGN_PHILOSOPHY.md](docs/DESIGN_PHILOSOPHY.md), [CONTRIBUTING.md](CONTRIBUTING.md) và [SECURITY.md](SECURITY.md).
- **Quy chuẩn quyền riêng tư & giới hạn nền tảng:** Zalux chỉ hỗ trợ quản lý dữ liệu hợp lệ của chính tài khoản đang đăng nhập. Dự án **không tiếp nhận** mọi yêu cầu vượt quyền riêng tư của người dùng khác (tìm tài khoản đã ẩn thông tin, nhắn tin/kết bạn vượt thiết lập chặn) hoặc vượt giới hạn máy chủ, spam và tự động hóa nuôi tài khoản.

## Miễn trừ trách nhiệm & Lưu ý pháp lý

- **Tính chất dự án:** Zalux là dự án nghiên cứu kỹ thuật mã nguồn mở độc lập, phi lợi nhuận, **không thuộc, không được tài trợ hay liên kết** dưới bất kỳ hình thức nào với Công ty Cổ phần VNG hoặc Zalo. Tên gọi **"Zalo"** là nhãn hiệu đã đăng ký của Công ty Cổ phần VNG và chỉ được nhắc tới nhằm mô tả khả năng tương thích.
- **Rủi ro tài khoản:** Việc sử dụng ứng dụng khách (client) từ bên thứ ba không nằm trong danh sách phần mềm được Zalo phê duyệt chính thức. Dù ứng dụng phục vụ nhắn tin cá nhân thông thường, không can thiệp hạ tầng máy chủ và không hỗ trợ spam hay tự động hóa, việc đăng nhập vẫn tiềm ẩn nguy cơ bị hệ thống tự động của nền tảng hạn chế hoặc khóa tài khoản. **Người dùng tự chịu hoàn toàn trách nhiệm về mọi rủi ro đối với tài khoản của mình.**
- **Bảo mật dữ liệu:** Ứng dụng hoạt động hoàn toàn cục bộ (*local-first*), mã hóa dữ liệu ngay trên máy người dùng; không thu thập, không lưu trữ và không truyền tải thông tin đăng nhập hay nội dung tin nhắn về bất kỳ máy chủ trung gian nào (ngoài kết nối trực tiếp tới máy chủ Zalo, ứng dụng chỉ truy vấn GitHub Releases công khai khi kiểm tra bản cập nhật).
- **Cung cấp nguyên trạng (AS-IS):** Theo Điều 15 và 16 của giấy phép **GNU GPL v3.0**, phần mềm được cung cấp nguyên trạng không kèm bất kỳ cam kết hay bảo đảm nào; tác giả và cộng đồng đóng góp không chịu trách nhiệm pháp lý đối với mọi thiệt hại trực tiếp hoặc gián tiếp phát sinh từ việc sử dụng phần mềm.
