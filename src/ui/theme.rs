//! Hệ thống giao diện và bảng màu chủ đề cho Zalux (GPUI).
//!
//! Hỗ trợ **Obsidian Dark**, **OLED Black** và **Light**, chuyển đổi tức thì
//! cùng với đồng bộ `gpui_component::ThemeMode`.

pub(crate) mod custom_font;

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use gpui::{App, FontFallbacks, Hsla, Window, WindowAppearance};
use gpui_component::{Theme, ThemeMode};

/// Phông chữ hệ thống mặc định sắc nét chuẩn bản địa (giống Chrome / Antigravity):
/// - Windows: `"Segoe UI"` (TrueType hinting gốc cho DirectWrite / ClearType)
/// - macOS: `".AppleSystemUIFont"` (SF Pro)
/// - Linux: `"Inter"`
#[cfg(target_os = "windows")]
pub const NATIVE_UI_FONT_FAMILY: &str = "Segoe UI";
#[cfg(target_os = "macos")]
pub const NATIVE_UI_FONT_FAMILY: &str = ".AppleSystemUIFont";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub const NATIVE_UI_FONT_FAMILY: &str = "Inter";

static SYSTEM_LIGHT_APPEARANCE: AtomicBool = AtomicBool::new(false);
static OLED_DARK: AtomicBool = AtomicBool::new(false);

pub fn set_oled_dark(enabled: bool) {
    OLED_DARK.store(enabled, Ordering::Relaxed);
}

// 0 = unsynced, 1 = dark, 2 = light, 3 = OLED
static SYNCED_THEME_STATE: AtomicU8 = AtomicU8::new(0);
// 0 = system (native), 1 = Inter, 2 = Be Vietnam Pro, 3 = custom
static ACTIVE_FONT_PREF: AtomicU8 = AtomicU8::new(0);
/// Màu chủ đạo đang kích hoạt (`0x00RRGGBB`, `0xFF00_0000` = dùng mặc định Zalo Blue).
const DEFAULT_PRIMARY_SENTINEL: u32 = 0xFF00_0000;
static ACTIVE_PRIMARY_RGB: AtomicU32 = AtomicU32::new(DEFAULT_PRIMARY_SENTINEL);
static SYNCED_PRIMARY_RGB: AtomicU32 = AtomicU32::new(u32::MAX);

/// Bộ màu chủ đạo (Primary) dựng sẵn cho Thiết lập -> Giao diện & hiển thị.
pub const PRIMARY_PRESETS: &[(&str, &str, &str)] = &[
    ("#0b7cff", "Xanh Zalo", "Zalo Blue"),
    ("#10b981", "Ngọc lục bảo", "Emerald"),
    ("#8b5cf6", "Tím oải hương", "Violet"),
    ("#f97316", "Cam năng động", "Tangerine"),
    ("#e11d48", "Đỏ hồng", "Crimson Rose"),
    ("#06b6d4", "Xanh ngọc", "Cyan"),
    ("#eab308", "Vàng nắng", "Sunburst"),
];

/// Giải mã chuỗi mã màu hex (`#rrggbb`, `rrggbb`, `#rgb`) thành RGB 24-bit.
pub fn parse_hex_rgb(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let s = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if s.len() == 6 {
        u32::from_str_radix(s, 16).ok()
    } else if s.len() == 3 {
        let mut out = 0u32;
        for ch in s.chars() {
            let d = ch.to_digit(16)?;
            out = (out << 8) | (d << 4) | d;
        }
        Some(out)
    } else {
        None
    }
}

/// Cập nhật màu chủ đạo toàn cục từ cấu hình (`"#0b7cff"` hoặc mã `#rrggbb` bất kỳ).
pub fn set_primary_color(raw: &str) {
    let next = match parse_hex_rgb(raw) {
        Some(rgb) if rgb != 0x0b7cff => rgb & 0x00ff_ffff,
        _ => DEFAULT_PRIMARY_SENTINEL,
    };
    ACTIVE_PRIMARY_RGB.store(next, Ordering::Relaxed);
}

/// Mã RGB 24-bit của màu chủ đạo hiện hành (trả về mặc định Zalo Blue nếu chưa tuỳ chỉnh).
#[inline]
pub fn current_primary_rgb(is_light: bool) -> u32 {
    let v = ACTIVE_PRIMARY_RGB.load(Ordering::Relaxed);
    if v == DEFAULT_PRIMARY_SENTINEL {
        if is_light { 0x0068ff } else { 0x0b7cff }
    } else {
        v & 0x00ff_ffff
    }
}

