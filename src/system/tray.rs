//! System tray: StatusNotifierItem (pure DBus qua `ksni`, không GTK/AppIndicator)
//! + context menu + pixel-baked unread badge.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

const TRAY_TITLE: &str = "Zalux";
const ORDERING: Ordering = Ordering::SeqCst;

static BADGE_TOTAL: AtomicI64 = AtomicI64::new(0);
static BADGE_DIRTY: AtomicBool = AtomicBool::new(true);
/// Cờ báo cần dựng lại menu khay hệ thống (khi đổi ngôn ngữ `vi`/`en`).
pub(crate) static MENU_DIRTY: AtomicBool = AtomicBool::new(false);
static TRAY_NOTIFY: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();

fn tray_notify() -> &'static tokio::sync::Notify {
    TRAY_NOTIFY.get_or_init(tokio::sync::Notify::new)
}

pub fn request_rebuild_menu() {
    MENU_DIRTY.store(true, ORDERING);
    tray_notify().notify_one();
}

static FOCUSED: AtomicBool = AtomicBool::new(true);
static TRAY_ALIVE: AtomicBool = AtomicBool::new(false);
static INSTALLED_MS: AtomicI64 = AtomicI64::new(0);
static EVENT_TX: std::sync::OnceLock<crate::system::EventTx> = std::sync::OnceLock::new();

pub const MENU_ECHO_GRACE_MS: i64 = 800;

pub(crate) fn note_installed() {
    INSTALLED_MS.store(super::unix_ms(), ORDERING);
}

pub fn menu_event_is_echo(now_ms: i64) -> bool {
    let t0 = INSTALLED_MS.load(ORDERING);
    if t0 <= 0 {
        return false;
    }
    now_ms.saturating_sub(t0) < MENU_ECHO_GRACE_MS
}

pub fn set_window_focused(focused: bool) {
    FOCUSED.store(focused, ORDERING);
}

pub fn request_show_main() {
    if let Some(tx) = EVENT_TX.get() {
        let _ = tx.send((
            "system-event".to_string(),
            serde_json::json!({ "action": "show-main" }),
        ));
    }
}

pub fn request_open_thread(thread_id: String) {
    if let Some(tx) = EVENT_TX.get() {
        let _ = tx.send((
            "system-event".to_string(),
            serde_json::json!({ "action": "open-thread", "thread_id": thread_id }),
        ));
        return;
    }
    super::notification::fallback_open_thread(&thread_id);
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ShellAction {
    Open,
    Toggle,
    OpenThread(String),
    OpenMessages,
    OpenSync,
    OpenSettings,
    Quit,
}

pub fn set_unread(total: i64) {
    let clamped = total.max(0);
    if BADGE_TOTAL.swap(clamped, Ordering::SeqCst) != clamped {
        BADGE_DIRTY.store(true, Ordering::SeqCst);
        tray_notify().notify_one();
    }
}

pub fn unread_total() -> i64 {
    BADGE_TOTAL.load(Ordering::SeqCst)
}

pub fn window_focused() -> bool {
    FOCUSED.load(Ordering::SeqCst)
}

pub fn tray_available() -> bool {
    TRAY_ALIVE.load(Ordering::SeqCst)
}

fn note_tray_unavailable() {
    if TRAY_ALIVE.swap(false, ORDERING) && !super::is_quitting() {
        if let Some(tx) = EVENT_TX.get() {
            let _ = tx.send((
                "system-event".to_string(),
                serde_json::json!({ "action": "tray-unavailable" }),
            ));
        }
    }
}

pub fn badge_label(count: i64) -> String {
    if count <= 0 {
        String::new()
    } else if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    }
}

pub fn window_title(count: i64) -> String {
    if count <= 0 {
        TRAY_TITLE.to_string()
    } else {
        format!("({count}) {TRAY_TITLE}")
    }
}

// ---------------------------------------------------------------------------
// Pixel bake (pure — không phụ thuộc toolkit, unit test chạy mọi nền tảng)
// ---------------------------------------------------------------------------

