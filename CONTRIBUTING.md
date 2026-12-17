# Đóng góp cho Zalux (`zalux-r`)

Cảm ơn bạn đã quan tâm và muốn cải thiện Zalux. Mọi báo lỗi, góp ý trải nghiệm và Pull Request giúp ứng dụng nhanh, gọn và ổn định hơn đều rất được hoan nghênh.

## Quy trình nhanh trước khi gửi PR

1. **Đọc định hướng & thảo luận trước với tính năng lớn:** Kiểm tra [ROADMAP.md](ROADMAP.md) và [docs/DESIGN_PHILOSOPHY.md](docs/DESIGN_PHILOSOPHY.md). Nếu bạn định triển khai tính năng mới hoặc thay đổi giao diện đáng kể, hãy bình luận/mở Issue để chốt thiết kế trước khi viết mã (tránh trùng lặp PR hoặc lệch hướng UI).
2. **Mỗi PR một mục tiêu độc lập (Atomic PR):** Fork repo và tạo nhánh riêng từ nhánh chính cho **một** vấn đề hoặc tính năng rõ ràng; không gộp nhiều thay đổi không liên quan vào chung một PR.
3. Đảm bảo toàn bộ cổng kiểm tra chạy xanh trên máy của bạn:

```bash
cargo check
cargo test
cargo test -p zalo-app
cargo clippy --bin zalux-r -- -D clippy::correctness -D clippy::let_underscore_future
```

4. Mô tả ngắn gọn vấn đề, cách sửa và kết quả đã kiểm thử trong phần mô tả PR (nếu sửa giao diện, hãy đính kèm ảnh chụp trước/sau ở cả chế độ Tối và Sáng).

## Nguyên tắc kỹ thuật chung

- **Thuần Rust + GPUI:** không đưa Electron, WebView, GTK hay WebKitGTK quay lại dự án.
- **Giữ mượt giao diện:** mọi thao tác SQLite, mạng, đọc/ghi tệp lớn, giải mã media hoặc tải cập nhật phải chạy nền trên Tokio (`crate::app::spawn_bg`), không chặn luồng UI chính.
- **Sẵn sàng đa nền tảng:** các phụ thuộc hoặc syscall riêng của Linux/Windows/macOS phải được tách rõ bằng `#[cfg(target_os = "...")]` và `[target.'cfg(...)'.dependencies]` trong `Cargo.toml`.
- **Nhất quán giao diện & UX:** Tuân thủ [docs/DESIGN_PHILOSOPHY.md](docs/DESIGN_PHILOSOPHY.md) — giữ thanh Rail gọn, bố cục Settings không "FOMO" kéo dài, dùng đúng control chuẩn (ví dụ thanh trượt kéo thả dùng chung thay cho nút `+ / −` thô), không gây giật bố cục.
- **An toàn dữ liệu:** không lưu secret/cookie dạng rõ trên đĩa; giữ nguyên kiểm tra HTTPS + SHA-256/Ed25519 của trình cập nhật.

## Quy chuẩn về Quyền riêng tư, Giới hạn nền tảng & Phạm vi không tiếp nhận

Zalux được xây dựng cho nhu cầu nhắn tin và làm việc hằng ngày của người dùng máy tính, chỉ tập trung tối ưu trải nghiệm và quản lý **dữ liệu hợp lệ của chính tài khoản đang đăng nhập**. Dự án tôn trọng tuyệt đối thiết lập quyền riêng tư của người dùng khác và các giới hạn an toàn từ phía nền tảng.

Các yêu cầu tính năng (Issue) hoặc Pull Request thuộc những nhóm sau sẽ **không được tiếp nhận** và sẽ bị đóng với nhãn `wontfix`:

1. **Vượt quyền riêng tư của người dùng khác:**
   - Tìm kiếm, dò quét hoặc khai thác tài khoản đã tắt/ẩn khả năng tìm kiếm qua số điện thoại hay thông tin cá nhân.
   - Nhắn tin, gọi điện hoặc gửi lời mời kết bạn vượt qua thiết lập chặn mà người nhận đã bật (chặn tin nhắn từ người lạ, chặn kết bạn, chặn người dùng).
   - Thu thập, trích xuất hoặc xem thông tin hồ sơ, nhật ký, thành viên nhóm vượt quá phạm vi mà người dùng khác và nền tảng cho phép.
2. **Vượt giới hạn nền tảng & Lạm dụng (Anti-Abuse):**
   - Vượt qua cơ chế kiểm soát, xác thực, rate-limit hoặc giới hạn an toàn tài khoản của máy chủ Zalo.
   - Gửi tin rác (spam), gửi tin nhắn hàng loạt (broadcast/seeding), kéo thành viên nhóm tự động, hoặc tự động hoá nuôi tài khoản hàng loạt.

## Giấy phép & Nhãn hiệu

Bằng việc gửi đóng góp, bạn đồng ý mã đóng góp của mình được phát hành theo giấy phép **GPL-3.0-only** ([LICENSE](LICENSE)) và tôn trọng chính sách nhãn hiệu tại [TRADEMARK.md](TRADEMARK.md).