/// Chuyển màu RGB 24-bit sang hệ HSV (`h`: `0.0..360.0`, `s`: `0.0..=1.0`, `v`: `0.0..=1.0`).
pub fn rgb_to_hsv(rgb: u32) -> (f32, f32, f32) {
    let r = (((rgb >> 16) & 0xff) as f32) / 255.0;
    let g = (((rgb >> 8) & 0xff) as f32) / 255.0;
    let b = ((rgb & 0xff) as f32) / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let h = if delta <= 1e-6 {
        0.0
    } else if (max - r).abs() <= 1e-6 {
        60.0 * (((g - b) / delta).rem_euclid(6.0))
    } else if (max - g).abs() <= 1e-6 {
        60.0 * (((b - r) / delta) + 2.0)
    } else {
        60.0 * (((r - g) / delta) + 4.0)
    };
    let s = if max <= 1e-6 { 0.0 } else { delta / max };
    (h, s, max)
}

/// Chuyển hệ màu HSV (`h`: `0.0..360.0`, `s`: `0.0..=1.0`, `v`: `0.0..=1.0`) về RGB 24-bit.
pub fn hsv_to_rgb(h: f32, s: f32, v: f32) -> u32 {
    let h = if h.is_finite() { h.rem_euclid(360.0) } else { 0.0 };
    let s = if s.is_finite() { s.clamp(0.0, 1.0) } else { 0.0 };
    let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    let r = ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u32;
    let g = ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u32;
    let b = ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u32;
    (r << 16) | (g << 8) | b
}

/// Pha trộn tuyến tính hai màu RGB 24-bit (`t = 0.0 -> a`, `t = 1.0 -> b`).
#[inline]
pub fn mix_rgb(a: u32, b: u32, t: f32) -> u32 {
    let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
    let ar = ((a >> 16) & 0xff) as f32;
    let ag = ((a >> 8) & 0xff) as f32;
    let ab = (a & 0xff) as f32;
    let br = ((b >> 16) & 0xff) as f32;
    let bg = ((b >> 8) & 0xff) as f32;
    let bb = (b & 0xff) as f32;
    let r = (ar + (br - ar) * t).round().clamp(0.0, 255.0) as u32;
    let g = (ag + (bg - ag) * t).round().clamp(0.0, 255.0) as u32;
    let bl = (ab + (bb - ab) * t).round().clamp(0.0, 255.0) as u32;
    (r << 16) | (g << 8) | bl
}

