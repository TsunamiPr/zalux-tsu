//! Lưu trữ hình học cửa sổ và tuỳ chọn giao diện (`shell-settings.json`) trong thư mục dữ liệu ứng dụng
//! (chỉ gồm kích thước cửa sổ và cờ cấu hình, **không chứa khoá bí mật hay token**).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Hình học cửa sổ. Lưu **pixel vật lý** + scale factor lúc ghi để khôi phục
/// chính xác trên cùng màn hình; đổi DPI thì xấp xỉ chấp nhận được (giới hạn
/// có chủ đích, đã ghi chú ở báo cáo).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    /// `true` khi `x`/`y` là vị trí thật đã lưu (file cũ không có cờ này → `false`, kể cả khi x = y = 0).
    #[serde(default)]
    pub has_position: bool,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default)]
    pub scale: f64,
}

impl WindowState {
    /// Kích thước hợp lệ để restore.
    pub fn is_valid(&self) -> bool {
        self.width >= 200 && self.height >= 200
    }

    /// Chỉ restore layout "chat" (3 pane). Cửa sổ login 400×640 **không**
    /// được restore/ghi đè — giữ nguyên flow resize login hiện hữu.
    /// So theo kích thước LOGICAL để đúng trên cả màn HiDPI.
    pub fn is_chat_layout(&self) -> bool {
        // Chỉ cần đạt kích thước tối thiểu của cửa sổ chat (500×560) để nhớ cả cỡ hẹp (giao diện mobile);
        // login 400×640 vẫn bị loại vì hẹp hơn 500.
        let (w, h) = self.logical_size();
        w >= 500.0 && h >= 560.0
    }

    /// Quy đổi về logical size/position để đưa vào tao.
    pub fn logical_size(&self) -> (f64, f64) {
        let s = if self.scale > 0.0 { self.scale } else { 1.0 };
        (self.width as f64 / s, self.height as f64 / s)
    }

    pub fn logical_position(&self) -> (f64, f64) {
        let s = if self.scale > 0.0 { self.scale } else { 1.0 };
        (self.x as f64 / s, self.y as f64 / s)
    }

    /// Kẹp kích thước logical trong vùng hiển thị hợp lệ của màn hình (chống
    /// cửa sổ phình vượt màn hình sau nhiều phiên Wayland CSD).
    pub fn clamped_logical_size(&self, max_w: f64, max_h: f64) -> (f64, f64) {
        let (w, h) = self.logical_size();
        let hi_w = max_w.max(500.0);
        let hi_h = max_h.max(560.0);
        (w.clamp(500.0, hi_w), h.clamp(560.0, hi_h))
    }
}

/// Monitor hình chữ nhật (x, y, w, h — pixel logic như tao MonitorHandle).
pub type Rect = (i32, i32, u32, u32);

/// Vị trí restore phải nằm trong (kéo dãn 1/3 màn hình của monitor nào đó),
/// tránh trường hợp window "rơi" ra ngoài màn hình khi cắm/rút monitor.
/// Thuật toán giống clamp trong các app desktop thông dụng.
pub fn position_is_sane(x: i32, y: i32, monitors: &[Rect]) -> bool {
    if monitors.is_empty() {
        return true; // không query được monitor → tin tưởng, avoid mất state
    }
    monitors.iter().any(|(mx, my, mw, mh)| {
        let (mw, mh) = (*mw as i32, *mh as i32);
        let margin_x = (mw / 3).max(40);
        let margin_y = (mh / 3).max(40);
        x >= mx - margin_x + 8 && x <= mx + mw - margin_x && y >= my - 8 && y <= my + mh - margin_y
    })
}

/// 4 câu phản hồi nhanh mặc định khi từ chối cuộc gọi (giống Zalux Studio).
pub fn default_quick_replies() -> Vec<String> {
    vec![
        "Anh/em đang bận chút, lát gọi lại nhé!".into(),
        "Đang trong cuộc họp, nhắn tin giúp mình nhé.".into(),
        "Hiện không tiện nghe máy, có việc gì gấp không ạ?".into(),
        "Đang ngoài đường ồn quá, lát về mình gọi lại nha.".into(),
    ]
}

