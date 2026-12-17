//! Panel chọn Sticker / Emoji / GIF + Kho sticker + Quản lý bộ sticker (100% thuần GPUI).
//!
//! Hộp chọn Sticker · Emoji · GIF hợp nhất trên GPUI:
//! - 3 tab: **Sticker** (`pick_tab == 0`), **Emoji** (`pick_tab == 1`), **GIF** (`pick_tab == 2`).
//! - Thanh tìm kiếm native (`gpui_component::input::Input`) với debounce 350ms + huỷ kết quả phiên cũ.
//! - Phóng to / Thu nhỏ (`pick_big`: 380×430 ↔ 540×560) và nút đóng.
//! - Tab Sticker:
//!   - View chính: Gần đây (tối đa 24) + từng bộ đã tải (`downloaded_packs()`, tối đa `MAIN_PACK_LIMIT`).
//!   - View tìm kiếm: nhóm kết quả theo bộ (`api::group_hits_by_pack`), gắn thẻ `Đã tải` / `Kho`.
//!   - View kho (`pick_store_view`): 2 tab con `STICKER STORE` (phân nhóm Đã tải / Miễn phí / Trả phí)
//!     và `QUẢN LÝ STICKER` (sắp xếp lên/xuống qua `reorder_sticker_packs` + xoá bộ qua `remove_sticker_pack`).
//!   - View chi tiết 1 bộ (`pick_pack_view`): nút quay lại, tên bộ, số lượng, nút lên/xuống,
//!     nút Tải về / Xoá (`toggle_saved_pack`), lưới đầy đủ sticker (click gửi qua `send_sticker_now`).
//!   - Thanh trượt bộ sticker dưới cùng: nút Gần đây, nút cuộn trái/phải, danh sách bộ đã tải, nút mở Kho `+`.
//! - Tab Emoji: thanh chọn nhóm danh mục (`api::emoji_group_label`) + lưới sprite Zalo bất đồng bộ
//!   (`api::zalo_emoji_rows` + `common::request_emoji_for_store`), fallback Unicode `EMOJIS`,
//!   click phát `AppEvent::ComposerInsertText(...)`.
//! - Tab GIF: tìm kiếm / thịnh hành (`media_actions::load_gifs`), trạng thái tải/lỗi/thử lại,
//!   lưới 2 cột (3 cột khi phóng to), click gọi `media_actions::send_gif_now`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    AnyElement, App, AsyncApp, Context, Entity, Focusable as _, FontWeight, ImageSource,
    MouseButton, ObjectFit, Render, RenderImage, ScrollHandle, SharedString, Subscription, Window,
    div, img, point,
};
use gpui_component::Sizable as _;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tooltip::Tooltip;

use crate::api;
use crate::app::{AppEvent, AppStore, media_actions, media_cache};
use crate::i18n::{Lang, t};
use crate::ui::common::{
    render_picker_sticker_img, request_emoji_for_store, vertical_scrollbar_auto,
};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hexa, palette};

/// Debounce tìm sticker / GIF (180ms: gõ xong hiện kết quả tức thì không cần Enter).
const SEARCH_DEBOUNCE_MS: u64 = 180;

/// Số bộ sticker tải mỗi trang trong Sticker Store (tránh nạp đồng loạt 399 ảnh bìa gây giật/đuổi cache).
const STORE_PAGE_STEP: usize = 48;

/// Cỡ ảnh thumbnail gốc CDN Zalo (`STICKER_NATIVE_SIZE`).
const THUMB_W: u32 = 130;

/// Kích thước popover chuẩn và khi phóng to.
pub const PICKER_W_NORMAL: f32 = 380.0;
pub const PICKER_H_NORMAL: f32 = 430.0;
pub const PICKER_W_BIG: f32 = 540.0;
pub const PICKER_H_BIG: f32 = 560.0;

/// Danh sách 9 nhóm emoji chuẩn Zalo (khớp `api::emoji_group_label`) kèm icon SVG dự phòng.
/// Khi render sẽ ưu tiên lấy sprite emoji thật đầu tiên của chính danh mục đó từ `all_rows`
/// (100% hiển thị đầy đủ màu sắc, tuyệt đối không bị ô trống như color-emoji font hệ thống).
const EMOJI_GROUPS: &[(&str, IconKind)] = &[
    ("Cảm xúc", IconKind::Smile),
    ("Con người", IconKind::Users),
    ("Tự nhiên", IconKind::Sun),
    ("Đồ ăn", IconKind::Star),
    ("Hoạt động", IconKind::Play),
    ("Du lịch", IconKind::Globe),
    ("Đồ vật", IconKind::Settings),
    ("Biểu tượng", IconKind::Bell),
    ("Quốc gia", IconKind::Pin),
];

/// Ảnh đại diện thống nhất cho 1 bộ sticker: ưu tiên sticker đầu tiên trong bộ rồi mới rơi về ảnh cover.
fn pack_thumb_src(
    p: &api::StickerPack,
    pack_hits: &HashMap<i64, Vec<api::StickerHit>>,
) -> String {
    pack_hits
        .get(&p.id)
        .and_then(|v| v.first())
        .map(|h| h.thumb_src(THUMB_W))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| p.preview_img().to_string())
}

fn localize_emoji_group(lang: Lang, raw: &str) -> String {
    match raw {
        "Cảm xúc" => t(lang, "Cảm xúc", "Smileys").to_string(),
        "Con người" => t(lang, "Con người", "People").to_string(),
        "Tự nhiên" => t(lang, "Tự nhiên", "Nature").to_string(),
        "Đồ ăn" => t(lang, "Đồ ăn", "Food").to_string(),
        "Hoạt động" => t(lang, "Hoạt động", "Activities").to_string(),
        "Du lịch" => t(lang, "Du lịch", "Travel").to_string(),
        "Đồ vật" => t(lang, "Đồ vật", "Objects").to_string(),
        "Biểu tượng" => t(lang, "Biểu tượng", "Symbols").to_string(),
        "Quốc gia" => t(lang, "Quốc gia", "Flags").to_string(),
        other => other.to_string(),
    }
}