/// Độ chói tương đối chuẩn WCAG 2.1 (`0.0` đen tuyệt đối .. `1.0` trắng tuyệt đối).
#[inline]
pub fn relative_luminance(rgb: u32) -> f32 {
    fn lin(c: u32) -> f32 {
        let s = (c as f32) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    let r = lin((rgb >> 16) & 0xff);
    let g = lin((rgb >> 8) & 0xff);
    let b = lin(rgb & 0xff);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// Chọn màu chữ/icon đối lập tương phản cao trên nền `bg_rgb`:
/// nền sáng (`L > 0.24`) dùng mực tối `#0b1220`, nền đậm dùng trắng `#ffffff`.
#[inline]
pub fn contrast_ink_rgb(bg_rgb: u32) -> u32 {
    if relative_luminance(bg_rgb) > 0.24 {
        0x0b1220
    } else {
        0xffffff
    }
}

/// Trả về `Hsla` chữ/icon đối lập cho bất kỳ màu nền RGB 24-bit nào.
#[inline]
pub fn contrast_ink_for_rgb(bg_rgb: u32) -> Hsla {
    hex(contrast_ink_rgb(bg_rgb))
}

/// Tự động hiệu chỉnh sắc độ chữ/icon màu `rgb` để luôn rõ nét trên nền Dark hoặc Light.
pub fn readable_accent_fg_rgb(rgb: u32, is_dark: bool) -> u32 {
    let mut cur = rgb & 0x00ff_ffff;
    if is_dark {
        for _ in 0..8 {
            if relative_luminance(cur) >= 0.34 {
                break;
            }
            cur = mix_rgb(cur, 0xffffff, 0.22);
        }
    } else {
        for _ in 0..8 {
            if relative_luminance(cur) <= 0.22 {
                break;
            }
            cur = mix_rgb(cur, 0x0b1220, 0.22);
        }
    }
    cur
}

/// Cập nhật lựa chọn phông chữ toàn cục.
pub fn set_ui_font_pref(pref: &str) {
    let code = match pref.trim() {
        "inter" => 1,
        "be_vietnam_pro" => 2,
        key if custom_font::is_custom(key) => 3,
        _ => 0,
    };
    ACTIVE_FONT_PREF.store(code, Ordering::Relaxed);
}

/// Tên họ phông chữ đang áp dụng cho mọi cửa sổ GPUI.
#[inline]
pub fn current_ui_font_family() -> gpui::SharedString {
    match ACTIVE_FONT_PREF.load(Ordering::Relaxed) {
        1 => "Inter".into(),
        2 => "Be Vietnam Pro".into(),
        3 => custom_font::family().unwrap_or_else(|| NATIVE_UI_FONT_FAMILY.into()),
        _ => NATIVE_UI_FONT_FAMILY.into(),
    }
}

/// Nạp sẵn 8 face tĩnh OFL (4 Inter + 4 Be Vietnam Pro) để người dùng đổi phông tức thì
/// trong Cài đặt → Chung mà không phụ thuộc font cài sẵn trên máy.
pub fn bundled_ui_fonts() -> Vec<Cow<'static, [u8]>> {
    vec![
        Cow::Borrowed(include_bytes!("../../assets/fonts/Inter-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../../assets/fonts/Inter-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../../assets/fonts/Inter-SemiBold.ttf")),
        Cow::Borrowed(include_bytes!("../../assets/fonts/Inter-Bold.ttf")),
        Cow::Borrowed(include_bytes!("../../assets/fonts/BeVietnamPro-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../../assets/fonts/BeVietnamPro-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../../assets/fonts/BeVietnamPro-SemiBold.ttf")),
        Cow::Borrowed(include_bytes!("../../assets/fonts/BeVietnamPro-Bold.ttf")),
    ]
}

/// Shared emoji & symbol fallback chain prioritizing the synthesized Zalo Emoji `sbix` font.
pub fn emoji_font_fallbacks() -> FontFallbacks {
    let mut families = vec![
        "Zalo Emoji".into(),
        "Segoe UI Emoji".into(),
        "Twemoji".into(),
        "Twitter Color Emoji".into(),
        "Apple Color Emoji".into(),
        "Noto Emoji".into(),
        "Noto Sans Symbols 2".into(),
        "Noto Sans Symbols".into(),
        "Symbola".into(),
    ];
    if ACTIVE_FONT_PREF.load(Ordering::Relaxed) == 3 {
        // DirectWrite chỉ tìm phông dự phòng trong bộ phông của hệ thống.
        #[cfg(target_os = "windows")]
        families.push("Segoe UI".into());
        #[cfg(not(target_os = "windows"))]
        families.push("Be Vietnam Pro".into());
    }
    FontFallbacks::from_fonts(families)
}

/// Update the cached OS appearance so `"system"` theme resolves dynamically to light or dark.
pub fn sync_window_appearance(appearance: WindowAppearance) -> bool {
    let is_light = matches!(
        appearance,
        WindowAppearance::Light | WindowAppearance::VibrantLight
    );
    SYSTEM_LIGHT_APPEARANCE.swap(is_light, Ordering::Relaxed) != is_light
}

/// Chuyển mã màu RGB 24-bit (vd `0x070a10`) thành `gpui::Hsla` (alpha = 1.0).
#[inline]
pub fn hex(v: u32) -> Hsla {
    gpui::rgb(v).into()
}

/// Chuyển mã màu RGB 24-bit kèm độ mờ `a` (`0.0..=1.0`) thành `gpui::Hsla`.
#[inline]
pub fn hexa(v: u32, a: f32) -> Hsla {
    let mut c = gpui::rgb(v);
    c.a = a.clamp(0.0, 1.0);
    c.into()
}

/// Bảng màu toàn cục Zalux.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub is_dark: bool,
    pub is_oled: bool,
    pub control_track: Hsla,
    pub bg: Hsla,
    pub bg2: Hsla,
    pub rail: Hsla,
    pub rail_fg: Hsla,
    pub rail_ink_rgb: u32,
    pub rail_ink: Hsla,
    pub rail_hover: Hsla,
    pub rail_active: Hsla,
    pub panel2: Hsla,
    pub chat_bg: Hsla,
    pub surface: Hsla,
    pub surface2: Hsla,
    pub surface3: Hsla,
    pub glass: Hsla,
    pub border: Hsla,
    pub line_soft: Hsla,
    pub border_strong: Hsla,
    pub pinned_bg: Hsla,
    pub composer_bg: Hsla,
    pub hover_subtle: Hsla,
    pub text: Hsla,
    pub text2: Hsla,
    pub muted: Hsla,
    pub faint: Hsla,
    pub accent_rgb: u32,
    pub accent: Hsla,
    pub accent2: Hsla,
    pub accent_fg: Hsla,
    pub accent_soft: Hsla,
    pub accent_border: Hsla,
    pub accent_ink: Hsla,
    pub accent_grad_start: Hsla,
    pub accent_grad_end: Hsla,
    pub accent_grad_hover_start: Hsla,
    pub accent_grad_hover_end: Hsla,
    pub badge: Hsla,
    pub green: Hsla,
    pub mine: Hsla,
    pub mine_border: Hsla,
    pub danger: Hsla,
    pub star: Hsla,
    pub amber: Hsla,
    pub overlay: Hsla,
}