fn glyph(ch: char) -> Option<[u8; 5]> {
    #[rustfmt::skip]
    const TABLE: [(char, [u8; 5]); 11] = [
        ('0', [0b111, 0b101, 0b101, 0b101, 0b111]),
        ('1', [0b010, 0b110, 0b010, 0b010, 0b111]),
        ('2', [0b111, 0b001, 0b111, 0b100, 0b111]),
        ('3', [0b111, 0b001, 0b111, 0b001, 0b111]),
        ('4', [0b101, 0b101, 0b111, 0b001, 0b001]),
        ('5', [0b111, 0b100, 0b111, 0b001, 0b111]),
        ('6', [0b111, 0b100, 0b111, 0b101, 0b111]),
        ('7', [0b111, 0b001, 0b010, 0b010, 0b010]),
        ('8', [0b111, 0b101, 0b111, 0b101, 0b111]),
        ('9', [0b111, 0b101, 0b111, 0b001, 0b111]),
        ('+', [0b000, 0b010, 0b111, 0b010, 0b000]),
    ];
    TABLE.iter().find(|(c, _)| *c == ch).map(|(_, g)| *g)
}

#[inline]
fn blend_pixel(buf: &mut [u8], size: usize, x: usize, y: usize, rgba: [u8; 4]) {
    if x >= size || y >= size {
        return;
    }
    let i = (y * size + x) * 4;
    if i + 3 >= buf.len() {
        return;
    }
    let sa = rgba[3] as u32;
    if sa == 0 {
        return;
    }
    let (sr, sg, sb) = (rgba[0] as u32, rgba[1] as u32, rgba[2] as u32);
    let (dr, dg, db, da) = (
        buf[i] as u32,
        buf[i + 1] as u32,
        buf[i + 2] as u32,
        buf[i + 3] as u32,
    );
    let out_a = sa + da * (255 - sa) / 255;
    if out_a == 0 {
        return;
    }
    let mix = |c: u32, d: u32| -> u8 {
        ((c * sa * 255 + d * da * (255 - sa)) / (255 * out_a)).clamp(0, 255) as u8
    };
    buf[i] = mix(sr, dr);
    buf[i + 1] = mix(sg, dg);
    buf[i + 2] = mix(sb, db);
    buf[i + 3] = out_a.clamp(0, 255) as u8;
}

pub fn bake_badge(rgba: &mut [u8], size: usize, label: &str) {
    if label.is_empty() || rgba.len() < size * size * 4 || size == 0 {
        return;
    }
    let chars: Vec<char> = label.chars().collect();
    let scale = if size >= 64 { 2.0 } else { 1.0 };
    let half_span = match chars.len() {
        1 => 0.0,
        2 => 2.0 * scale,
        _ => 4.0 * scale,
    };
    let border_width = 1.2 * scale;
    let zalo_radius = 6.5 * scale;
    let fit_radius = ((size as f64 - 2.0 - 2.0 * half_span - border_width.ceil() - 1.0) / 2.0)
        .max(2.0);
    let badge_radius = zalo_radius.min(fit_radius);
    let cx = size as f64 - badge_radius - half_span - border_width.ceil();
    let cy = badge_radius + border_width.floor();

    let min_y = (cy - badge_radius - border_width - 1.0).max(0.0) as usize;
    let max_y = (cy + badge_radius + border_width + 2.0).min(size as f64) as usize;
    let min_x = (cx - half_span - badge_radius - border_width - 1.0).max(0.0) as usize;
    let max_x = (cx + half_span + badge_radius + border_width + 2.0).min(size as f64) as usize;

    for y in min_y..max_y {
        for x in min_x..max_x {
            let clamped_x = (cx - half_span).max((x as f64).min(cx + half_span));
            let dist = ((x as f64 - clamped_x).powi(2) + (y as f64 - cy).powi(2)).sqrt();
            if dist > badge_radius + border_width + 0.6 {
                continue;
            }
            if dist <= badge_radius - 0.5 {
                blend_pixel(rgba, size, x, y, [239, 56, 56, 255]);
            } else if dist <= badge_radius + 0.5 {
                let t = (dist - (badge_radius - 0.5)) / 1.0;
                let mixv = |a: f64, b: f64| (a * (1.0 - t) + b * t).round() as u8;
                blend_pixel(
                    rgba,
                    size,
                    x,
                    y,
                    [
                        mixv(239.0, 255.0),
                        mixv(56.0, 255.0),
                        mixv(56.0, 255.0),
                        255,
                    ],
                );
            } else {
                let edge_a =
                    ((badge_radius + border_width + 0.6 - dist) * 220.0).clamp(0.0, 255.0) as u8;
                blend_pixel(rgba, size, x, y, [255, 255, 255, edge_a]);
            }
        }
    }

    let glyph_w = (3.0 * scale) as usize;
    let glyph_h = (5.0 * scale) as usize;
    let gap = scale as usize;
    let total_w = chars.len() * glyph_w + (chars.len() - 1) * gap;
    let mut start_x = (cx - total_w as f64 / 2.0).round() as i64;
    let start_y = (cy - glyph_h as f64 / 2.0).round() as i64;
    let glyph_lo = 1i64;
    let glyph_hi = size as i64 - total_w as i64 - 1;
    if glyph_hi >= glyph_lo {
        start_x = start_x.clamp(glyph_lo, glyph_hi);
    }

    for ch in &chars {
        if let Some(rows) = glyph(*ch) {
            for ry in 0..5usize {
                for rx in 0..3usize {
                    if (rows[ry] >> (2 - rx)) & 1 == 0 {
                        continue;
                    }
                    let sx = scale as usize;
                    for py in 0..sx {
                        for px in 0..sx {
                            let x = start_x + (rx * sx + px) as i64;
                            let y = start_y + (ry * sx + py) as i64;
                            if x < 0 || y < 0 {
                                continue;
                            }
                            blend_pixel(rgba, size, x as usize, y as usize, [255, 255, 255, 255]);
                        }
                    }
                }
            }
        }
        start_x += (glyph_w + gap) as i64;
    }
}

