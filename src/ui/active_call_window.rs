//! Cửa sổ OS độc lập 120Hz cho Cuộc gọi 1-1 & Cuộc gọi nhóm (100% pure GPUI).
//!
//! Kiến trúc hiển thị video thuần GPU:
//! - Giải mã & đổ khung video live (`1v1-peer`, `1v1-local`, `grp-local`, `grp-{ssrc}`) trực tiếp
//!   lên GPU thông qua `media_cache::render_image_from_rgb24` (hoặc JPEG fallback) + `img(ImageSource::Render(...))`
//!   với `ObjectFit::Contain` và `fit_contain` chính xác tuyệt đối (video điện thoại 9:16 không bao giờ bị cắt hay kéo dãn),
//!   tự động giải phóng texture cũ bằng `window.drop_image(...)` để 0MB rò rỉ VRAM GPU.
//! - Hỗ trợ PiP camera tự xem góc dưới phải, lưới cuộc gọi nhóm động (`fit_aspects_layout`,
//!   `gallery_layout`, `speaker_layout`), vòng phát sáng người đang nói, bảng thành viên đóng/mở
//!   kèm mời nhanh thành viên, thanh Dock đủ 7 nút (`Micro`, `Loa`, `Camera`, `Màn hình`,
//!   `Thiết bị`, `Thành viên`, `Kết thúc`), và popover chọn Micro / Loa / Camera thật.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use crate::ui::zoom::{logical, px, window_size};
use gpui::{
    AnyElement, App, AsyncApp, BoxShadow, Context, ElementId, Entity, FontWeight, ImageSource,
    ObjectFit, RenderImage, SharedString, Subscription, TitlebarOptions, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, div, img,
    point, size,
};
use gpui_component::Root;

use crate::api;
use crate::app::{
    ActiveCallSnapshot, AppStore, CallUi, GroupMemberUi, GroupUi, call_actions, media_cache,
    spawn_bg,
};
use crate::i18n::{Lang, t};
use crate::ui::common::{fmt_dur, now_ms, render_avatar};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hex, hexa, palette};

// ---------------------------------------------------------------------------
// Toán học bố cục & nhãn thanh điều khiển cuộc gọi
// ---------------------------------------------------------------------------