/// Alias tương thích cho các module tham chiếu `ThemePalette`.
#[allow(dead_code)]
pub type ThemePalette = Palette;

/// Returns whether the configured theme (`"light"`, `"dark"`, or `"system"`) resolves to light mode.
#[inline]
pub fn is_light_theme(theme: &str) -> bool {
    let t = theme.trim();
    t.eq_ignore_ascii_case("light")
        || (t.eq_ignore_ascii_case("system") && SYSTEM_LIGHT_APPEARANCE.load(Ordering::Relaxed))
}

/// Bảng màu Obsidian Dark (mặc định).
pub fn dark_palette() -> Palette {
    let is_default = ACTIVE_PRIMARY_RGB.load(Ordering::Relaxed) == DEFAULT_PRIMARY_SENTINEL;
    let acc_rgb = current_primary_rgb(false);
    let acc2_rgb = if is_default {
        0x3f9bff
    } else {
        mix_rgb(acc_rgb, 0xffffff, 0.20)
    };
    let acc_fg_rgb = if is_default {
        0x7cb9ff
    } else {
        readable_accent_fg_rgb(acc_rgb, true)
    };
    let ink_rgb = contrast_ink_rgb(acc_rgb);
    let mine_rgb = if is_default {
        0x173e73
    } else {
        mix_rgb(0x0d1524, acc_rgb, 0.30)
    };
    let mine_bd_rgb = if is_default {
        0x60a8ff
    } else {
        mix_rgb(acc_rgb, 0xffffff, 0.25)
    };
    let (g0, g1, gh0, gh1) = if is_default {
        (0x1fa2ff, 0x1d4ed8, 0x38b6ff, 0x2563eb)
    } else {
        (
            mix_rgb(acc_rgb, 0xffffff, 0.16),
            mix_rgb(acc_rgb, 0x0b1220, 0.22),
            mix_rgb(acc_rgb, 0xffffff, 0.26),
            mix_rgb(acc_rgb, 0x0b1220, 0.12),
        )
    };

    Palette {
        is_dark: true,
        is_oled: false,
        control_track: hexa(0x080c14, 0.55),
        bg: hex(0x070a10),
        bg2: hex(0x0b0f17),
        rail: hex(0x07090f),
        rail_fg: hex(0x8a97ad),
        rail_ink_rgb: 0xffffff,
        rail_ink: hex(0xffffff),
        rail_hover: hexa(0xffffff, 0.07),
        rail_active: hexa(acc_rgb, 0.17),
        panel2: hex(0x121826),
        chat_bg: hex(0x080c13),
        surface: hex(0x111622),
        surface2: hex(0x161d2b),
        surface3: hex(0x1e283b),
        glass: hexa(0x0e131e, 0.96),
        border: hexa(0xffffff, 0.085),
        line_soft: hexa(0xffffff, 0.055),
        border_strong: hexa(0xffffff, 0.16),
        pinned_bg: hexa(0x101724, 0.82),
        composer_bg: hexa(0x121927, 0.86),
        hover_subtle: hexa(0xffffff, 0.065),
        text: hex(0xeef3fb),
        text2: hex(0xbcc7d9),
        muted: hex(0x8a97ad),
        faint: hex(0x6f7c93),
        accent_rgb: acc_rgb,
        accent: hex(acc_rgb),
        accent2: hex(acc2_rgb),
        accent_fg: hex(acc_fg_rgb),
        accent_soft: hexa(acc_rgb, 0.16),
        accent_border: hexa(acc2_rgb, 0.32),
        accent_ink: hex(ink_rgb),
        accent_grad_start: hex(g0),
        accent_grad_end: hex(g1),
        accent_grad_hover_start: hex(gh0),
        accent_grad_hover_end: hex(gh1),
        badge: hex(0xff3b3b),
        green: hex(0x22c55e),
        mine: hex(mine_rgb),
        mine_border: hexa(mine_bd_rgb, 0.30),
        danger: hex(0xf05d67),
        star: hex(0xeab954),
        amber: hex(0xf59e0b),
        overlay: hexa(0x03060c, 0.68),
    }
}