/// Cỡ nguồn icon tray cho Linux SNI (chuẩn ô tray nhỏ của panel ~22-24px).
/// Windows query `SM_CXSMICON` theo DPI nên không dùng hằng này.
pub const TRAY_ICON_SIZE: usize = 24;
pub const WINDOW_ICON_SIZE: usize = 64;
/// Tỉ lệ artwork chiếm trong ô tray — inset nhẹ để icon "thở", đồng bộ chuẩn
/// inset với Dock macOS (#88: artwork 412/512 ≈ 80% canvas; tray ô nhỏ nên
/// inset nhẹ hơn). Lượng trống này làm tray không nhìn "to/khít" quá.
pub const TRAY_ARTWORK_RATIO: f32 = 0.92;

pub fn base_icon_rgba(size: usize) -> Option<(Vec<u8>, usize)> {
    let img = image::load_from_memory(include_bytes!("../../assets/zalux.png"))
        .ok()?
        .to_rgba8();
    let resized = image::imageops::resize(
        &img,
        size as u32,
        size as u32,
        image::imageops::FilterType::Triangle,
    );
    Some((resized.into_raw(), size))
}

/// Icon tray: artwork chiếm `TRAY_ARTWORK_RATIO` của ô, căn giữa trên canvas
/// trong suốt (inset đều 4 cạnh). Dùng chung cho Windows tray + Linux SNI để
/// chuẩn hình thể nhất quán với Dock macOS (#88).
pub fn tray_icon_rgba(size: usize) -> Option<(Vec<u8>, usize)> {
    let art = ((size as f32 * TRAY_ARTWORK_RATIO).round() as usize).clamp(8, size);
    let img = image::load_from_memory(include_bytes!("../../assets/zalux.png"))
        .ok()?
        .to_rgba8();
    let resized = image::imageops::resize(
        &img,
        art as u32,
        art as u32,
        image::imageops::FilterType::Triangle,
    );
    let mut canvas = vec![0u8; size.saturating_mul(size).saturating_mul(4)];
    let off = (size - art) / 2;
    let stride = size * 4;
    let raw = resized.into_raw();
    for y in 0..art {
        let dst = (y + off) * stride + off * 4;
        let src = y * art * 4;
        canvas[dst..dst + art * 4].copy_from_slice(&raw[src..src + art * 4]);
    }
    Some((canvas, size))
}

/// Chuyển RGBA sang BGRA premultiplied alpha cho `CreateDIBSection` 32bpp trên Win32.
#[allow(dead_code)]
pub fn rgba_to_premultiplied_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut bgra = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        let a = px[3] as u32;
        let pm = |c: u8| ((c as u32 * a + 127) / 255) as u8;
        bgra.push(pm(px[2]));
        bgra.push(pm(px[1]));
        bgra.push(pm(px[0]));
        bgra.push(px[3]);
    }
    bgra
}