static PICKER_MEDIA_NOTIFY_SCHEDULED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Tải ảnh bất đồng bộ qua `media_cache` với `ObjectFit::Contain` (không cắt xén sticker / cover)
/// kèm gom thông báo 24ms tránh re-render liên tiếp khi nạp hàng chục sticker cùng lúc.
fn request_contain_image(
    store: &Entity<AppStore>,
    src: &str,
    width_hint: u32,
    cx: &mut App,
) -> Option<Arc<RenderImage>> {
    let clean = src.trim();
    if clean.is_empty() {
        return None;
    }
    if let Some(hit) = media_cache::get_cached(clean, width_hint, 0) {
        return Some(hit);
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    if let Some(hit) = media_cache::request_image(clean.to_string(), width_hint, 0, move |key| {
        let _ = tx.send(key);
    }) {
        return Some(hit);
    }
    let weak = store.downgrade();
    cx.spawn(async move |cx: &mut AsyncApp| {
        if let Ok(key) = rx.await {
            if PICKER_MEDIA_NOTIFY_SCHEDULED
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
            {
                cx.background_executor()
                    .timer(Duration::from_millis(24))
                    .await;
                PICKER_MEDIA_NOTIFY_SCHEDULED.store(false, std::sync::atomic::Ordering::SeqCst);
                let _ = weak.update(cx, |s, cx| {
                    s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                    cx.emit(AppEvent::MediaCacheUpdated(key));
                    cx.notify();
                });
            }
        }
    })
    .detach();
    None
}

fn render_contain_thumb(
    store: &Entity<AppStore>,
    src: &str,
    size_px: f32,
    fallback_letter: Option<&str>,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    if let Some(arc_img) = request_contain_image(store, src, THUMB_W, cx) {
        div()
            .size(px(size_px))
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(
                img(ImageSource::Render(arc_img))
                    .size(px(size_px))
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element()
    } else if let Some(letter) = fallback_letter.filter(|s| !s.is_empty()) {
        div()
            .size(px(size_px))
            .rounded(px(8.0))
            .bg(pal.surface3)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .text_size(px((size_px * 0.42).clamp(11.0, 20.0)))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(pal.text2)
            .child(letter.to_string())
            .into_any_element()
    } else {
        let ico_sz = (size_px * 0.34).clamp(14.0, 26.0);
        div()
            .size(px(size_px))
            .rounded(px(10.0))
            .bg(pal.surface2)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(icon(IconKind::Sticker, ico_sz, pal.faint))
            .into_any_element()
    }
}

/// View GPUI độc lập cho bảng chọn Sticker / Emoji / GIF nổi phía trên ô soạn tin.
pub struct PickerView {
    store: Entity<AppStore>,
    search_input: Entity<InputState>,
    body_scroll: ScrollHandle,
    bar_scroll: ScrollHandle,
    /// Nhóm emoji đang lọc (`None` = hiển thị tất cả theo từng nhóm).
    emoji_group_filter: Option<&'static str>,
    /// Số bộ tối đa đang hiển thị trong Sticker Store (tăng dần +48 khi bấm "Xem thêm").
    store_limit: usize,
    /// Ô GIF duy nhất đang rê chuột để phát động mượt từng khung (tránh tràn GPU atlas gây giật giao diện).
    hovered_gif: Option<(String, Instant, u64)>,
    /// Bộ nhớ đệm đồng bộ placeholder `(pick_tab, store_view, is_en)`.
    last_placeholder_key: (usize, bool, bool),
    /// Giá trị `sticker_kw` gần nhất đã đồng bộ để tránh vòng lặp `InputEvent::Change`.
    last_synced_kw: String,
    /// Ghi nhận lần đóng tự động do bấm ra ngoài để nút mở tab cùng loại không mở lại tức thì.
    last_outside_dismiss: Option<(usize, Instant)>,
    _subs: Vec<Subscription>,
}

impl PickerView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (init_tab, init_store_view, init_lang, init_kw) = {
            let s = store.read(cx);
            (s.pick_tab, s.pick_store_view, s.lang(), s.sticker_kw.clone())
        };
        let init_ph = Self::search_placeholder(init_tab, init_store_view, init_lang);
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder(init_ph));
        if !init_kw.is_empty() {
            search_input.update(cx, |inp, cx| inp.set_value(init_kw.clone(), window, cx));
        }

        let mut subs = Vec::new();
        subs.push(cx.observe(&store, |_, _, cx| cx.notify()));

        let store_ev = store.clone();
        subs.push(cx.subscribe_in(
            &search_input,
            window,
            move |this, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    let kw = input.read(cx).value().to_string();
                    this.last_synced_kw = kw.clone();
                    let tab = store_ev.read(cx).pick_tab;

                    if tab == 0 {
                        this.store_limit = STORE_PAGE_STEP;
                        let gen = store_ev.update(cx, |s, cx| {
                            s.sticker_kw = kw.clone();
                            s.sticker_search_gen = s.sticker_search_gen.wrapping_add(1);
                            if kw.trim().is_empty() {
                                s.sticker_hits.clear();
                                s.sticker_searching = false;
                                s.sticker_search_err.clear();
                            }
                            cx.notify();
                            s.sticker_search_gen
                        });
                        let in_store = store_ev.read(cx).pick_store_view;
                        if !kw.trim().is_empty() && !in_store {
                            let st = store_ev.clone();
                            cx.spawn(async move |_this, cx| {
                                cx.background_executor()
                                    .timer(Duration::from_millis(SEARCH_DEBOUNCE_MS))
                                    .await;
                                let still_latest =
                                    st.read_with(cx, |s, _| s.sticker_search_gen == gen);
                                if still_latest {
                                    cx.update(|cx| {
                                        media_actions::run_sticker_search(st, gen, cx);
                                    });
                                }
                            })
                            .detach();
                        }
                    } else if tab == 2 {
                        let gen = store_ev.update(cx, |s, cx| {
                            s.sticker_kw = kw.clone();
                            s.gif_search_gen = s.gif_search_gen.wrapping_add(1);
                            cx.notify();
                            s.gif_search_gen
                        });
                        let st = store_ev.clone();
                        let q = kw.clone();
                        cx.spawn(async move |_this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(SEARCH_DEBOUNCE_MS))
                                .await;
                            let still_latest = st.read_with(cx, |s, _| s.gif_search_gen == gen);
                            if still_latest {
                                cx.update(|cx| {
                                    media_actions::load_gifs(st, q, cx);
                                });
                            }
                        })
                        .detach();
                    } else {
                        // Tab Emoji: lọc trực tiếp tại chỗ từ `emoji_entries`.
                        store_ev.update(cx, |s, cx| {
                            s.sticker_kw = kw;
                            cx.notify();
                        });
                    }
                }
                InputEvent::PressEnter { .. } => {
                    let kw = input.read(cx).value().trim().to_string();
                    let tab = store_ev.read(cx).pick_tab;
                    if tab == 0 && !kw.is_empty() {
                        let gen = store_ev.update(cx, |s, cx| {
                            s.sticker_kw = kw;
                            s.sticker_search_gen = s.sticker_search_gen.wrapping_add(1);
                            cx.notify();
                            s.sticker_search_gen
                        });
                        media_actions::run_sticker_search(store_ev.clone(), gen, cx);
                    } else if tab == 2 {
                        media_actions::load_gifs(store_ev.clone(), kw, cx);
                    }
                }
                _ => {}
            },
        ));

        Self {
            store,
            search_input,
            body_scroll: ScrollHandle::new(),
            bar_scroll: ScrollHandle::new(),
            emoji_group_filter: None,
            store_limit: STORE_PAGE_STEP,
            hovered_gif: None,
            last_placeholder_key: (init_tab, init_store_view, init_lang.is_en()),
            last_synced_kw: init_kw,
            last_outside_dismiss: None,
            _subs: subs,
        }
    }

    /// Kiểm tra xem bảng chọn có vừa bị đóng bởi click ra ngoài cho đúng `tab` trong 250ms gần đây không
    /// (tránh hiện tượng bấm nút toggle tab trên composer vừa đóng rồi mở lại ngay).
    #[allow(dead_code)]
    pub fn was_just_dismissed_for_tab(&self, tab: usize) -> bool {
        self.last_outside_dismiss
            .is_some_and(|(t_prev, at)| t_prev == tab && at.elapsed() < Duration::from_millis(250))
    }

    fn search_placeholder(tab: usize, store_view: bool, lang: Lang) -> &'static str {
        if tab == 1 {
            t(lang, "Tìm kiếm emoji", "Search emoji")
        } else if tab == 2 {
            t(lang, "Tìm kiếm GIF thịnh hành…", "Search trending GIFs…")
        } else if store_view {
            t(lang, "Tìm bộ sticker", "Search sticker packs")
        } else {
            t(lang, "Tìm kiếm sticker", "Search stickers")
        }
    }

    fn sync_input_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (tab, store_view, lang, store_kw) = {
            let s = self.store.read(cx);
            (s.pick_tab, s.pick_store_view, s.lang(), s.sticker_kw.clone())
        };
        let key = (tab, store_view, lang.is_en());
        if self.last_placeholder_key != key {
            self.last_placeholder_key = key;
            let ph = Self::search_placeholder(tab, store_view, lang);
            self.search_input
                .update(cx, |inp, cx| inp.set_placeholder(ph, window, cx));
        }
        if self.last_synced_kw != store_kw {
            self.last_synced_kw = store_kw.clone();
            self.search_input
                .update(cx, |inp, cx| inp.set_value(store_kw, window, cx));
        }
    }

    fn render_header(
        &self,
        tab: usize,
        big: bool,
        can_expand: bool,
        lang: Lang,
        pal: Palette,
    ) -> AnyElement {
        let seg_btn = |id: &'static str,
                       kind: IconKind,
                       label: &'static str,
                       target_tab: usize|
         -> AnyElement {
            let active = tab == target_tab;
            let store = self.store.clone();
            let fg = if active { pal.accent_fg } else { pal.muted };
            let bg = if active {
                pal.accent_soft
            } else {
                gpui::transparent_black()
            };
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(5.0))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .bg(bg)
                .text_color(fg)
                .text_size(px(12.5))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(if active {
                        pal.accent_soft
                    } else {
                        pal.surface3
                    })
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if target_tab == 0 {
                        store.update(cx, |s, cx| {
                            s.pick_tab = 0;
                            s.sticker_kw.clear();
                            s.sticker_hits.clear();
                            s.sticker_searching = false;
                            cx.notify();
                        });
                        media_actions::open_stickers(store.clone(), cx);
                    } else if target_tab == 1 {
                        store.update(cx, |s, cx| {
                            s.pick_tab = 1;
                            s.sticker_kw.clear();
                            s.sticker_hits.clear();
                            s.sticker_searching = false;
                            cx.notify();
                        });
                        media_actions::load_emoji(store.clone(), cx);
                    } else {
                        store.update(cx, |s, cx| {
                            s.pick_tab = 2;
                            s.sticker_kw.clear();
                            s.sticker_hits.clear();
                            s.sticker_searching = false;
                            cx.notify();
                        });
                        media_actions::load_gifs(store.clone(), String::new(), cx);
                    }
                })
                .child(icon(kind, 15.0, fg))
                .child(label)
                .into_any_element()
        };

        let store_big = self.store.clone();
        let store_close = self.store.clone();

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(pal.border)
            .flex_shrink_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .child(seg_btn("pick-tab-stk", IconKind::Sticker, "Sticker", 0))
                    .child(seg_btn("pick-tab-emo", IconKind::Smile, "Emoji", 1))
                    .child(seg_btn("pick-tab-gif", IconKind::Image, "GIF", 2)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(3.0))
                    .when(can_expand, |el| {
                        el.child(
                            div()
                                .id("pick-toggle-big")
                                .size(px(28.0))
                                .rounded(px(7.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .tooltip(move |window, cx| {
                                    Tooltip::new(if big {
                                        t(lang, "Thu gọn khung chọn", "Compact picker")
                                    } else {
                                        t(lang, "Mở rộng khung chọn", "Expand picker")
                                    })
                                    .build(window, cx)
                                })
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    store_big.update(cx, |s, cx| {
                                        s.pick_big = !s.pick_big;
                                        cx.notify();
                                    });
                                })
                                .child(icon(
                                    if big {
                                        IconKind::Minimize
                                    } else {
                                        IconKind::Maximize
                                    },
                                    15.0,
                                    pal.muted,
                                )),
                        )
                    })
                    .child(
                        div()
                            .id("pick-close")
                            .size(px(28.0))
                            .rounded(px(7.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .tooltip(move |window, cx| {
                                Tooltip::new(t(lang, "Đóng", "Close")).build(window, cx)
                            })
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                store_close.update(cx, |s, cx| {
                                    s.sticker_open = false;
                                    cx.notify();
                                });
                            })
                            .child(icon(IconKind::Close, 15.0, pal.muted)),
                    ),
            )
            .into_any_element()
    }

    fn render_search_bar(&self, pal: Palette, cx: &mut Context<Self>) -> AnyElement {
        // Ô tìm kiếm gọn nhẹ (cao 30px, bo góc nhẹ 6px đồng bộ phong cách tìm kiếm chung).
        div()
            .px(px(10.0))
            .pt(px(6.0))
            .pb(px(5.0))
            .flex_shrink_0()
            .child(
                div()
                    .id("picker-search-box")
                    .h(px(30.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .bg(pal.surface2)
                    .border_1()
                    .border_color(pal.border)
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            let fh = this.search_input.focus_handle(cx);
                            window.focus(&fh, cx);
                        }),
                    )
                    .child(icon(IconKind::Search, 13.5, pal.muted))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.search_input)
                                .appearance(false)
                                .bordered(false)
                                .focus_bordered(false)
                                .bg(gpui::transparent_black())
                                .px(px(0.0))
                                .small()
                                .cleanable(true),
                        ),
                    ),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pack_detail_header(
        &self,
        pv: i64,
        mine: &[api::StickerPack],
        saved: &[api::StickerPack],
        owned: &[i64],
        store_packs: &[api::StickerPack],
        pack_hits: &HashMap<i64, Vec<api::StickerHit>>,
        lang: Lang,
        pal: Palette,
    ) -> AnyElement {
        let items = pack_hits.get(&pv);
        let name = api::pack_display_name(pv, mine, store_packs);
        let count = match items {
            Some(list) if !list.is_empty() => list.len() as i64,
            _ => store_packs
                .iter()
                .find(|p| p.id == pv)
                .map(|p| p.total)
                .unwrap_or(0),
        };
        let is_saved = saved.iter().any(|p| p.id == pv);
        let is_owned = owned.contains(&pv);
        let downloaded = is_saved || is_owned;
        let pos_in_mine = mine.iter().position(|p| p.id == pv);
        let prev_id = pos_in_mine.and_then(|i| i.checked_sub(1)).and_then(|i| mine.get(i)).map(|p| p.id);
        let next_id = pos_in_mine.and_then(|i| i.checked_add(1)).and_then(|i| mine.get(i)).map(|p| p.id);

        let store_toggle = self.store.clone();

        let mut title_row = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(pal.text)
                    .truncate()
                    .child(name),
            );
        if count > 0 {
            title_row = title_row.child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded_full()
                    .bg(pal.surface3)
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.muted)
                    .flex_shrink_0()
                    .child(count.to_string()),
            );
        }

        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(5.0))
            .border_b_1()
            .border_color(pal.border)
            .bg(pal.panel2)
            .flex_shrink_0()
            .child(title_row);

        // Nút đổi thứ tự lên/xuống trực tiếp trong chi tiết bộ đã tải.
        if let Some(pid_prev) = prev_id {
            let st_up = self.store.clone();
            row = row.child(
                div()
                    .id("pick-pack-up")
                    .size(px(24.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        media_actions::reorder_sticker_packs(st_up.clone(), pv, pid_prev, cx);
                    })
                    .child(icon(IconKind::ChevronUp, 14.0, pal.text2)),
            );
        }
        if let Some(pid_next) = next_id {
            let st_dn = self.store.clone();
            row = row.child(
                div()
                    .id("pick-pack-down")
                    .size(px(24.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        media_actions::reorder_sticker_packs(st_dn.clone(), pv, pid_next, cx);
                    })
                    .child(icon(IconKind::ChevronDown, 14.0, pal.text2)),
            );
        }

        if downloaded {
            let danger_bg = hexa(0xf05d67, if pal.is_dark { 0.14 } else { 0.10 });
            let danger_hover = hexa(0xf05d67, if pal.is_dark { 0.24 } else { 0.18 });
            row = row.child(
                div()
                    .id("pick-pack-rm")
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(7.0))
                    .bg(danger_bg)
                    .text_color(pal.danger)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .hover(move |s| s.bg(danger_hover))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        media_actions::toggle_saved_pack(store_toggle.clone(), pv, cx);
                    })
                    .child(icon(IconKind::Trash, 13.0, pal.danger))
                    .child(t(lang, "Xoá", "Remove")),
            );
        } else {
            row = row.child(
                div()
                    .id("pick-pack-dl")
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(7.0))
                    .bg(pal.accent_soft)
                    .text_color(pal.accent_fg)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        media_actions::toggle_saved_pack(store_toggle.clone(), pv, cx);
                    })
                    .child(icon(IconKind::Download, 13.0, pal.accent_fg))
                    .child(t(lang, "Tải về", "Download")),
            );
        }

        row.into_any_element()
    }

    fn render_store_header(&self, store_tab: usize, lang: Lang, pal: Palette) -> AnyElement {
        let store_back = self.store.clone();
        let store_t0 = self.store.clone();
        let store_t1 = self.store.clone();

        let sub_tab = |id: &'static str,
                       label: String,
                       active: bool,
                       on_click: Box<dyn Fn(&mut App)>|
         -> AnyElement {
            let fg = if active { pal.accent_fg } else { pal.muted };
            let bg = if active {
                pal.accent_soft
            } else {
                gpui::transparent_black()
            };
            div()
                .id(id)
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(7.0))
                .bg(bg)
                .text_color(fg)
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(if active {
                        pal.accent_soft
                    } else {
                        pal.surface3
                    })
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    on_click(cx);
                })
                .child(label)
                .into_any_element()
        };

        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(pal.border)
            .bg(pal.panel2)
            .flex_shrink_0()
            .child(
                div()
                    .id("pick-store-back")
                    .size(px(26.0))
                    .rounded(px(7.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        media_actions::picker_back_to_main(store_back.clone(), cx);
                    })
                    .child(icon(IconKind::ChevronLeft, 16.0, pal.text2)),
            )
            .child(sub_tab(
                "pick-st-0",
                "STICKER STORE".to_string(),
                store_tab == 0,
                Box::new(move |cx| {
                    store_t0.update(cx, |s, cx| {
                        s.pick_store_tab = 0;
                        cx.notify();
                    });
                }),
            ))
            .child(sub_tab(
                "pick-st-1",
                t(lang, "QUẢN LÝ STICKER", "MANAGE STICKERS").to_string(),
                store_tab == 1,
                Box::new(move |cx| {
                    store_t1.update(cx, |s, cx| {
                        s.pick_store_tab = 1;
                        cx.notify();
                    });
                    media_actions::open_stickers(store_t1.clone(), cx);
                }),
            ))
            .into_any_element()
    }

    fn render_sticker_grid(
        &self,
        key_prefix: &'static str,
        items: &[api::StickerHit],
        big: bool,
        pal: Palette,
        cx: &mut App,
    ) -> AnyElement {
        let cols: usize = if big { 6 } else { 4 };
        let cell_h = if big { 78.0 } else { 82.0 };
        let img_sz = if big { 68.0 } else { 72.0 };
        let mut grid = div().flex().flex_col().gap(px(4.0)).w_full();
        for (row_idx, chunk) in items.chunks(cols).enumerate() {
            let mut row = div().flex().items_center().gap(px(4.0)).w_full();
            for (c_idx, h) in chunk.iter().enumerate() {
                let sid = h.id;
                let cid = h.cat_id;
                let kind = h.kind;
                let src = h.thumb_src(THUMB_W);
                let store = self.store.clone();
                let inst_key = format!("{key_prefix}-{cid}-{sid}-{row_idx}-{c_idx}");
                let id = SharedString::from(inst_key.clone());
                row = row.child(
                    div()
                        .id(id)
                        .flex_1()
                        .h(px(cell_h))
                        .rounded(px(9.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            media_actions::send_sticker_now(store.clone(), sid, cid, kind, cx);
                        })
                        .child(render_picker_sticker_img(
                            &self.store,
                            &inst_key,
                            sid,
                            &src,
                            img_sz,
                            pal,
                            cx,
                        )),
                );
            }
            for _ in chunk.len()..cols {
                row = row.child(div().flex_1().h(px(cell_h)));
            }
            grid = grid.child(row);
        }
        grid.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_sticker_main(
        &self,
        packs: &[api::StickerPack],
        recent: &[api::RecentSticker],
        pack_hits: &HashMap<i64, Vec<api::StickerHit>>,
        pack_loading: &[i64],
        catalog_loading: bool,
        big: bool,
        lang: Lang,
        pal: Palette,
        cx: &mut App,
    ) -> AnyElement {
        let mut col = div().flex().flex_col().gap(px(12.0)).w_full();

        let recent_items: Vec<api::StickerHit> = recent
            .iter()
            .filter(|r| r.id > 0)
            .take(24)
            .map(|r| api::StickerHit {
                id: r.id,
                cat_id: r.cat_id,
                kind: if r.kind > 0 { r.kind } else { 7 },
                url: api::sticker_url(r.id, THUMB_W),
            })
            .collect();

        if !recent_items.is_empty() {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.muted)
                            .child(t(lang, "Gần đây", "Recent")),
                    )
                    .child(self.render_sticker_grid("rec", &recent_items, big, pal, cx)),
            );
        }

        for p in packs {
            let pid = p.id;
            let loading = pack_loading.contains(&pid);
            let store_open = self.store.clone();
            let mut sec = div().flex().flex_col().gap(px(6.0)).child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text2)
                            .truncate()
                            .child(p.name.clone()),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("pk-open-{pid}")))
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .text_size(px(11.5))
                            .text_color(pal.accent_fg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.accent_soft))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                media_actions::picker_open_pack(
                                    store_open.clone(),
                                    pid,
                                    false,
                                    cx,
                                );
                            })
                            .child(t(lang, "Xem ›", "View ›")),
                    ),
            );

            if let Some(list) = pack_hits.get(&pid) {
                if list.is_empty() {
                    sec = sec.child(Self::stub_text(
                        t(lang, "Không tải được bộ này.", "Failed to load this pack."),
                        pal,
                    ));
                } else {
                    sec = sec.child(self.render_sticker_grid("pk", list, big, pal, cx));
                }
            } else if loading {
                sec = sec.child(Self::stub_text(t(lang, "Đang tải…", "Loading…"), pal));
            }

            col = col.child(sec);
        }

        if packs.is_empty() {
            if catalog_loading {
                col = col.child(Self::stub_text(
                    t(lang, "Đang tải bộ sticker…", "Loading sticker packs…"),
                    pal,
                ));
            } else {
                col = col.child(Self::stub_text(
                    t(
                        lang,
                        "Chưa có bộ nào. Bấm + bên dưới để mở kho sticker.",
                        "No packs yet. Click + below to open the sticker store.",
                    ),
                    pal,
                ));
            }
        }

        col.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_sticker_search(
        &self,
        query: &str,
        hits: &[api::StickerHit],
        mine: &[api::StickerPack],
        store_packs: &[api::StickerPack],
        searching: bool,
        err: &str,
        big: bool,
        lang: Lang,
        pal: Palette,
        cx: &mut App,
    ) -> AnyElement {
        let groups = api::group_hits_by_pack(hits);
        let q_low = query.trim().to_lowercase();
        let matching_packs: Vec<&api::StickerPack> = if q_low.chars().count() >= 2 {
            let mut out = Vec::new();
            for p in mine.iter().chain(store_packs.iter()) {
                if p.id > 0
                    && p.name.to_lowercase().contains(&q_low)
                    && !out.iter().any(|x: &&api::StickerPack| x.id == p.id)
                {
                    out.push(p);
                    if out.len() >= 4 {
                        break;
                    }
                }
            }
            out
        } else {
            Vec::new()
        };
        let heading = format!("{} \"{query}\"", t(lang, "Kết quả cho", "Results for"));
        let mut col = div().flex().flex_col().gap(px(10.0)).w_full().child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.muted)
                .child(heading),
        );

        if !matching_packs.is_empty() {
            let mut pack_chips = div().flex().items_center().flex_wrap().gap(px(5.0));
            for p in matching_packs {
                let pid = p.id;
                let st_open = self.store.clone();
                let is_mine = mine.iter().any(|m| m.id == pid);
                pack_chips = pack_chips.child(
                    div()
                        .id(SharedString::from(format!("sr-pack-{pid}")))
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .bg(if is_mine { pal.accent_soft } else { pal.surface2 })
                        .border_1()
                        .border_color(if is_mine { pal.accent2 } else { pal.border })
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if is_mine { pal.accent_fg } else { pal.text2 })
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            media_actions::picker_open_pack(st_open.clone(), pid, false, cx);
                        })
                        .child(p.name.clone()),
                );
            }
            col = col.child(pack_chips);
        }

        if searching && groups.is_empty() {
            col = col.child(Self::stub_text(t(lang, "Đang tìm…", "Searching…"), pal));
        } else if !err.is_empty() && groups.is_empty() {
            col = col.child(Self::stub_text(
                format!("{}: {err}", t(lang, "Tìm lỗi", "Search error")),
                pal,
            ));
        } else if groups.is_empty() {
            col = col.child(Self::stub_text(
                t(lang, "Không có sticker nào.", "No stickers found."),
                pal,
            ));
        } else {
            for (cat, items) in groups {
                let name = api::pack_display_name(cat, mine, store_packs);
                let is_mine = mine.iter().any(|p| p.id == cat);
                let tag = if is_mine {
                    t(lang, "Đã tải", "Downloaded")
                } else {
                    t(lang, "Kho", "Store")
                };
                let (tag_bg, tag_fg) = if is_mine {
                    (pal.accent_soft, pal.accent_fg)
                } else {
                    (pal.surface3, pal.muted)
                };
                col = col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(pal.text2)
                                        .truncate()
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(1.0))
                                        .rounded_full()
                                        .bg(tag_bg)
                                        .text_color(tag_fg)
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(tag),
                                ),
                        )
                        .child(self.render_sticker_grid("sr", &items, big, pal, cx)),
                );
            }
        }
        col.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_store_body(
        &self,
        store_tab: usize,
        query: &str,
        mine: &[api::StickerPack],
        saved: &[api::StickerPack],
        owned: &[i64],
        store_packs: &[api::StickerPack],
        pack_hits: &HashMap<i64, Vec<api::StickerHit>>,
        store_loading: bool,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if store_tab == 1 {
            return self.render_manage_tab(mine, saved, store_packs, pack_hits, lang, pal, cx);
        }

        let q_low = query.to_lowercase();
        let store_list: Vec<api::StickerPack> = store_packs
            .iter()
            .filter(|p| q_low.is_empty() || p.name.to_lowercase().contains(&q_low))
            .cloned()
            .collect();

        if store_loading && store_list.is_empty() {
            return Self::stub_text(t(lang, "Đang tải kho…", "Loading store…"), pal);
        }
        if store_packs.is_empty() {
            return Self::stub_text(
                t(
                    lang,
                    "Không tải được kho sticker.",
                    "Failed to load sticker store.",
                ),
                pal,
            );
        }
        if store_list.is_empty() {
            return Self::stub_text(t(lang, "Không có bộ nào khớp.", "No matching packs."), pal);
        }

        let is_dl = |id: i64| -> bool {
            saved.iter().any(|p| p.id == id) || owned.contains(&id)
        };

        let mut sections: Vec<(&'static str, Vec<api::StickerPack>)> = Vec::new();
        let dl_list: Vec<_> = store_list.iter().filter(|p| is_dl(p.id)).cloned().collect();
        if !dl_list.is_empty() {
            sections.push((t(lang, "Đã tải", "Downloaded"), dl_list));
        }
        let free_list: Vec<_> = store_list
            .iter()
            .filter(|p| !is_dl(p.id) && p.price <= 0)
            .cloned()
            .collect();
        if !free_list.is_empty() {
            sections.push((t(lang, "Miễn phí", "Free"), free_list));
        }
        let paid_list: Vec<_> = store_list
            .iter()
            .filter(|p| !is_dl(p.id) && p.price > 0)
            .cloned()
            .collect();
        if !paid_list.is_empty() {
            sections.push((t(lang, "Trả phí", "Paid"), paid_list));
        }

        let mut sections_col = div().flex().flex_col().gap(px(12.0)).w_full();
        let total_packs: usize = sections.iter().map(|(_, list)| list.len()).sum();
        let mut remaining_budget = self.store_limit.max(STORE_PAGE_STEP);
        for (title, items) in sections {
            if remaining_budget == 0 {
                break;
            }
            let count = items.len();
            let take_n = count.min(remaining_budget);
            remaining_budget = remaining_budget.saturating_sub(take_n);
            let mut grid = div().flex().flex_wrap().gap(px(8.0)).w_full();
            for p in items.into_iter().take(take_n) {
                let pid = p.id;
                let downloaded = is_dl(pid);
                let src = {
                    let preview = p.preview_img();
                    if !preview.is_empty() {
                        preview.to_string()
                    } else {
                        pack_thumb_src(&p, pack_hits)
                    }
                };
                let letter: String = p.name.chars().next().unwrap_or('?').to_string();
                let store_open = self.store.clone();
                let store_dl = self.store.clone();

                let mut card = div()
                    .id(SharedString::from(format!("sc-{pid}")))
                    .relative()
                    .w(px(108.0))
                    .p(px(7.0))
                    .rounded(px(10.0))
                    .bg(pal.surface2)
                    .border_1()
                    .border_color(pal.border)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(5.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        media_actions::picker_open_pack(store_open.clone(), pid, true, cx);
                    })
                    .child(render_contain_thumb(
                        &self.store,
                        &src,
                        68.0,
                        Some(&letter),
                        pal,
                        cx,
                    ))
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text)
                            .truncate()
                            .child(p.name.clone()),
                    );

                if p.price > 0 {
                    card = card.child(
                        div()
                            .absolute()
                            .top(px(5.0))
                            .left(px(5.0))
                            .px(px(4.0))
                            .py(px(1.0))
                            .rounded(px(5.0))
                            .bg(pal.glass)
                            .text_size(px(10.0))
                            .child("💰"),
                    );
                }

                card = card.child(
                    div()
                        .id(SharedString::from(format!("sc-dl-{pid}")))
                        .absolute()
                        .top(px(5.0))
                        .right(px(5.0))
                        .size(px(22.0))
                        .rounded(px(6.0))
                        .bg(if downloaded {
                            hexa(0x22c55e, 0.18)
                        } else {
                            pal.accent_soft
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            media_actions::toggle_saved_pack(store_dl.clone(), pid, cx);
                        })
                        .child(icon(
                            if downloaded {
                                IconKind::Check
                            } else {
                                IconKind::Download
                            },
                            12.0,
                            if downloaded { pal.green } else { pal.accent_fg },
                        )),
                );
                grid = grid.child(card);
            }

            sections_col = sections_col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.muted)
                            .child(format!("{title} ({count})")),
                    )
                    .child(grid),
            );
        }

        if total_packs > self.store_limit {
            let left = total_packs.saturating_sub(self.store_limit);
            let label = if lang.is_en() {
                format!("Load more ({left} remaining)")
            } else {
                format!("Xem thêm bộ sticker (còn {left} bộ)")
            };
            sections_col = sections_col.child(
                div()
                    .id("store-load-more")
                    .w_full()
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(pal.surface2)
                    .border_1()
                    .border_color(pal.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.accent_fg)
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.store_limit = this.store_limit.saturating_add(STORE_PAGE_STEP);
                        cx.notify();
                    }))
                    .child(label),
            );
        }

        sections_col.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_manage_tab(
        &self,
        packs: &[api::StickerPack],
        saved: &[api::StickerPack],
        store_packs: &[api::StickerPack],
        pack_hits: &HashMap<i64, Vec<api::StickerHit>>,
        lang: Lang,
        pal: Palette,
        cx: &mut App,
    ) -> AnyElement {
        if packs.is_empty() {
            return Self::stub_text(
                t(
                    lang,
                    "Chưa tải bộ nào. Sang tab STICKER STORE để tải.",
                    "No packs downloaded yet. Switch to STICKER STORE to download.",
                ),
                pal,
            );
        }

        let mut col = div().flex().flex_col().gap(px(6.0)).w_full().child(
            div()
                .text_size(px(11.5))
                .text_color(pal.muted)
                .pb(px(4.0))
                .child(t(
                    lang,
                    "Sắp xếp thứ tự hoặc xoá bộ sticker đã tải",
                    "Reorder or remove downloaded sticker packs",
                )),
        );

        for (idx, p) in packs.iter().enumerate() {
            let pid = p.id;
            let local = saved.iter().any(|x| x.id == pid);
            let count = pack_hits
                .get(&pid)
                .map(|v| v.len())
                .filter(|n| *n > 0)
                .map(|n| n.to_string())
                .unwrap_or_else(|| {
                    let tot = store_packs
                        .iter()
                        .find(|x| x.id == pid)
                        .map(|x| x.total)
                        .unwrap_or(0);
                    if tot > 0 {
                        tot.to_string()
                    } else {
                        "?".to_string()
                    }
                });
            let sub_label = if local {
                format!(
                    "{count} {}",
                    t(lang, "sticker (đã tải)", "stickers (downloaded)")
                )
            } else {
                format!(
                    "{count} {}",
                    t(lang, "sticker (đồng bộ Zalo)", "stickers (synced)")
                )
            };
            let letter: String = p.name.chars().next().unwrap_or('?').to_string();
            let preview = pack_thumb_src(p, pack_hits);
            let prev_id = idx.checked_sub(1).and_then(|i| packs.get(i)).map(|x| x.id);
            let next_id = packs.get(idx + 1).map(|x| x.id);

            let store_open = self.store.clone();
            let store_del = self.store.clone();

            let mut row = div()
                .id(SharedString::from(format!("mg-{pid}")))
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(9.0))
                .bg(pal.surface2)
                .border_1()
                .border_color(pal.border)
                .hover(move |s| s.bg(pal.surface3))
                .child(
                    div()
                        .id(SharedString::from(format!("mg-open-{pid}")))
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            media_actions::picker_open_pack(store_open.clone(), pid, true, cx);
                        })
                        .child(render_contain_thumb(
                            &self.store,
                            &preview,
                            36.0,
                            Some(&letter),
                            pal,
                            cx,
                        ))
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
                                        .text_color(pal.text)
                                        .truncate()
                                        .child(p.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(pal.muted)
                                        .child(sub_label),
                                ),
                        ),
                );

            if let Some(pid_prev) = prev_id {
                let st_up = self.store.clone();
                row = row.child(
                    div()
                        .id(SharedString::from(format!("mg-up-{pid}")))
                        .size(px(24.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.panel2))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            media_actions::reorder_sticker_packs(st_up.clone(), pid, pid_prev, cx);
                        })
                        .child(icon(IconKind::ChevronUp, 14.0, pal.text2)),
                );
            }
            if let Some(pid_next) = next_id {
                let st_dn = self.store.clone();
                row = row.child(
                    div()
                        .id(SharedString::from(format!("mg-dn-{pid}")))
                        .size(px(24.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.panel2))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            media_actions::reorder_sticker_packs(st_dn.clone(), pid, pid_next, cx);
                        })
                        .child(icon(IconKind::ChevronDown, 14.0, pal.text2)),
                );
            }

            row = row.child(
                div()
                    .id(SharedString::from(format!("mg-del-{pid}")))
                    .size(px(26.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hexa(0xf05d67, 0.16)))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        media_actions::remove_sticker_pack(store_del.clone(), pid, cx);
                    })
                    .child(icon(IconKind::Trash, 14.0, pal.danger)),
            );

            col = col.child(row);
        }

        col.into_any_element()
    }

    fn render_bottom_bar(
        &self,
        mine: &[api::StickerPack],
        pack_hits: &HashMap<i64, Vec<api::StickerHit>>,
        pack_view: Option<i64>,
        store_view: bool,
        store_tab: usize,
        pal: Palette,
        cx: &mut App,
    ) -> AnyElement {
        let store_recent = self.store.clone();
        let store_open_store = self.store.clone();
        let recent_active = pack_view.is_none() && !store_view;
        let store_active = store_view && store_tab == 0;

        let mut bar = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(8.0))
            .py(px(6.0))
            .rounded_b(px(13.0))
            .border_t_1()
            .border_color(pal.border)
            .bg(pal.panel2)
            .flex_shrink_0()
            .child(
                div()
                    .id("pick-bar-recent")
                    .size(px(32.0))
                    .rounded(px(8.0))
                    .bg(if recent_active {
                        pal.accent_soft
                    } else {
                        gpui::transparent_black()
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        media_actions::picker_back_to_main(store_recent.clone(), cx);
                    })
                    .child(icon(
                        IconKind::Clock,
                        15.0,
                        if recent_active {
                            pal.accent_fg
                        } else {
                            pal.muted
                        },
                    )),
            );

        if mine.len() > 5 {
            let handle_l = self.bar_scroll.clone();
            bar = bar.child(
                div()
                    .id("pick-bar-left")
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let cur = handle_l.offset();
                        let next_x = (cur.x + px(140.0)).min(px(0.0));
                        handle_l.set_offset(point(next_x, cur.y));
                    })
                    .child(icon(IconKind::ChevronLeft, 13.0, pal.muted)),
            );
        }

        let mut strip = div()
            .id("pick-bar-scroll")
            .flex_1()
            .min_w_0()
            .overflow_x_scroll()
            .track_scroll(&self.bar_scroll)
            .flex()
            .items_center()
            .gap(px(4.0));

        for p in mine {
            let pid = p.id;
            let active = pack_view == Some(pid);
            let src = pack_thumb_src(p, pack_hits);
            let letter: String = p.name.chars().next().unwrap_or('?').to_string();
            let st_open = self.store.clone();
            strip = strip.child(
                div()
                    .id(SharedString::from(format!("pb-{pid}")))
                    .size(px(32.0))
                    .rounded(px(8.0))
                    .bg(if active {
                        pal.accent_soft
                    } else {
                        gpui::transparent_black()
                    })
                    .border_1()
                    .border_color(if active {
                        pal.accent
                    } else {
                        gpui::transparent_black()
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        media_actions::picker_open_pack(st_open.clone(), pid, false, cx);
                    })
                    .child(render_contain_thumb(
                        &self.store,
                        &src,
                        24.0,
                        Some(&letter),
                        pal,
                        cx,
                    )),
            );
        }
        bar = bar.child(strip);

        if mine.len() > 5 {
            let handle_r = self.bar_scroll.clone();
            bar = bar.child(
                div()
                    .id("pick-bar-right")
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let cur = handle_r.offset();
                        handle_r.set_offset(point(cur.x - px(140.0), cur.y));
                    })
                    .child(icon(IconKind::ChevronRight, 13.0, pal.muted)),
            );
        }

        bar = bar.child(
            div()
                .id("pick-bar-store")
                .size(px(32.0))
                .rounded(px(8.0))
                .bg(if store_active {
                    pal.accent_soft
                } else {
                    gpui::transparent_black()
                })
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface3))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    media_actions::picker_open_store(store_open_store.clone(), cx);
                })
                .child(icon(
                    IconKind::Plus,
                    15.0,
                    if store_active {
                        pal.accent_fg
                    } else {
                        pal.muted
                    },
                )),
        );

        bar.into_any_element()
    }

    fn render_emoji_tab(
        &self,
        entries: &[api::EmojiEntry],
        query: &str,
        big: bool,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let q = query.to_lowercase();
        let filtering = !q.is_empty();
        let all_rows = api::zalo_emoji_rows(entries);
        let cols: usize = if big { 11 } else { 8 };

        // Chỉ dùng bộ emoji sprite Zalo — khi đang nạp lần đầu hiện trạng thái chờ (không trộn font hệ thống).
        if all_rows.is_empty() && !filtering {
            return Self::stub_text(
                t(lang, "Đang tải bộ emoji Zalo…", "Loading Zalo emojis…"),
                pal,
            );
        }

        // Lấy sprite emoji thật đại diện cho từng danh mục (không dùng ký tự Unicode color-emoji hay bị trống).
        let mut cat_sprite_pos: HashMap<&'static str, String> = HashMap::new();
        for (idx, _, pos) in &all_rows {
            let grp = api::emoji_group_label(*idx);
            cat_sprite_pos.entry(grp).or_insert_with(|| pos.clone());
        }

        let filtered_rows: Vec<(usize, String, String)> = all_rows
            .into_iter()
            .filter(|(idx, code, _)| {
                if filtering {
                    code.to_lowercase().contains(&q)
                } else if let Some(grp) = self.emoji_group_filter {
                    api::emoji_group_label(*idx) == grp
                } else {
                    true
                }
            })
            .collect();

        let mut col = div().flex().flex_col().gap(px(8.0)).w_full();

        // Thanh chọn nhóm emoji khi không tìm kiếm.
        if !filtering {
            let all_active = self.emoji_group_filter.is_none();
            let mut cat_bar = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(3.0))
                .pb(px(5.0))
                .border_b_1()
                .border_color(pal.border)
                .child(
                    div()
                        .id("emo-cat-all")
                        .h(px(26.0))
                        .px(px(8.0))
                        .rounded(px(6.0))
                        .bg(if all_active {
                            pal.accent_soft
                        } else {
                            gpui::transparent_black()
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(if all_active { pal.accent_fg } else { pal.muted })
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .tooltip(move |window, cx| {
                            Tooltip::new(t(lang, "Tất cả emoji", "All emojis")).build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.emoji_group_filter = None;
                            this.body_scroll.set_offset(point(px(0.0), px(0.0)));
                            cx.notify();
                        }))
                        .child(t(lang, "Tất cả", "All")),
                );

            for &(raw_grp, fallback_ico) in EMOJI_GROUPS {
                let active = self.emoji_group_filter == Some(raw_grp);
                let tip_label = SharedString::from(localize_emoji_group(lang, raw_grp));
                let badge_el: AnyElement = if let Some(cell) = cat_sprite_pos
                    .get(raw_grp)
                    .and_then(|pos| request_emoji_for_store(&self.store, pos, cx))
                {
                    img(ImageSource::Render(cell))
                        .size(px(17.0))
                        .object_fit(ObjectFit::Contain)
                        .into_any_element()
                } else {
                    icon(
                        fallback_ico,
                        14.0,
                        if active { pal.accent_fg } else { pal.muted },
                    )
                };
                cat_bar = cat_bar.child(
                    div()
                        .id(SharedString::from(format!("emo-cat-{raw_grp}")))
                        .size(px(26.0))
                        .rounded(px(6.0))
                        .bg(if active {
                            pal.accent_soft
                        } else {
                            gpui::transparent_black()
                        })
                        .when(active, |el| {
                            el.border_1().border_color(hexa(0x0b7cff, 0.28))
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .tooltip(move |window, cx| {
                            Tooltip::new(tip_label.clone()).build(window, cx)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.emoji_group_filter = Some(raw_grp);
                            this.body_scroll.set_offset(point(px(0.0), px(0.0)));
                            cx.notify();
                        }))
                        .child(badge_el),
                );
            }
            col = col.child(cat_bar);
        }

        if filtered_rows.is_empty() {
            col = col.child(Self::stub_text(
                t(lang, "Không có emoji nào khớp.", "No matching emoji."),
                pal,
            ));
            return col.into_any_element();
        }

        // Nhóm theo danh mục gốc Zalo khi không lọc từ khoá.
        let mut sections: Vec<(String, Vec<(usize, String, String)>)> = Vec::new();
        for row in filtered_rows {
            if filtering {
                match sections.last_mut() {
                    Some((_, items)) => items.push(row),
                    None => sections.push((String::new(), vec![row])),
                }
            } else {
                let label = localize_emoji_group(lang, api::emoji_group_label(row.0));
                match sections.last_mut() {
                    Some((lbl, items)) if *lbl == label => items.push(row),
                    _ => sections.push((label, vec![row])),
                }
            }
        }

        for (sec_idx, (label, items)) in sections.into_iter().enumerate() {
            let mut sec_wrap = div().flex().flex_col().gap(px(5.0)).w_full();
            if !filtering && !label.is_empty() {
                sec_wrap = sec_wrap.child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.muted)
                        .child(label),
                );
            }
            let mut grid = div().flex().flex_col().gap(px(2.0)).w_full();
            for (row_idx, chunk) in items.chunks(cols).enumerate() {
                let mut row = div().flex().items_center().gap(px(2.0)).w_full();
                for (c_idx, (_orig_idx, code, pos)) in chunk.iter().enumerate() {
                    let cell_img = request_emoji_for_store(&self.store, pos, cx);
                    let resolved = crate::emoji_shortcode::resolve_picker_insert(code, pos);
                    let st = self.store.clone();
                    let ins = if resolved.is_ascii() {
                        format!("{resolved} ")
                    } else {
                        resolved.clone()
                    };

                    // Chỉ hiển thị bộ sprite emoji Zalo — KHÔNG fallback sang font emoji hệ thống
                    // (tránh nhấp nháy giữa emoji vàng hệ thống và sprite Zalo khi đang giải mã).
                    let inner: AnyElement = if let Some(arc_img) = cell_img {
                        img(ImageSource::Render(arc_img))
                            .size(px(24.0))
                            .object_fit(ObjectFit::Contain)
                            .into_any_element()
                    } else {
                        div()
                            .size(px(20.0))
                            .rounded_full()
                            .bg(hexa(0x94a3b8, if pal.is_dark { 0.10 } else { 0.12 }))
                            .into_any_element()
                    };

                    row = row.child(
                        div()
                            .id(SharedString::from(format!(
                                "em-{sec_idx}-{row_idx}-{c_idx}"
                            )))
                            .flex_1()
                            .h(px(34.0))
                            .rounded(px(7.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                st.update(cx, |_, cx| {
                                    cx.emit(AppEvent::ComposerInsertText(ins.clone()));
                                });
                            })
                            .child(inner),
                    );
                }
                for _ in chunk.len()..cols {
                    row = row.child(div().flex_1().h(px(34.0)));
                }
                grid = grid.child(row);
            }
            sec_wrap = sec_wrap.child(grid);
            col = col.child(sec_wrap);
        }

        col.into_any_element()
    }

    fn render_gif_tab(
        &self,
        items: &[api::GifItem],
        loading: bool,
        err: &str,
        kw: &str,
        big: bool,
        lang: Lang,
        pal: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if loading && items.is_empty() {
            return Self::stub_text(t(lang, "Đang tải kho GIF…", "Loading GIFs…"), pal);
        }
        if !err.is_empty() && items.is_empty() {
            let st_retry = self.store.clone();
            let retry_kw = kw.to_string();
            return div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .py(px(28.0))
                .px(px(12.0))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(pal.muted)
                        .text_center()
                        .child(format!(
                            "{}: {err}",
                            t(lang, "Không tải được kho GIF", "Failed to load GIFs")
                        )),
                )
                .child(
                    div()
                        .id("gif-retry")
                        .px(px(12.0))
                        .py(px(5.0))
                        .rounded(px(7.0))
                        .bg(pal.surface2)
                        .border_1()
                        .border_color(pal.border)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text)
                        .cursor_pointer()
                        .hover(move |s| s.bg(pal.surface3))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            media_actions::load_gifs(st_retry.clone(), retry_kw.clone(), cx);
                        })
                        .child(t(lang, "Thử lại", "Retry")),
                )
                .into_any_element();
        }
        if items.is_empty() {
            return Self::stub_text(
                t(lang, "Không có GIF khớp từ khoá.", "No matching GIFs."),
                pal,
            );
        }

        // Bố cục Pinterest Masonry chuẩn theo đúng tỉ lệ thật từng GIF (2 cột thường, 3 cột phóng to):
        // Mặc định hiển thị khung tĩnh 0 cực nhẹ (0% giật giao diện), rê chuột vào ô nào chỉ phát động đúng ô đó!
        let cols: usize = if big { 3 } else { 2 };
        let col_w: f32 = if big { 166.0 } else { 174.0 };
        let mut columns: Vec<Vec<(usize, &api::GifItem, f32)>> = vec![Vec::new(); cols];
        let mut col_heights: Vec<f32> = vec![0.0; cols];

        for (idx, g) in items.iter().enumerate() {
            let src = if !g.preview.is_empty() {
                g.preview.as_str()
            } else {
                g.url.as_str()
            };
            let (nw, nh) = if let Some(cached) = media_cache::get_cached(src, 240, 0) {
                let sz = cached.size(0);
                ((sz.width.0 as f32).max(1.0), (sz.height.0 as f32).max(1.0))
            } else if g.width > 0 && g.height > 0 {
                (g.width as f32, g.height as f32)
            } else {
                (174.0, 128.0)
            };
            let tile_h = ((col_w * nh) / nw).clamp(72.0, 260.0).round();
            let best_col = col_heights
                .iter()
                .enumerate()
                .min_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
                .map(|(i, _)| i)
                .unwrap_or(0);
            columns[best_col].push((idx, g, tile_h));
            col_heights[best_col] += tile_h + 6.0;
        }

        let mut masonry = div()
            .flex()
            .items_start()
            .gap(px(6.0))
            .w_full();

        for (col_idx, col_items) in columns.into_iter().enumerate() {
            let mut col_div = div()
                .id(SharedString::from(format!("gif-col-{col_idx}")))
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(6.0));

            for (idx, g, tile_h) in col_items {
                let gif = g.clone();
                let src = if !g.preview.is_empty() {
                    g.preview.clone()
                } else {
                    g.url.clone()
                };
                let tile_key = format!("gif-{idx}-{}", g.id);
                let is_hovered = self
                    .hovered_gif
                    .as_ref()
                    .is_some_and(|(k, _, _)| k == &tile_key);

                // Nếu đang hover ô này: phát từng khung mượt (single-frame-at-a-time) qua `hover_gif`;
                // còn lại dùng khung tĩnh 0 cực nhẹ đã cache.
                let display_img: Option<Arc<RenderImage>> = if is_hovered {
                    let src_h = src.clone();
                    let weak_h = cx.entity().downgrade();
                    let hover_sf = media_cache::request_gif_hover_frames(src_h, 240, move |_| {
                        let _ = weak_h;
                    });
                    if let Some(sf) = hover_sf {
                        let elapsed = self
                            .hovered_gif
                            .as_ref()
                            .map(|(_, t0, _)| t0.elapsed().as_millis() as u64)
                            .unwrap_or(0);
                        let step = (sf.delay_ms as u64).max(50);
                        let fi = ((elapsed / step) as usize) % sf.frames.len().max(1);
                        sf.frames.get(fi).cloned()
                    } else {
                        request_contain_image(&self.store, &src, 240, cx)
                    }
                } else {
                    request_contain_image(&self.store, &src, 240, cx)
                };

                let inner: AnyElement = if let Some(arc_img) = display_img {
                    img(ImageSource::Render(arc_img))
                        .w_full()
                        .h(px(tile_h))
                        .rounded(px(8.0))
                        .object_fit(ObjectFit::Cover)
                        .into_any_element()
                } else {
                    div()
                        .w_full()
                        .h(px(tile_h))
                        .rounded(px(8.0))
                        .bg(pal.surface2)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(IconKind::Image, 20.0, pal.faint))
                        .into_any_element()
                };

                let st_send = self.store.clone();
                let hover_key = tile_key.clone();
                col_div = col_div.child(
                    div()
                        .id(SharedString::from(tile_key))
                        .w_full()
                        .h(px(tile_h))
                        .rounded(px(8.0))
                        .overflow_hidden()
                        .bg(pal.surface2)
                        .border_1()
                        .border_color(if is_hovered { pal.accent } else { pal.border })
                        .cursor_pointer()
                        .on_hover(cx.listener(move |this, hovering: &bool, _window, cx| {
                            if *hovering {
                                let gen = this
                                    .hovered_gif
                                    .as_ref()
                                    .map(|(_, _, g)| g.wrapping_add(1))
                                    .unwrap_or(1);
                                this.hovered_gif = Some((hover_key.clone(), Instant::now(), gen));
                                cx.notify();
                                cx.spawn(async move |weak, cx| {
                                    for _ in 0..80 {
                                        cx.background_executor()
                                            .timer(Duration::from_millis(85))
                                            .await;
                                        let keep = weak
                                            .update(cx, |v, cx| {
                                                let active = v
                                                    .hovered_gif
                                                    .as_ref()
                                                    .is_some_and(|(_, _, g)| *g == gen);
                                                if active {
                                                    cx.notify();
                                                }
                                                active
                                            })
                                            .unwrap_or(false);
                                        if !keep {
                                            break;
                                        }
                                    }
                                })
                                .detach();
                            } else if this
                                .hovered_gif
                                .as_ref()
                                .is_some_and(|(k, _, _)| k == &hover_key)
                            {
                                this.hovered_gif = None;
                                media_cache::clear_gif_hover_frames();
                                cx.notify();
                            }
                        }))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            media_cache::clear_gif_hover_frames();
                            media_actions::send_gif_now(st_send.clone(), gif.clone(), cx);
                        })
                        .child(inner),
                );
            }

            masonry = masonry.child(col_div);
        }

        masonry.into_any_element()
    }

    fn stub_text(msg: impl Into<SharedString>, pal: Palette) -> AnyElement {
        div()
            .w_full()
            .py(px(28.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.5))
            .text_color(pal.muted)
            .text_center()
            .child(msg.into())
            .into_any_element()
    }
}