/// Nhãn 7 nút trên thanh điều khiển dock cuộc gọi, theo đúng thứ tự
/// `[mic, spk, cam, scr, dev, mem, end]`.
pub fn dock_label_texts(lang: Lang) -> [&'static str; 7] {
    [
        t(lang, "Micro", "Mic"),
        t(lang, "Loa", "Speaker"),
        t(lang, "Camera", "Camera"),
        t(lang, "Màn hình", "Screen"),
        t(lang, "Thiết bị", "Devices"),
        t(lang, "Thành viên", "Members"),
        t(lang, "Kết thúc", "End"),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TileRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Tính hình chữ nhật `contain` căn giữa hoàn hảo cho ảnh/video `(iw × ih)` trong khung `(rw × rh)` —
/// bảo đảm tỉ lệ gốc 100%, video dọc `9:16` không bị cắt và không bị stretch khi phóng to/resize.
pub fn fit_contain(iw: f64, ih: f64, rw: f64, rh: f64) -> TileRect {
    if iw <= 0.0 || ih <= 0.0 || rw <= 0.0 || rh <= 0.0 {
        return TileRect {
            x: 0.0,
            y: 0.0,
            w: rw.max(0.0),
            h: rh.max(0.0),
        };
    }
    let scale = (rw / iw).min(rh / ih);
    let dw = (iw * scale).max(1.0);
    let dh = (ih * scale).max(1.0);
    TileRect {
        x: ((rw - dw) / 2.0).max(0.0),
        y: ((rh - dh) / 2.0).max(0.0),
        w: dw,
        h: dh,
    }
}

/// Tính kích thước cửa sổ 1:1 theo tỉ lệ video đối phương (giống `bridge.js::fitSizeForVideo`).
pub fn fit_size_for_video(vw: u32, vh: u32, max_w: f64, max_h: f64) -> (f64, f64) {
    let max_w = max_w.max(480.0);
    let max_h = max_h.max(480.0);
    if vw == 0 || vh == 0 {
        return (460.0_f64.min(max_w), 560.0_f64.min(max_h));
    }
    let aspect = (vw as f64) / (vh as f64);
    if aspect >= 1.15 {
        return (860.0_f64.min(max_w), 560.0_f64.min(max_h));
    }
    const CHROME_H: f64 = 128.0;
    let height = 760.0_f64.min(max_h).max(520.0);
    let ideal_w = ((height - CHROME_H).max(280.0) * aspect).round();
    let width = ideal_w.clamp(420.0, 860.0_f64.min(max_w));
    (width, height)
}

/// Tính kích thước cửa sổ gọi nhóm theo số thành viên (giống `group-layout.js::windowSizeForCount`).
pub fn window_size_for_count(n: usize, max_w: f64, max_h: f64) -> (f64, f64) {
    let (w, h): (f64, f64) = if n <= 2 {
        (960.0, 560.0)
    } else if n <= 4 {
        (940.0, 600.0)
    } else if n <= 6 {
        (980.0, 640.0)
    } else if n <= 9 {
        (1100.0, 700.0)
    } else {
        (1200.0, 760.0)
    };
    (w.min(max_w).max(640.0), h.min(max_h).max(480.0))
}

/// Thuật toán xếp lưới tối ưu diện tích khung hình cho nhiều người tham gia.
pub fn gallery_layout(n: usize, w: f64, h: f64, gap: f64, aspect: f64) -> Vec<TileRect> {
    if n == 0 || w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    let mut best: Option<(usize, usize, f64, f64, f64, usize)> = None;
    for c in 1..=n {
        let r = n.div_ceil(c);
        let cell_w = (w - (c as f64 - 1.0) * gap) / c as f64;
        let cell_h = (h - (r as f64 - 1.0) * gap) / r as f64;
        if cell_w <= 0.0 || cell_h <= 0.0 {
            continue;
        }
        let tw = cell_w.min(cell_h * aspect);
        let th = tw / aspect;
        let area = tw * th;
        let waste = r * c - n;
        let better = match best {
            None => true,
            Some((_, _, _, _, ba, bw)) => {
                area > ba + 0.5 || ((area - ba).abs() <= 0.5 && waste < bw)
            }
        };
        if better {
            best = Some((c, r, tw, th, area, waste));
        }
    }
    let Some((cols, rows, tw, th, _, _)) = best else {
        return Vec::new();
    };
    let tw = tw.floor().max(1.0);
    let th = th.floor().max(1.0);
    let total_h = rows as f64 * th + (rows as f64 - 1.0) * gap;
    let y0 = ((h - total_h) / 2.0).floor().max(0.0);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let row = i / cols;
        let col = i % cols;
        let in_row = if row == rows - 1 {
            n - cols * (rows - 1)
        } else {
            cols
        };
        let row_w = in_row as f64 * tw + (in_row as f64 - 1.0) * gap;
        let x0 = ((w - row_w) / 2.0).floor().max(0.0);
        out.push(TileRect {
            x: x0 + col as f64 * (tw + gap),
            y: y0 + row as f64 * (th + gap),
            w: tw,
            h: th,
        });
    }
    out
}

/// Xếp ô giữ đúng tỉ lệ riêng của từng người (1–2 người) như `group-layout.js::fitAspects`.
pub fn fit_aspects_layout(aspects: &[f64], w: f64, h: f64, gap: f64) -> Vec<TileRect> {
    if aspects.is_empty() || w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    let norm = |a: f64| if a > 0.05 { a } else { 16.0 / 9.0 };
    if aspects.len() == 1 {
        let a = norm(aspects[0]);
        let mut tw = w.min(h * a);
        let mut th = tw / a;
        if th > h {
            th = h;
            tw = th * a;
        }
        return vec![TileRect {
            x: ((w - tw) / 2.0).floor().max(0.0),
            y: ((h - th) / 2.0).floor().max(0.0),
            w: tw.floor().max(1.0),
            h: th.floor().max(1.0),
        }];
    }
    if aspects.len() == 2 {
        let a0 = norm(aspects[0]);
        let a1 = norm(aspects[1]);
        if h * (a0 + a1) + gap <= w {
            let w0 = (h * a0).floor();
            let w1 = (h * a1).floor();
            let x0 = ((w - (w0 + w1 + gap)) / 2.0).floor().max(0.0);
            return vec![
                TileRect {
                    x: x0,
                    y: 0.0,
                    w: w0,
                    h,
                },
                TileRect {
                    x: x0 + w0 + gap,
                    y: 0.0,
                    w: w1,
                    h,
                },
            ];
        }
        if w / a0 + w / a1 + gap <= h {
            let h0 = (w / a0).floor();
            let h1 = (w / a1).floor();
            let y0 = ((h - (h0 + h1 + gap)) / 2.0).floor().max(0.0);
            return vec![
                TileRect {
                    x: 0.0,
                    y: y0,
                    w,
                    h: h0,
                },
                TileRect {
                    x: 0.0,
                    y: y0 + h0 + gap,
                    w,
                    h: h1,
                },
            ];
        }
        let hh = ((w - gap) / (a0 + a1)).floor().max(1.0);
        let w0 = (hh * a0).floor().max(1.0);
        let w1 = (hh * a1).floor().max(1.0);
        let xx = ((w - (w0 + w1 + gap)) / 2.0).floor().max(0.0);
        let yy = ((h - hh) / 2.0).floor().max(0.0);
        return vec![
            TileRect {
                x: xx,
                y: yy,
                w: w0,
                h: hh,
            },
            TileRect {
                x: xx + w0 + gap,
                y: yy,
                w: w1,
                h: hh,
            },
        ];
    }
    let avg = aspects.iter().map(|&a| norm(a)).sum::<f64>() / aspects.len() as f64;
    gallery_layout(aspects.len(), w, h, gap, avg)
}

/// Speaker View: ô chính + dải thumbnail (phải khi cửa sổ ngang, dưới khi cửa sổ dọc).
pub fn speaker_layout(
    others: usize,
    w: f64,
    h: f64,
    gap: f64,
    aspect: f64,
) -> (TileRect, Vec<TileRect>) {
    let full = TileRect {
        x: 0.0,
        y: 0.0,
        w,
        h,
    };
    if others == 0 || w <= 0.0 || h <= 0.0 {
        return (full, Vec::new());
    }
    let wide = w >= h * 1.15;
    let mut strip = Vec::new();
    if wide {
        let strip_w = (w * 0.22).clamp(144.0, 216.0).floor();
        let tile_h = (strip_w / aspect).floor().max(48.0);
        let fit = (((h + gap) / (tile_h + gap)).floor() as usize).max(1);
        let vis = others.min(fit);
        let total_h = vis as f64 * tile_h + (vis as f64 - 1.0) * gap;
        let y0 = ((h - total_h) / 2.0).floor().max(0.0);
        for i in 0..vis {
            strip.push(TileRect {
                x: w - strip_w,
                y: y0 + i as f64 * (tile_h + gap),
                w: strip_w,
                h: tile_h,
            });
        }
        let main = TileRect {
            x: 0.0,
            y: 0.0,
            w: (w - strip_w - gap).max(80.0),
            h,
        };
        (main, strip)
    } else {
        let strip_h = (h * 0.22).clamp(82.0, 126.0).floor();
        let tile_w = (strip_h * aspect).floor().max(64.0);
        let fit = (((w + gap) / (tile_w + gap)).floor() as usize).max(1);
        let vis = others.min(fit);
        let total_w = vis as f64 * tile_w + (vis as f64 - 1.0) * gap;
        let x0 = ((w - total_w) / 2.0).floor().max(0.0);
        for j in 0..vis {
            strip.push(TileRect {
                x: x0 + j as f64 * (tile_w + gap),
                y: h - strip_h,
                w: tile_w,
                h: strip_h,
            });
        }
        let main = TileRect {
            x: 0.0,
            y: 0.0,
            w,
            h: (h - strip_h - gap).max(80.0),
        };
        (main, strip)
    }
}

fn window_title_for(snap: &ActiveCallSnapshot, lang: Lang) -> String {
    match snap {
        ActiveCallSnapshot::None => "Zalux Call".to_string(),
        ActiveCallSnapshot::OneToOne(c) => {
            if c.name.trim().is_empty() {
                "Zalux Call".to_string()
            } else {
                format!("Zalux Call — {}", c.name.trim())
            }
        }
        ActiveCallSnapshot::Group(g) => {
            if g.name.trim().is_empty() {
                format!("Zalux Call — {}", t(lang, "Cuộc gọi nhóm", "Group call"))
            } else {
                format!("Zalux Call — {}", g.name.trim())
            }
        }
    }
}

fn fmt_elapsed(started_ms: i64, now: i64) -> String {
    if started_ms <= 0 {
        return String::new();
    }
    let secs = ((now - started_ms).max(0) / 1000) as u64;
    fmt_dur(secs)
}

// ---------------------------------------------------------------------------
// Quản lý cửa sổ GPUI độc lập & các biến trạng thái thread-local
// ---------------------------------------------------------------------------

thread_local! {
    static ACTIVE_WIN: RefCell<Option<WindowHandle<Root>>> = const { RefCell::new(None) };
    static ACTIVE_OPENING: Cell<bool> = const { Cell::new(false) };
    static ACTIVE_SHOULD_EXIST: Cell<bool> = const { Cell::new(false) };
    static ACTIVE_PROGRAMMATIC_CLOSE: Cell<bool> = const { Cell::new(false) };
    static ACTIVE_LATEST_SNAP: RefCell<ActiveCallSnapshot> = const { RefCell::new(ActiveCallSnapshot::None) };
}

pub fn is_open() -> bool {
    ACTIVE_WIN.with(|c| c.borrow().is_some())
}

/// Đưa cửa sổ cuộc gọi độc lập lên trước (khi bấm thanh call bar trong cửa sổ chat chính).
pub fn focus_window(cx: &mut App) -> bool {
    let wh = ACTIVE_WIN.with(|c| *c.borrow());
    if let Some(wh) = wh {
        return wh
            .update(cx, |_, window, _| {
                window.activate_window();
            })
            .is_ok();
    }
    false
}

/// Đồng bộ cửa sổ cuộc gọi GPUI độc lập:
/// - `ActiveCallSnapshot::OneToOne` / `Group` đang active: mở mới (nếu chưa có) hoặc cập nhật tại chỗ.
/// - `ActiveCallSnapshot::None` (hoặc không active): đóng cửa sổ gọn gàng.
pub fn sync_active_call_window(
    handle: &mut Option<WindowHandle<Root>>,
    store: Entity<AppStore>,
    snap: ActiveCallSnapshot,
    cx: &mut App,
) {
    if handle.is_none() {
        if let Some(existing) = ACTIVE_WIN.with(|c| *c.borrow()) {
            *handle = Some(existing);
        }
    } else if let Some(h) = *handle {
        ACTIVE_WIN.with(|c| {
            if c.borrow().is_none() {
                *c.borrow_mut() = Some(h);
            }
        });
    }

    ACTIVE_LATEST_SNAP.with(|c| *c.borrow_mut() = snap.clone());

    if !snap.is_active() {
        ACTIVE_SHOULD_EXIST.with(|f| f.set(false));
        ACTIVE_OPENING.with(|f| f.set(false));
        let existing = handle
            .take()
            .or_else(|| ACTIVE_WIN.with(|c| c.borrow_mut().take()));
        if let Some(wh) = existing {
            ACTIVE_PROGRAMMATIC_CLOSE.with(|f| f.set(true));
            let _ = wh.update(cx, |_, window, _| window.remove_window());
            ACTIVE_PROGRAMMATIC_CLOSE.with(|f| f.set(false));
        }
        return;
    }

    ACTIVE_SHOULD_EXIST.with(|f| f.set(true));

    if let Some(wh) = *handle {
        let updated = wh.update(cx, |root, window, cx| {
            if let Ok(view) = root.view().clone().downcast::<ActiveCallWindowView>() {
                view.update(cx, |v, cx| v.set_snapshot(snap.clone(), window, cx));
            }
        });
        if updated.is_ok() {
            return;
        }
        *handle = None;
        ACTIVE_WIN.with(|c| *c.borrow_mut() = None);
    }

    if ACTIVE_OPENING.with(|f| f.get()) {
        return;
    }
    ACTIVE_OPENING.with(|f| f.set(true));

    let lang = store.read(cx).lang();
    let title = window_title_for(&snap, lang);
    let (init_w, init_h) = match &snap {
        ActiveCallSnapshot::OneToOne(c) => fit_size_for_video(c.video_w, c.video_h, 1280.0, 820.0),
        ActiveCallSnapshot::Group(g) => {
            let vis = g
                .members
                .iter()
                .filter(|m| m.me || !matches!(m.call_state, 0 | 4))
                .count()
                .max(1);
            window_size_for_count(vis, 1280.0, 820.0)
        }
        ActiveCallSnapshot::None => (520.0, 620.0),
    };

    let initial_size = window_size(init_w, init_h, cx.primary_display().as_deref());
    let bounds = WindowBounds::centered(None, initial_size, cx);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from(title)),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        focus: true,
        show: true,
        kind: WindowKind::Normal,
        is_movable: true,
        is_resizable: true,
        is_minimizable: true,
        inactive_frame_interval: Some(Duration::from_micros(16_667)),
        window_min_size: Some(size(px(360.0), px(420.0))),
        window_background: WindowBackgroundAppearance::Opaque,
        app_id: Some("zalux-r-active-call".to_string()),
        ..Default::default()
    };

    let store_open = store.clone();
    let initial_snap = snap;
    let open_task = cx.open_window(options, move |window, cx| {
        let store_close = store_open.clone();
        window.on_window_should_close(cx, move |_window, cx| {
            ACTIVE_WIN.with(|c| *c.borrow_mut() = None);
            ACTIVE_OPENING.with(|f| f.set(false));
            let prog = ACTIVE_PROGRAMMATIC_CLOSE.with(|f| f.get());
            if !prog {
                // Người dùng bấm X đóng cửa sổ cuộc gọi → gác máy gọn, không tắt app chính.
                let cur = ACTIVE_LATEST_SNAP.with(|c| c.borrow().clone());
                if cur.is_active() && !cur.is_ended() {
                    match cur {
                        ActiveCallSnapshot::OneToOne(_) => {
                            call_actions::call_hangup(store_close.clone(), cx);
                        }
                        ActiveCallSnapshot::Group(_) => {
                            call_actions::group_hangup(store_close.clone(), cx);
                        }
                        ActiveCallSnapshot::None => {}
                    }
                }
            }
            true
        });

        let view = cx.new(|cx| ActiveCallWindowView::new(store_open, initial_snap, cx));
        cx.new(|cx| Root::new(view, window, cx))
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let res = open_task.await;
        ACTIVE_OPENING.with(|f| f.set(false));
        if let Ok(wh) = res {
            let should_exist = ACTIVE_SHOULD_EXIST.with(|f| f.get());
            if !should_exist {
                let _ = cx.update(|cx| {
                    ACTIVE_PROGRAMMATIC_CLOSE.with(|f| f.set(true));
                    let _ = wh.update(cx, |_, window, _| window.remove_window());
                    ACTIVE_PROGRAMMATIC_CLOSE.with(|f| f.set(false));
                });
                return;
            }
            ACTIVE_WIN.with(|c| *c.borrow_mut() = Some(wh));
            let latest = ACTIVE_LATEST_SNAP.with(|c| c.borrow().clone());
            if latest.is_active() {
                let _ = cx.update(|cx| {
                    let _ = wh.update(cx, |root, window, cx| {
                        if let Ok(view) = root.view().clone().downcast::<ActiveCallWindowView>() {
                            view.update(cx, |v, cx| v.set_snapshot(latest, window, cx));
                        }
                    });
                });
            }
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Bộ đệm khung video GPU & danh sách thiết bị âm thanh / camera
// ---------------------------------------------------------------------------

static LOCAL_MIC_LEVEL_BITS: AtomicU32 = AtomicU32::new(0);
static LOCAL_SPEAKING_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

/// Nhận mức tín hiệu micro cục bộ từ `group-call-level` để làm sáng ô của chính mình khi đang nói.
pub fn push_mic_level(level: f32) {
    let clamped = level.clamp(0.0, 1.0);
    LOCAL_MIC_LEVEL_BITS.store(clamped.to_bits(), Ordering::Relaxed);
    if clamped > 0.045 {
        let hold = (now_ms().max(0) as u64).saturating_add(450);
        LOCAL_SPEAKING_UNTIL_MS.store(hold, Ordering::Relaxed);
    }
}

fn is_local_speaking_now() -> bool {
    let level = f32::from_bits(LOCAL_MIC_LEVEL_BITS.load(Ordering::Relaxed));
    if level > 0.045 {
        return true;
    }
    let until = LOCAL_SPEAKING_UNTIL_MS.load(Ordering::Relaxed);
    (now_ms().max(0) as u64) < until
}

struct CachedVideoFrame {
    seq: u64,
    width: u32,
    height: u32,
    image: Arc<RenderImage>,
    blur_image: Option<Arc<RenderImage>>,
    last_seen: Instant,
}

/// Tạo ảnh nền mờ (ambient blurred backdrop) siêu nhẹ (~0.04ms CPU) từ buffer RGB24 bằng
/// downsample 32×24 + 2 lượt box blur 3×3; GPU kéo mịn full-bleed phía sau video 9:16 giống bản `main`.
fn build_blurred_backdrop_from_rgb24(w: u32, h: u32, rgb: &[u8]) -> Option<Arc<RenderImage>> {
    if w == 0 || h == 0 || rgb.len() < (w as usize * h as usize * 3) {
        return None;
    }
    const BW: usize = 32;
    const BH: usize = 24;
    let mut grid = vec![[0u32; 3]; BW * BH];
    for by in 0..BH {
        let sy = ((by * h as usize) / BH).min(h as usize - 1);
        for bx in 0..BW {
            let sx = ((bx * w as usize) / BW).min(w as usize - 1);
            let off = (sy * w as usize + sx) * 3;
            grid[by * BW + bx] = [rgb[off] as u32, rgb[off + 1] as u32, rgb[off + 2] as u32];
        }
    }
    let mut tmp = vec![[0u32; 3]; BW * BH];
    for _pass in 0..2 {
        for y in 0..BH {
            for x in 0..BW {
                let mut acc = [0u32; 3];
                let mut cnt = 0u32;
                let y0 = y.saturating_sub(1);
                let y1 = (y + 1).min(BH - 1);
                let x0 = x.saturating_sub(1);
                let x1 = (x + 1).min(BW - 1);
                for yy in y0..=y1 {
                    for xx in x0..=x1 {
                        let p = grid[yy * BW + xx];
                        acc[0] += p[0];
                        acc[1] += p[1];
                        acc[2] += p[2];
                        cnt += 1;
                    }
                }
                tmp[y * BW + x] = [acc[0] / cnt, acc[1] / cnt, acc[2] / cnt];
            }
        }
        std::mem::swap(&mut grid, &mut tmp);
    }
    let mut rgba = Vec::with_capacity(BW * BH * 4);
    for p in grid {
        rgba.push(p[0] as u8);
        rgba.push(p[1] as u8);
        rgba.push(p[2] as u8);
        rgba.push(255);
    }
    media_cache::render_image_from_rgba(BW as u32, BH as u32, rgba)
}

#[derive(Clone, Debug, Default)]
struct DeviceListState {
    loading: bool,
    loaded: bool,
    inputs: Vec<(String, String)>,
    outputs: Vec<(String, String)>,
    videos: Vec<(String, String, bool)>,
    selected_input: String,
    selected_output: String,
    selected_video: String,
}

fn live_frame_to_render_image(f: &zalo_app::call_video::LiveFrame) -> Option<Arc<RenderImage>> {
    if let Some(rgb) = f.rgb.as_ref() {
        if f.width > 0 && f.height > 0 {
            if let Some(img) = media_cache::render_image_from_rgb24(f.width, f.height, rgb) {
                return Some(img);
            }
        }
    }
    if !f.jpeg.is_empty() {
        return media_cache::decode_bytes_to_render_image(&f.jpeg, 0);
    }
    None
}

// ---------------------------------------------------------------------------
// View GPUI 120Hz cho Cửa sổ Cuộc gọi (`ActiveCallWindowView`)
// ---------------------------------------------------------------------------

pub struct ActiveCallWindowView {
    store: Entity<AppStore>,
    snap: ActiveCallSnapshot,
    frames: HashMap<String, CachedVideoFrame>,
    stale_images: Vec<Arc<RenderImage>>,
    last_tick_sec: i64,
    speaker_mode: bool,
    pinned_member_id: Option<String>,
    show_roster: bool,
    show_devices: bool,
    devices: DeviceListState,
    roster_group_id: String,
    roster_group_members: Vec<api::GroupMember>,
    roster_loading: bool,
    roster_selected: HashSet<String>,
    last_auto_resize_key: String,
    _store_sub: Subscription,
}

impl ActiveCallWindowView {
    pub fn new(
        store: Entity<AppStore>,
        snap: ActiveCallSnapshot,
        cx: &mut Context<Self>,
    ) -> Self {
        let store_sub = cx.observe(&store, |this, store, cx| {
            let next = {
                let s = store.read(cx);
                if let Some(c) = s
                    .call_state
                    .as_ref()
                    .filter(|c| c.state != "incoming" && c.state != "incoming-ended")
                {
                    ActiveCallSnapshot::OneToOne(c.clone())
                } else if let Some(g) = s
                    .group_call
                    .as_ref()
                    .filter(|g| !g.incoming() && g.state != "incoming-ended")
                {
                    ActiveCallSnapshot::Group(g.clone())
                } else {
                    ActiveCallSnapshot::None
                }
            };
            if this.snap != next {
                this.snap = next;
            }
            cx.notify();
        });

        // Vòng bơm khung hình video mượt 30-60Hz (và tick đồng hồ 1s khi gọi thoại).
        cx.spawn(async move |this, cx| {
            loop {
                let interval_ms = this
                    .read_with(cx, |v, _| v.poll_interval_ms())
                    .unwrap_or(0);
                if interval_ms == 0 {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(interval_ms))
                    .await;
                let keep_going = this
                    .update(cx, |view, cx| {
                        let changed = view.poll_live_frames_and_clock();
                        if changed {
                            cx.notify();
                        }
                        view.snap.is_active()
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();

        Self {
            store,
            snap,
            frames: HashMap::new(),
            stale_images: Vec::new(),
            last_tick_sec: now_ms() / 1000,
            speaker_mode: false,
            pinned_member_id: None,
            show_roster: false,
            show_devices: false,
            devices: DeviceListState::default(),
            roster_group_id: String::new(),
            roster_group_members: Vec::new(),
            roster_loading: false,
            roster_selected: HashSet::new(),
            last_auto_resize_key: String::new(),
            _store_sub: store_sub,
        }
    }

    pub fn set_snapshot(
        &mut self,
        snap: ActiveCallSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let lang = self.store.read(cx).lang();
        window.set_window_title(&window_title_for(&snap, lang));

        // Tự động điều chỉnh kích thước cửa sổ khi hướng video đối phương hoặc sĩ số nhóm đổi.
        if !window.is_maximized() && !window.is_fullscreen() {
            match &snap {
                ActiveCallSnapshot::OneToOne(c)
                    if c.has_remote_video && c.video_w > 0 && c.video_h > 0 =>
                {
                    let key = format!("1v1-{}", if c.is_portrait { "tall" } else { "wide" });
                    if self.last_auto_resize_key != key {
                        self.last_auto_resize_key = key;
                        let (w, h) = fit_size_for_video(c.video_w, c.video_h, 1280.0, 820.0);
                        window.resize(window_size(w, h, window.display(cx).as_deref()));
                    }
                }
                ActiveCallSnapshot::Group(g) => {
                    let vis = g
                        .members
                        .iter()
                        .filter(|m| m.me || !matches!(m.call_state, 0 | 4))
                        .count()
                        .max(1);
                    let key = format!("grp-{vis}");
                    if self.last_auto_resize_key != key {
                        self.last_auto_resize_key = key;
                        let (w, h) = window_size_for_count(vis, 1280.0, 820.0);
                        window.resize(window_size(w, h, window.display(cx).as_deref()));
                    }
                }
                _ => {}
            }
        }

        if !snap.is_active() || snap.is_ended() {
            for (_, old) in self.frames.drain() {
                self.stale_images.push(old.image);
                if let Some(b) = old.blur_image {
                    self.stale_images.push(b);
                }
            }
        }

        self.snap = snap;
        cx.notify();
    }

    fn poll_interval_ms(&self) -> u64 {
        match &self.snap {
            ActiveCallSnapshot::None => 0,
            ActiveCallSnapshot::OneToOne(c) => {
                if c.state == "ended" || c.state == "incoming-ended" {
                    500
                } else if c.video || c.cam_on || c.sharing_screen || c.has_remote_video || c.has_local_video {
                    25 // ~40Hz mượt mà khi có luồng video 1-1
                } else {
                    450
                }
            }
            ActiveCallSnapshot::Group(g) => {
                if g.state == "ended" || g.state == "incoming-ended" {
                    500
                } else if g.video || g.cam_on || g.sharing_screen || g.has_media {
                    30 // ~33Hz mượt mà cho lưới video nhóm
                } else {
                    450
                }
            }
        }
    }

    fn refresh_slot(&mut self, slot: &str) -> bool {
        let Some(live) = zalo_app::call_video::get_live_frame(slot) else {
            return false;
        };
        if let Some(cached) = self.frames.get(slot) {
            if cached.seq == live.seq {
                return false;
            }
        }
        let Some(render_img) = live_frame_to_render_image(&live) else {
            return false;
        };
        let blur_img = live
            .rgb
            .as_ref()
            .and_then(|rgb| build_blurred_backdrop_from_rgb24(live.width, live.height, rgb));
        if let Some(old) = self.frames.insert(
            slot.to_string(),
            CachedVideoFrame {
                seq: live.seq,
                width: live.width,
                height: live.height,
                image: render_img,
                blur_image: blur_img,
                last_seen: Instant::now(),
            },
        ) {
            self.stale_images.push(old.image);
            if let Some(b) = old.blur_image {
                self.stale_images.push(b);
            }
        }
        true
    }

    fn poll_live_frames_and_clock(&mut self) -> bool {
        let mut dirty = false;
        let now_sec = now_ms() / 1000;
        if now_sec != self.last_tick_sec {
            self.last_tick_sec = now_sec;
            dirty = true;
        }

        let slots: Vec<String> = match &self.snap {
            ActiveCallSnapshot::None => Vec::new(),
            ActiveCallSnapshot::OneToOne(c) => {
                let mut v = Vec::new();
                if c.state != "ended" {
                    if c.video || c.has_remote_video || c.peer_cam_on {
                        v.push("1v1-peer".to_string());
                    }
                    if c.cam_on || c.sharing_screen || c.has_local_video {
                        v.push("1v1-local".to_string());
                    }
                }
                v
            }
            ActiveCallSnapshot::Group(g) => {
                let mut v = Vec::new();
                if g.state != "ended" {
                    if g.cam_on || g.sharing_screen {
                        v.push("grp-local".to_string());
                    }
                    for m in &g.members {
                        if !m.me && !matches!(m.call_state, 0 | 4) {
                            if let Ok(ssrc) = m.id.parse::<u32>() {
                                v.push(format!("grp-{ssrc}"));
                            }
                        }
                    }
                }
                v
            }
        };

        for slot in slots {
            if self.refresh_slot(&slot) {
                dirty = true;
            }
        }
        dirty
    }

    fn ensure_roster_members_loaded(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        let gid = conv_id.trim();
        if gid.is_empty() {
            return;
        }
        if self.roster_group_id == gid && (!self.roster_group_members.is_empty() || self.roster_loading) {
            return;
        }
        self.roster_group_id = gid.to_string();
        self.roster_selected.clear();
        // Kiểm tra cache trong AppStore trước để hiện danh sách tức thì.
        let cached: Vec<api::GroupMember> = {
            let s = self.store.read(cx);
            if s.group_info.id == gid && !s.group_info.members.is_empty() {
                s.group_info.members.clone()
            } else if let Some(gi) = s.group_info_cache.get(gid).filter(|g| !g.members.is_empty()) {
                gi.members.clone()
            } else {
                Vec::new()
            }
        };
        if !cached.is_empty() {
            self.roster_group_members = cached;
            self.roster_loading = false;
            return;
        }
        self.roster_loading = true;
        let gid_bg = gid.to_string();
        let store_c = self.store.clone();
        cx.spawn(async move |this, cx| {
            let gid_fetch = gid_bg.clone();
            let gi_res = spawn_bg(async move { api::group_info(&gid_fetch).await }).await;
            if let Ok(gi) = gi_res {
                let members = gi.members.clone();
                store_c.update(cx, |s, cx| {
                    if !gi.id.is_empty() {
                        s.group_info_cache.insert(gi.id.clone(), gi.clone());
                    }
                    if s.active.as_deref() == Some(gid_bg.as_str()) {
                        s.group_info = gi;
                    }
                    cx.notify();
                });
                let _ = this.update(cx, |view, cx| {
                    if view.roster_group_id == gid_bg {
                        view.roster_group_members = members;
                        view.roster_loading = false;
                        cx.notify();
                    }
                });
            } else {
                let _ = this.update(cx, |view, cx| {
                    if view.roster_group_id == gid_bg {
                        view.roster_loading = false;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn toggle_devices_popover(&mut self, cx: &mut Context<Self>) {
        self.show_devices = !self.show_devices;
        if self.show_devices {
            self.show_roster = false;
            self.load_devices_async(cx);
        }
        cx.notify();
    }

    fn load_devices_async(&mut self, cx: &mut Context<Self>) {
        if self.devices.loading {
            return;
        }
        self.devices.loading = true;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = spawn_bg(async move {
                let (inputs, outputs) = api::list_audio_devices();
                let (saved_in, saved_out) = api::saved_audio_device_prefs();
                let (def_in, def_out) = api::default_audio_devices();
                let videos = api::list_video_devices();
                let saved_vid = api::saved_video_device_pref();
                let def_vid = api::default_video_device();
                (
                    inputs,
                    outputs,
                    if saved_in.is_empty() { def_in } else { saved_in },
                    if saved_out.is_empty() {
                        def_out
                    } else {
                        saved_out
                    },
                    videos,
                    if saved_vid.is_empty() {
                        def_vid
                    } else {
                        saved_vid
                    },
                )
            })
            .await;
            let _ = this.update(cx, |view, cx| {
                view.devices.loading = false;
                if let Ok((inputs, outputs, sel_in, sel_out, videos, sel_vid)) = res {
                    view.devices.loaded = true;
                    view.devices.inputs = inputs;
                    view.devices.outputs = outputs;
                    view.devices.videos = videos;
                    view.devices.selected_input = sel_in;
                    view.devices.selected_output = sel_out;
                    view.devices.selected_video = sel_vid;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_top_bar(
        &self,
        lang: Lang,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let now = now_ms();
        let (title, pill_text, is_live, is_group, visible_cnt) = match &self.snap {
            ActiveCallSnapshot::OneToOne(c) => {
                let dur = fmt_elapsed(c.started_ms, now);
                let st = match c.state.as_str() {
                    "calling" => t(lang, "Đang gọi…", "Calling…").to_string(),
                    "connecting" => t(lang, "Đang kết nối…", "Connecting…").to_string(),
                    "connected" => {
                        if dur.is_empty() {
                            t(lang, "Đang gọi", "In call").to_string()
                        } else {
                            format!("{} · {dur}", t(lang, "Đang gọi", "In call"))
                        }
                    }
                    "ended" => t(lang, "Đã kết thúc", "Ended").to_string(),
                    other => other.to_string(),
                };
                (c.name.clone(), st, c.state == "connected", false, 1usize)
            }
            ActiveCallSnapshot::Group(g) => {
                let dur = fmt_elapsed(g.started_ms, now);
                let vis = g
                    .members
                    .iter()
                    .filter(|m| m.me || !matches!(m.call_state, 0 | 4))
                    .count();
                let pill = if !dur.is_empty() {
                    format!("{} · {dur}", t(lang, "Đang gọi", "In call"))
                } else if vis > 0 {
                    if lang.is_en() {
                        if vis == 1 {
                            "1 participant".to_string()
                        } else {
                            format!("{vis} participants")
                        }
                    } else {
                        format!("{vis} người")
                    }
                } else {
                    t(lang, "Đang kết nối…", "Connecting…").to_string()
                };
                (g.name.clone(), pill, g.has_media || g.state == "connected", true, vis)
            }
            ActiveCallSnapshot::None => (String::new(), String::new(), false, false, 0),
        };

        let is_fs = window.is_fullscreen();
        let st_min = self.store.clone();
        let st_max = self.store.clone();

        let mut right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

        // Chuyển đổi Gallery ↔ Speaker cho cuộc gọi nhóm (>1 người)
        if is_group && visible_cnt > 1 {
            let speaker_on = self.speaker_mode;
            right = right.child(
                div()
                    .id("ac-top-layout-toggle")
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .bg(if speaker_on {
                        hexa(0x0b7cff, 0.34)
                    } else {
                        hexa(0xffffff, 0.09)
                    })
                    .border_1()
                    .border_color(if speaker_on {
                        hexa(0x60a8ff, 0.65)
                    } else {
                        hexa(0xffffff, 0.14)
                    })
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hex(0xeef5ff))
                    .cursor_pointer()
                    .hover(|s| s.bg(hexa(0xffffff, 0.18)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.speaker_mode = !this.speaker_mode;
                        cx.notify();
                    }))
                    .child(if speaker_on {
                        t(lang, "Lưới", "Gallery")
                    } else {
                        t(lang, "Người nói", "Speaker")
                    }),
            );
        }

        // Thu nhỏ
        right = right
            .child(top_icon_btn("ac-top-min", IconKind::Minimize, move |window, cx| {
                if is_group {
                    call_actions::group_toggle_minimize(st_min.clone(), cx);
                } else {
                    call_actions::call_toggle_minimize(st_min.clone(), cx);
                }
                window.minimize_window();
            }))
            // Phóng to / Khôi phục
            .child(top_icon_btn("ac-top-max", IconKind::Maximize, move |window, cx| {
                if is_group {
                    call_actions::group_toggle_maximize(st_max.clone(), cx);
                } else {
                    call_actions::call_toggle_maximize(st_max.clone(), cx);
                }
                if is_fs {
                    window.toggle_fullscreen();
                } else {
                    window.zoom_window();
                }
            }));

        div()
            .w_full()
            .h(px(48.0))
            .px(px(14.0))
            .bg(hexa(0x080d18, 0.94))
            .border_b_1()
            .border_color(hexa(0xffffff, 0.09))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(hex(0xf4f8ff))
                            .truncate()
                            .child(title),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .px(px(10.0))
                            .py(px(3.0))
                            .rounded_full()
                            .bg(if is_live {
                                hexa(0x22c55e, 0.18)
                            } else {
                                hexa(0xffffff, 0.09)
                            })
                            .border_1()
                            .border_color(if is_live {
                                hexa(0x22c55e, 0.45)
                            } else {
                                hexa(0xffffff, 0.14)
                            })
                            .when(is_live, |el| {
                                el.child(div().size(px(6.0)).rounded_full().bg(hex(0x4ade80)))
                            })
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if is_live {
                                        hex(0x86efac)
                                    } else {
                                        hex(0xc5daf7)
                                    })
                                    .child(pill_text),
                            ),
                    ),
            )
            .child(right)
            .into_any_element()
    }

    fn render_1v1_stage(
        &self,
        call: &CallUi,
        stage_w: f64,
        stage_h: f64,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut stage = div()
            .relative()
            .flex_1()
            .w_full()
            .min_h_0()
            .overflow_hidden()
            .bg(hex(0x080e1a))
            .flex()
            .items_center()
            .justify_center();

        let remote_frame = self.frames.get("1v1-peer");
        if let Some(rf) = remote_frame {
            // 1. Nền mờ mở rộng (ambient blurred backdrop) cover toàn sân khấu phía sau video dọc 9:16 giống bản `main`.
            let bg_img = rf.blur_image.as_ref().unwrap_or(&rf.image).clone();
            stage = stage.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .opacity(0.68)
                    .child(
                        img(ImageSource::Render(bg_img))
                            .size_full()
                            .object_fit(ObjectFit::Cover),
                    ),
            );
            // 2. Lớp phủ tối dịu giữa nền mờ và khung video chính.
            stage = stage.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .bg(hexa(0x050912, 0.44)),
            );
            // 3. Khung video chính tính theo `fit_contain` + `ObjectFit::Contain` — 9:16 không bao giờ bị cắt hay kéo dãn!
            let rect = fit_contain(rf.width as f64, rf.height as f64, stage_w, stage_h);
            stage = stage.child(
                div()
                    .absolute()
                    .left(px(rect.x as f32))
                    .top(px(rect.y as f32))
                    .w(px(rect.w as f32))
                    .h(px(rect.h as f32))
                    .child(
                        img(ImageSource::Render(rf.image.clone()))
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    ),
            );
        } else {
            // Giao diện cuộc gọi thoại / đang chờ khung hình đối phương
            let av = render_avatar(&self.store, &call.avatar, &call.name, 96.0, false, pal, cx);
            let sub = match call.state.as_str() {
                "calling" => t(lang, "Đang đổ chuông…", "Ringing…").to_string(),
                "connecting" => t(lang, "Đang kết nối…", "Connecting…").to_string(),
                "connected" => {
                    let dur = fmt_elapsed(call.started_ms, now_ms());
                    if dur.is_empty() {
                        t(lang, "Đang kết nối âm thanh", "Connected").to_string()
                    } else {
                        dur
                    }
                }
                "ended" => t(lang, "Cuộc gọi đã kết thúc", "Call ended").to_string(),
                other => other.to_string(),
            };
            let halo_color = if call.state == "connected" {
                hexa(0x22c55e, 0.45)
            } else {
                hexa(0x38bdf8, 0.45)
            };

            let mut center = div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(14.0))
                .child(
                    div()
                        .p(px(6.0))
                        .rounded_full()
                        .border_2()
                        .border_color(halo_color)
                        .child(av),
                )
                .child(
                    div()
                        .text_size(px(20.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(hex(0xffffff))
                        .child(call.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(13.5))
                        .text_color(hex(0x9ec5fe))
                        .child(sub),
                );

            if call.peer_muted {
                center = center.child(status_chip(
                    t(lang, "Đối phương đang tắt micro", "Peer muted microphone"),
                    hexa(0x0f172a, 0.85),
                    hex(0xfca5a5),
                ));
            }
            if call.video && !call.peer_cam_on && call.state == "connected" {
                center = center.child(status_chip(
                    t(lang, "Đối phương đang tắt camera", "Peer camera is off"),
                    hexa(0x0f172a, 0.85),
                    hex(0xcbd5e1),
                ));
            }

            stage = stage.child(center);
        }

        // Nhãn đối phương tắt micro khi đang có video
        if remote_frame.is_some() && call.peer_muted {
            stage = stage.child(
                div()
                    .absolute()
                    .top(px(12.0))
                    .left(px(12.0))
                    .child(status_chip(
                        t(lang, "Đối phương tắt micro", "Peer muted"),
                        hexa(0x0f172a, 0.80),
                        hex(0xfca5a5),
                    )),
            );
        }

        // Ô Picture-in-Picture camera của mình góc dưới phải
        if call.cam_on && call.state != "ended" {
            if let Some(lf) = self.frames.get("1v1-local") {
                let (pw, ph) = if call.is_portrait {
                    (104.0_f32, 140.0_f32)
                } else {
                    (156.0_f32, 104.0_f32)
                };
                stage = stage.child(
                    div()
                        .absolute()
                        .right(px(14.0))
                        .bottom(px(14.0))
                        .w(px(pw))
                        .h(px(ph))
                        .rounded(px(12.0))
                        .overflow_hidden()
                        .bg(hex(0x0b1220))
                        .border_2()
                        .border_color(hexa(0xffffff, 0.28))
                        .shadow_lg()
                        .child(
                            img(ImageSource::Render(lf.image.clone()))
                                .size_full()
                                .object_fit(ObjectFit::Cover),
                        )
                        .child(
                            div()
                                .absolute()
                                .left(px(6.0))
                                .bottom(px(6.0))
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(6.0))
                                .bg(hexa(0x050912, 0.76))
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hex(0xf8fafc))
                                .child(t(lang, "Bạn", "You")),
                        ),
                );
            }
        }

        // Thông báo lỗi / trạng thái kết thúc
        if !call.error.is_empty() {
            stage = stage.child(
                div()
                    .absolute()
                    .bottom(px(16.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(status_chip(
                        call.error.as_str(),
                        hexa(0xd92234, 0.92),
                        hex(0xffffff),
                    )),
            );
        }

        stage.into_any_element()
    }

    fn render_group_stage(
        &self,
        g: &GroupUi,
        stage_w: f64,
        stage_h: f64,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let visible: Vec<&GroupMemberUi> = g
            .members
            .iter()
            .filter(|m| m.me || !matches!(m.call_state, 0 | 4))
            .collect();

        let mut stage = div()
            .relative()
            .flex_1()
            .w_full()
            .min_h_0()
            .overflow_hidden()
            .bg(hex(0x080e1a));

        if visible.is_empty() {
            return stage
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(18.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(hex(0xffffff))
                        .child(g.name.clone()),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(hex(0x9ec5fe))
                        .child(t(
                            lang,
                            "Đang kết nối cuộc gọi nhóm…",
                            "Connecting group call…",
                        )),
                )
                .into_any_element();
        }

        let pad = 10.0;
        let gap = 8.0;
        let gw = (stage_w - pad * 2.0).max(80.0);
        let gh = (stage_h - pad * 2.0).max(80.0);

        let mut member_frames: Vec<(Option<&CachedVideoFrame>, f64)> =
            Vec::with_capacity(visible.len());
        for m in &visible {
            let slot = if m.me {
                "grp-local".to_string()
            } else {
                format!("grp-{}", m.id.parse::<u32>().unwrap_or(0))
            };
            let cf = self.frames.get(&slot).filter(|f| {
                if m.me {
                    g.cam_on || g.sharing_screen
                } else {
                    m.video || f.last_seen.elapsed().as_millis() <= 4000
                }
            });
            let aspect = cf
                .map(|f| f.width as f64 / f.height.max(1) as f64)
                .unwrap_or(16.0 / 9.0);
            member_frames.push((cf, aspect));
        }

        let mut placed: Vec<(usize, TileRect)> = Vec::new();
        if self.speaker_mode && visible.len() > 1 {
            let main_idx = self
                .pinned_member_id
                .as_deref()
                .and_then(|pid| visible.iter().position(|m| m.id == pid))
                .or_else(|| {
                    visible.iter().position(|m| {
                        m.id.parse::<u32>()
                            .map(|s| g.speaking.contains(&s))
                            .unwrap_or(false)
                    })
                })
                .or_else(|| member_frames.iter().position(|(f, _)| f.is_some()))
                .unwrap_or(0);
            let others: Vec<usize> = (0..visible.len()).filter(|&i| i != main_idx).collect();
            let (main_r, strip_r) = speaker_layout(others.len(), gw, gh, gap, 16.0 / 10.0);
            placed.push((
                main_idx,
                TileRect {
                    x: main_r.x + pad,
                    y: main_r.y + pad,
                    w: main_r.w,
                    h: main_r.h,
                },
            ));
            for (k, &idx) in others.iter().enumerate() {
                if let Some(sr) = strip_r.get(k) {
                    placed.push((
                        idx,
                        TileRect {
                            x: sr.x + pad,
                            y: sr.y + pad,
                            w: sr.w,
                            h: sr.h,
                        },
                    ));
                }
            }
        } else if visible.len() <= 2 {
            let aspects: Vec<f64> = member_frames.iter().map(|(_, a)| *a).collect();
            for (i, r) in fit_aspects_layout(&aspects, gw, gh, gap)
                .into_iter()
                .enumerate()
            {
                placed.push((
                    i,
                    TileRect {
                        x: r.x + pad,
                        y: r.y + pad,
                        w: r.w,
                        h: r.h,
                    },
                ));
            }
        } else {
            for (i, r) in gallery_layout(visible.len(), gw, gh, gap, 16.0 / 9.0)
                .into_iter()
                .enumerate()
            {
                placed.push((
                    i,
                    TileRect {
                        x: r.x + pad,
                        y: r.y + pad,
                        w: r.w,
                        h: r.h,
                    },
                ));
            }
        }

        let local_talking = !g.muted && is_local_speaking_now();
        for (idx, rect) in placed {
            let m = visible[idx];
            let (cf, _) = member_frames[idx];
            let is_speaking = if m.me {
                local_talking
            } else {
                m.id.parse::<u32>()
                    .map(|s| g.speaking.contains(&s))
                    .unwrap_or(false)
            };
            let is_pinned = self.pinned_member_id.as_deref() == Some(m.id.as_str());
            let border_color = if is_speaking {
                hex(0x22c55e)
            } else if is_pinned {
                hex(0x38bdf8)
            } else {
                hexa(0xffffff, 0.14)
            };

            let mid_click = m.id.clone();
            let mid_key = m.id.clone();

            let mut tile = div()
                .id(ElementId::Name(SharedString::from(format!(
                    "grp-tile-{mid_key}"
                ))))
                .absolute()
                .left(px(rect.x as f32))
                .top(px(rect.y as f32))
                .w(px(rect.w as f32))
                .h(px(rect.h as f32))
                .rounded(px(12.0))
                .overflow_hidden()
                .bg(hex(0x10192b))
                .border_2()
                .border_color(border_color)
                .when(is_speaking, |el| {
                    el.shadow(vec![BoxShadow {
                        color: hexa(0x22c55e, 0.62),
                        offset: point(px(0.0), px(0.0)),
                        blur_radius: px(18.0),
                        spread_radius: px(2.0),
                        inset: false,
                    }])
                })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.pinned_member_id.as_deref() == Some(mid_click.as_str()) {
                        this.pinned_member_id = None;
                    } else {
                        this.pinned_member_id = Some(mid_click.clone());
                        this.speaker_mode = true;
                    }
                    cx.notify();
                }));

            if let Some(frame) = cf {
                // Hình mờ mở rộng phía sau mỗi ô video nhóm (đặc biệt đẹp khi điện thoại gọi dọc 9:16).
                if let Some(bg_blur) = frame.blur_image.as_ref() {
                    tile = tile
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .right_0()
                                .bottom_0()
                                .opacity(0.62)
                                .child(
                                    img(ImageSource::Render(bg_blur.clone()))
                                        .size_full()
                                        .object_fit(ObjectFit::Cover),
                                ),
                        )
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .right_0()
                                .bottom_0()
                                .bg(hexa(0x060b16, 0.42)),
                        );
                }
                tile = tile.child(
                    img(ImageSource::Render(frame.image.clone()))
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                );
            } else {
                let av_sz = (rect.w.min(rect.h) * 0.34).clamp(40.0, 84.0) as f32;
                let av = render_avatar(&self.store, &m.avatar, &m.name, av_sz, false, pal, cx);
                let calling_sub = if m.call_state == 1 && !m.me {
                    Some(t(lang, "Đang gọi…", "Calling…"))
                } else {
                    None
                };
                tile = tile.child(
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(8.0))
                        .child(av)
                        .when_some(calling_sub, |el, txt| {
                            el.child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(hex(0x93c5fd))
                                    .child(txt),
                            )
                        }),
                );
            }

            // Nhãn tên + trạng thái micro góc dưới trái ô
            let label = if m.me {
                format!("{} ({})", m.name, t(lang, "Bạn", "You"))
            } else {
                m.name.clone()
            };
            tile = tile.child(
                div()
                    .absolute()
                    .left(px(8.0))
                    .bottom(px(8.0))
                    .max_w(px((rect.w - 16.0).max(40.0) as f32))
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(7.0))
                    .bg(hexa(0x050912, 0.78))
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .when(m.muted, |el| {
                        el.child(icon(IconKind::MicOff, 11.0, hex(0xf87171)))
                    })
                    .when(is_speaking, |el| {
                        el.child(div().size(px(6.0)).rounded_full().bg(hex(0x4ade80)))
                    })
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(hex(0xf8fafc))
                            .child(label),
                    ),
            );

            stage = stage.child(tile);
        }

        if !g.error.is_empty() {
            stage = stage.child(
                div()
                    .absolute()
                    .bottom(px(16.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(status_chip(
                        g.error.as_str(),
                        hexa(0xd92234, 0.92),
                        hex(0xffffff),
                    )),
            );
        }

        stage.into_any_element()
    }

    fn render_roster_drawer(
        &mut self,
        g: &GroupUi,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_roster_members_loaded(&g.conv_id, cx);
        let in_call: HashSet<String> = g.members.iter().map(|m| m.id.clone()).collect();
        let my_uid = self.store.read(cx).my_uid.clone();
        let invite_candidates: Vec<api::GroupMember> = self
            .roster_group_members
            .iter()
            .filter(|m| {
                !m.uid.trim().is_empty()
                    && m.uid != my_uid
                    && !in_call.contains(&m.uid)
                    && !in_call.contains(&m.global)
            })
            .cloned()
            .collect();
        let selected_cnt = self.roster_selected.len();
        let mut list = div()
            .id("ac-roster-scroll")
            .flex_1()
            .overflow_y_scroll()
            .p(px(10.0))
            .flex()
            .flex_col()
            .gap(px(6.0));

        for m in &g.members {
            let av = render_avatar(&self.store, &m.avatar, &m.name, 30.0, false, pal, cx);
            let st_txt = if m.me || m.call_state == 2 {
                t(lang, "Đang trong cuộc gọi", "In call")
            } else if m.call_state == 1 {
                t(lang, "Đang đổ chuông…", "Ringing…")
            } else {
                t(lang, "Đã rời / Chưa tham gia", "Left / Not joined")
            };
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(9.0))
                    .bg(hexa(0xffffff, 0.05))
                    .child(av)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(hex(0xf1f5f9))
                                    .truncate()
                                    .child(m.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(hex(0x94a3b8))
                                    .truncate()
                                    .child(st_txt),
                            ),
                    )
                    .child(icon(
                        if m.muted {
                            IconKind::MicOff
                        } else {
                            IconKind::Mic
                        },
                        13.0,
                        if m.muted { hex(0xf87171) } else { hex(0x86efac) },
                    )),
            );
        }

        if self.roster_loading && invite_candidates.is_empty() {
            list = list.child(
                div()
                    .pt(px(12.0))
                    .text_size(px(11.5))
                    .text_color(hex(0x94a3b8))
                    .child(t(
                        lang,
                        "Đang tải danh sách thành viên nhóm…",
                        "Loading group members…",
                    )),
            );
        } else if !invite_candidates.is_empty() {
            list = list.child(
                div()
                    .pt(px(10.0))
                    .pb(px(2.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(hex(0x93c5fd))
                            .child(format!(
                                "{} ({})",
                                t(lang, "Mời thêm từ nhóm", "Invite from group"),
                                invite_candidates.len()
                            )),
                    )
                    .when(selected_cnt > 0, |el| {
                        el.child(
                            div()
                                .id("ac-roster-inv-selected")
                                .px(px(8.0))
                                .py(px(2.5))
                                .rounded(px(6.0))
                                .bg(hex(0x16a34a))
                                .hover(|s| s.bg(hex(0x22c55e)))
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hex(0xffffff))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let ids: Vec<String> =
                                        this.roster_selected.drain().collect();
                                    if !ids.is_empty() {
                                        call_actions::group_invite_call_members(
                                            this.store.clone(),
                                            ids,
                                            cx,
                                        );
                                    }
                                    cx.notify();
                                }))
                                .child(format!(
                                    "{} ({selected_cnt})",
                                    t(lang, "Mời", "Invite")
                                )),
                        )
                    }),
            );
            for cand in invite_candidates.into_iter().take(40) {
                let av = render_avatar(&self.store, &cand.avatar, &cand.name, 26.0, false, pal, cx);
                let uid = cand.uid.clone();
                let uid_chk = cand.uid.clone();
                let uid_key = cand.uid.clone();
                let is_sel = self.roster_selected.contains(&uid);
                let st_inv = self.store.clone();
                list = list.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "ac-cand-row-{uid_key}"
                        ))))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(8.0))
                        .bg(if is_sel {
                            hexa(0x0b7cff, 0.22)
                        } else {
                            hexa(0xffffff, 0.04)
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.roster_selected.remove(&uid_chk) {
                                this.roster_selected.insert(uid_chk.clone());
                            }
                            cx.notify();
                        }))
                        .child(av)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.0))
                                .text_color(hex(0xe2e8f0))
                                .child(cand.name.clone()),
                        )
                        .child(
                            div()
                                .id(ElementId::Name(SharedString::from(format!(
                                    "ac-quick-inv-{uid_key}"
                                ))))
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(6.0))
                                .bg(hex(0x0b7cff))
                                .hover(|s| s.bg(hex(0x3f9bff)))
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hex(0xffffff))
                                .cursor_pointer()
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    call_actions::group_invite_call_members(
                                        st_inv.clone(),
                                        vec![uid.clone()],
                                        cx,
                                    );
                                })
                                .child(t(lang, "Mời", "Invite")),
                        ),
                );
            }
        }

        let conv_reload = g.conv_id.clone();
        div()
            .w(px(278.0))
            .h_full()
            .flex_shrink_0()
            .bg(hex(0x0c1322))
            .border_l_1()
            .border_color(hexa(0xffffff, 0.10))
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .border_b_1()
                    .border_color(hexa(0xffffff, 0.09))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(hex(0xf8fafc))
                            .child(format!(
                                "{} ({})",
                                t(lang, "Thành viên", "Participants"),
                                g.members.len()
                            )),
                    )
                    .child(
                        div()
                            .id("ac-roster-refresh-invite")
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(7.0))
                            .bg(hexa(0x0b7cff, 0.25))
                            .hover(|s| s.bg(hexa(0x0b7cff, 0.40)))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hex(0x93c5fd))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                // Tải lại danh sách thành viên nhóm ngay trong cửa sổ cuộc gọi — KHÔNG kéo cửa sổ chat chính lên!
                                this.roster_group_id.clear();
                                this.roster_group_members.clear();
                                this.ensure_roster_members_loaded(&conv_reload, cx);
                                cx.notify();
                            }))
                            .child(icon(IconKind::Refresh, 12.0, hex(0x93c5fd)))
                            .child(t(lang, "Làm mới", "Refresh")),
                    ),
            )
            .child(list)
            .into_any_element()
    }

    fn render_devices_popover(&self, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let is_group = matches!(self.snap, ActiveCallSnapshot::Group(_));
        let d = &self.devices;

        let mut body = div()
            .id("ac-dev-pop-scroll")
            .max_h(px(340.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(10.0));

        if d.loading && !d.loaded {
            body = body.child(
                div()
                    .py(px(16.0))
                    .text_center()
                    .text_size(px(12.5))
                    .text_color(hex(0x94a3b8))
                    .child(t(lang, "Đang tải danh sách thiết bị…", "Loading devices…")),
            );
        } else {
            // 1. Microphone
            let mut mic_sec = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(dev_sec_hdr(IconKind::Mic, t(lang, "Micro", "Microphone")));
            for (idx, (id, label)) in d.inputs.iter().enumerate() {
                let selected = d.selected_input == *id;
                let dev_id = id.clone();
                mic_sec = mic_sec.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!("ac-mic-dev-{idx}"))))
                        .px(px(9.0))
                        .py(px(6.0))
                        .rounded(px(7.0))
                        .bg(if selected {
                            hexa(0x0b7cff, 0.28)
                        } else {
                            hexa(0xffffff, 0.05)
                        })
                        .hover(|s| s.bg(hexa(0xffffff, 0.14)))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.devices.selected_input = dev_id.clone();
                            if is_group {
                                call_actions::group_set_audio_device(
                                    this.store.clone(),
                                    Some(dev_id.clone()),
                                    None,
                                    cx,
                                );
                            } else {
                                call_actions::call_set_audio_device(
                                    this.store.clone(),
                                    Some(dev_id.clone()),
                                    None,
                                    cx,
                                );
                            }
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.0))
                                .text_color(hex(0xf1f5f9))
                                .child(label.clone()),
                        )
                        .when(selected, |el| {
                            el.child(icon(IconKind::Check, 13.0, hex(0x60a5fa)))
                        }),
                );
            }
            body = body.child(mic_sec);

            // 2. Speaker
            let mut spk_sec = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(dev_sec_hdr(IconKind::Volume, t(lang, "Loa", "Speaker")));
            for (idx, (id, label)) in d.outputs.iter().enumerate() {
                let selected = d.selected_output == *id;
                let dev_id = id.clone();
                spk_sec = spk_sec.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!("ac-spk-dev-{idx}"))))
                        .px(px(9.0))
                        .py(px(6.0))
                        .rounded(px(7.0))
                        .bg(if selected {
                            hexa(0x0b7cff, 0.28)
                        } else {
                            hexa(0xffffff, 0.05)
                        })
                        .hover(|s| s.bg(hexa(0xffffff, 0.14)))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.devices.selected_output = dev_id.clone();
                            if is_group {
                                call_actions::group_set_audio_device(
                                    this.store.clone(),
                                    None,
                                    Some(dev_id.clone()),
                                    cx,
                                );
                            } else {
                                call_actions::call_set_audio_device(
                                    this.store.clone(),
                                    None,
                                    Some(dev_id.clone()),
                                    cx,
                                );
                            }
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.0))
                                .text_color(hex(0xf1f5f9))
                                .child(label.clone()),
                        )
                        .when(selected, |el| {
                            el.child(icon(IconKind::Check, 13.0, hex(0x60a5fa)))
                        }),
                );
            }
            body = body.child(spk_sec);

            // 3. Camera
            if !d.videos.is_empty() {
                let mut cam_sec = div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(dev_sec_hdr(IconKind::Camera, t(lang, "Camera", "Camera")));
                for (idx, (path, label, _is_def)) in d.videos.iter().enumerate() {
                    let selected = d.selected_video == *path;
                    let dev_path = path.clone();
                    cam_sec = cam_sec.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "ac-cam-dev-{idx}"
                            ))))
                            .px(px(9.0))
                            .py(px(6.0))
                            .rounded(px(7.0))
                            .bg(if selected {
                                hexa(0x0b7cff, 0.28)
                            } else {
                                hexa(0xffffff, 0.05)
                            })
                            .hover(|s| s.bg(hexa(0xffffff, 0.14)))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.devices.selected_video = dev_path.clone();
                                api::set_video_device(&dev_path);
                                this.store.update(cx, |s, cx| {
                                    let l = s.lang();
                                    s.show_toast(
                                        t(l, "Đã đổi thiết bị camera", "Changed camera device"),
                                        false,
                                        cx,
                                    );
                                });
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.0))
                                    .text_color(hex(0xf1f5f9))
                                    .child(label.clone()),
                            )
                            .when(selected, |el| {
                                el.child(icon(IconKind::Check, 13.0, hex(0x60a5fa)))
                            }),
                    );
                }
                body = body.child(cam_sec);
            }
        }

        div()
            .absolute()
            .bottom(px(90.0))
            .right(px(16.0))
            .w(px(292.0))
            .p(px(12.0))
            .rounded(px(14.0))
            .bg(hexa(0x0d1526, 0.98))
            .border_1()
            .border_color(hexa(0xffffff, 0.16))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(hex(0xf8fafc))
                            .child(if is_group {
                                t(lang, "Thiết bị cuộc gọi nhóm", "Group call devices")
                            } else {
                                t(lang, "Thiết bị cuộc gọi", "Call devices")
                            }),
                    )
                    .child(
                        div()
                            .id("ac-dev-pop-close")
                            .size(px(24.0))
                            .rounded_full()
                            .hover(|s| s.bg(hexa(0xffffff, 0.14)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_devices = false;
                                cx.notify();
                            }))
                            .child(icon(IconKind::Close, 13.0, hex(0xcbd5e1))),
                    ),
            )
            .child(body)
            .into_any_element()
    }

    fn render_dock(&self, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let labels = dock_label_texts(lang);
        let (is_group, muted, speaker_off, cam_on, show_cam, sharing_screen, show_screen) =
            match &self.snap {
                ActiveCallSnapshot::OneToOne(c) => (
                    false,
                    c.muted,
                    c.speaker_off,
                    c.cam_on,
                    c.video || c.cam_on || c.state == "connected",
                    c.sharing_screen,
                    c.state == "connected",
                ),
                ActiveCallSnapshot::Group(g) => (
                    true,
                    g.muted,
                    g.speaker_off,
                    g.cam_on,
                    true,
                    g.sharing_screen,
                    true,
                ),
                ActiveCallSnapshot::None => (false, false, false, false, false, false, false),
            };

        let st_mic = self.store.clone();
        let st_spk = self.store.clone();
        let st_cam = self.store.clone();
        let st_scr = self.store.clone();
        let st_end = self.store.clone();

        let mut row = div()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(14.0));

        // 0: Micro
        row = row.child(dock_btn(
            "ac-dock-mic",
            if muted { IconKind::MicOff } else { IconKind::Mic },
            labels[0],
            muted,
            false,
            false,
            move |_, cx| {
                if is_group {
                    call_actions::group_toggle_mute(st_mic.clone(), cx);
                } else {
                    call_actions::call_toggle_mute(st_mic.clone(), cx);
                }
            },
        ));

        // 1: Loa
        row = row.child(dock_btn(
            "ac-dock-spk",
            if speaker_off {
                IconKind::VolumeOff
            } else {
                IconKind::Volume
            },
            labels[1],
            speaker_off,
            false,
            false,
            move |_, cx| {
                if is_group {
                    call_actions::group_toggle_speaker(st_spk.clone(), cx);
                } else {
                    call_actions::call_toggle_speaker(st_spk.clone(), cx);
                }
            },
        ));

        // 2: Camera
        if show_cam {
            row = row.child(dock_btn(
                "ac-dock-cam",
                if cam_on {
                    IconKind::Video
                } else {
                    IconKind::CameraOff
                },
                labels[2],
                !cam_on,
                cam_on,
                false,
                move |_, cx| {
                    if is_group {
                        call_actions::group_toggle_camera(st_cam.clone(), cx);
                    } else {
                        call_actions::call_toggle_camera(st_cam.clone(), cx);
                    }
                },
            ));
        }

        // 3: Màn hình (hỗ trợ cả cuộc gọi nhóm lẫn cuộc gọi 1:1 đã kết nối)
        if show_screen {
            row = row.child(dock_btn(
                "ac-dock-screen",
                IconKind::Monitor,
                labels[3],
                false,
                sharing_screen,
                false,
                move |_, cx| {
                    if is_group {
                        call_actions::group_toggle_screen_share(st_scr.clone(), cx);
                    } else {
                        call_actions::call_toggle_screen_share(st_scr.clone(), cx);
                    }
                },
            ));
        }

        // 4: Thiết bị
        let dev_open = self.show_devices;
        row = row.child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(4.0))
                .child(
                    div()
                        .id("ac-dock-devices")
                        .size(px(46.0))
                        .rounded_full()
                        .bg(if dev_open {
                            hexa(0x0b7cff, 0.36)
                        } else {
                            hexa(0xffffff, 0.11)
                        })
                        .border_1()
                        .border_color(if dev_open {
                            hexa(0x60a8ff, 0.65)
                        } else {
                            hexa(0xffffff, 0.16)
                        })
                        .hover(|s| s.bg(hexa(0xffffff, 0.22)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_devices_popover(cx);
                        }))
                        .child(icon(IconKind::Settings, 20.0, hex(0xf4f8ff))),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(hex(0xb7d2f2))
                        .child(labels[4]),
                ),
        );

        // 5: Thành viên (cuộc gọi nhóm)
        if is_group {
            let roster_open = self.show_roster;
            row = row.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        div()
                            .id("ac-dock-members")
                            .size(px(46.0))
                            .rounded_full()
                            .bg(if roster_open {
                                hexa(0x0b7cff, 0.36)
                            } else {
                                hexa(0xffffff, 0.11)
                            })
                            .border_1()
                            .border_color(if roster_open {
                                hexa(0x60a8ff, 0.65)
                            } else {
                                hexa(0xffffff, 0.16)
                            })
                            .hover(|s| s.bg(hexa(0xffffff, 0.22)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_roster = !this.show_roster;
                                if this.show_roster {
                                    this.show_devices = false;
                                }
                                cx.notify();
                            }))
                            .child(icon(IconKind::Users, 20.0, hex(0xf4f8ff))),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(hex(0xb7d2f2))
                            .child(labels[5]),
                    ),
            );
        }

        // 6: Kết thúc
        row = row.child(dock_btn(
            "ac-dock-end",
            IconKind::PhoneOff,
            labels[6],
            false,
            false,
            true,
            move |_, cx| {
                if is_group {
                    call_actions::group_hangup(st_end.clone(), cx);
                } else {
                    call_actions::call_hangup(st_end.clone(), cx);
                }
            },
        ));

        div()
            .w_full()
            .h(px(82.0))
            .px(px(16.0))
            .bg(hexa(0x080d18, 0.96))
            .border_t_1()
            .border_color(hexa(0xffffff, 0.09))
            .flex()
            .items_center()
            .justify_center()
            .child(row)
            .into_any_element()
    }
}