#[cfg(target_os = "linux")]
mod platform {
    use ksni::TrayMethods;
    use serde_json::json;
    use tracing::warn;

    use super::{
        BADGE_DIRTY, EVENT_TX, MENU_DIRTY, ORDERING, TRAY_ALIVE, TRAY_ICON_SIZE, badge_label,
        bake_badge, menu_event_is_echo, note_installed, tray_icon_rgba, tray_notify, unread_total,
        window_title,
    };
    use crate::i18n::{Lang, t};
    use crate::system::{EventTx, window_state};

    fn rgba_to_argb32(rgba: &[u8]) -> Vec<u8> {
        let mut argb = Vec::with_capacity(rgba.len());
        for px in rgba.chunks_exact(4) {
            argb.push(px[3]);
            argb.push(px[0]);
            argb.push(px[1]);
            argb.push(px[2]);
        }
        argb
    }

    struct ZaluxTray {
        base_rgba: Vec<u8>,
        size: usize,
        unread: i64,
        event_tx: EventTx,
    }

    impl ZaluxTray {
        fn emit(&self, payload: serde_json::Value) {
            if menu_event_is_echo(crate::system::unix_ms()) {
                return;
            }
            if self.event_tx.send(("system-event".to_string(), payload)).is_err() {
                warn!("[shell] event pump đã đóng — bỏ qua system-event");
            }
        }
    }

    impl ksni::Tray for ZaluxTray {
        fn id(&self) -> String {
            "zalux-r".to_string()
        }

        fn title(&self) -> String {
            window_title(self.unread)
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            let mut rgba = self.base_rgba.clone();
            let lbl = badge_label(self.unread);
            if !lbl.is_empty() {
                bake_badge(&mut rgba, self.size, &lbl);
            }
            vec![ksni::Icon {
                width: self.size as i32,
                height: self.size as i32,
                data: rgba_to_argb32(&rgba),
            }]
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            self.emit(json!({ "action": "show-main" }));
        }

        fn secondary_activate(&mut self, _x: i32, _y: i32) {
            self.emit(json!({ "action": "show-main" }));
        }

        fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
            super::note_tray_unavailable();
            true
        }