impl Render for PickerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.store.read(cx).sticker_open;
        if !open {
            if self.hovered_gif.take().is_some() {
                media_cache::clear_gif_hover_frames();
            }
            return div().into_any_element();
        }

        self.sync_input_state(window, cx);

        let (
            lang,
            theme_name,
            tab,
            big,
            store_view,
            store_tab,
            pack_view,
            kw,
            hits,
            mine,
            saved,
            owned,
            store_packs,
            pack_hits,
            pack_loading,
            recent,
            store_loading,
            searching,
            search_err,
            emoji_entries,
            gif_items,
            gif_loading,
            gif_err,
            show_info,
            rail_tab,
            has_active,
        ) = {
            let s = self.store.read(cx);
            (
                s.lang(),
                s.shell_settings.theme.clone(),
                s.pick_tab,
                s.pick_big,
                s.pick_store_view,
                s.pick_store_tab,
                s.pick_pack_view,
                s.sticker_kw.clone(),
                s.sticker_hits.clone(),
                s.downloaded_packs(),
                s.saved_packs.clone(),
                s.owned_packs.clone(),
                s.sticker_store_packs.clone(),
                s.sticker_pack_hits.clone(),
                s.sticker_pack_loading.clone(),
                s.sticker_recent.clone(),
                s.sticker_loading,
                s.sticker_searching,
                s.sticker_search_err.clone(),
                s.emoji_entries.clone(),
                s.gif_items.clone(),
                s.gif_loading,
                s.gif_err.clone(),
                s.show_info,
                s.rail_tab,
                s.active.is_some(),
            )
        };

        let pal = palette(&theme_name);
        let query = if tab == 0 || tab == 2 {
            kw.trim().to_string()
        } else {
            String::new()
        };
        let main_packs: Vec<api::StickerPack> = mine
            .iter()
            .take(media_actions::MAIN_PACK_LIMIT)
            .cloned()
            .collect();
        let show_bar = tab == 0 && (!store_view || store_tab == 1 || pack_view.is_some());
        let search_active = tab == 0 && !store_view && pack_view.is_none() && !query.is_empty();

        // Tự động khoá/kẹp kích thước khung chọn Sticker/Emoji/GIF theo vùng khả dụng của khung chat
        // để khi cửa sổ hẹp (kiểu điện thoại / chia đôi màn hình) không bao giờ bị tràn ra ngoài.
        let vp = window.viewport_size();
        let vw = logical(vp.width);
        let vh = logical(vp.height);
        let side_w = if vw > 100.0 && vw < 900.0 {
            0.0
        } else if vw > 100.0 && vw < 1060.0 {
            286.0
        } else {
            320.0
        };
        let info_w = if show_info && rail_tab != 1 && has_active && vw >= 1160.0 {
            300.0
        } else {
            0.0
        };
        let avail_w = if vw > 100.0 {
            (vw - 64.0 - side_w - info_w - 24.0).max(280.0)
        } else {
            PICKER_W_BIG
        };
        let avail_h = if vh > 100.0 {
            (vh - 190.0).max(260.0)
        } else {
            PICKER_H_BIG
        };
        let can_expand = avail_w >= PICKER_W_NORMAL + 64.0 && avail_h >= PICKER_H_NORMAL + 40.0;
        let effective_big = big && can_expand;
        let (w, h) = if effective_big {
            (PICKER_W_BIG.min(avail_w), PICKER_H_BIG.min(avail_h))
        } else {
            (PICKER_W_NORMAL.min(avail_w), PICKER_H_NORMAL.min(avail_h))
        };

        let body_content: AnyElement = if tab == 1 {
            self.render_emoji_tab(&emoji_entries, &query, effective_big, lang, pal, cx)
        } else if tab == 2 {
            self.render_gif_tab(&gif_items, gif_loading, &gif_err, &kw, effective_big, lang, pal, cx)
        } else if let Some(pv) = pack_view {
            let items = pack_hits.get(&pv).cloned().unwrap_or_default();
            let loading = pack_loading.contains(&pv);
            if loading && items.is_empty() {
                Self::stub_text(t(lang, "Đang tải bộ…", "Loading pack…"), pal)
            } else if items.is_empty() {
                Self::stub_text(
                    t(lang, "Không tải được bộ này.", "Failed to load this pack."),
                    pal,
                )
            } else {
                self.render_sticker_grid("pv", &items, effective_big, pal, cx)
            }
        } else if store_view {
            self.render_store_body(
                store_tab,
                &query,
                &mine,
                &saved,
                &owned,
                &store_packs,
                &pack_hits,
                store_loading,
                lang,
                pal,
                cx,
            )
        } else if search_active {
            self.render_sticker_search(
                &query,
                &hits,
                &mine,
                &store_packs,
                searching,
                &search_err,
                effective_big,
                lang,
                pal,
                cx,
            )
        } else {
            self.render_sticker_main(
                &main_packs,
                &recent,
                &pack_hits,
                &pack_loading,
                store_loading,
                effective_big,
                lang,
                pal,
                cx,
            )
        };

        let mut panel = div()
            .id("picker-popover")
            .occlude()
            .w(px(w))
            .h(px(h))
            .rounded(px(14.0))
            .bg(pal.glass)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .flex()
            .flex_col()
            .overflow_hidden()
            .text_color(pal.text)
            .on_scroll(|_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                let prev_tab = this.store.read(cx).pick_tab;
                this.last_outside_dismiss = Some((prev_tab, Instant::now()));
                this.store.update(cx, |s, cx| {
                    if s.sticker_open {
                        s.sticker_open = false;
                        cx.notify();
                    }
                });
            }))
            .child(self.render_header(tab, effective_big, can_expand, lang, pal));

        // Hiển thị ô tìm kiếm gọn cho tab Sticker (khi không ở chi tiết bộ) và tab GIF; tab Emoji giữ sạch không có ô tìm kiếm.
        if (tab == 0 && pack_view.is_none()) || tab == 2 {
            panel = panel.child(self.render_search_bar(pal, cx));
        }

        if tab == 0 {
            if let Some(pv) = pack_view {
                panel = panel.child(self.render_pack_detail_header(
                    pv,
                    &mine,
                    &saved,
                    &owned,
                    &store_packs,
                    &pack_hits,
                    lang,
                    pal,
                ));
            } else if store_view {
                panel = panel.child(self.render_store_header(store_tab, lang, pal));
            }
        }

        panel = panel.child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("picker-body")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_y_scroll()
                        .track_scroll(&self.body_scroll)
                        .p(px(10.0))
                        .child(body_content),
                )
                .child(vertical_scrollbar_auto(
                    "picker-body-scrollbar",
                    &self.body_scroll,
                    pal,
                )),
        );

        if show_bar {
            panel = panel.child(self.render_bottom_bar(
                &mine,
                &pack_hits,
                pack_view,
                store_view,
                store_tab,
                pal,
                cx,
            ));
        }

        panel.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_dimensions_expand_when_big() {
        assert!(PICKER_W_BIG > PICKER_W_NORMAL);
        assert!(PICKER_H_BIG > PICKER_H_NORMAL);
        assert_eq!(THUMB_W, 130);
    }

    #[test]
    fn localize_emoji_group_maps_vi_and_en() {
        assert_eq!(localize_emoji_group(Lang::Vi, "Cảm xúc"), "Cảm xúc");
        assert_eq!(localize_emoji_group(Lang::En, "Cảm xúc"), "Smileys");
        assert_eq!(localize_emoji_group(Lang::En, "Đồ ăn"), "Food");
        assert_eq!(localize_emoji_group(Lang::En, "Quốc gia"), "Flags");
    }
}