impl Render for ActiveCallWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        super::zoom::sync_rem_size(window, cx);
        // Giải phóng các GPU texture của khung hình cũ để 0MB rò rỉ VRAM.
        for old in self.stale_images.drain(..) {
            let _ = window.drop_image(old);
        }

        let (lang, theme) = {
            let s = self.store.read(cx);
            (s.lang(), s.shell_settings.theme.clone())
        };
        let pal = palette(&theme);
        let vp = window.viewport_size();
        let roster_w = if self.show_roster && matches!(self.snap, ActiveCallSnapshot::Group(_)) {
            278.0
        } else {
            0.0
        };
        let stage_w = (logical(vp.width) as f64 - roster_w).max(200.0);
        let stage_h = (logical(vp.height) as f64 - 48.0 - 82.0).max(200.0);

        let snap_clone = self.snap.clone();
        let center: AnyElement = match &snap_clone {
            ActiveCallSnapshot::OneToOne(c) => {
                self.render_1v1_stage(c, stage_w, stage_h, lang, pal, cx)
            }
            ActiveCallSnapshot::Group(g) => {
                let stage = self.render_group_stage(g, stage_w, stage_h, lang, pal, cx);
                if self.show_roster {
                    let drawer = self.render_roster_drawer(g, lang, pal, cx);
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .flex()
                        .flex_row()
                        .child(stage)
                        .child(drawer)
                        .into_any_element()
                } else {
                    stage
                }
            }
            ActiveCallSnapshot::None => div()
                .flex_1()
                .w_full()
                .bg(hex(0x080e1a))
                .flex()
                .items_center()
                .justify_center()
                .text_color(hex(0x94a3b8))
                .child(t(lang, "Cuộc gọi đã kết thúc", "Call ended"))
                .into_any_element(),
        };

        let mut root = div()
            .relative()
            .size_full()
            .font_family(crate::ui::theme::current_ui_font_family())
            .bg(hex(0x080e1a))
            .flex()
            .flex_col()
            .child(self.render_top_bar(lang, window, cx))
            .child(center)
            .child(self.render_dock(lang, cx));
        root.text_style().font_fallbacks = Some(crate::ui::theme::emoji_font_fallbacks());

        if self.show_devices {
            root = root.child(self.render_devices_popover(lang, cx));
        }

        root
    }
}