        fn watcher_online(&self) {
            TRAY_ALIVE.store(true, ORDERING);
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            use ksni::menu::*;
            let settings = window_state::settings();
            let lang = Lang::from_code(&settings.lang);
            vec![
                StandardItem {
                    label: t(lang, "Mở Zalux", "Open Zalux").to_string(),
                    activate: Box::new(|this: &mut Self| {
                        this.emit(json!({ "action": "show-main" }));
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: t(lang, "Cài đặt", "Settings").to_string(),
                    activate: Box::new(|this: &mut Self| {
                        this.emit(json!({ "action": "open-settings" }));
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: t(lang, "Thoát", "Quit").to_string(),
                    activate: Box::new(|this: &mut Self| {
                        crate::system::mark_quitting();
                        this.emit(json!({ "action": "quit" }));
                        // Lưới an toàn: trên Wayland khi 0 cửa sổ đang mở, calloop có thể không
                        // thoát ngay sau `cx.quit()`. Chờ ngắn cho App lưu hình học rồi thoát hẳn.
                        std::thread::spawn(|| {
                            std::thread::sleep(std::time::Duration::from_millis(350));
                            std::process::exit(0);
                        });
                    }),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub fn install(event_tx: EventTx) {
        let _ = EVENT_TX.set(event_tx.clone());
        let Some((base_rgba, size)) = tray_icon_rgba(TRAY_ICON_SIZE) else {
            return;
        };
        let tray = ZaluxTray {
            base_rgba,
            size,
            unread: unread_total(),
            event_tx,
        };
        crate::app::tokio_rt().spawn(async move {
            match tray.spawn().await {
                Ok(handle) => {
                    TRAY_ALIVE.store(true, ORDERING);
                    note_installed();
                    let notify = tray_notify();
                    loop {
                        notify.notified().await;
                        let badge_dirty = BADGE_DIRTY.swap(false, ORDERING);
                        let menu_dirty = MENU_DIRTY.swap(false, ORDERING);
                        if badge_dirty || menu_dirty {
                            let u = unread_total();
                            if handle
                                .update(move |t| {
                                    t.unread = u;
                                })
                                .await
                                .is_none()
                            {
                                super::note_tray_unavailable();
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!("[shell] không thể đăng ký DBus SNI tray: {e}");
                }
            }
        });
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::ptr;

    use serde_json::json;
    use tracing::warn;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, HICON,
        HWND_MESSAGE, ICONINFO, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
        RegisterClassW, SetForegroundWindow, SetTimer, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
        TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_DESTROY,
        WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WM_TIMER, WM_USER, WNDCLASSW,
    };

    use super::{
        BADGE_DIRTY, EVENT_TX, MENU_DIRTY, ORDERING, TRAY_ALIVE, badge_label, bake_badge,
        base_icon_rgba, menu_event_is_echo, note_installed, rgba_to_premultiplied_bgra,
        tray_icon_rgba, unread_total, window_title,
    };
    use crate::i18n::{Lang, t};
    use crate::system::{EventTx, window_state};

    const WM_TRAYICON: u32 = WM_USER + 1;
    const TRAY_UID: u32 = 1;
    const TIMER_SYNC_ID: usize = 1;
    const CMD_SHOW_MAIN: usize = 1001;
    const CMD_SETTINGS: usize = 1002;
    const CMD_QUIT: usize = 1003;

    /// Cỡ icon tray chuẩn của hệ thống theo DPI hiện hành (`SM_CXSMICON` — 16px
    /// logical nhân DPI scale). Cấp đúng cỡ này cho `Shell_NotifyIconW` thay vì
    /// DIB 32px cứng để icon tray không nhìn "to" so với các app khác (#79 follow-up).
    unsafe fn tray_icon_px() -> usize {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
        GetSystemMetrics(SM_CXSMICON).max(16) as usize
    }

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn write_tip(dst: &mut [u16; 128], text: &str) {
        dst.fill(0);
        for (i, u) in text.encode_utf16().take(127).enumerate() {
            dst[i] = u;
        }
    }

    fn emit_action(payload: serde_json::Value) {
        if menu_event_is_echo(crate::system::unix_ms()) {
            return;
        }
        if let Some(tx) = EVENT_TX.get() {
            let _ = tx.send(("system-event".to_string(), payload));
        }
    }

    unsafe fn create_hicon_32(base_rgba: &[u8], unread: i64, size: usize) -> HICON {
        let mut rgba = base_rgba.to_vec();
        let lbl = badge_label(unread);
        if !lbl.is_empty() {
            bake_badge(&mut rgba, size, &lbl);
        }
        let bgra = rgba_to_premultiplied_bgra(&rgba);

        let mut bmi: BITMAPINFO = core::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32), // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: bgra.len() as u32,
            ..Default::default()
        };

        let mut bits: *mut core::ffi::c_void = ptr::null_mut();
        let hbm_color = CreateDIBSection(
            ptr::null_mut(),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            ptr::null_mut(),
            0,
        );
        if hbm_color.is_null() || bits.is_null() {
            if !hbm_color.is_null() {
                DeleteObject(hbm_color);
            }
            return ptr::null_mut();
        }
        ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());

        let mask_bytes = vec![0u8; (size * size) / 8];
        let hbm_mask = CreateBitmap(
            size as i32,
            size as i32,
            1,
            1,
            mask_bytes.as_ptr() as *const core::ffi::c_void,
        );
        if hbm_mask.is_null() {
            DeleteObject(hbm_color);
            return ptr::null_mut();
        }

        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&info);
        DeleteObject(hbm_mask);
        DeleteObject(hbm_color);
        hicon
    }

    unsafe fn show_context_menu(hwnd: HWND) {
        let settings = window_state::settings();
        let lang = Lang::from_code(&settings.lang);
        let hmenu = CreatePopupMenu();
        if hmenu.is_null() {
            return;
        }
        let lbl_open = wide_nul(t(lang, "Mở Zalux", "Open Zalux"));
        let lbl_settings = wide_nul(t(lang, "Cài đặt", "Settings"));
        let lbl_quit = wide_nul(t(lang, "Thoát", "Quit"));

        AppendMenuW(hmenu, MF_STRING, CMD_SHOW_MAIN, lbl_open.as_ptr());
        AppendMenuW(hmenu, MF_STRING, CMD_SETTINGS, lbl_settings.as_ptr());
        AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
        AppendMenuW(hmenu, MF_STRING, CMD_QUIT, lbl_quit.as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            hmenu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            ptr::null(),
        ) as usize;
        DestroyMenu(hmenu);
        PostMessageW(hwnd, 0, 0, 0);

        match cmd {
            CMD_SHOW_MAIN => emit_action(json!({ "action": "show-main" })),
            CMD_SETTINGS => emit_action(json!({ "action": "open-settings" })),
            CMD_QUIT => {
                crate::system::mark_quitting();
                emit_action(json!({ "action": "quit" }));
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(350));
                    std::process::exit(0);
                });
            }
            _ => {}
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAYICON => {
                let ev = (lparam as u32) & 0xffff;
                if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                    emit_action(json!({ "action": "show-main" }));
                } else if ev == WM_RBUTTONUP {
                    show_context_menu(hwnd);
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn install(event_tx: EventTx) {
        let _ = EVENT_TX.set(event_tx);
        let size = unsafe { tray_icon_px() };
        let Some(base_rgba) = tray_icon_rgba(size).map(|(rgba, _)| rgba) else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("zalux-win32-tray".into())
            .spawn(move || unsafe {
                let hinst = GetModuleHandleW(ptr::null());                let class_name = wide_nul("ZaluxTrayMessageWindow");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinst,
                    lpszClassName: class_name.as_ptr(),
                    ..Default::default()
                };
                RegisterClassW(&wc);

                let hwnd = CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    class_name.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    ptr::null_mut(),
                    hinst,
                    ptr::null(),
                );
                if hwnd.is_null() {
                    warn!("[shell] không tạo được cửa sổ ẩn Win32 tray");
                    return;
                }

                let mut current_unread = unread_total();
                let mut current_icon = create_hicon_32(&base_rgba, current_unread, size);
                let mut nid: NOTIFYICONDATAW = core::mem::zeroed();
                nid.cbSize = core::mem::size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = hwnd;
                nid.uID = TRAY_UID;
                nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
                nid.uCallbackMessage = WM_TRAYICON;
                nid.hIcon = current_icon;
                write_tip(&mut nid.szTip, &window_title(current_unread));

                if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
                    if !current_icon.is_null() {
                        DestroyIcon(current_icon);
                    }
                    warn!("[shell] không thể đăng ký Win32 Shell_NotifyIconW");
                    return;
                }

                BADGE_DIRTY.store(false, ORDERING);
                TRAY_ALIVE.store(true, ORDERING);
                note_installed();
                SetTimer(hwnd, TIMER_SYNC_ID, 350, None);

                let mut msg: MSG = core::mem::zeroed();
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    if msg.message == WM_TIMER && msg.wParam == TIMER_SYNC_ID {
                        if crate::system::is_quitting() {
                            break;
                        }
                        let badge_dirty = BADGE_DIRTY.swap(false, ORDERING);
                        let _ = MENU_DIRTY.swap(false, ORDERING);
                        if badge_dirty {
                            let next_unread = unread_total();
                            if next_unread != current_unread {
                                current_unread = next_unread;
                                let next_icon = create_hicon_32(&base_rgba, current_unread, size);
                                if !next_icon.is_null() {
                                    let prev_icon = current_icon;
                                    current_icon = next_icon;
                                    nid.hIcon = current_icon;
                                    write_tip(&mut nid.szTip, &window_title(current_unread));
                                    Shell_NotifyIconW(NIM_MODIFY, &nid);
                                    if !prev_icon.is_null() {
                                        DestroyIcon(prev_icon);
                                    }
                                }
                            }
                        }
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                super::note_tray_unavailable();
                Shell_NotifyIconW(NIM_DELETE, &nid);
                if !current_icon.is_null() {
                    DestroyIcon(current_icon);
                }
            });
    }
}

#[cfg(all(not(target_os = "linux"), not(target_os = "windows")))]
mod platform {
    use super::EVENT_TX;
    use crate::system::EventTx;

    pub fn install(event_tx: EventTx) {
        let _ = EVENT_TX.set(event_tx);
    }
}

pub use platform::install;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_label_format() {
        assert_eq!(badge_label(0), "");
        assert_eq!(badge_label(-5), "");
        assert_eq!(badge_label(1), "1");
        assert_eq!(badge_label(99), "99");
        assert_eq!(badge_label(100), "99+");
        assert_eq!(badge_label(i64::MAX), "99+");
    }

    #[test]
    fn window_title_with_badge() {
        assert_eq!(window_title(0), "Zalux");
        assert_eq!(window_title(3), "(3) Zalux");
    }

    fn blank(size: usize) -> Vec<u8> {
        vec![0u8; size * size * 4]
    }

    #[test]
    fn bake_empty_label_is_noop() {
        let mut a = blank(32);
        let b = a.clone();
        bake_badge(&mut a, 32, "");
        assert_eq!(a, b);
    }

    #[test]
    fn bake_draws_pill_and_glyphs() {
        for (size, label) in [(32usize, "5"), (32, "12"), (32, "99+"), (64, "7")] {
            let mut px = blank(size);
            bake_badge(&mut px, size, label);
            let red = px
                .chunks_exact(4)
                .filter(|p| p[3] > 200 && p[0] > 150 && p[1] < 120 && p[2] < 120)
                .count();
            assert!(red > 30, "size={size} label={label}: red={red}");
            let white = px
                .chunks_exact(4)
                .filter(|p| p[0] > 250 && p[1] > 250 && p[2] > 250 && p[3] == 255)
                .count();
            assert!(white > 5, "size={size} label={label}: white={white}");
            let corner = ((size - 2) * size + 2) * 4;
            assert_eq!(&px[corner..corner + 4], &[0, 0, 0, 0]);
            assert_eq!(px.len(), size * size * 4);
        }
    }

    #[test]
    fn bake_rejects_undersized_buffer() {
        let mut tiny = vec![0u8; 16];
        bake_badge(&mut tiny, 32, "9");
        assert!(tiny.iter().all(|&b| b == 0));
    }

    #[test]
    fn bake_layout_all_sizes_not_clipped() {
        fn is_red(p: &[u8]) -> bool {
            p[3] > 200 && p[0] > 180 && p[1] < 120 && p[2] < 120
        }
        for size in [16usize, 32, 48, 64, 128] {
            let scale_px = if size >= 64 { 2 } else { 1 };
            for label in ["1", "12", "99+"] {
                let mut px = blank(size);
                bake_badge(&mut px, size, label);
                assert_eq!(px.len(), size * size * 4);

                let at = |x: usize, y: usize| &px[(y * size + x) * 4..(y * size + x) * 4 + 4];
                for k in 0..size {
                    assert!(!is_red(at(k, 0)), "size={size} label={label}: pill cắt mép trên");
                    assert!(!is_red(at(k, size - 1)), "size={size} label={label}: pill cắt mép dưới");
                    assert!(!is_red(at(0, k)), "size={size} label={label}: pill cắt mép trái");
                    assert!(!is_red(at(size - 1, k)), "size={size} label={label}: pill cắt mép phải");
                }

                let red = px.chunks_exact(4).filter(|p| is_red(p)).count();
                assert!(red * 64 > size * size, "size={size} label={label}: red={red} quá ít");

                let bits: usize = label
                    .chars()
                    .map(|c| {
                        glyph(c)
                            .unwrap()
                            .iter()
                            .map(|r| r.count_ones() as usize)
                            .sum::<usize>()
                    })
                    .sum();
                let white = px
                    .chunks_exact(4)
                    .filter(|p| p[0] > 250 && p[1] > 250 && p[2] > 250 && p[3] == 255)
                    .count();
                let expect = bits * scale_px * scale_px;
                assert!(white >= expect, "size={size} label={label}: white={white} < {expect}");
            }
        }
    }

    #[test]
    fn bake_pill_position_upper_right() {
        for size in [32usize, 64, 128] {
            for label in ["5", "12"] {
                let mut px = blank(size);
                bake_badge(&mut px, size, label);
                let mut sx = 0f64;
                let mut sy = 0f64;
                let mut n = 0f64;
                for (i, p) in px.chunks_exact(4).enumerate() {
                    if p[3] > 200 && p[0] > 180 && p[1] < 120 && p[2] < 120 {
                        sx += (i % size) as f64;
                        sy += (i / size) as f64;
                        n += 1.0;
                    }
                }
                assert!(n > 0.0, "size={size} label={label}: không có pixel đỏ");
                let (mx, my) = (sx / n, sy / n);
                assert!(
                    mx > size as f64 * 0.55 && my < size as f64 * 0.42,
                    "size={size} label={label}: tâm badge ({mx},{my}) lệch khỏi phải-trên"
                );
            }
        }
    }

    #[test]
    fn bake_keeps_base_pixels_outside_badge() {
        for size in [16usize, 32, 48, 64, 128] {
            for label in ["1", "12", "99+"] {
                let mut px = vec![10u8, 20, 30, 255]
                    .into_iter()
                    .cycle()
                    .take(size * size * 4)
                    .collect::<Vec<u8>>();
                bake_badge(&mut px, size, label);
                let corner = ((size - 2) * size + 2) * 4;
                assert_eq!(&px[corner..corner + 4], &[10, 20, 30, 255]);
                assert_eq!(px.len(), size * size * 4);
            }
        }
    }

    #[test]
    fn base_icon_sizes_and_badge_bake() {
        for size in [TRAY_ICON_SIZE, WINDOW_ICON_SIZE, 128] {
            let (rgba, s) = base_icon_rgba(size).expect("decode zalux.png");
            assert_eq!(s, size);
            assert_eq!(rgba.len(), size * size * 4);
            assert!(rgba.chunks_exact(4).any(|p| p[3] > 0));
            let mut baked = rgba;
            bake_badge(&mut baked, size, "5");
            let red = baked
                .chunks_exact(4)
                .filter(|p| p[3] == 255 && p[0] > 180 && p[1] < 120 && p[2] < 120)
                .count();
            assert!(red > 0);
            let bgra = rgba_to_premultiplied_bgra(&baked);
            assert_eq!(bgra.len(), size * size * 4);
        }
    }

    /// Icon tray phải có inset nhẹ (`TRAY_ARTWORK_RATIO`) — góc canvas trong suốt,
    /// vùng artwork canh giữa, đồng bộ chuẩn inset với Dock macOS (#88).
    #[test]
    fn tray_icon_has_centered_inset_artwork() {
        for size in [TRAY_ICON_SIZE, 32, 48] {
            let (rgba, s) = tray_icon_rgba(size).expect("tray icon");
            assert_eq!(s, size);
            assert_eq!(rgba.len(), size * size * 4);
            // Góc canvas trong suốt (inset)
            let corner = 0;
            assert_eq!(rgba[corner..corner + 4], [0, 0, 0, 0]);
            // Trung tâm canvas có artwork
            let center = ((size / 2) * size + size / 2) * 4;
            assert!(rgba[center + 3] > 0);
            // Gần mép đúng vị trí inset không phải artwork (off - 1 px)
            let art = ((size as f32 * super::TRAY_ARTWORK_RATIO).round() as usize).clamp(8, size);
            let off = (size - art) / 2;
            if off > 0 {
                let edge = (off * size + off) * 4; // pixel đầu tiên của vùng artwork
                assert!(rgba[edge + 3] > 0 || rgba[edge..edge + 4] == [0, 0, 0, 0]);
                let before = ((off - 1) * size + off) * 4; // ngay trên artwork
                assert_eq!(rgba[before..before + 4], [0, 0, 0, 0]);
            }
        }
    }

    #[test]
    fn glyphs_cover_all_label_chars() {
        for ch in "0123456789+".chars() {
            assert!(glyph(ch).is_some(), "thiếu glyph {ch}");
        }
        assert!(glyph('x').is_none());
    }

    #[test]
    fn unread_roundtrip_clamps_negative() {
        set_unread(4);
        assert_eq!(unread_total(), 4);
        set_unread(-1);
        assert_eq!(unread_total(), 0);
        set_unread(0);
    }

    #[test]
    fn tray_unavailable_before_install() {
        assert!(!tray_available());
    }

    #[test]
    fn menu_echo_gate_not_armed_before_install() {
        assert!(!menu_event_is_echo(0));
        assert!(!menu_event_is_echo(i64::MAX / 2));
    }
}