/// Tuỳ chọn shell + Thiết lập Zalux — file `shell-settings.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellSettings {
    /// Giao diện: `"dark"` | `"light"` | `"system"`.
    pub theme: String,
    /// Nền đen tuyệt đối khi giao diện hiện tại là tối.
    pub oled_dark: bool,
    /// Ngôn ngữ hiển thị: `"vi"` | `"en"`.
    pub lang: String,
    /// Tỷ lệ hiển thị toàn bộ giao diện (%).
    pub ui_zoom: i16,
    /// Phông chữ giao diện: `"system"` (mặc định OS sắc nét như Chrome) | `"inter"` | `"be_vietnam_pro"` | `"custom:<sha256>"`.
    pub font_family: String,
    /// Nhấn Enter để gửi (`false` → Ctrl+Enter gửi, Enter xuống dòng).
    pub send_on_enter: bool,
    /// Bắn desktop notification khi có tin nhắn mới.
    pub notifications: bool,
    /// Ẩn nội dung tin nhắn trên thông báo hệ thống (chỉ hiện "Bạn có tin nhắn mới").
    pub notify_hide_preview: bool,
    /// Hiện thông báo desktop ngay cả khi cửa sổ Zalux đang mở/focus.
    pub notify_when_focused: bool,
    /// Bấm X thì ẩn xuống tray thay vì thoát (chỉ áp dụng khi tray khả dụng).
    pub minimize_to_tray: bool,
    /// Chỉ khởi động ẩn khi còn phiên và khay hệ thống khả dụng.
    pub start_minimized: bool,
    /// Tự khởi động Zalux cùng phiên đăng nhập Linux (XDG autostart).
    pub autostart: bool,
    /// Tự động kiểm tra bản cập nhật mới từ GitHub Releases ở nền.
    pub auto_check_updates: bool,
    /// Giới hạn render về 60Hz (`false` = mở khoá Full Hz theo màn hình).
    pub cap_60fps: bool,
    /// Phát âm thanh cho notification mới.
    pub sound: bool,
    /// Tên file (trong sounds dir) hoặc rỗng = mặc định/placeholder.
    pub noti_sound: String,
    /// Tên file ringtone trong sounds dir ("" = ringtone mặc định).
    pub ringtone: String,
    /// Zalux Studio · Riêng tư: chặn gửi tín hiệu "Đang nhập…".
    pub hide_typing: bool,
    /// Zalux Studio · Riêng tư: chặn gửi tín hiệu "Đã nhận".
    pub hide_delivered: bool,
    /// Zalux Studio · Riêng tư: chặn gửi tín hiệu "Đã xem".
    pub hide_seen: bool,
    /// Zalux Studio · Phản hồi nhanh khi từ chối cuộc gọi đến.
    pub quick_reply_enabled: bool,
    /// Tối đa 5 câu trả lời mẫu.
    pub quick_replies: Vec<String>,
    /// Cảm xúc mặc định khi click trái nút thả nhanh góc bong bóng.
    pub quick_react_default: String,
    /// Thanh cảm xúc cá nhân (1..=8 icon) khi chuột phải / bấm nút cảm xúc.
    pub quick_react_bar: Vec<String>,
    /// Thư mục tải xuống mặc định do người dùng chọn (rỗng = tự nhận diện thư mục Downloads của OS).
    pub download_dir: String,
    /// Cho phép lưu phiên/CSDL dạng không mã hoá khi OS Keyring không khả dụng (mặc định `false`:
    /// chỉ giữ phiên trong RAM và cảnh báo rõ cho người dùng).
    pub allow_unencrypted_storage: bool,
    /// Bật hiển thị trạng thái "Đã xem" trên tài khoản để đồng bộ trạng thái đã xem với đối phương (mặc định `true`).
    pub account_display_seen: bool,
    /// Ghi nhớ trạng thái thanh định dạng `Aa` và kiểu chữ mặc định khi khởi động lại app.
    pub composer_fmt: ComposerFmtPrefs,
    /// Màu chủ đạo toàn ứng dụng (`"#0b7cff"` mặc định; chuỗi hex `#rrggbb`).
    pub primary_color: String,
    /// Chế độ mở lại thanh danh sách khi đang thu gọn: `"click"` | `"hover"`.
    pub sidebar_reveal_mode: String,
    /// Chiều rộng giọt nước thu gọn sidebar (px, mặc định 20).
    pub sidebar_droplet_width: u16,
    /// Chiều cao giọt nước thu gọn sidebar (px, mặc định 84).
    pub sidebar_droplet_height: u16,
    /// Độ bầu tròn của giọt nước (%, 30..=92, mặc định 35).
    pub sidebar_droplet_fullness: u8,
    /// Màu giọt nước khi có tin chưa đọc: `"red"` (Đỏ nổi bật) | `"primary"` (Theo Primary).
    pub sidebar_droplet_color: String,
    /// Thời gian tự thu gọn bubble tin nhắn mới (ms, mặc định 3000).
    pub sidebar_bubble_ttl_ms: u32,
    /// Hiển thị vạch đếm ngược thời gian phía dưới mỗi bubble tin mới (mặc định `false` = tắt).
    pub sidebar_bubble_timer_bar: bool,
    /// Tỉ lệ vị trí dọc của giọt nước khi người dùng kéo lên/xuống (`0.12..=0.88`, mặc định 0.46).
    pub sidebar_droplet_y_ratio: f32,
    /// Ghi nhớ trạng thái đang thu gọn thanh danh sách desktop.
    pub sidebar_collapsed: bool,
}

/// Trạng thái định dạng văn bản giàu `Aa` được lưu bền vững trong `shell-settings.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComposerFmtPrefs {
    pub open: bool,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub font_size: Option<u8>,
    pub color: Option<String>,
}

pub fn default_quick_react_bar() -> Vec<String> {
    vec![
        "/-heart".to_string(),
        "/-strong".to_string(),
        ":>".to_string(),
        ":o".to_string(),
        ":-((".to_string(),
        ":-h".to_string(),
    ]
}

impl Default for ShellSettings {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            oled_dark: false,
            lang: "vi".into(),
            ui_zoom: Self::DEFAULT_ZOOM,
            font_family: "system".into(),
            send_on_enter: true,
            notifications: true,
            notify_hide_preview: false,
            notify_when_focused: false,
            minimize_to_tray: true,
            start_minimized: false,
            autostart: false,
            auto_check_updates: true,
            cap_60fps: false,
            sound: true,
            noti_sound: String::new(),
            ringtone: String::new(),
            hide_typing: false,
            hide_delivered: false,
            hide_seen: false,
            quick_reply_enabled: true,
            quick_replies: default_quick_replies(),
            quick_react_default: "/-heart".to_string(),
            quick_react_bar: default_quick_react_bar(),
            download_dir: String::new(),
            allow_unencrypted_storage: false,
            account_display_seen: true,
            composer_fmt: ComposerFmtPrefs::default(),
            primary_color: "#0b7cff".into(),
            sidebar_reveal_mode: "click".into(),
            sidebar_droplet_width: 20,
            sidebar_droplet_height: 84,
            sidebar_droplet_fullness: 35,
            sidebar_droplet_color: "red".into(),
            sidebar_bubble_ttl_ms: 3000,
            sidebar_bubble_timer_bar: false,
            sidebar_droplet_y_ratio: 0.46,
            sidebar_collapsed: false,
        }
    }
}

fn valid_font_family(key: &str) -> bool {
    matches!(key, "system" | "inter" | "be_vietnam_pro")
        || crate::ui::theme::custom_font::is_custom(key)
}