// ---------------------------------------------------------------------------
// Hỗ trợ dựng widget nhỏ cho cửa sổ cuộc gọi
// ---------------------------------------------------------------------------

fn top_icon_btn(
    id: &'static str,
    ico: IconKind,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .size(px(30.0))
        .rounded(px(8.0))
        .bg(hexa(0xffffff, 0.08))
        .border_1()
        .border_color(hexa(0xffffff, 0.12))
        .hover(|s| s.bg(hexa(0xffffff, 0.18)))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .child(icon(ico, 14.0, hex(0xdce8fa)))
        .into_any_element()
}

fn dock_btn(
    id: &'static str,
    ico: IconKind,
    label: &'static str,
    is_off: bool,
    is_active: bool,
    is_danger: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let (bg, hover_bg, border) = if is_danger {
        (hex(0xdc2626), hex(0xef4444), hex(0xef4444))
    } else if is_active {
        (
            hexa(0x0b7cff, 0.36),
            hexa(0x0b7cff, 0.50),
            hexa(0x60a8ff, 0.65),
        )
    } else if is_off {
        (
            hexa(0xf05d67, 0.22),
            hexa(0xf05d67, 0.34),
            hexa(0xf05d67, 0.45),
        )
    } else {
        (
            hexa(0xffffff, 0.11),
            hexa(0xffffff, 0.22),
            hexa(0xffffff, 0.16),
        )
    };

    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(4.0))
        .child(
            div()
                .id(id)
                .size(px(46.0))
                .rounded_full()
                .bg(bg)
                .border_1()
                .border_color(border)
                .hover(move |s| s.bg(hover_bg))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_click(window, cx);
                })
                .child(icon(ico, 20.0, hex(0xffffff))),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(hex(0xb7d2f2))
                .child(label),
        )
        .into_any_element()
}