/// Nền chính tắt hẳn điểm ảnh OLED. Các lớp nổi và tin nhắn giữ độ tương phản riêng.
fn oled_palette() -> Palette {
    let dark = dark_palette();
    let black = hex(0x000000);
    Palette {
        is_oled: true,
        bg: black,
        bg2: black,
        rail: black,
        chat_bg: black,
        panel2: black,
        glass: black,
        control_track: black,
        rail_fg: hex(0xa6a6ab),
        rail_hover: hexa(0xffffff, 0.10),
        rail_active: hexa(dark.accent_rgb, 0.24),
        surface: hex(0x101011),
        surface2: hex(0x1b1b1e),
        surface3: hex(0x2b2b30),
        pinned_bg: hex(0x101011),
        composer_bg: hex(0x101011),
        hover_subtle: hexa(0xffffff, 0.09),
        border: hexa(0xffffff, 0.12),
        border_strong: hexa(0xffffff, 0.23),
        line_soft: hexa(0xffffff, 0.08),
        text: hex(0xf2f2f4),
        text2: hex(0xcdcdd2),
        muted: hex(0xa3a3aa),
        faint: hex(0x8a8a91),
        mine: hex(mix_rgb(0x101114, dark.accent_rgb, 0.32)),
        overlay: hexa(0x000000, 0.75),
        ..dark
    }
}

/// Chỉ nội suy nền của hộp Thiết lập trong lúc xoay biểu tượng OLED.
pub(super) fn transition_oled_surfaces(mut pal: Palette, level: f32) -> Palette {
    let (slate, oled) = if pal.is_oled {
        (dark_palette(), pal)
    } else {
        (pal, oled_palette())
    };
    let mix = |from: Hsla, to: Hsla| {
        from.alpha(1.0)
            .blend(to.alpha(level))
            .alpha(from.a + (to.a - from.a) * level)
    };
    pal.glass = mix(slate.glass, oled.glass);
    pal.control_track = mix(slate.control_track, oled.control_track);
    pal.surface = mix(slate.surface, oled.surface);
    pal.surface2 = mix(slate.surface2, oled.surface2);
    pal.surface3 = mix(slate.surface3, oled.surface3);
    pal
}

/// Bảng màu giao diện Sáng (Light Theme).
pub fn light_palette() -> Palette {
    let is_default = ACTIVE_PRIMARY_RGB.load(Ordering::Relaxed) == DEFAULT_PRIMARY_SENTINEL;
    let acc_rgb = current_primary_rgb(true);
    let acc2_rgb = if is_default {
        0x1877ff
    } else {
        mix_rgb(acc_rgb, 0x0b1220, 0.10)
    };
    let acc_fg_rgb = if is_default {
        0x005ae0
    } else {
        readable_accent_fg_rgb(acc_rgb, false)
    };
    let ink_rgb = contrast_ink_rgb(acc_rgb);
    let rail_rgb = if is_default {
        0x0068ff
    } else {
        mix_rgb(acc_rgb, 0x0b1220, 0.06)
    };
    let rail_ink = contrast_ink_rgb(rail_rgb);
    let mine_rgb = if is_default {
        0xe5f1ff
    } else {
        mix_rgb(0xffffff, acc_rgb, 0.13)
    };
    let (g0, g1, gh0, gh1) = if is_default {
        (0x1fa2ff, 0x1d4ed8, 0x38b6ff, 0x2563eb)
    } else {
        (
            mix_rgb(acc_rgb, 0xffffff, 0.14),
            mix_rgb(acc_rgb, 0x0b1220, 0.20),
            mix_rgb(acc_rgb, 0xffffff, 0.24),
            mix_rgb(acc_rgb, 0x0b1220, 0.10),
        )
    };

    Palette {
        is_dark: false,
        is_oled: false,
        control_track: hex(0xf4f4f2),
        bg: hex(0xf4f4f2),
        bg2: hex(0xffffff),
        rail: hex(rail_rgb),
        rail_fg: hexa(rail_ink, 0.86),
        rail_ink_rgb: rail_ink,
        rail_ink: hex(rail_ink),
        rail_hover: hexa(rail_ink, 0.14),
        rail_active: hexa(rail_ink, 0.22),
        panel2: hex(0xf7f7f5),
        chat_bg: hex(0xecebe7),
        surface: hex(0xffffff),
        surface2: hex(0xf4f4f2),
        surface3: hex(0xe8e8e5),
        glass: hexa(0xffffff, 0.96),
        border: hexa(0x0f172a, 0.10),
        line_soft: hexa(0x0f172a, 0.06),
        border_strong: hexa(0x0f172a, 0.18),
        pinned_bg: hex(0xf1f5f9),
        composer_bg: hex(0xffffff),
        hover_subtle: hexa(0x0f172a, 0.06),
        text: hex(0x111827),
        text2: hex(0x374151),
        muted: hex(0x6b7280),
        faint: hex(0x8c95a3),
        accent_rgb: acc_rgb,
        accent: hex(acc_rgb),
        accent2: hex(acc2_rgb),
        accent_fg: hex(acc_fg_rgb),
        accent_soft: hexa(acc_rgb, 0.11),
        accent_border: hexa(acc_rgb, 0.26),
        accent_ink: hex(ink_rgb),
        accent_grad_start: hex(g0),
        accent_grad_end: hex(g1),
        accent_grad_hover_start: hex(gh0),
        accent_grad_hover_end: hex(gh1),
        badge: hex(0xff3b3b),
        green: hex(0x16a34a),
        mine: hex(mine_rgb),
        mine_border: hexa(acc_rgb, 0.20),
        danger: hex(0xd92d20),
        star: hex(0xd97706),
        amber: hex(0xd97706),
        overlay: hexa(0x0f172a, 0.42),
    }
}

