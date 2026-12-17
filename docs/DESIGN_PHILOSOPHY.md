# Triết lý Thiết kế UI/UX & Nguyên tắc Đóng góp Giao diện

Tài liệu này mô tả triết lý giao diện và các chuẩn mực tương tác của **Zalux (`zalux-r`)**. Mọi lập trình viên và AI coding agent khi thiết kế hoặc chỉnh sửa `src/ui/` cần tuân thủ các nguyên tắc này để ứng dụng giữ được sự tinh gọn, nhất quán và mượt mà trên cả **Linux · Windows · macOS**.

---

## 1. Tối giản có kỷ luật (Minimal, Intentional Chrome)

- **Thanh điều hướng trái (Rail) phân tầng rõ & tối giản:**
  - **Cụm trên** dành cho các không gian làm việc / tab điều hướng cốt lõi (`Tin nhắn`, `Danh bạ`, `Thông báo`, `Thùng rác`).
  - **Cụm dưới** (tách bởi khoảng trống phía trên `Thiết lập`) chỉ đặt các lối tắt nền tảng thiết yếu quen thuộc (như *Tài liệu của tôi / Cloud* ngay trên icon `Thiết lập`, tương đồng Zalo gốc), phải dùng kiểu phẳng (không khung border) và cùng cỡ với 4 nút điều hướng phía trên (`42×42`, bo `13px`, icon ~`20px`); chỉ nút `Thiết lập` ở đáy giữ kiểu đóng khung làm điểm neo hệ thống, tránh cụm đáy nặng và lệch. Tại mọi thời điểm chỉ một nút điều hướng sáng (mở Cloud thì nút Tin nhắn tắt). Không gắn các lối tắt hội thoại cá nhân tuỳ tiện hay tiện ích rời rạc lên Rail.
- **Đặt thao tác đúng ngữ cảnh:** Ưu tiên menu chuột phải, thanh thao tác nổi khi hover, ô tìm kiếm nhanh hoặc menu Avatar thay vì nhân đôi cùng một nút ở nhiều vị trí.
- **Không phô bày rườm rà:** Ví dụ với tính năng đa cửa sổ/đa hồ sơ, giữ một biểu tượng System Tray gọn gàng như bình thường với menu chọn tài khoản, không nhân bản nhiều icon hay vẽ thêm nhãn màu thừa lên cửa sổ.

---

## 2. Bố cục Settings gọn — Chống "FOMO" & Đúng thứ bậc ưu tiên

Khi Zalux mở rộng nhiều mảng tính năng mới, **không để Settings phình dài buộc người dùng phải kéo cuộn xuống liên tục**:

- **Đặt đúng thứ bậc ưu tiên:** Các thiết lập cốt lõi, dùng thường xuyên (Ngôn ngữ, Giao diện…) đứng ở vị trí tự nhiên phía trên. Những thiết lập cấu hình một lần hoặc ít chạm (như *Thu phóng giao diện*, *mô hình OCR*, *cấu hình AI Agent*) **không được chèn lên đầu** tab `Chung`.
- **Giữ nhãn tab ngắn gọn, đồng nhất:** Các tab Settings dùng tên ngắn gọn, đều nhau (không nhồi thêm chữ phụ kiểu `Riêng tư · PIN` làm mất cân đối và phá nhịp thị giác).
- **Phân tầng mở rộng (Progressive Disclosure):** Không trải phẳng mọi công tắc và tuỳ chọn mới vào mặt chính của tab `Chung`. Các cấu hình chuyên sâu (Kho Theme/Hình nền, Chụp màn hình & OCR, Quyền AI Agent, Quản lý khách hàng) nên tổ chức thành **nhánh con (sub-view)** hoặc thẻ gập gọn.

---

## 3. Chọn đúng Control cho đúng loại dữ liệu

Mọi tuỳ chỉnh cần dùng đúng thành phần tương tác chuẩn của Zalux, tránh tự chế control thô:

| Loại dữ liệu / Thiết lập | Control chuẩn | Tránh dùng |
|---|---|---|
| Bật / tắt nhị phân | `studio_switch` | Nút bấm văn bản rời |
| 2–3 lựa chọn rời rạc ngắn gọn (Sáng/Tối/Hệ thống, Việt/Anh) | `seg_btn` (nhóm phân đoạn) | Dropdown cho chỉ 2 lựa chọn |
| Giá trị `%`, tỷ lệ hoặc thông số có nhiều nấc (Thu phóng 80–160%, Độ đậm / Độ sáng / Làm mờ nền, thông số layer Theme…) | **Component Stepped Slider kéo thả có nấc dùng chung** (hít theo mốc, hiển thị giá trị gọn, hỗ trợ đặt lại tinh tế) | Cặp nút `+ / −` thô hoặc nhét 4–5 nút `seg_btn` chật chội |
| Danh sách nhiều lựa chọn (Phông chữ, thiết bị âm thanh/camera…) | Dropdown popup nổi gọn (không đẩy layout) | Danh sách radio chiếm nhiều dòng |

---

## 4. Hệ màu nhất quán & Độ dễ đọc trên hết

- **Một nguồn màu duy nhất (`Palette` + màu chủ đạo `Primary`):** Mọi màn hình, hộp thoại và thẻ mới phải sử dụng token từ `src/ui/theme.rs` hoạt động hài hoà ở cả **Tối (Obsidian Dark)** lẫn **Sáng (Clean Light)** — không tự đưa hệ màu hay phong cách ngoài lệch tông.
- **Bảo vệ độ tương phản trên nền ảnh / Theme nhiều layer:** Bất kỳ nội dung nào hiển thị trên ảnh nền hoặc lớp trang trí (dải phân cách ngày, thông báo hệ thống giữa dòng, tin nhắn thu hồi, thanh soạn tin nổi) đều phải có lớp nền/scrim phù hợp để chữ luôn dễ đọc trong mọi điều kiện sáng/tối.

---

## 5. Thủ công tinh tế & Không giật bố cục (Zero Layout Shift)

- Các thành phần trọng tâm như màn khoá ứng dụng (**Centered Glass Card**), tay nắm giọt nước **Slime** trên cạnh Sidebar, hay hàng sửa tên inline đều tuân thủ nguyên tắc **ổn định kích thước**: trạng thái lỗi, đang tải, hay quá trình gõ phím không làm nhảy khung hay xô lệch bố cục.
- Với màn khoá ứng dụng (**App Lock**): duy trì bố cục ổn định, rõ ràng và không lưu lộ độ dài mã khoá dạng rõ trên đĩa.

---

## 6. Chuyển động có mục đích (Purposeful Motion · 120Hz)

- Hiệu ứng ngắn gọn (thường `≤ 340ms`, đường cong mượt như `ease_out_quint` / `ease_out_back`), phục vụ trực tiếp cho phản hồi thao tác (hover, mở thẻ, rung nhẹ khi nhập sai PIN, đàn hồi khi thả tay).
- **Luôn tôn trọng `reduce_motion`** và không gắn animation lặp vô hạn gây xao nhãng trên các phần tử điều hướng tĩnh.
- Mọi hiệu ứng động của Theme nhiều layer phải nằm trong ngân sách GPU texture atlas và tự tạm dừng khi cửa sổ ẩn/thu nhỏ.

---

## 7. Kỷ luật kỹ thuật & Pull Request cho Giao diện

- **Không chặn luồng UI chính:** Mọi thao tác đọc/ghi SQLite, giải mã/làm mờ ảnh, tải mạng, OCR phải chạy nền qua `crate::app::spawn_bg`, có kiểm tra `session_gen` / `owner_uid` trước khi ghi lại vào `AppStore`.
- **Không mutate store gây vòng lặp bên trong `Render::render`:** Kích hoạt tải dữ liệu nền tại điểm phát sinh sự kiện (đổi tài khoản, chọn hội thoại, bấm nút) thay vì gọi `store.update` + `spawn` trong hàm vẽ.
- **Tối ưu 120Hz:** Tránh quét tuyến tính `O(N)` (như duyệt toàn bộ `threads`/`friends`) cho từng bong bóng tin nhắn trong mỗi khung hình; dùng index/map `O(1)` (`Arc<HashMap>`).
- **Tránh bẫy bảo trì toàn cục:** Khi thay đổi cơ chế layout/tỷ lệ hiển thị, cân nhắc tác động tới các file UI mới trong tương lai và đồng bộ đầy đủ với `gpui_component` (như `rem_size` / `Theme`).
- **PR đụng UI bắt buộc:** 1 PR = 1 vấn đề độc lập; đính kèm ảnh chụp **trước/sau** ở cả chế độ **Tối** và **Sáng** (và trạng thái hẹp/rộng nếu liên quan bố cục).