fn status_chip(text: &str, bg: gpui::Hsla, fg: gpui::Hsla) -> AnyElement {
    div()
        .px(px(12.0))
        .py(px(5.0))
        .rounded_full()
        .bg(bg)
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(text.to_string())
        .into_any_element()
}

fn dev_sec_hdr(ico: IconKind, label: &'static str) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .pt(px(2.0))
        .child(icon(ico, 13.0, hex(0x93c5fd)))
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::BOLD)
                .text_color(hex(0x93c5fd))
                .child(label),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Kiểm thử đơn vị toán học bố cục & nhãn Dock
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_contain_preserves_9_16_portrait_without_cropping_or_stretching() {
        let r = fit_contain(720.0, 1280.0, 1280.0, 720.0);
        // Chiều cao khớp 720, chiều rộng = 720 * 9/16 = 405, căn giữa ngang.
        assert!((r.h - 720.0).abs() < 0.01);
        assert!((r.w - 405.0).abs() < 0.01);
        assert!((r.x - (1280.0 - 405.0) / 2.0).abs() < 0.01);
        assert!((r.y - 0.0).abs() < 0.01);

        // Ngược lại: video ngang 16:9 trong khung dọc 400×800 → căn giữa dọc.
        let r2 = fit_contain(1280.0, 720.0, 400.0, 800.0);
        assert!((r2.w - 400.0).abs() < 0.01);
        assert!((r2.h - 225.0).abs() < 0.01);
        assert!((r2.y - (800.0 - 225.0) / 2.0).abs() < 0.01);
    }

    #[test]
    fn fit_size_for_video_portrait_and_landscape() {
        let (pw, ph) = fit_size_for_video(240, 426, 1280.0, 780.0);
        assert!(
            (420.0..=500.0).contains(&pw),
            "portrait width expected ~420..500, got {pw}"
        );
        assert!(
            (700.0..=780.0).contains(&ph),
            "portrait height expected ~760, got {ph}"
        );

        let (lw, lh) = fit_size_for_video(1280, 720, 1280.0, 780.0);
        assert_eq!((lw, lh), (860.0, 560.0));
    }

    #[test]
    fn window_size_for_count_scales_cleanly() {
        assert_eq!(window_size_for_count(2, 1400.0, 900.0), (960.0, 560.0));
        assert_eq!(window_size_for_count(4, 1400.0, 900.0), (940.0, 600.0));
        assert_eq!(window_size_for_count(6, 1400.0, 900.0), (980.0, 640.0));
        assert_eq!(window_size_for_count(9, 1400.0, 900.0), (1100.0, 700.0));
        assert_eq!(window_size_for_count(12, 1400.0, 900.0), (1200.0, 760.0));
    }

    #[test]
    fn fit_aspects_preserves_portrait_and_landscape_side_by_side() {
        let rects = fit_aspects_layout(&[9.0 / 16.0, 16.0 / 9.0], 960.0, 540.0, 8.0);
        assert_eq!(rects.len(), 2);
        // Ô 1 dọc (width < height), Ô 2 ngang (width > height), không chồng lên nhau
        assert!(rects[0].w < rects[0].h);
        assert!(rects[1].w > rects[1].h);
        assert!(rects[0].x + rects[0].w + 8.0 <= rects[1].x + 0.5);
    }

    #[test]
    fn gallery_and_speaker_layouts_cover_multi_participant_calls() {
        let g = gallery_layout(5, 960.0, 600.0, 8.0, 16.0 / 9.0);
        assert_eq!(g.len(), 5);
        for r in &g {
            assert!(r.w > 100.0 && r.h > 50.0);
        }
        let (main, strip) = speaker_layout(4, 960.0, 600.0, 8.0, 16.0 / 10.0);
        assert!(main.w > 600.0);
        assert!(!strip.is_empty());
        assert!(strip[0].x >= main.w);
    }

    #[test]
    fn dock_label_texts_matches_all_seven_controls_in_order() {
        let en = dock_label_texts(Lang::En);
        assert_eq!(en.len(), 7);
        assert_eq!(
            en,
            ["Mic", "Speaker", "Camera", "Screen", "Devices", "Members", "End"]
        );

        let vi = dock_label_texts(Lang::Vi);
        assert_eq!(vi.len(), 7);
        assert_eq!(
            vi,
            [
                "Micro",
                "Loa",
                "Camera",
                "Màn hình",
                "Thiết bị",
                "Thành viên",
                "Kết thúc"
            ]
        );
    }
}