/// Trả về bảng màu ứng với `shell_settings.theme` (`"light"` | `"dark"` | `"system"`).
pub fn palette(theme: &str) -> Palette {
    if is_light_theme(theme) {
        light_palette()
    } else if OLED_DARK.load(Ordering::Relaxed) {
        oled_palette()
    } else {
        dark_palette()
    }
}

/// Đồng bộ chế độ sáng/tối của `gpui_component::Theme` khớp với `shell_settings.theme`.
///
/// An toàn để gọi nhiều lần: chỉ gọi `Theme::change` khi `mode` thực sự thay đổi
/// nhằm tránh làm mới cửa sổ thừa mỗi frame.
pub fn sync_gpui_component_theme(theme: &str, window: Option<&mut Window>, cx: &mut App) {
    if let Some(win) = window.as_deref() {
        sync_window_appearance(win.appearance());
    }
    let light = is_light_theme(theme);
    let target = if light {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    let target_tag: u8 = if light { 2 } else if OLED_DARK.load(Ordering::Relaxed) { 3 } else { 1 };
    let mode_changed = cx
        .try_global::<Theme>()
        .map(|t| t.mode != target)
        .unwrap_or(true);
    if mode_changed {
        Theme::change(target, window, cx);
    }
    let active_font = current_ui_font_family();
    let active_primary = ACTIVE_PRIMARY_RGB.load(Ordering::Relaxed);
    if cx.has_global::<Theme>()
        && (mode_changed
            || SYNCED_THEME_STATE.load(Ordering::Relaxed) != target_tag
            || SYNCED_PRIMARY_RGB.load(Ordering::Relaxed) != active_primary
            || Theme::global(cx).font_family != active_font
            || Theme::global(cx).font_size != super::zoom::px(16.0))
    {
        let pal = palette(theme);
        Theme::update(cx, |th| {
            th.font_family = active_font;
            th.font_size = super::zoom::px(16.0);
            th.mono_font_size = super::zoom::px(13.0);
            apply_component_palette(th, pal);
        });
        SYNCED_THEME_STATE.store(target_tag, Ordering::Relaxed);
        SYNCED_PRIMARY_RGB.store(active_primary, Ordering::Relaxed);
    }
}

fn selection_contrast(bg: Hsla, selection: Hsla) -> f32 {
    let luminance = |color: Hsla| {
        let rgb = color.to_rgb();
        let byte = |channel: f32| (channel * 255.0).round() as u32;
        relative_luminance((byte(rgb.r) << 16) | (byte(rgb.g) << 8) | byte(rgb.b))
    };
    let a = luminance(bg);
    let b = luminance(bg.blend(selection));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn text_selection_color(pal: &Palette) -> Hsla {
    // Đo sau khi pha lên cả hai nền tin nhắn. Ngưỡng thấp hơn một chút
    // so với độ tương phản của vùng chọn xanh mặc định (khoảng 1.15:1).
    let incoming = if pal.is_dark { pal.surface2 } else { pal.surface };
    if [incoming, pal.mine]
        .into_iter()
        .any(|bg| selection_contrast(bg, pal.accent_soft) < 1.14)
    {
        pal.accent_fg.alpha(0.22)
    } else {
        pal.accent_soft
    }
}

fn apply_component_palette(th: &mut Theme, pal: Palette) {
    let c = &mut th.colors;
    c.background = pal.bg;
    c.foreground = pal.text;
    c.border = pal.border;
    c.input = pal.border_strong;
    c.ring = pal.accent;
    c.caret = pal.accent_fg;
    c.selection = text_selection_color(&pal);
    c.accent = pal.surface3;
    c.accent_foreground = pal.text;
    c.muted = pal.surface2;
    c.muted_foreground = pal.muted;
    c.popover = pal.surface;
    c.popover_foreground = pal.text;
    c.primary = pal.accent;
    c.primary_hover = pal.accent2;
    c.primary_active = pal.accent;
    c.primary_foreground = pal.accent_ink;
    c.secondary = pal.surface2;
    c.secondary_hover = pal.surface3;
    c.secondary_active = pal.surface3;
    c.secondary_foreground = pal.text2;
    c.danger = pal.danger;
    c.danger_hover = pal.danger;
    c.danger_active = pal.danger;
    c.danger_foreground = hex(0xffffff);
    c.link = pal.accent_fg;
    c.link_hover = pal.accent2;
    c.link_active = pal.accent;
    c.list = pal.bg2;
    c.list_hover = pal.hover_subtle;
    c.list_active = pal.accent_soft;
    c.list_active_border = pal.accent;
    c.sidebar = pal.bg2;
    c.sidebar_foreground = pal.text;
    c.sidebar_border = pal.border;
    c.sidebar_accent = pal.surface2;
    c.sidebar_accent_foreground = pal.text;
    c.scrollbar = gpui::transparent_black();
    c.scrollbar_thumb = if pal.is_dark {
        hexa(0x94a3b8, 0.28)
    } else {
        hexa(0x0f172a, 0.22)
    };
    c.scrollbar_thumb_hover = if pal.is_dark {
        hexa(0xb8c5d9, 0.44)
    } else {
        hexa(0x0f172a, 0.38)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oled_uses_black_panels_and_distinct_message_surfaces() {
        let pal = oled_palette();
        assert!(pal.is_dark && pal.is_oled);
        for bg in [pal.bg, pal.bg2, pal.rail, pal.chat_bg, pal.panel2, pal.glass] {
            assert_eq!(bg, hex(0));
        }
        assert_ne!(pal.surface2, pal.chat_bg);
        assert_ne!(pal.mine, pal.surface2);
        assert_ne!(dark_palette().chat_bg, pal.chat_bg);
        assert!(!palette("light").is_oled);
    }

    #[test]
    fn palette_switches_dark_and_light() {
        let d = palette("dark");
        let l = palette("light");
        assert!(d.is_dark);
        assert!(!l.is_dark);
        assert_ne!(d.bg, l.bg);
        assert_ne!(d.chat_bg, l.chat_bg);
        assert_ne!(d.mine, l.mine);
    }

    #[test]
    fn selection_stays_visible_when_primary_matches_message_background() {
        // Chỉ đổi bản sao bảng màu để không ảnh hưởng các test chạy song song.
        for (mut pal, primary, mine) in [
            (light_palette(), 0xffffff, 0xffffff),
            (light_palette(), 0xf0f9ff, 0xfdfeff),
            (dark_palette(), 0x000000, 0x090f19),
            (oled_palette(), 0x1b1b1e, 0x141417),
        ] {
            pal.accent_soft = hexa(primary, pal.accent_soft.a);
            pal.accent_fg = hex(readable_accent_fg_rgb(primary, pal.is_dark));
            pal.mine = hex(mine);
            let incoming = if pal.is_dark { pal.surface2 } else { pal.surface };
            let selection = text_selection_color(&pal);
            for bg in [incoming, pal.mine] {
                assert!(selection_contrast(bg, selection) >= 1.2, "primary #{primary:06x}");
            }
        }
    }

    #[test]
    fn selection_checks_sent_messages_even_when_received_messages_are_clear() {
        let mut pal = light_palette();
        let primary = 0xf13af1;
        pal.accent_soft = hexa(primary, pal.accent_soft.a);
        pal.accent_fg = hex(readable_accent_fg_rgb(primary, false));
        pal.mine = hex(mix_rgb(0xffffff, primary, 0.13));
        assert!(selection_contrast(pal.surface, pal.accent_soft) >= 1.14);
        assert!(selection_contrast(pal.mine, pal.accent_soft) < 1.14);
        assert!(selection_contrast(pal.mine, text_selection_color(&pal)) >= 1.14);
    }

    #[test]
    fn selection_keeps_default_blue_on_all_themes() {
        for pal in [light_palette(), dark_palette(), oled_palette()] {
            assert_eq!(text_selection_color(&pal), pal.accent_soft);
        }
    }

    #[test]
    fn hex_and_hexa_preserve_alpha() {
        let opaque = hex(0x0b7cff);
        assert!((opaque.a - 1.0).abs() < 1e-4);
        let soft = hexa(0x0b7cff, 0.16);
        assert!((soft.a - 0.16).abs() < 1e-4);
    }

    #[test]
    fn system_theme_follows_window_appearance() {
        sync_window_appearance(WindowAppearance::Light);
        assert!(is_light_theme("system"));
        assert!(!palette("system").is_dark);

        sync_window_appearance(WindowAppearance::Dark);
        assert!(!is_light_theme("system"));
        assert!(palette("system").is_dark);
    }

    #[test]
    fn bundled_ui_fonts_are_valid_ttf_faces() {
        set_ui_font_pref("system");
        assert_eq!(current_ui_font_family(), NATIVE_UI_FONT_FAMILY);
        set_ui_font_pref("inter");
        assert_eq!(current_ui_font_family(), "Inter");
        set_ui_font_pref("be_vietnam_pro");
        assert_eq!(current_ui_font_family(), "Be Vietnam Pro");
        set_ui_font_pref("system");
        let fonts = bundled_ui_fonts();
        assert_eq!(fonts.len(), 8);
        for data in fonts {
            assert!(data.len() > 32_768);
            assert!(data.starts_with(&[0x00, 0x01, 0x00, 0x00]));
        }
    }

    #[test]
    fn primary_color_contrast_ink_switches_for_bright_and_dark_hues() {
        assert_eq!(parse_hex_rgb("#0b7cff"), Some(0x0b7cff));
        assert_eq!(parse_hex_rgb("eab308"), Some(0xeab308));
        assert_eq!(parse_hex_rgb("#fff"), Some(0xffffff));
        assert_eq!(parse_hex_rgb("xyz"), None);

        // Màu đậm dùng chữ/icon trắng; màu sáng (kể cả Cam năng động #f97316) dùng mực tối đối lập.
        assert_eq!(contrast_ink_rgb(0x0b7cff), 0xffffff);
        assert_eq!(contrast_ink_rgb(0x8b5cf6), 0xffffff);
        assert_eq!(contrast_ink_rgb(0xe11d48), 0xffffff);
        assert_eq!(contrast_ink_rgb(0xf97316), 0x0b1220);
        assert_eq!(contrast_ink_rgb(0x10b981), 0x0b1220);
        assert_eq!(contrast_ink_rgb(0xeab308), 0x0b1220);
        assert_eq!(contrast_ink_rgb(0x06b6d4), 0x0b1220);
        assert_eq!(contrast_ink_rgb(0xffffff), 0x0b1220);

        // Chặn chuỗi hex giả dạng có dấu `+` hoặc nhiều `#`.
        assert_eq!(parse_hex_rgb("#+12345"), None);
        assert_eq!(parse_hex_rgb("###0b7cff"), None);
        assert_eq!(parse_hex_rgb("+00000"), None);

        // NaN / Inf không làm lệch màu hoặc panic.
        assert_eq!(hsv_to_rgb(f32::NAN, f32::INFINITY, f32::NEG_INFINITY), 0x000000);
        assert_eq!(mix_rgb(0x112233, 0xaabbcc, f32::NAN), 0x112233);

        // Mọi preset màu chủ đạo phải có tỉ lệ tương phản >= 3.5:1 với contrast_ink_rgb.
        for (hex_str, _, _) in PRIMARY_PRESETS {
            let bg = parse_hex_rgb(hex_str).expect("valid preset");
            let ink = contrast_ink_rgb(bg);
            let l1 = relative_luminance(bg);
            let l2 = relative_luminance(ink);
            let ratio = (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05);
            assert!(ratio >= 3.5, "preset {hex_str} contrast ratio too low: {ratio:.2}");
        }

        // Chữ accent trên nền tối luôn đủ sáng, trên nền sáng luôn đủ đậm.
        assert!(relative_luminance(readable_accent_fg_rgb(0x1e3a8a, true)) >= 0.34);
        assert!(relative_luminance(readable_accent_fg_rgb(0xeab308, false)) <= 0.22);

        // Chuyển đổi RGB <-> HSV khứ hồi chính xác.
        for sample in [0x0b7cff, 0x10b981, 0xeab308, 0xe11d48, 0x8b5cf6, 0x06b6d4] {
            let (h, s, v) = rgb_to_hsv(sample);
            let back = hsv_to_rgb(h, s, v);
            let dr = (((sample >> 16) & 0xff) as i32 - ((back >> 16) & 0xff) as i32).abs();
            let dg = (((sample >> 8) & 0xff) as i32 - ((back >> 8) & 0xff) as i32).abs();
            let db = ((sample & 0xff) as i32 - (back & 0xff) as i32).abs();
            assert!(dr <= 1 && dg <= 1 && db <= 1, "hsv roundtrip mismatch: {sample:#08x} vs {back:#08x}");
        }
    }
}