impl ShellSettings {
    pub const MIN_ZOOM: i16 = 80;
    pub const MAX_ZOOM: i16 = 200;
    pub const DEFAULT_ZOOM: i16 = 100;
    pub const ZOOM_STEPS: &'static [i16] = &[
        Self::MIN_ZOOM, 90, Self::DEFAULT_ZOOM, 110, 125, 150,
    ];

    /// Đếm số lớp bảo vệ riêng tư đang bật (0..=3).
    pub fn privacy_count(&self) -> usize {
        [self.hide_typing, self.hide_delivered, self.hide_seen]
            .into_iter()
            .filter(|&x| x)
            .count()
    }

    /// Merge một patch JSON vào settings hiện tại (chỉ nhận key đã biết,
    /// sai kiểu thì bỏ qua) — giống whitelist `zalo:set-shell-settings`.
    pub fn merged_with_patch(&self, patch: &serde_json::Value) -> Self {
        let mut out = self.clone();
        let Some(obj) = patch.as_object() else {
            return out;
        };
        for (k, v) in obj {
            match k.as_str() {
                "oled_dark"
                | "send_on_enter"
                | "notifications"
                | "notify_hide_preview"
                | "notify_when_focused"
                | "minimize_to_tray"
                | "start_minimized"
                | "autostart"
                | "auto_check_updates"
                | "cap_60fps"
                | "sound"
                | "hide_typing"
                | "hide_delivered"
                | "hide_seen"
                | "quick_reply_enabled"
                | "allow_unencrypted_storage"
                | "account_display_seen"
                | "sidebar_collapsed"
                | "sidebar_bubble_timer_bar" => {
                    let Some(b) = v.as_bool() else { continue };
                    match k.as_str() {
                        "oled_dark" => out.oled_dark = b,
                        "send_on_enter" => out.send_on_enter = b,
                        "notifications" => out.notifications = b,
                        "notify_hide_preview" => out.notify_hide_preview = b,
                        "notify_when_focused" => out.notify_when_focused = b,
                        "minimize_to_tray" => out.minimize_to_tray = b,
                        "start_minimized" => out.start_minimized = b,
                        "autostart" => out.autostart = b,
                        "auto_check_updates" => out.auto_check_updates = b,
                        "cap_60fps" => out.cap_60fps = b,
                        "sound" => out.sound = b,
                        "hide_typing" => out.hide_typing = b,
                        "hide_delivered" => out.hide_delivered = b,
                        "hide_seen" => out.hide_seen = b,
                        "allow_unencrypted_storage" => out.allow_unencrypted_storage = b,
                        "account_display_seen" => out.account_display_seen = b,
                        "sidebar_collapsed" => out.sidebar_collapsed = b,
                        "sidebar_bubble_timer_bar" => out.sidebar_bubble_timer_bar = b,
                        _ => out.quick_reply_enabled = b,
                    }
                }
                "theme" => {
                    if let Some(s) = v.as_str() {
                        if matches!(s, "dark" | "light" | "system") {
                            out.theme = s.to_string();
                        }
                    }
                }
                "lang" => {
                    if let Some(s) = v.as_str() {
                        if matches!(s, "vi" | "en") {
                            out.lang = s.to_string();
                        }
                    }
                }
                "ui_zoom" => {
                    if let Some(percent) = v.as_i64().and_then(|n| i16::try_from(n).ok()) {
                        if (Self::MIN_ZOOM..=Self::MAX_ZOOM).contains(&percent) {
                            out.ui_zoom = percent;
                        }
                    }
                }
                "font_family" => {
                    if let Some(s) = v.as_str() {
                        if valid_font_family(s) {
                            out.font_family = s.to_string();
                        }
                    }
                }
                "primary_color" => {
                    if let Some(s) = v.as_str() {
                        if let Some(rgb) = crate::ui::theme::parse_hex_rgb(s) {
                            out.primary_color = format!("#{rgb:06x}");
                        }
                    }
                }
                "sidebar_reveal_mode" => {
                    if let Some(s) = v.as_str() {
                        if matches!(s, "click" | "hover") {
                            out.sidebar_reveal_mode = s.to_string();
                        }
                    }
                }
                "sidebar_droplet_width" => {
                    if let Some(n) = v.as_u64() {
                        out.sidebar_droplet_width = n.clamp(16, 42) as u16;
                    }
                }
                "sidebar_droplet_height" => {
                    if let Some(n) = v.as_u64() {
                        out.sidebar_droplet_height = n.clamp(64, 156) as u16;
                    }
                }
                "sidebar_droplet_fullness" => {
                    if let Some(n) = v.as_u64() {
                        out.sidebar_droplet_fullness = n.clamp(30, 92) as u8;
                    }
                }
                "sidebar_droplet_color" => {
                    if let Some(s) = v.as_str() {
                        if matches!(s, "red" | "primary") {
                            out.sidebar_droplet_color = s.to_string();
                        }
                    }
                }
                "sidebar_bubble_ttl_ms" => {
                    if let Some(n) = v.as_u64() {
                        out.sidebar_bubble_ttl_ms = n.clamp(1500, 15000) as u32;
                    }
                }
                "sidebar_droplet_y_ratio" => {
                    if let Some(f) = v.as_f64() {
                        if f.is_finite() {
                            out.sidebar_droplet_y_ratio = (f as f32).clamp(0.12, 0.88);
                        }
                    }
                }
                "noti_sound" => {
                    if let Some(s) = v.as_str() {
                        out.noti_sound = sanitize_file_name(s);
                    }
                }
                "ringtone" => {
                    if let Some(s) = v.as_str() {
                        out.ringtone = sanitize_file_name(s);
                    }
                }
                "download_dir" => {
                    if let Some(s) = v.as_str() {
                        let clean = s.trim().trim_end_matches(['/', '\\']).to_string();
                        out.download_dir = clean;
                    }
                }
                "quick_replies" => {
                    if let Some(arr) = v.as_array() {
                        out.quick_replies = arr
                            .iter()
                            .filter_map(|x| x.as_str())
                            .map(|s| s.trim().chars().take(160).collect::<String>())
                            .filter(|s| !s.is_empty())
                            .take(5)
                            .collect();
                    }
                }
                "quick_react_default" => {
                    if let Some(s) = v.as_str() {
                        let s = s.trim();
                        if !s.is_empty() && s.len() <= 24 {
                            out.quick_react_default = s.to_string();
                        }
                    }
                }
                "quick_react_bar" => {
                    if let Some(arr) = v.as_array() {
                        let next: Vec<String> = arr
                            .iter()
                            .filter_map(|x| x.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty() && s.len() <= 24)
                            .take(8)
                            .collect();
                        if !next.is_empty() {
                            out.quick_react_bar = next;
                        }
                    }
                }
                "composer_fmt" => {
                    if let Some(obj) = v.as_object() {
                        if let Some(b) = obj.get("open").and_then(|x| x.as_bool()) {
                            out.composer_fmt.open = b;
                        }
                        if let Some(b) = obj.get("bold").and_then(|x| x.as_bool()) {
                            out.composer_fmt.bold = b;
                        }
                        if let Some(b) = obj.get("italic").and_then(|x| x.as_bool()) {
                            out.composer_fmt.italic = b;
                        }
                        if let Some(b) = obj.get("underline").and_then(|x| x.as_bool()) {
                            out.composer_fmt.underline = b;
                        }
                        if let Some(b) = obj.get("strike").and_then(|x| x.as_bool()) {
                            out.composer_fmt.strike = b;
                        }
                        if let Some(fs_val) = obj.get("font_size") {
                            if fs_val.is_null() {
                                out.composer_fmt.font_size = None;
                            } else if let Some(n) = fs_val.as_u64() {
                                if matches!(n, 13 | 18) {
                                    out.composer_fmt.font_size = Some(n as u8);
                                }
                            }
                        }
                        if let Some(c_val) = obj.get("color") {
                            if c_val.is_null() {
                                out.composer_fmt.color = None;
                            } else if let Some(s) = c_val.as_str() {
                                let clean = s.trim().trim_start_matches('#').to_ascii_lowercase();
                                if clean.is_empty() {
                                    out.composer_fmt.color = None;
                                } else if clean.len() == 6
                                    && clean.bytes().all(|b| b.is_ascii_hexdigit())
                                {
                                    out.composer_fmt.color = Some(clean);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// Chỉ giữ tên file trần, chặn path traversal (giống `safeMp3` bên tham chiếu).
// API cho UI/settings ở slice sau — chưa có call-site trong binary.
#[allow(dead_code)]
pub fn sanitize_file_name(raw: &str) -> String {
    let base = Path::new(raw.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if base.is_empty() {
        return String::new();
    }
    let ok = base
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | ' '));
    let has_ext = {
        let lower = base.to_ascii_lowercase();
        lower.ends_with(".mp3") || lower.ends_with(".wav") || lower.ends_with(".ogg")
    };
    if ok && has_ext && !base.starts_with('.') {
        base.to_string()
    } else {
        String::new()
    }
}

// ---------------------------------------------------------------------------
// Đường dẫn + I/O
// ---------------------------------------------------------------------------

/// Thư mục dữ liệu app — cùng chỗ `api.rs` đặt session của zalo-app
/// (`default_data_dir`). Không chứa secret ở lớp này.
pub fn shell_data_dir() -> PathBuf {
    zalo_app::default_data_dir().unwrap_or_else(|_| std::env::temp_dir().join("zalux-r"))
}

pub fn window_state_path(dir: &Path) -> PathBuf {
    dir.join("window-state.json")
}

pub fn shell_settings_path(dir: &Path) -> PathBuf {
    dir.join("shell-settings.json")
}

/// Đọc state; file hỏng/thiếu → default (không panic, app phải mở được).
pub fn load_window_state(dir: &Path) -> WindowState {
    fs::read_to_string(window_state_path(dir))
        .ok()
        .and_then(|s| serde_json::from_str::<WindowState>(&s).ok())
        .filter(|w| w.is_valid())
        .unwrap_or_default()
}

/// Ghi state best-effort (tmp + rename để không hỏng file khi crash giữa
/// chừng); lỗi I/O chỉ log trace.
pub fn save_window_state(dir: &Path, state: &WindowState) {
    if !state.is_valid() {
        return;
    }
    let path = window_state_path(dir);
    let tmp = format!("{}.tmp", path.display());
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_string(state) {
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

impl ShellSettings {
    /// Chuẩn hoá mọi trường sau khi nạp từ `shell-settings.json` (chống file chỉnh tay/hỏng biên).
    pub fn sanitized(mut self) -> Self {
        if !matches!(self.theme.as_str(), "dark" | "light" | "system") {
            self.theme = "dark".to_string();
        }
        if !matches!(self.lang.as_str(), "vi" | "en") {
            self.lang = "vi".to_string();
        }
        self.ui_zoom = self.ui_zoom.clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
        if !valid_font_family(&self.font_family) {
            self.font_family = "system".to_string();
        }
        if let Some(rgb) = crate::ui::theme::parse_hex_rgb(&self.primary_color) {
            self.primary_color = format!("#{rgb:06x}");
        } else {
            self.primary_color = "#0b7cff".to_string();
        }
        if !matches!(self.sidebar_reveal_mode.as_str(), "click" | "hover") {
            self.sidebar_reveal_mode = "click".to_string();
        }
        self.sidebar_droplet_width = self.sidebar_droplet_width.clamp(16, 42);
        self.sidebar_droplet_height = self.sidebar_droplet_height.clamp(64, 156);
        self.sidebar_droplet_fullness = self.sidebar_droplet_fullness.clamp(30, 92);
        if !matches!(self.sidebar_droplet_color.as_str(), "red" | "primary") {
            self.sidebar_droplet_color = "red".to_string();
        }
        self.sidebar_bubble_ttl_ms = self.sidebar_bubble_ttl_ms.clamp(1500, 15000);
        if !self.sidebar_droplet_y_ratio.is_finite() {
            self.sidebar_droplet_y_ratio = 0.46;
        } else {
            self.sidebar_droplet_y_ratio = self.sidebar_droplet_y_ratio.clamp(0.12, 0.88);
        }
        self.noti_sound = sanitize_file_name(&self.noti_sound);
        self.ringtone = sanitize_file_name(&self.ringtone);
        self
    }
}

pub fn load_shell_settings(dir: &Path) -> ShellSettings {
    fs::read_to_string(shell_settings_path(dir))
        .ok()
        .and_then(|s| {
            let mut json = serde_json::from_str::<serde_json::Value>(&s).ok()?;
            // Chỉ chuyển cỡ chữ cũ nếu chưa có tỷ lệ riêng. Giữ nguyên composer_fmt.
            if json.get("ui_zoom").is_none() {
                let zoom = match json.get("font_size").and_then(|v| v.as_str()) {
                    Some("sm" | "small") => 90,
                    Some("lg" | "large") => 110,
                    _ => ShellSettings::DEFAULT_ZOOM,
                };
                if let Some(obj) = json.as_object_mut() {
                    obj.insert("ui_zoom".into(), zoom.into());
                }
            }
            serde_json::from_value::<ShellSettings>(json).ok()
        })
        .map(ShellSettings::sanitized)
        .unwrap_or_default()
}

// API cho UI/settings ở slice sau — chưa có call-site trong binary.
#[allow(dead_code)]
pub fn save_shell_settings(dir: &Path, settings: &ShellSettings) {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let path = shell_settings_path(dir);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = format!("{}.{}.{}.tmp", path.display(), std::process::id(), seq);
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_string_pretty(settings) {
        if fs::write(&tmp, json).is_ok() {
            if fs::rename(&tmp, &path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

/// Điểm truy cập settings dạng cache cho các module khác (notification,
/// tray). Lazy load một lần; `update_settings` ghi đè + persist.
static SETTINGS: std::sync::OnceLock<std::sync::Mutex<ShellSettings>> = std::sync::OnceLock::new();

fn settings_mutex() -> &'static std::sync::Mutex<ShellSettings> {
    SETTINGS.get_or_init(|| {
        let dir = shell_data_dir();
        let mut st = load_shell_settings(&dir);
        #[cfg(target_os = "linux")]
        {
            if let Some(base) = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            {
                let exists = base.join("autostart").join("zalux-r.desktop").is_file();
                if st.autostart != exists {
                    st.autostart = exists;
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(exists) = query_windows_autostart_enabled() {
                if st.autostart != exists {
                    st.autostart = exists;
                } else if exists {
                    // Nếu người dùng di chuyển thư mục Portable .exe, tự cập nhật lại đường dẫn Run key.
                    sync_autostart(true);
                }
            }
        }
        std::sync::Mutex::new(st)
    })
}

pub fn settings() -> ShellSettings {
    settings_mutex()
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default()
}

/// Đồng bộ file XDG autostart (`~/.config/autostart/zalux-r.desktop`) trên Linux.
#[cfg(target_os = "linux")]
pub fn sync_autostart(enabled: bool) {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let Some(cfg_dir) = base else { return };
    let dir = cfg_dir.join("autostart");
    let path = dir.join("zalux-r.desktop");
    if !enabled {
        let _ = fs::remove_file(&path);
        return;
    }
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "zalux-r".to_string());
    let content = format!(
        "[Desktop Entry]\nType=Application\nName=Zalux\nComment=Zalo Desktop Client\nExec=\"{exe}\"\nTerminal=false\nCategories=Network;InstantMessaging;\nX-GNOME-Autostart-enabled=true\n"
    );
    if fs::create_dir_all(&dir).is_ok() {
        let _ = fs::write(&path, content);
    }
}

/// Kiểm tra khóa Registry user-scope `HKCU\...\Run\Zalux` có đang tồn tại không.
#[cfg(target_os = "windows")]
fn query_windows_autostart_enabled() -> Option<bool> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    let status = std::process::Command::new("reg")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["query", RUN_KEY, "/v", "Zalux"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    Some(status.success())
}

/// Đồng bộ tự khởi động trên Windows qua Registry user-scope (`HKCU\...\Run`, không cần UAC).
#[cfg(target_os = "windows")]
pub fn sync_autostart(enabled: bool) {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

    let mut cmd = std::process::Command::new("reg");
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    if enabled {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let quoted = format!("\"{}\"", exe.to_string_lossy());
        cmd.args(["add", RUN_KEY, "/v", "Zalux", "/t", "REG_SZ", "/d", &quoted, "/f"]);
    } else {
        cmd.args(["delete", RUN_KEY, "/v", "Zalux", "/f"]);
    }
    let _ = cmd.status();
}

/// Đồng bộ tự khởi động trên macOS qua `~/Library/LaunchAgents/io.zalux.ZaluxR.plist`.
#[cfg(target_os = "macos")]
pub fn sync_autostart(enabled: bool) {
    let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from) else {
        return;
    };
    let dir = home.join("Library").join("LaunchAgents");
    let plist_path = dir.join("io.zalux.ZaluxR.plist");
    if !enabled {
        let _ = fs::remove_file(&plist_path);
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let exe_escaped = xml_escape_plist(&exe.to_string_lossy());
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
  <key>Label</key><string>io.zalux.ZaluxR</string>\n\
  <key>ProgramArguments</key>\n\
  <array><string>{exe_escaped}</string></array>\n\
  <key>RunAtLoad</key><true/>\n\
</dict>\n\
</plist>\n"
    );
    if fs::create_dir_all(&dir).is_ok() {
        let _ = fs::write(&plist_path, plist);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub fn sync_autostart(_enabled: bool) {}

#[allow(dead_code)]
fn xml_escape_plist(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

struct PersistSettingsJob {
    settings: ShellSettings,
    sync_ringtone: bool,
    sync_autostart: bool,
}

fn persist_settings_tx() -> &'static std::sync::mpsc::Sender<PersistSettingsJob> {
    static TX: std::sync::OnceLock<std::sync::mpsc::Sender<PersistSettingsJob>> =
        std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<PersistSettingsJob>();
        let _ = std::thread::Builder::new()
            .name("zalux-settings-io".to_string())
            .spawn(move || {
                while let Ok(mut job) = rx.recv() {
                    // Coalesce burst liên tiếp (vd bấm nút +/- liên tục) nhưng vẫn giữ mọi cờ sync
                    while let Ok(next) = rx.try_recv() {
                        job.sync_ringtone |= next.sync_ringtone;
                        job.sync_autostart |= next.sync_autostart;
                        job.settings = next.settings;
                    }
                    save_shell_settings(&shell_data_dir(), &job.settings);
                    if job.sync_ringtone {
                        crate::system::sound::sync_ringtone_setting(&job.settings.ringtone);
                    }
                    if job.sync_autostart {
                        sync_autostart(job.settings.autostart);
                    }
                }
            });
        tx
    })
}

/// Áp patch JSON (`{"notifications": false, ...}`) nguyên tử trong RAM và đẩy việc ghi đĩa /
/// đồng bộ autostart sang luồng nền tuần tự để không bao giờ chặn luồng UI chính.
pub fn update_settings(patch: &serde_json::Value) -> ShellSettings {
    let merged = match settings_mutex().lock() {
        Ok(mut guard) => {
            let next = guard.merged_with_patch(patch);
            *guard = next.clone();
            next
        }
        Err(_) => ShellSettings::default().merged_with_patch(patch),
    };
    if patch.get("sound").is_some() && !merged.sound {
        crate::system::sound::stop_ringtone_loop();
    }
    if patch.get("lang").is_some() {
        crate::system::tray::request_rebuild_menu();
    }
    let _ = persist_settings_tx().send(PersistSettingsJob {
        settings: merged.clone(),
        sync_ringtone: patch.get("ringtone").is_some(),
        sync_autostart: patch.get("autostart").is_some(),
    });
    merged
}

/// Tự nhận diện thư mục Downloads mặc định theo hệ điều hành:
/// - Linux: đọc `XDG_DOWNLOAD_DIR` từ `~/.config/user-dirs.dirs`, fallback `$HOME/Downloads`.
/// - macOS: `$HOME/Downloads`.
/// - Windows: `%USERPROFILE%\Downloads`.
pub fn default_downloads_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return PathBuf::from(profile).join("Downloads");
        }
        return PathBuf::from("Downloads");
    }
    #[cfg(not(target_os = "windows"))]
    {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        #[cfg(target_os = "linux")]
        {
            let cfg_root = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"));
            if let Ok(raw) = std::fs::read_to_string(cfg_root.join("user-dirs.dirs")) {
                for line in raw.lines() {
                    let l = line.trim();
                    if let Some(rest) = l.strip_prefix("XDG_DOWNLOAD_DIR=") {
                        let unquoted = rest.trim().trim_matches('"');
                        let expanded = if let Some(sub) = unquoted.strip_prefix("$HOME/") {
                            home.join(sub)
                        } else if unquoted == "$HOME" {
                            home.clone()
                        } else {
                            PathBuf::from(unquoted)
                        };
                        if !expanded.as_os_str().is_empty() {
                            return expanded;
                        }
                    }
                }
            }
        }
        home.join("Downloads")
    }
}

/// Thư mục tải xuống hiệu lực: dùng `download_dir` người dùng chọn nếu hợp lệ,
/// ngược lại fallback về `default_downloads_dir()` của hệ điều hành.
pub fn effective_download_dir() -> PathBuf {
    let custom = settings().download_dir;
    let trimmed = custom.trim();
    if !trimmed.is_empty() {
        return PathBuf::from(trimmed);
    }
    default_downloads_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "zalux-shell-ws-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn window_state_roundtrip() {
        let dir = temp_dir("rt");
        let st = WindowState {
            width: 1366,
            height: 800,
            x: 120,
            y: 60,
            has_position: true,
            maximized: false,
            scale: 1.25,
        };
        save_window_state(&dir, &st);
        let back = load_window_state(&dir);
        assert_eq!(back, st);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_file_falls_back_to_default() {
        let dir = temp_dir("bad");
        fs::write(window_state_path(&dir), "{ not json !!").unwrap();
        assert_eq!(load_window_state(&dir), WindowState::default());
        fs::write(shell_settings_path(&dir), "{{{").unwrap();
        assert_eq!(load_shell_settings(&dir), ShellSettings::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_size_not_saved_or_restored() {
        let dir = temp_dir("inv");
        save_window_state(
            &dir,
            &WindowState {
                width: 50,
                height: 10,
                ..Default::default()
            },
        );
        assert!(!window_state_path(&dir).exists());
        // state hợp lệ nhưng width nhỏ → không được coi là chat layout
        let login = WindowState {
            width: 400,
            height: 640,
            x: 10,
            y: 10,
            ..Default::default()
        };
        assert!(login.is_valid());
        assert!(!login.is_chat_layout());
        let chat = WindowState {
            width: 1180,
            height: 780,
            x: 10,
            y: 10,
            ..Default::default()
        };
        assert!(chat.is_chat_layout());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn chat_layout_gate_is_dpi_aware() {
        // HiDPI 2×: login 400×640 logical = 800×1280 physical → KHÔNG restore
        let login_hidpi = WindowState {
            width: 800,
            height: 1280,
            x: 10,
            y: 10,
            scale: 2.0,
            ..Default::default()
        };
        assert!(!login_hidpi.is_chat_layout());
        // chat 1180×780 logical = 2360×1560 physical → restore
        let chat_hidpi = WindowState {
            width: 2360,
            height: 1560,
            x: 10,
            y: 10,
            scale: 2.0,
            ..Default::default()
        };
        assert!(chat_hidpi.is_chat_layout());
    }

    #[test]
    fn chat_layout_gate_accepts_narrow_window_down_to_min_size() {
        let narrow = WindowState {
            width: 500,
            height: 560,
            ..Default::default()
        };
        assert!(narrow.is_chat_layout());
        let too_narrow = WindowState {
            width: 499,
            height: 560,
            ..Default::default()
        };
        assert!(!too_narrow.is_chat_layout());
    }

    #[test]
    fn old_state_file_has_no_position_but_origin_state_does() {
        let old: WindowState =
            serde_json::from_str(r#"{"width":1180,"height":780,"x":0,"y":0,"maximized":false,"scale":1.0}"#)
                .unwrap();
        assert!(!old.has_position);
        let at_origin = WindowState {
            width: 1180,
            height: 780,
            has_position: true,
            ..Default::default()
        };
        let back: WindowState = serde_json::from_str(&serde_json::to_string(&at_origin).unwrap()).unwrap();
        assert!(back.has_position && back.x == 0 && back.y == 0);
    }

    #[test]
    fn position_sanity() {
        let monitors = vec![(0, 0, 1920, 1080), (1920, 0, 1280, 1024)];
        assert!(position_is_sane(100, 50, &monitors));
        assert!(position_is_sane(1930, 10, &monitors));
        assert!(!position_is_sane(50_000, 50, &monitors));
        assert!(!position_is_sane(-800, 400, &monitors));
        // không query được monitor → mặc định tin
        assert!(position_is_sane(9999, 9999, &[]));
    }

    #[test]
    fn logical_conversion_uses_scale() {
        let st = WindowState {
            width: 2000,
            height: 1200,
            x: 200,
            y: 100,
            has_position: true,
            scale: 2.0,
            maximized: false,
        };
        assert_eq!(st.logical_size(), (1000.0, 600.0));
        assert_eq!(st.logical_position(), (100.0, 50.0));
    }

    #[test]
    fn settings_patch_merge_whitelists_keys() {
        let base = ShellSettings::default();
        let patch = serde_json::json!({
            "notifications": false,
            "unknown_key": 123,
            "sound": "yes",           // sai kiểu bool → bỏ qua
            "minimize_to_tray": true,
            "noti_sound": "../../etc/passwd.mp3", // path traversal → bị strip
            "ringtone": "my ring.mp3"
        });
        let merged = base.merged_with_patch(&patch);
        assert!(!merged.notifications);
        assert!(merged.sound); // vẫn default vì patch sai kiểu
        assert!(merged.minimize_to_tray);
        assert_eq!(merged.noti_sound, "passwd.mp3"); // file_name basename
                                                     // hmm: "../..etc" → basename "passwd.mp3", ký tự hợp lệ → giữ
        assert_eq!(merged.ringtone, "my ring.mp3");
    }

    #[test]
    fn start_minimized_accepts_only_booleans_and_defaults_off() {
        let old: ShellSettings = serde_json::from_str(r#"{"autostart":true}"#).unwrap();
        assert!(!old.start_minimized);
        let enabled = old.merged_with_patch(&serde_json::json!({"start_minimized": true}));
        assert!(enabled.start_minimized);
        assert_eq!(
            enabled.merged_with_patch(&serde_json::json!({"start_minimized": "false"})),
            enabled
        );
        assert_eq!(
            enabled.merged_with_patch(&serde_json::json!({"start_minimized": false})),
            old
        );
    }

    #[test]
    fn sanitize_file_name_rules() {
        assert_eq!(sanitize_file_name("noti-x.mp3"), "noti-x.mp3");
        assert_eq!(sanitize_file_name("/a/b/ringtone z.ogg"), "ringtone z.ogg");
        assert_eq!(sanitize_file_name("evil.sh"), "");
        assert_eq!(sanitize_file_name("..mp3"), "");
        assert_eq!(sanitize_file_name(""), "");
        assert_eq!(sanitize_file_name("weird;rm.mp3"), "");
    }

    #[test]
    fn save_shell_settings_roundtrip() {
        let dir = temp_dir("set");
        let s = ShellSettings {
            notifications: false,
            minimize_to_tray: false,
            sound: true,
            noti_sound: "a.wav".into(),
            ringtone: String::new(),
            ..Default::default()
        };
        save_shell_settings(&dir, &s);
        assert_eq!(load_shell_settings(&dir), s);
        let _ = fs::remove_dir_all(&dir);
    }

    // --- Yêu cầu slice settings: test serialize đúng hình dạng file JSON ---
    #[test]
    fn shell_settings_serde_json_roundtrip_keeps_keys() {
        let s = ShellSettings {
            theme: "light".into(),
            oled_dark: false,
            lang: "en".into(),
            ui_zoom: 135,
            font_family: "inter".into(),
            send_on_enter: false,
            notifications: false,
            notify_hide_preview: true,
            notify_when_focused: true,
            minimize_to_tray: true,
            start_minimized: true,
            autostart: true,
            auto_check_updates: false,
            cap_60fps: true,
            sound: false,
            noti_sound: "noti-pop.mp3".into(),
            ringtone: "ringtone-a.mp3".into(),
            hide_typing: true,
            hide_delivered: false,
            hide_seen: true,
            quick_reply_enabled: true,
            quick_replies: vec!["Đang bận".into()],
            quick_react_default: "/-heart".into(),
            quick_react_bar: default_quick_react_bar(),
            download_dir: String::new(),
            allow_unencrypted_storage: false,
            account_display_seen: true,
            composer_fmt: ComposerFmtPrefs {
                open: true,
                bold: true,
                italic: true,
                underline: false,
                strike: false,
                font_size: Some(18),
                color: Some("db342e".into()),
            },
            primary_color: "#eab308".into(),
            sidebar_reveal_mode: "hover".into(),
            sidebar_droplet_width: 20,
            sidebar_droplet_height: 84,
            sidebar_droplet_fullness: 35,
            sidebar_droplet_color: "primary".into(),
            sidebar_bubble_ttl_ms: 3000,
            sidebar_bubble_timer_bar: false,
            sidebar_droplet_y_ratio: 0.46,
            sidebar_collapsed: true,
        };
        let json = serde_json::to_string(&s).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 38);
        assert_eq!(v["oled_dark"], false);
        assert_eq!(v["sidebar_bubble_timer_bar"], false);
        assert_eq!(v["primary_color"], "#eab308");
        assert_eq!(v["sidebar_reveal_mode"], "hover");
        assert_eq!(v["sidebar_droplet_width"], 20);
        assert_eq!(v["sidebar_droplet_height"], 84);
        assert_eq!(v["sidebar_droplet_fullness"], 35);
        assert_eq!(v["sidebar_droplet_color"], "primary");
        assert_eq!(v["sidebar_bubble_ttl_ms"], 3000);
        assert_eq!(v["sidebar_collapsed"], true);
        assert_eq!(v["composer_fmt"]["open"], true);
        assert_eq!(v["composer_fmt"]["bold"], true);
        assert_eq!(v["composer_fmt"]["color"], "db342e");
        assert_eq!(v["allow_unencrypted_storage"], false);
        assert_eq!(v["account_display_seen"], true);
        assert_eq!(v["theme"], "light");
        assert_eq!(v["lang"], "en");
        assert_eq!(v["ui_zoom"], 135);
        assert!(obj.get("font_size").is_none());
        assert_eq!(v["font_family"], "inter");
        assert_eq!(v["send_on_enter"], false);
        assert_eq!(v["notifications"], false);
        assert_eq!(v["notify_hide_preview"], true);
        assert_eq!(v["notify_when_focused"], true);
        assert_eq!(v["minimize_to_tray"], true);
        assert_eq!(v["start_minimized"], true);
        assert_eq!(v["autostart"], true);
        assert_eq!(v["cap_60fps"], true);
        assert_eq!(v["sound"], false);
        assert_eq!(v["noti_sound"], "noti-pop.mp3");
        assert_eq!(v["ringtone"], "ringtone-a.mp3");
        assert_eq!(v["hide_typing"], true);
        assert_eq!(v["hide_seen"], true);
        assert_eq!(v["quick_reply_enabled"], true);
        let back: ShellSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn custom_font_roundtrips_and_rejects_paths_in_settings() {
        let dir = temp_dir("custom-font");
        let key = format!("custom:{}", "ab".repeat(32));
        let custom = ShellSettings::default()
            .merged_with_patch(&serde_json::json!({ "font_family": key }))
            .merged_with_patch(&serde_json::json!({ "ui_zoom": 175 }));
        save_shell_settings(&dir, &custom);
        let loaded = load_shell_settings(&dir);
        assert_eq!(loaded.font_family, key);
        assert_eq!(loaded.ui_zoom, 175);
        let invalid = loaded.merged_with_patch(&serde_json::json!({ "font_family": "../font.ttf" }));
        assert_eq!(invalid.font_family, key);
        assert!(!valid_font_family("custom:../../font.ttf"));
        assert!(valid_font_family("custom"));
        let reset = loaded.merged_with_patch(&serde_json::json!({ "font_family": "system" }));
        assert_eq!(reset.font_family, "system");
        assert_eq!(reset.ui_zoom, 175);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oled_dark_preserves_theme_and_survives_settings_reload() {
        let old: ShellSettings = serde_json::from_str(r#"{"theme":"system"}"#).unwrap();
        assert!(!old.oled_dark);
        let on = old.merged_with_patch(&serde_json::json!({"oled_dark": true}));
        let saved = serde_json::to_string(&on).unwrap();
        let loaded: ShellSettings = serde_json::from_str(&saved).unwrap();
        assert!(loaded.oled_dark);
        assert_eq!(loaded.theme, "system");
        assert_eq!(loaded.merged_with_patch(&serde_json::json!({"oled_dark":"yes"})), on);
    }

    #[test]
    fn ui_zoom_defaults_and_rejects_invalid_settings() {
        let old: ShellSettings = serde_json::from_str(r#"{"lang":"en"}"#).unwrap();
        assert_eq!(old.ui_zoom, 100);
        for percent in 80..=200 {
            let patch = serde_json::json!({"ui_zoom": percent});
            assert_eq!(old.merged_with_patch(&patch).ui_zoom, percent);
        }
        for invalid in [0, 79, 201, 65536] {
            let patch = serde_json::json!({"ui_zoom": invalid});
            assert_eq!(old.merged_with_patch(&patch).ui_zoom, 100);
        }
    }

    #[test]
    fn legacy_font_size_migrates_once_and_respects_explicit_zoom() {
        let dir = temp_dir("zoom_migration");
        for (json, expected) in [
            (r#"{"font_size":"sm"}"#, 90),
            (r#"{"font_size":"md"}"#, 100),
            (r#"{"font_size":"lg"}"#, 110),
            (r#"{"font_size":"sm","ui_zoom":135}"#, 135),
            (r#"{"font_size":"lg","ui_zoom":100}"#, 100),
            (r#"{"ui_zoom":160}"#, 160),
            (r#"{"ui_zoom":200}"#, 200),
            (r#"{"ui_zoom":201}"#, 200),
            (r#"{"ui_zoom":75}"#, 80),
        ] {
            fs::write(shell_settings_path(&dir), json).unwrap();
            let settings = load_shell_settings(&dir);
            assert_eq!(settings.ui_zoom, expected);
            save_shell_settings(&dir, &settings);
            assert_eq!(load_shell_settings(&dir), settings);
        }
    }

    #[test]
    fn settings_patch_validates_theme() {
        let base = ShellSettings::default();
        let merged = base.merged_with_patch(&serde_json::json!({
            "theme": "light",
            "send_on_enter": false,
            "notify_hide_preview": true,
            "notify_when_focused": true,
            "cap_60fps": true,
        }));
        assert_eq!(merged.theme, "light");
        assert!(!merged.send_on_enter);
        assert!(merged.notify_hide_preview);
        assert!(merged.notify_when_focused);
        assert!(merged.cap_60fps);

        // Giá trị lạ bị từ chối, giữ nguyên bản cũ.
        let rejected = merged.merged_with_patch(&serde_json::json!({
            "theme": "neon-rainbow",
        }));
        assert_eq!(rejected.theme, "light");
    }

    #[test]
    fn clamped_logical_size_prevents_overscan_creep() {
        let bloated = WindowState {
            width: 4184,
            height: 3382,
            x: 0,
            y: 0,
            has_position: false,
            maximized: false,
            scale: 2.0,
        };
        assert_eq!(bloated.clamped_logical_size(1440.0, 860.0), (1440.0, 860.0));
        let tiny = WindowState {
            width: 360,
            height: 400,
            scale: 1.0,
            ..Default::default()
        };
        assert_eq!(tiny.clamped_logical_size(1440.0, 860.0), (500.0, 560.0));
    }

    #[test]
    fn shell_settings_missing_fields_fall_back_to_defaults() {
        // File cũ/thiếu key (nâng cấp từ bản trước) → vẫn mở được, field
        // thiếu dùng default (serde(default) trên struct).
        let v: ShellSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(v, ShellSettings::default());
        assert!(v.notifications && v.minimize_to_tray && v.sound);
        let v2: ShellSettings = serde_json::from_str(r#"{"sound": false}"#).unwrap();
        assert!(!v2.sound);
        assert!(v2.notifications && v2.minimize_to_tray);
        // Kiểu sai → serde từ chối cả file → load_shell_settings (bọc .ok())
        // rơi về default, không panic: đúng đường của file settings hỏng.
        let dir = temp_dir("badtype");
        fs::write(shell_settings_path(&dir), r#"{"notifications": "on"}"#).unwrap();
        assert_eq!(load_shell_settings(&dir), ShellSettings::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_patch_and_sanitized_clamp_overflow_and_corrupted_values() {
        let base = ShellSettings::default();
        // Kiểm tra chống tràn narrow cast (`256 as u8 == 0`, `70000 as u16 == 4464`).
        let patched = base.merged_with_patch(&serde_json::json!({
            "sidebar_droplet_width": 70000,
            "sidebar_droplet_height": 999999,
            "sidebar_droplet_fullness": 256,
            "sidebar_bubble_ttl_ms": 5_000_000_000u64,
            "sidebar_droplet_y_ratio": 9.5,
            "primary_color": "#+12345",
        }));
        assert_eq!(patched.sidebar_droplet_width, 42);
        assert_eq!(patched.sidebar_droplet_height, 156);
        assert_eq!(patched.sidebar_droplet_fullness, 92);
        assert_eq!(patched.sidebar_bubble_ttl_ms, 15000);
        assert!((patched.sidebar_droplet_y_ratio - 0.88).abs() < 1e-5);
        assert_eq!(patched.primary_color, "#0b7cff");

        // File JSON chỉnh tay có giá trị biên xấu -> load_shell_settings tự chuẩn hoá qua sanitized().
        let dir = temp_dir("corrupt_bounds");
        fs::write(
            shell_settings_path(&dir),
            r####"{"theme":"bad","sidebar_droplet_width":1,"sidebar_droplet_height":9999,"sidebar_droplet_fullness":200,"sidebar_bubble_ttl_ms":50,"sidebar_droplet_y_ratio":-5.0,"primary_color":"###0b7cff"}"####,
        )
        .unwrap();
        let loaded = load_shell_settings(&dir);
        assert_eq!(loaded.theme, "dark");
        assert_eq!(loaded.sidebar_droplet_width, 16);
        assert_eq!(loaded.sidebar_droplet_height, 156);
        assert_eq!(loaded.sidebar_droplet_fullness, 92);
        assert_eq!(loaded.sidebar_bubble_ttl_ms, 1500);
        assert!((loaded.sidebar_droplet_y_ratio - 0.12).abs() < 1e-5);
        assert_eq!(loaded.primary_color, "#0b7cff");
        let _ = fs::remove_dir_all(&dir);
    }
}
