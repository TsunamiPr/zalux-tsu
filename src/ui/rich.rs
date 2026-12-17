//! `render_rich_card` & `render_link_preview_card` thuần GPUI cho tin OA / ZInstant /
//! Thẻ chào mừng (Greeting Ecard) / Xem trước liên kết (`parselink`).
//!
//! Hoàn toàn render theo model `zalo_app::rich::RichMessage`, không bao giờ chạy HTML/JS.

use std::collections::{HashMap, HashSet, VecDeque};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{OnceLock, RwLock};

use gpui::prelude::*;
use crate::ui::zoom::px;
use gpui::{
    AnyElement, App, AsyncApp, ElementId, Entity, FontWeight, ImageSource, MouseButton, ObjectFit,
    SharedString, Window, div, img, linear_color_stop, linear_gradient,
};
use zalo_app::rich::{
    RichBlock, RichGreeting, RichInline, RichMessage, RichSource, banner_for_theme, fallback_image,
};

use crate::api;
use crate::app::{AppStore, media_actions, social_actions, spawn_bg};
use crate::i18n::{Lang, t};
use crate::ui::common::{
    render_async_img, render_avatar, render_picker_sticker_img, request_image_for_store,
};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hex, hexa};

// ---------------------------------------------------------------------------
// Bộ nhớ đệm bất đồng bộ cho ZInstant hydrate, Greeting stickers & Link preview
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum RichLoad {
    Pending,
    Done,
    Failed,
}

const HYDRATE_CACHE_MAX: usize = 160;

struct HydrateCache {
    map: HashMap<String, Result<RichMessage, ()>>,
    order: VecDeque<String>,
    inflight: HashSet<String>,
}

impl HydrateCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            inflight: HashSet::new(),
        }
    }

    fn insert(&mut self, key: String, val: Result<RichMessage, ()>) {
        if !self.map.contains_key(&key) {
            while self.map.len() >= HYDRATE_CACHE_MAX {
                if let Some(old) = self.order.pop_front() {
                    self.map.remove(&old);
                } else {
                    self.map.clear();
                    break;
                }
            }
            self.order.push_back(key.clone());
        }
        self.map.insert(key, val);
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.inflight.clear();
    }
}

fn hydrate_cache() -> &'static RwLock<HydrateCache> {
    static CACHE: OnceLock<RwLock<HydrateCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HydrateCache::new()))
}

struct GreetingStickerCache {
    hello: Option<Vec<api::StickerHit>>,
    hello_inflight: bool,
    packs: HashMap<i64, Vec<api::StickerHit>>,
    packs_inflight: HashSet<i64>,
}

impl GreetingStickerCache {
    fn new() -> Self {
        Self {
            hello: None,
            hello_inflight: false,
            packs: HashMap::new(),
            packs_inflight: HashSet::new(),
        }
    }

    fn clear(&mut self) {
        self.hello = None;
        self.hello_inflight = false;
        self.packs.clear();
        self.packs_inflight.clear();
    }
}

fn greeting_cache() -> &'static RwLock<GreetingStickerCache> {
    static CACHE: OnceLock<RwLock<GreetingStickerCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(GreetingStickerCache::new()))
}

fn resolve_hydrated_rich(
    store: &Entity<AppStore>,
    rich: &RichMessage,
    cache_salt: u64,
    cx: &mut App,
) -> (RichMessage, RichLoad) {
    let url = rich.data_url.trim();
    if url.is_empty() || rich.source == RichSource::ZinstantHtml {
        return (rich.clone(), RichLoad::Done);
    }
    let cache_key = format!("{url}#{cache_salt:x}");

    if let Ok(g) = hydrate_cache().read() {
        if let Some(res) = g.map.get(&cache_key) {
            return match res {
                Ok(hydrated) => (hydrated.clone(), RichLoad::Done),
                Err(()) => (rich.clone(), RichLoad::Failed),
            };
        }
    }

    let should_spawn = hydrate_cache()
        .write()
        .map(|mut g| !g.map.contains_key(&cache_key) && g.inflight.insert(cache_key.clone()))
        .unwrap_or(false);

    if should_spawn {
        let key = cache_key;
        let input = rich.clone();
        let weak = store.downgrade();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let fetched = spawn_bg(async move { api::hydrate_rich(&input).await }).await;
            let entry = match fetched {
                Ok(Ok(v)) => Ok(v),
                _ => Err(()),
            };
            if let Ok(mut g) = hydrate_cache().write() {
                g.inflight.remove(&key);
                g.insert(key, entry);
            }
            let _ = weak.update(cx, |s, cx| {
                s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                cx.notify();
            });
        })
        .detach();
    }

    (rich.clone(), RichLoad::Pending)
}

pub fn ensure_greeting_stickers(store: &Entity<AppStore>, cat_id: i64, cx: &mut App) -> Vec<api::StickerHit> {
    let mut out = Vec::new();
    let (need_hello, need_pack) = {
        if let Ok(g) = greeting_cache().read() {
            if let Some(h) = &g.hello {
                out.extend(h.iter().cloned());
            }
            if cat_id > 0 {
                if let Some(p) = g.packs.get(&cat_id) {
                    out.extend(p.iter().cloned());
                }
            }
            (
                g.hello.is_none() && !g.hello_inflight,
                cat_id > 0 && !g.packs.contains_key(&cat_id) && !g.packs_inflight.contains(&cat_id),
            )
        } else {
            (false, false)
        }
    };

    if need_hello || need_pack {
        let mut spawn_hello = false;
        let mut spawn_pack = false;
        if let Ok(mut g) = greeting_cache().write() {
            if need_hello && g.hello.is_none() && !g.hello_inflight {
                g.hello_inflight = true;
                spawn_hello = true;
            }
            if need_pack && !g.packs.contains_key(&cat_id) && g.packs_inflight.insert(cat_id) {
                spawn_pack = true;
            }
        }
        if spawn_hello || spawn_pack {
            let weak = store.downgrade();
            cx.spawn(async move |cx: &mut AsyncApp| {
                let res = spawn_bg(async move {
                    let h = if spawn_hello {
                        Some(api::greeting_stickers().await)
                    } else {
                        None
                    };
                    let p = if spawn_pack {
                        Some(api::pack_stickers(cat_id).await.unwrap_or_default())
                    } else {
                        None
                    };
                    (h, p)
                })
                .await;
                if let Ok((h_opt, p_opt)) = res {
                    if let Ok(mut g) = greeting_cache().write() {
                        if spawn_hello {
                            g.hello_inflight = false;
                            if let Some(h) = h_opt {
                                g.hello = Some(h);
                            }
                        }
                        if spawn_pack {
                            g.packs_inflight.remove(&cat_id);
                            if let Some(p) = p_opt {
                                g.packs.insert(cat_id, p);
                            }
                        }
                    }
                    let _ = weak.update(cx, |s, cx| {
                        s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                        cx.notify();
                    });
                }
            })
            .detach();
        }
    }

    out
}

fn seed_hash(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn is_nav_url(u: &str) -> bool {
    let t = u.trim();
    if t.is_empty() {
        return false;
    }
    if t.to_ascii_lowercase().starts_with("tel:") {
        return true;
    }
    !zalo_app::rich::is_static_asset_url(t)
}

/// Mở liên kết từ thẻ OA / ZNS:
/// - `tel:<số>`: sao chép số tổng đài vào clipboard + báo toast để dùng ngay trên máy tính.
/// - Liên kết `http://` / `https://`: mở trực tiếp trên trình duyệt hệ thống.
pub fn open_rich_link(
    store: &Entity<AppStore>,
    url: &str,
    _title_hint: &str,
    cx: &mut App,
) {
    let u = url.trim();
    if u.is_empty() {
        return;
    }
    if let Some(tel) = u
        .strip_prefix("tel:")
        .or_else(|| u.strip_prefix("TEL:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(tel.to_string()));
        let phone = tel.to_string();
        store.update(cx, |s, cx| {
            let msg = if s.lang().is_en() {
                format!("Copied phone number: {phone}")
            } else {
                format!("Đã sao chép số tổng đài: {phone}")
            };
            s.show_toast(msg, false, cx);
        });
        return;
    }
    crate::app::open_external(u);
}

// ---------------------------------------------------------------------------
// Public entry point: render_rich_card & hydrated lookup
// ---------------------------------------------------------------------------

pub fn rich_msg_seed(msg: &api::Message, rich: &RichMessage) -> u64 {
    seed_hash(&format!("{}-{}-{}", msg.id, msg.ts, rich.title))
}

/// Đọc nhanh bản `RichMessage` đã hydrate từ cache (không kích mạng) để `chat.rs`/`rows.rs`
/// nhận diện thẻ tạo nhóm / thông báo nhóm ZInstant ngay sau khi hydrate xong.
pub fn peek_hydrated_rich_for_msg(msg: &api::Message, rich: &RichMessage) -> Option<RichMessage> {
    let url = rich.data_url.trim();
    if url.is_empty() || rich.source == RichSource::ZinstantHtml {
        return Some(rich.clone());
    }
    let cache_key = format!("{url}#{:x}", rich_msg_seed(msg, rich));
    hydrate_cache()
        .read()
        .ok()?
        .map
        .get(&cache_key)?
        .as_ref()
        .ok()
        .cloned()
}

/// Lấy bản `RichMessage` đã hydrate (và kích tải nền nếu chưa có trong cache) trước khi
/// quyết định bọc bubble chat hay render dạng thông báo/thẻ hệ thống căn giữa.
pub fn resolve_rich_for_msg(
    store: &Entity<AppStore>,
    msg: &api::Message,
    rich: &RichMessage,
    cx: &mut App,
) -> (RichMessage, bool) {
    let (view, load) = resolve_hydrated_rich(store, rich, rich_msg_seed(msg, rich), cx);
    (view, load == RichLoad::Pending)
}

/// Dựng thẻ OA / ZInstant / Greeting Ecard thuần GPUI từ `zalo_app::rich::RichMessage`.
pub fn render_rich_card(
    store: &Entity<AppStore>,
    msg: &api::Message,
    rich: &RichMessage,
    pal: Palette,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let lang = store.read(cx).lang();
    let msg_seed = rich_msg_seed(msg, rich);
    let (view, load) = resolve_hydrated_rich(store, rich, msg_seed, cx);

    if let Some(greeting) = view.greeting.as_ref() {
        return render_greeting_ecard(store, &view.title, &view.subtitle, greeting, pal, lang, msg_seed, cx);
    }

    if view.is_empty() {
        return div().into_any_element();
    }

    let chosen_logo = banner_for_theme(&view.logo, view.logo_dark.clone(), pal.is_dark);
    let base_banner = banner_for_theme(&view.banner, view.banner_dark.clone(), pal.is_dark);
    let block_img = fallback_image(
        &view
            .blocks
            .iter()
            .filter(|b| matches!(b, RichBlock::Image { url, .. } if *url != base_banner))
            .cloned()
            .collect::<Vec<_>>(),
    );
    let chosen_banner = if !base_banner.is_empty() {
        Some(base_banner.clone())
    } else {
        block_img.clone()
    };
    let skip_in_body = if base_banner.is_empty() {
        chosen_banner.clone()
    } else {
        None
    };

    let body_blocks: Vec<&RichBlock> = view
        .blocks
        .iter()
        .filter(|b| !matches!(b, RichBlock::Button { .. }))
        .filter(|b| match (skip_in_body.as_deref(), b) {
            (Some(skip), RichBlock::Image { url, .. }) => url != skip,
            _ => true,
        })
        .collect();

    let buttons: Vec<&RichBlock> = view
        .blocks
        .iter()
        .filter(|b| match b {
            RichBlock::Button { url, action, .. } => {
                let u = url.trim();
                if u.is_empty() {
                    !action.is_empty()
                } else {
                    is_nav_url(u)
                }
            }
            _ => false,
        })
        .collect();

    let first_block_plain = body_blocks
        .iter()
        .find_map(|b| match b {
            RichBlock::Paragraph(i) | RichBlock::Heading(i) => Some(i.plain().trim().to_lowercase()),
            _ => None,
        })
        .unwrap_or_default();
    let title_norm = view.title.trim().to_lowercase();
    let hide_dup_title = view.title.is_empty()
        || (!first_block_plain.is_empty()
            && (first_block_plain == title_norm
                || first_block_plain.contains(&title_norm)
                || title_norm.contains(&first_block_plain)));

    let single_url_btn = if buttons.len() == 1 {
        match buttons[0] {
            RichBlock::Button { url, .. } if is_nav_url(url) => Some(url.trim().to_string()),
            _ => None,
        }
    } else {
        None
    };

    let primary_url: Option<String> = view
        .cards
        .first()
        .filter(|c| is_nav_url(&c.url) && (view.cards.len() == 1 || c.title == view.title))
        .map(|c| c.url.trim().to_string())
        .or_else(|| {
            view.links
                .iter()
                .find(|l| is_nav_url(&l.url))
                .map(|l| l.url.trim().to_string())
        })
        .or(single_url_btn);

    let has_table = body_blocks
        .iter()
        .any(|b| matches!(b, RichBlock::Table(_)));
    let has_zns_cta = buttons.iter().any(|b| {
        matches!(
            b,
            RichBlock::Button { action, .. }
                if action.starts_with("zns.")
        )
    });
    let is_zns_card = has_table || has_zns_cta || !chosen_logo.is_empty();

    let visible_buttons: Vec<&RichBlock> = buttons
        .into_iter()
        .filter(|b| match b {
            RichBlock::Button { label, url, action } => {
                let u = url.trim();
                let act_low = action.to_ascii_lowercase();
                if u.is_empty() {
                    act_low.contains("calendar")
                        || act_low.contains("reminder")
                        || act_low.contains("grouptopic")
                        || act_low.contains("oa.open.phone")
                        || act_low.contains("oa.query")
                        || act_low.starts_with("zns.")
                        || (!label.trim().is_empty() && act_low.starts_with("oa."))
                } else if u.to_ascii_lowercase().starts_with("tel:") || is_zns_card {
                    true
                } else {
                    primary_url.as_deref() != Some(u)
                }
            }
            _ => true,
        })
        .collect();

    // Khử trùng đoạn chữ lặp lại tiêu đề của thẻ con (`view.cards`) hoặc nhãn nút (`visible_buttons`)
    // để tránh hiển thị double dòng ở các thẻ quảng cáo/game OA (vd: text + card click trùng nhau).
    let mut rendered_card_or_btn_texts: HashSet<String> = HashSet::new();
    for (cidx, c) in view.cards.iter().enumerate() {
        let is_dup_header = cidx == 0
            && !c.title.is_empty()
            && c.title.eq_ignore_ascii_case(&view.title)
            && (c.description.is_empty() || c.description.eq_ignore_ascii_case(&view.subtitle));
        if !is_dup_header && !c.title.trim().is_empty() {
            rendered_card_or_btn_texts.insert(norm_rich_label(&c.title));
        }
    }
    for b in &visible_buttons {
        if let RichBlock::Button { label, .. } = b {
            if !label.trim().is_empty() {
                rendered_card_or_btn_texts.insert(norm_rich_label(label));
            }
        }
    }
    let body_blocks: Vec<&RichBlock> = body_blocks
        .into_iter()
        .filter(|b| match b {
            RichBlock::Paragraph(inl) | RichBlock::Heading(inl) => {
                let norm = norm_rich_label(&inl.plain());
                norm.is_empty() || !rendered_card_or_btn_texts.contains(&norm)
            }
            _ => true,
        })
        .collect();

    let has_rendered_body = !hide_dup_title
        || !view.subtitle.is_empty()
        || !body_blocks.is_empty()
        || !view.cards.is_empty()
        || !visible_buttons.is_empty()
        || !chosen_logo.is_empty()
        || chosen_banner.is_some();

    let mut card = div()
        .w(px(330.0))
        .max_w_full()
        .min_w(px(0.0))
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(8.0));

    // Logo thương hiệu ZNS (vd: FPT Retail | Tiêm chủng Long Châu) — giữ đúng tỷ lệ gốc, căn trái gọn gàng.
    if !chosen_logo.is_empty() {
        let (logo_w, logo_h) = request_image_for_store(store, &chosen_logo, 360, 0, cx)
            .map(|im| {
                let sz = im.size(0);
                let nw = (sz.width.0 as f32).max(1.0);
                let nh = (sz.height.0 as f32).max(1.0);
                let h = 36.0f32;
                let w = ((h * nw) / nh).clamp(72.0, 220.0).round();
                (w, h)
            })
            .unwrap_or((168.0, 36.0));
        let logo_el: AnyElement = if let Some(arc_img) =
            request_image_for_store(store, &chosen_logo, 360, 0, cx)
        {
            img(ImageSource::Render(arc_img))
                .w(px(logo_w))
                .h(px(logo_h))
                .object_fit(ObjectFit::Contain)
                .into_any_element()
        } else {
            render_async_img(store, &chosen_logo, 360, 0, logo_w, logo_h, 4.0, pal, cx)
        };
        card = card.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .pb(px(2.0))
                .child(logo_el),
        );
    }

    // OA icon header (nếu có và chưa có logo ZNS)
    if chosen_logo.is_empty() {
        if let Some(oa_icon) = view.oa.as_ref().and_then(|o| o.icons.first()) {
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(render_async_img(store, oa_icon, 64, 0, 26.0, 26.0, 6.0, pal, cx)),
            );
        }
    }

    // Banner ảnh (tự co giãn chiều cao theo tỷ lệ ảnh thật — nếu ảnh cao cho hiển thị cao tự nhiên tới 460px, bo góc 10px trực tiếp)
    if let Some(banner_src) = chosen_banner {
        let banner_h = request_image_for_store(store, &banner_src, 640, 0, cx)
            .map(|im| {
                let sz = im.size(0);
                let nw = (sz.width.0 as f32).max(1.0);
                let nh = (sz.height.0 as f32).max(1.0);
                ((330.0 * nh) / nw).clamp(120.0, 460.0).round()
            })
            .unwrap_or(168.0);
        let banner_img =
            render_async_img(store, &banner_src, 640, 0, 330.0, banner_h, 10.0, pal, cx);
        if let Some(u) = primary_url.clone() {
            let st_click = store.clone();
            let title_hint = view.title.clone();
            card = card.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "rich-banner-{msg_seed:x}"
                    ))))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        open_rich_link(&st_click, &u, &title_hint, cx);
                    })
                    .child(banner_img),
            );
        } else {
            card = card.child(banner_img);
        }
    }

    // Tiêu đề chính
    if !hide_dup_title {
        let title_el = div()
            .text_size(px(14.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(pal.text)
            .line_height(px(20.0))
            .child(view.title.clone());

        if let Some(u) = primary_url.clone() {
            let st_click = store.clone();
            let title_hint = view.title.clone();
            card = card.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "rich-title-{msg_seed:x}"
                    ))))
                    .cursor_pointer()
                    .hover(move |s| s.text_color(pal.accent_fg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        open_rich_link(&st_click, &u, &title_hint, cx);
                    })
                    .child(title_el),
            );
        } else {
            card = card.child(title_el);
        }
    }

    // Phụ đề (lọc bỏ giá trị giữ chỗ "null" / "undefined")
    let sub_clean = view.subtitle.trim();
    if !sub_clean.is_empty()
        && !sub_clean.eq_ignore_ascii_case("null")
        && !sub_clean.eq_ignore_ascii_case("undefined")
        && sub_clean.to_lowercase() != title_norm
        && sub_clean.to_lowercase() != first_block_plain
    {
        let sub_el = div()
            .text_size(px(12.5))
            .text_color(pal.text2)
            .line_height(px(18.0))
            .child(view.subtitle.clone());

        if let Some(u) = primary_url.clone() {
            let st_click = store.clone();
            let title_hint = view.title.clone();
            card = card.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "rich-sub-{msg_seed:x}"
                    ))))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        open_rich_link(&st_click, &u, &title_hint, cx);
                    })
                    .child(sub_el),
            );
        } else {
            card = card.child(sub_el);
        }
    }

    // Các block nội dung (Heading / Paragraph / Image / List / Table)
    for (bidx, block) in body_blocks.iter().enumerate() {
        let rendered = render_rich_block(
            store,
            block,
            pal,
            lang,
            msg_seed ^ (bidx as u64 * 31),
            false,
            is_zns_card,
            cx,
        );
        let clickable_block = !is_zns_card && !matches!(block, RichBlock::Table(_));
        if clickable_block {
            if let Some(u) = primary_url.clone() {
                let st_click = store.clone();
                let title_hint = view.title.clone();
                card = card.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "rich-blk-{msg_seed:x}-{bidx}"
                        ))))
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            open_rich_link(&st_click, &u, &title_hint, cx);
                        })
                        .child(rendered),
                );
                continue;
            }
        }
        card = card.child(rendered);
    }

    // Thẻ con `cards` (bỏ qua card đầu nếu trùng header chính, hiển thị đủ toàn bộ các mục con
    // `attaches[1..]` như 3 dòng con trong bản tin OA Long Châu).
    for (cidx, c) in view.cards.iter().enumerate() {
        let is_dup_header = cidx == 0
            && !c.title.is_empty()
            && c.title.eq_ignore_ascii_case(&view.title)
            && (c.description.is_empty() || c.description.eq_ignore_ascii_case(&view.subtitle));
        if is_dup_header {
            continue;
        }
        let mut mini = div()
            .w_full()
            .p(px(8.0))
            .rounded(px(10.0))
            .bg(pal.surface2)
            .border_1()
            .border_color(pal.border)
            .flex()
            .items_center()
            .gap(px(10.0));

        if !c.image.is_empty() {
            mini = mini.child(render_async_img(store, &c.image, 120, 0, 44.0, 44.0, 7.0, pal, cx));
        }
        let mut meta = div().flex_1().min_w(px(0.0)).flex().flex_col().gap(px(2.0));
        if !c.title.is_empty() {
            meta = meta.child(
                div()
                    .text_size(px(13.0))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(pal.text)
                    .child(c.title.clone()),
            );
        }
        let card_desc = c.description.trim();
        if !card_desc.is_empty()
            && !card_desc.eq_ignore_ascii_case("null")
            && !card_desc.eq_ignore_ascii_case("undefined")
        {
            meta = meta.child(
                div()
                    .text_size(px(11.5))
                    .line_height(px(16.0))
                    .text_color(pal.muted)
                    .child(card_desc.to_string()),
            );
        }
        mini = mini.child(meta);

        if is_nav_url(&c.url) {
            let cu = c.url.trim().to_string();
            let ctitle = c.title.clone();
            let st_click = store.clone();
            card = card.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "rich-card-{msg_seed:x}-{cidx}"
                    ))))
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .rounded(px(10.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        open_rich_link(&st_click, &cu, &ctitle, cx);
                    })
                    .child(mini),
            );
        } else {
            card = card.child(mini);
        }
    }

    // Các nút hành động (nếu là thẻ ZNS thì xếp dọc full-width: nút chính xanh #0068FF, nút phụ nền tối/trung tính)
    if !visible_buttons.is_empty() {
        let mut btn_row = if is_zns_card {
            div().w_full().flex().flex_col().gap(px(7.0)).pt(px(4.0))
        } else {
            div().flex().flex_wrap().gap(px(6.0)).pt(px(2.0))
        };
        for (bi, b) in visible_buttons.iter().enumerate() {
            let full_primary = match b {
                RichBlock::Button { action, .. } if action.starts_with("zns.primary") => true,
                RichBlock::Button { action, .. } if action.starts_with("zns.secondary") => false,
                _ => is_zns_card && bi == 0,
            };
            btn_row = btn_row.child(render_rich_block(
                store,
                b,
                pal,
                lang,
                msg_seed ^ ((bi as u64 + 100) * 17),
                full_primary,
                is_zns_card,
                cx,
            ));
        }
        card = card.child(btn_row);
    }

    // Thu thập toàn bộ URL đã hiển thị trong card / nút / văn bản / primary_url
    // để KHÔNG lặp lại dãy link thô dư thừa ở cuối bubble OA.
    let mut rendered_urls: HashSet<String> = HashSet::new();
    if let Some(pu) = primary_url.as_deref() {
        if has_rendered_body {
            rendered_urls.insert(pu.trim().to_string());
        }
    }
    for c in &view.cards {
        if is_nav_url(&c.url) {
            rendered_urls.insert(c.url.trim().to_string());
        }
    }
    for b in &visible_buttons {
        if let RichBlock::Button { url, .. } = b {
            if is_nav_url(url) {
                rendered_urls.insert(url.trim().to_string());
            }
        }
    }
    for blk in &body_blocks {
        match blk {
            RichBlock::Heading(inl) | RichBlock::Paragraph(inl) => {
                for sp in &inl.0 {
                    if let Some(h) = sp.href.as_deref().filter(|h| is_nav_url(h)) {
                        rendered_urls.insert(h.trim().to_string());
                    }
                }
            }
            RichBlock::List(items) => {
                for inl in items {
                    for sp in &inl.0 {
                        if let Some(h) = sp.href.as_deref().filter(|h| is_nav_url(h)) {
                            rendered_urls.insert(h.trim().to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Liên kết phụ (chỉ hiển thị những URL chưa xuất hiện ở các thẻ/nút phía trên)
    for (li, link) in view.links.iter().enumerate() {
        if !is_nav_url(&link.url) {
            continue;
        }
        let lu = link.url.trim().to_string();
        if !rendered_urls.insert(lu.clone()) {
            continue;
        }
        let lbl = if link.label.trim().is_empty() {
            lu.clone()
        } else {
            link.label.clone()
        };
        let st_click = store.clone();
        let lbl_hint = lbl.clone();
        card = card.child(
            div()
                .id(ElementId::Name(SharedString::from(format!(
                    "rich-lnk-{msg_seed:x}-{li}"
                ))))
                .w_full()
                .min_w(px(0.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .bg(pal.accent_soft)
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface3))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    open_rich_link(&st_click, &lu, &lbl_hint, cx);
                })
                .child(icon(IconKind::Link, 13.0, pal.accent_fg))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.accent_fg)
                        .child(lbl),
                ),
        );
    }

    // Trạng thái đang tải / lỗi hydrate ZInstant khi chưa có body nào khác
    if !view.data_url.is_empty() && !has_rendered_body {
        let hint = match load {
            RichLoad::Pending => Some(t(lang, "Đang tải nội dung…", "Loading content…")),
            RichLoad::Failed => Some(t(
                lang,
                "Không tải được nội dung đầy đủ",
                "Unable to load full content",
            )),
            RichLoad::Done => None,
        };
        if let Some(txt) = hint {
            card = card.child(
                div()
                    .text_size(px(11.5))
                    .text_color(pal.muted)
                    .child(txt),
            );
        }
    }

    card.into_any_element()
}

fn render_rich_block(
    store: &Entity<AppStore>,
    block: &RichBlock,
    pal: Palette,
    lang: Lang,
    seed: u64,
    full_primary: bool,
    full_width_cta: bool,
    cx: &mut App,
) -> AnyElement {
    match block {
        RichBlock::Heading(inl) => div()
            .text_size(px(14.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(pal.text)
            .child(render_rich_inline(store, inl, 14.0, pal.text, pal, seed))
            .into_any_element(),
        RichBlock::Paragraph(inl) => {
            render_rich_inline(store, inl, 13.0, pal.text2, pal, seed)
        }
        RichBlock::Image { url, .. } => {
            let img_h = request_image_for_store(store, url, 640, 0, cx)
                .map(|im| {
                    let sz = im.size(0);
                    let nw = (sz.width.0 as f32).max(1.0);
                    let nh = (sz.height.0 as f32).max(1.0);
                    ((306.0 * nh) / nw).clamp(110.0, 440.0).round()
                })
                .unwrap_or(156.0);
            render_async_img(store, url, 640, 0, 306.0, img_h, 10.0, pal, cx)
        }
        RichBlock::Button { label, url, action } => {
            if !url.trim().is_empty() {
                let u = url.trim().to_string();
                let is_tel = u.to_ascii_lowercase().starts_with("tel:");
                let lbl = if label.trim().is_empty() {
                    if is_tel {
                        t(lang, "Liên hệ Tổng đài", "Call hotline").to_string()
                    } else {
                        t(lang, "Mở liên kết", "Open link").to_string()
                    }
                } else {
                    label.clone()
                };
                let st_click = store.clone();
                let lbl_hint = lbl.clone();
                let mut btn = div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "rich-btn-{seed:x}"
                    ))))
                    .px(px(12.0))
                    .py(px(if full_primary { 8.0 } else { 6.0 }))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        open_rich_link(&st_click, &u, &lbl_hint, cx);
                    });
                if full_primary {
                    btn = btn
                        .w_full()
                        .py(px(9.0))
                        .bg(pal.accent)
                        .text_color(pal.accent_ink)
                        .font_weight(FontWeight::SEMIBOLD)
                        .hover(move |s| s.opacity(0.92));
                } else if full_width_cta {
                    btn = btn
                        .w_full()
                        .py(px(9.0))
                        .bg(if pal.is_dark { pal.surface3 } else { pal.surface2 })
                        .border_1()
                        .border_color(pal.border)
                        .text_color(pal.text)
                        .font_weight(FontWeight::SEMIBOLD)
                        .hover(move |s| s.bg(pal.surface2));
                } else {
                    btn = btn
                        .bg(pal.accent_soft)
                        .border_1()
                        .border_color(pal.accent2)
                        .text_color(pal.accent_fg)
                        .hover(move |s| s.bg(pal.surface3));
                }
                if is_tel {
                    btn = btn.child(icon(
                        IconKind::Phone,
                        14.0,
                        if full_primary {
                            pal.accent_ink
                        } else if full_width_cta {
                            pal.text
                        } else {
                            pal.accent_fg
                        },
                    ));
                }
                btn.child(lbl).into_any_element()
            } else if action.contains("calendar")
                || action.contains("reminder")
                || action.contains("grouptopic")
            {
                let lbl = if label.is_empty() || label.starts_with("action.") {
                    if action.contains("create") {
                        t(lang, "Tạo nhắc hẹn", "Create reminder")
                    } else {
                        t(lang, "Xem nhắc hẹn", "View reminder")
                    }
                } else {
                    label.as_str()
                };
                let st = store.clone();
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "rich-rem-{seed:x}"
                    ))))
                    .px(px(12.0))
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .bg(pal.accent_soft)
                    .border_1()
                    .border_color(pal.accent2)
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.accent_fg)
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        st.update(cx, |s, cx| {
                            s.show_info = true;
                            s.info_tab = 2;
                            cx.notify();
                        });
                        social_actions::load_info_now(st.clone(), cx);
                    })
                    .child(lbl.to_string())
                    .into_any_element()
            } else {
                let lbl = if label.starts_with("action.") || label.trim().is_empty() {
                    t(lang, "Xem chi tiết", "View details")
                } else {
                    label.as_str()
                };
                div()
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .bg(pal.surface2)
                    .border_1()
                    .border_color(pal.border)
                    .text_size(px(12.0))
                    .text_color(pal.muted)
                    .child(lbl.to_string())
                    .into_any_element()
            }
        }
        RichBlock::Table(rows) => {
            let mut tbl = div()
                .w_full()
                .py(px(4.0))
                .flex()
                .flex_col()
                .gap(px(7.0));
            for (k, v) in rows {
                tbl = tbl.child(
                    div()
                        .w_full()
                        .flex()
                        .items_start()
                        .gap(px(10.0))
                        .child(
                            div()
                                .w(px(106.0))
                                .flex_shrink_0()
                                .text_size(px(12.5))
                                .line_height(px(18.0))
                                .text_color(pal.muted)
                                .child(k.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(12.5))
                                .line_height(px(18.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(pal.text)
                                .child(v.clone()),
                        ),
                );
            }
            tbl.into_any_element()
        }
        RichBlock::List(items) => {
            let mut list = div().flex().flex_col().gap(px(4.0));
            for (i, inl) in items.iter().enumerate() {
                list = list.child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(pal.accent_fg)
                                .child("•"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .child(render_rich_inline(
                                    store,
                                    inl,
                                    13.0,
                                    pal.text2,
                                    pal,
                                    seed ^ (i as u64 * 13),
                                )),
                        ),
                );
            }
            list.into_any_element()
        }
    }
}

fn render_rich_inline(
    store: &Entity<AppStore>,
    inl: &RichInline,
    font_px: f32,
    default_fg: gpui::Hsla,
    pal: Palette,
    seed: u64,
) -> AnyElement {
    let line_h = px((font_px * 1.45).round());

    // Đường nhanh: 1 span thuần chữ không link → block div tự wrap chuẩn trong chiều rộng bubble,
    // tuyệt đối không bị tràn ra ngoài viền phải.
    let non_empty: Vec<&zalo_app::rich::RichSpan> =
        inl.0.iter().filter(|s| !s.text.is_empty()).collect();
    if non_empty.len() == 1 && non_empty[0].href.as_deref().unwrap_or("").is_empty() {
        let sp = non_empty[0];
        let mut el = div()
            .w_full()
            .min_w(px(0.0))
            .text_size(px(font_px))
            .line_height(line_h)
            .text_color(default_fg);
        if sp.bold {
            el = el.font_weight(FontWeight::SEMIBOLD).text_color(pal.text);
        }
        if sp.italic {
            el = el.italic();
        }
        return el.child(sp.text.clone()).into_any_element();
    }

    // Nhiều span / có hyperlink: tách từng từ bằng `split_inclusive(' ')` để `flex_wrap`
    // tự xuống dòng gọn trong chiều rộng thẻ, không tràn khung.
    let mut row = div()
        .flex()
        .flex_wrap()
        .items_baseline()
        .w_full()
        .min_w(px(0.0))
        .max_w_full()
        .text_size(px(font_px))
        .line_height(line_h);

    for (i, span) in inl.0.iter().enumerate() {
        if span.text.is_empty() {
            continue;
        }
        if let Some(href) = span.href.as_ref().filter(|h| !h.is_empty()) {
            for (wi, chunk) in span.text.split_inclusive(' ').enumerate() {
                let u = href.clone();
                let st_click = store.clone();
                let ch_hint = chunk.trim().to_string();
                let mut el = div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "rich-inl-{seed:x}-{i}-{wi}"
                    ))))
                    .max_w_full()
                    .min_w(px(0.0))
                    .text_color(pal.accent_fg)
                    .underline()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        open_rich_link(&st_click, &u, &ch_hint, cx);
                    });
                if span.bold {
                    el = el.font_weight(FontWeight::SEMIBOLD);
                }
                if span.italic {
                    el = el.italic();
                }
                row = row.child(el.child(chunk.to_string()));
            }
        } else {
            for chunk in span.text.split_inclusive(' ') {
                let mut el = div().max_w_full().min_w(px(0.0)).text_color(default_fg);
                if span.bold {
                    el = el.font_weight(FontWeight::SEMIBOLD).text_color(pal.text);
                }
                if span.italic {
                    el = el.italic();
                }
                row = row.child(el.child(chunk.to_string()));
            }
        }
    }

    row.into_any_element()
}

// ---------------------------------------------------------------------------
// Thẻ chào mừng / kết bạn Zalo (Greeting Ecard)
// ---------------------------------------------------------------------------

fn infer_friend_name_from_title(title: &str) -> String {
    let t = title.trim().trim_end_matches('.').trim();
    for prefix in ["Bạn vừa kết bạn với ", "Bạn đã kết bạn với "] {
        if let Some(rest) = t.strip_prefix(prefix) {
            let n = rest.trim().trim_end_matches('.').trim();
            if !n.is_empty() {
                return n.to_string();
            }
        }
    }
    for sep in [
        " được ",
        " đã tham gia",
        " vừa tham gia",
        " đã vào nhóm",
        " was added",
        " joined the group",
        " joined ",
    ] {
        if let Some(pos) = t.find(sep) {
            let n = t[..pos].trim();
            if !n.is_empty() {
                return n.to_string();
            }
        }
    }
    for suffix in [" đã đồng ý kết bạn", " đang sử dụng Zalo", " is now your friend"] {
        if let Some(rest) = t.strip_suffix(suffix) {
            let n = rest.trim();
            if !n.is_empty() {
                return n.to_string();
            }
        }
    }
    String::new()
}

fn is_broken_friend_subtitle(s: &str) -> bool {
    let t = s.trim();
    t.is_empty() || t == "Bạn và ." || t == "Bạn và" || t.contains("Bạn và .") || t.ends_with("và .")
}

#[allow(clippy::too_many_arguments)]
fn render_greeting_ecard(
    store: &Entity<AppStore>,
    title: &str,
    subtitle: &str,
    greeting: &RichGreeting,
    pal: Palette,
    lang: Lang,
    seed: u64,
    cx: &mut App,
) -> AnyElement {
    let cat_id = greeting.cat_id;
    let primary_sid = greeting.sticker_id;
    let primary_type = if greeting.sticker_type > 0 {
        greeting.sticker_type
    } else {
        7
    };

    let cached_hits = ensure_greeting_stickers(store, cat_id, cx);
    let mut pool: Vec<(i64, i64, i64)> = Vec::new();
    let mut push_unique = |sid: i64, cid: i64, stype: i64| {
        if sid > 0 && !pool.iter().any(|(id, _, _)| *id == sid) {
            pool.push((sid, cid, stype));
        }
    };
    for &(sid, scid, stype) in &greeting.stickers {
        push_unique(
            sid,
            if scid > 0 { scid } else { cat_id },
            if stype > 0 { stype } else { primary_type },
        );
    }
    for h in &cached_hits {
        push_unique(
            h.id,
            if h.cat_id > 0 { h.cat_id } else { cat_id },
            if h.kind > 0 { h.kind } else { primary_type },
        );
    }
    if primary_sid > 0 {
        push_unique(primary_sid, cat_id, primary_type);
    }
    let suggested: Vec<(i64, i64, i64)> = pool.into_iter().take(5).collect();

    let (self_av, self_name, peer_av, friend_name, peer_member) = {
        let s = store.read(cx);
        let self_av = if !s.me.avatar.is_empty() {
            s.me.avatar.clone()
        } else {
            s.qr_avatar.clone()
        };
        let self_name = if !s.me.name.trim().is_empty() {
            s.me.name.trim().to_string()
        } else {
            t(lang, "Bạn", "You").to_string()
        };

        let fuid = greeting.friend_uid.trim();
        let inferred_name = infer_friend_name_from_title(title);
        let member_hit: Option<api::GroupMember> = if !fuid.is_empty() {
            s.group_member_index
                .get_by_uid(fuid)
                .cloned()
                .or_else(|| {
                    api::cached_user_mini(fuid).map(|u| api::GroupMember {
                        uid: fuid.to_string(),
                        name: u.name,
                        avatar: u.avatar,
                        global: String::new(),
                        admin: false,
                    })
                })
                .or_else(|| {
                    s.friends.iter().find(|f| f.uid == fuid).map(|f| api::GroupMember {
                        uid: f.uid.clone(),
                        name: f.name.clone(),
                        avatar: f.avatar.clone(),
                        global: String::new(),
                        admin: false,
                    })
                })
                .or_else(|| {
                    s.threads.iter().find(|th| th.id == fuid).map(|th| api::GroupMember {
                        uid: th.id.clone(),
                        name: th.name.clone(),
                        avatar: th.avatar.clone(),
                        global: String::new(),
                        admin: false,
                    })
                })
        } else {
            None
        }
        .or_else(|| {
            if inferred_name.is_empty() {
                return None;
            }
            s.group_member_index
                .resolve("", &inferred_name)
                .cloned()
                .or_else(|| {
                    s.friends
                        .iter()
                        .find(|f| f.name.trim().eq_ignore_ascii_case(&inferred_name))
                        .map(|f| api::GroupMember {
                            uid: f.uid.clone(),
                            name: f.name.clone(),
                            avatar: f.avatar.clone(),
                            global: String::new(),
                            admin: false,
                        })
                })
                .or_else(|| {
                    s.threads
                        .iter()
                        .find(|th| {
                            !th.group
                                && !th.oa
                                && th.name.trim().eq_ignore_ascii_case(&inferred_name)
                        })
                        .map(|th| api::GroupMember {
                            uid: th.id.clone(),
                            name: th.name.clone(),
                            avatar: th.avatar.clone(),
                            global: String::new(),
                            admin: false,
                        })
                })
        })
        .or_else(|| {
            s.active_thread()
                .filter(|th| !th.group && !th.oa)
                .map(|th| api::GroupMember {
                    uid: th.id.clone(),
                    name: th.name.clone(),
                    avatar: th.avatar.clone(),
                    global: String::new(),
                    admin: false,
                })
        });

        let peer_av = if !greeting.avatar_url.is_empty() {
            greeting.avatar_url.clone()
        } else {
            member_hit
                .as_ref()
                .map(|m| m.avatar.clone())
                .unwrap_or_default()
        };
        let friend_name = member_hit
            .as_ref()
            .map(|m| m.name.trim().to_string())
            .filter(|nm| !nm.is_empty())
            .unwrap_or(inferred_name);

        let peer_member = member_hit
            .map(|mut m| {
                if m.avatar.is_empty() {
                    m.avatar = peer_av.clone();
                }
                if m.name.trim().is_empty() {
                    m.name = friend_name.clone();
                }
                m
            })
            .or_else(|| {
                (!fuid.is_empty() && fuid != "0").then(|| api::GroupMember {
                    uid: fuid.to_string(),
                    name: friend_name.clone(),
                    avatar: peer_av.clone(),
                    global: String::new(),
                    admin: false,
                })
            })
            .filter(|m| !m.uid.trim().is_empty() && m.uid.trim() != "0");

        (self_av, self_name, peer_av, friend_name, peer_member)
    };

    let combined_probe = format!("{title} {subtitle} {}", greeting.bg_url);
    let is_birthday_card = greeting.is_birthday || zalo_app::rich::text_looks_birthday(&combined_probe);
    let is_friend_card = !is_birthday_card
        && (greeting.is_new_friend || zalo_app::rich::text_looks_new_friend(&combined_probe));

    let headline = if !title.trim().is_empty() && !is_broken_friend_subtitle(title) {
        title.trim().to_string()
    } else if is_birthday_card {
        if !friend_name.is_empty() {
            if lang.is_en() {
                format!("Today is {friend_name}'s birthday")
            } else {
                format!("Hôm nay là sinh nhật của {friend_name}")
            }
        } else {
            t(lang, "Chúc mừng sinh nhật", "Happy Birthday").to_string()
        }
    } else if is_friend_card && !friend_name.is_empty() {
        if lang.is_en() {
            format!("You are now friends with {friend_name}")
        } else {
            format!("Bạn vừa kết bạn với {friend_name}")
        }
    } else if is_friend_card {
        t(lang, "Hai bạn đã trở thành bạn bè", "You are now friends").to_string()
    } else if !friend_name.is_empty() {
        friend_name.clone()
    } else {
        t(lang, "Thiệp chúc mừng", "Greeting card").to_string()
    };

    let pair_caption = if is_friend_card {
        if !friend_name.is_empty() {
            if lang.is_en() {
                format!("{self_name} and {friend_name} are now friends")
            } else {
                format!("{self_name} và {friend_name} đã trở thành bạn bè")
            }
        } else if !is_broken_friend_subtitle(subtitle) && subtitle.trim() != headline {
            subtitle.trim().to_string()
        } else {
            t(
                lang,
                "Hãy gửi lời chào để bắt đầu trò chuyện",
                "Say hello to start chatting",
            )
            .to_string()
        }
    } else if !subtitle.trim().is_empty()
        && !is_broken_friend_subtitle(subtitle)
        && subtitle.trim() != headline
        && !zalo_app::rich::text_looks_new_friend(subtitle)
    {
        subtitle.trim().to_string()
    } else if is_birthday_card {
        t(
            lang,
            "Hãy gửi lời chúc mừng sinh nhật thật ý nghĩa",
            "Send a warm birthday wish",
        )
        .to_string()
    } else {
        String::new()
    };

    let raw_act_lbl = greeting.action_label.trim();
    let is_default_hello_lbl = raw_act_lbl.is_empty()
        || raw_act_lbl == "Gửi lời chào bằng Sticker"
        || raw_act_lbl == "Chọn một sticker dưới đây để gửi lời chào";
    let prompt_label = if is_birthday_card && is_default_hello_lbl {
        t(
            lang,
            "Chọn một sticker dưới đây để gửi lời chúc",
            "Pick a sticker below to send wishes",
        )
        .to_string()
    } else if raw_act_lbl.is_empty() {
        t(
            lang,
            "Chọn một sticker dưới đây để gửi lời chào",
            "Pick a sticker below to say hello",
        )
        .to_string()
    } else {
        raw_act_lbl.to_string()
    };

    let peer_fallback = if friend_name.is_empty() {
        if is_birthday_card {
            t(lang, "Sinh nhật", "Birthday").to_string()
        } else {
            t(lang, "Bạn mới", "New friend").to_string()
        }
    } else {
        friend_name.clone()
    };

    let card_grad = if pal.is_dark {
        linear_gradient(
            160.0,
            linear_color_stop(hex(0x14223b), 0.0),
            linear_color_stop(hex(0x0d1525), 1.0),
        )
    } else {
        linear_gradient(
            160.0,
            linear_color_stop(hex(0xeaf3ff), 0.0),
            linear_color_stop(pal.surface, 1.0),
        )
    };
    let scrim_grad = if pal.is_dark {
        linear_gradient(
            180.0,
            linear_color_stop(hexa(0x0d1628, 0.30), 0.0),
            linear_color_stop(hexa(0x0d1525, 0.94), 0.85),
        )
    } else {
        linear_gradient(
            180.0,
            linear_color_stop(hexa(0xeaf3ff, 0.62), 0.0),
            linear_color_stop(hexa(0xffffff, 0.96), 0.80),
        )
    };
    let ring_grad = linear_gradient(
        135.0,
        linear_color_stop(hexa(0x3f9bff, 0.92), 0.0),
        linear_color_stop(hexa(0x0b7cff, 0.58), 1.0),
    );
    let tray_bg = if pal.is_dark {
        hexa(0x080d18, 0.54)
    } else {
        hexa(0x0b7cff, 0.05)
    };
    let tray_border = if pal.is_dark {
        hexa(0xffffff, 0.09)
    } else {
        hexa(0x0b7cff, 0.14)
    };

    let mut card = div()
        .relative()
        .w(px(396.0))
        .max_w_full()
        .rounded(px(16.0))
        .overflow_hidden()
        .bg(card_grad)
        .border_1()
        .border_color(if pal.is_dark {
            hexa(0x60a8ff, 0.20)
        } else {
            hexa(0x0b7cff, 0.18)
        })
        .shadow_md();

    // Ảnh nền chào mừng full-bleed hoà mềm theo theme (không còn khối đen tách rời)
    if !greeting.bg_url.is_empty() {
        if let Some(bg_img) = request_image_for_store(store, &greeting.bg_url, 480, 0, cx) {
            card = card.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .rounded(px(16.0))
                    .overflow_hidden()
                    .child(
                        img(ImageSource::Render(bg_img))
                            .size_full()
                            .rounded(px(16.0))
                            .object_fit(ObjectFit::Cover)
                            .opacity(if pal.is_dark { 0.28 } else { 0.20 }),
                    ),
            );
        }
    }
    card = card.child(
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .rounded(px(16.0))
            .bg(scrim_grad),
    );

    let mut body = div()
        .relative()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(7.0))
        .px(px(16.0))
        .pt(px(20.0))
        .pb(px(15.0));

    // Cặp avatar chồng chỉ dành cho thiệp Kết bạn mới; thiệp Sinh nhật / Chúc mừng / Chào nhóm hiện 1 avatar người nhận
    // Bấm vào avatar người dùng mở ngay thẻ thông tin cá nhân (`PersonCard`).
    if is_friend_card {
        let mut peer_ring = div()
            .id(ElementId::Name(SharedString::from(format!(
                "greet-peer-av-{seed}"
            ))))
            .ml(px(-14.0))
            .p(px(2.5))
            .rounded_full()
            .bg(ring_grad.clone())
            .child(
                div()
                    .p(px(2.0))
                    .rounded_full()
                    .bg(if pal.is_dark { hex(0x10192b) } else { pal.surface })
                    .child(render_avatar(store, &peer_av, &peer_fallback, 54.0, false, pal, cx)),
            );
        if let Some(member) = peer_member {
            let st_peer = store.clone();
            peer_ring = peer_ring
                .cursor_pointer()
                .hover(|s| s.opacity(0.92))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    social_actions::open_person_card(st_peer.clone(), member.clone(), cx);
                });
        }
        body = body.child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .pb(px(2.0))
                .child(
                    div()
                        .p(px(2.5))
                        .rounded_full()
                        .bg(ring_grad)
                        .child(
                            div()
                                .p(px(2.0))
                                .rounded_full()
                                .bg(if pal.is_dark { hex(0x10192b) } else { pal.surface })
                                .child(render_avatar(store, &self_av, &self_name, 54.0, false, pal, cx)),
                        ),
                )
                .child(peer_ring),
        );
    } else {
        let mut peer_ring = div()
            .id(ElementId::Name(SharedString::from(format!(
                "greet-peer-av-{seed}"
            ))))
            .p(px(2.5))
            .rounded_full()
            .bg(ring_grad)
            .child(
                div()
                    .p(px(2.0))
                    .rounded_full()
                    .bg(if pal.is_dark { hex(0x10192b) } else { pal.surface })
                    .child(render_avatar(store, &peer_av, &peer_fallback, 58.0, false, pal, cx)),
            );
        if let Some(member) = peer_member {
            let st_peer = store.clone();
            peer_ring = peer_ring
                .cursor_pointer()
                .hover(|s| s.opacity(0.92))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    social_actions::open_person_card(st_peer.clone(), member.clone(), cx);
                });
        }
        body = body.child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .pb(px(2.0))
                .child(peer_ring),
        );
    }

    // Badge tên: chỉ ghép đôi `Self × Friend` khi thực sự là thiệp Kết bạn mới
    if is_friend_card && !friend_name.is_empty() {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .px(px(9.0))
                .py(px(1.5))
                .rounded_full()
                .bg(pal.accent_soft)
                .border_1()
                .border_color(hexa(0x0b7cff, if pal.is_dark { 0.30 } else { 0.22 }))
                .text_size(px(11.0))
                .line_height(px(15.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if pal.is_dark { hex(0xe6f0ff) } else { pal.accent_fg })
                .child(self_name)
                .child(div().text_color(pal.muted).child("×"))
                .child(friend_name),
        );
    } else if is_birthday_card && !friend_name.is_empty() {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .px(px(9.0))
                .py(px(1.5))
                .rounded_full()
                .bg(pal.accent_soft)
                .border_1()
                .border_color(hexa(0x0b7cff, if pal.is_dark { 0.30 } else { 0.22 }))
                .text_size(px(11.0))
                .line_height(px(15.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if pal.is_dark { hex(0xe6f0ff) } else { pal.accent_fg })
                .child(t(lang, "Sinh nhật", "Birthday"))
                .child(div().text_color(pal.muted).child("·"))
                .child(friend_name),
        );
    }

    body = body.child(
        div()
            .pt(px(1.0))
            .text_size(px(14.0))
            .font_weight(FontWeight::BOLD)
            .text_color(pal.text)
            .text_center()
            .child(headline),
    );
    if !pair_caption.is_empty() {
        body = body.child(
            div()
                .text_size(px(12.0))
                .text_color(pal.text2)
                .text_center()
                .child(pair_caption),
        );
    }
    body = body.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(8.0))
                .pt(px(3.0))
                .child(div().flex_1().h(px(1.0)).bg(pal.border))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(pal.muted)
                        .whitespace_nowrap()
                        .child(prompt_label),
                )
                .child(div().flex_1().h(px(1.0)).bg(pal.border)),
        );

    // 5 sticker gợi ý gọn trong ĐÚNG 1 hàng ngang (không rớt dòng) + chạy động khi hover
    if !suggested.is_empty() {
        let mut strip = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .px(px(6.0))
            .py(px(6.0))
            .rounded(px(12.0))
            .bg(tray_bg)
            .border_1()
            .border_color(tray_border);
        for (idx, (sid, cid, skind)) in suggested.into_iter().enumerate() {
            let st = store.clone();
            let inst_key = format!("ec-stk-{seed:x}-{idx}-{sid}");
            let thumb_src = api::sticker_url(sid, 130);
            strip = strip.child(
                div()
                    .id(ElementId::Name(SharedString::from(inst_key.clone())))
                    .flex_1()
                    .h(px(60.0))
                    .rounded(px(10.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        media_actions::send_sticker_now(st.clone(), sid, cid, skind, cx);
                    })
                    .child(render_picker_sticker_img(
                        store, &inst_key, sid, &thumb_src, 52.0, pal, cx,
                    )),
            );
        }
        body = body.child(strip);
    } else {
        let st_pick = store.clone();
        body = body.child(
            div()
                .id(ElementId::Name(SharedString::from(format!(
                    "ec-open-stk-{seed:x}"
                ))))
                .flex()
                .items_center()
                .gap(px(6.0))
                .px(px(14.0))
                .py(px(7.0))
                .rounded_full()
                .bg(pal.accent_soft)
                .border_1()
                .border_color(pal.accent2)
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.accent_fg)
                .cursor_pointer()
                .hover(move |s| s.bg(pal.surface3))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    media_actions::open_picker(st_pick.clone(), 0, cx);
                })
                .child(icon(IconKind::Smile, 15.0, pal.accent_fg))
                .child(if is_birthday_card {
                    t(lang, "Mở kho sticker chúc mừng", "Open birthday stickers")
                } else {
                    t(lang, "Mở kho sticker chào", "Open greeting stickers")
                }),
        );
    }

    card.child(body).into_any_element()
}

// ---------------------------------------------------------------------------
// Link preview trong tin text thuần / bubble link (https, meet.google.com...)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct LinkMeta {
    pub title: String,
    pub desc: String,
    pub image: String,
    pub host: String,
}

const LINK_CACHE_MAX: usize = 256;

struct LinkCache {
    map: HashMap<String, Option<LinkMeta>>,
    order: VecDeque<String>,
    inflight: HashSet<String>,
}

impl LinkCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            inflight: HashSet::new(),
        }
    }

    fn get(&self, url: &str) -> Option<Option<LinkMeta>> {
        self.map.get(url).cloned()
    }

    fn insert(&mut self, url: String, meta: Option<LinkMeta>) {
        if self.map.contains_key(&url) {
            self.map.insert(url, meta);
            return;
        }
        while self.map.len() >= LINK_CACHE_MAX {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            } else {
                self.map.clear();
                break;
            }
        }
        self.order.push_back(url.clone());
        self.map.insert(url, meta);
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.inflight.clear();
    }
}

fn link_cache() -> &'static RwLock<LinkCache> {
    static CACHE: OnceLock<RwLock<LinkCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(LinkCache::new()))
}

/// Xoá toàn bộ cache preview link + ZInstant hydrate + greeting stickers (gọi khi đăng xuất).
pub fn clear_link_cache() {
    if let Ok(mut c) = link_cache().write() {
        c.clear();
    }
    if let Ok(mut h) = hydrate_cache().write() {
        h.clear();
    }
    if let Ok(mut g) = greeting_cache().write() {
        g.clear();
    }
}

/// URL đầu tiên trong text thuần (`http://` / `https://`) — cắt dấu câu đuôi.
pub fn extract_first_url(text: &str) -> Option<String> {
    let hay = text.as_bytes();
    let mut i = 0usize;
    while i < hay.len() {
        let (scheme_len, matched) = if hay[i..].starts_with(b"https://") {
            (8usize, true)
        } else if hay[i..].starts_with(b"http://") {
            (7usize, true)
        } else {
            (0usize, false)
        };
        if !matched {
            i += 1;
            while i < hay.len() && (hay[i] & 0b1100_0000) == 0b1000_0000 {
                i += 1;
            }
            continue;
        }
        let start = i;
        i += scheme_len;
        while i < hay.len() {
            let ch = text[i..].chars().next().unwrap();
            if ch.is_whitespace() || matches!(ch, ')' | '>' | '"' | '<' | ']') {
                break;
            }
            i += ch.len_utf8();
        }
        let mut end = i;
        while end > start
            && matches!(
                text[..end].chars().next_back().unwrap_or(' '),
                '.' | ',' | ';' | ':'
            )
        {
            end -= 1;
        }
        let url = &text[start..end];
        if url.len() > scheme_len + 3 {
            return Some(url.to_string());
        }
        i = end.max(start + scheme_len);
    }
    None
}

/// Link họp trực tuyến (Google Meet / Zavi) → nhãn "Tham gia họp".
pub fn is_meet_url(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    low.contains("meet.google.com") || low.contains("zavi.") || low.contains("/zv/")
}

fn host_of(url: &str) -> String {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("")
        .to_string()
}

fn meta_from_parse(v: &serde_json::Value) -> Option<LinkMeta> {
    let data = v.get("data").unwrap_or(v);
    if !data.is_object() {
        return None;
    }
    let pick_str = |keys: &[&str]| -> String {
        keys.iter()
            .find_map(|k| {
                data.get(k)
                    .and_then(|x| x.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default()
    };
    let title = pick_str(&["title", "name"]);
    let desc = pick_str(&["description", "desc", "subtitle"]);
    let image = pick_str(&["image", "thumb", "thumbnail", "logo", "icon"]);
    let host = {
        let h = pick_str(&["host", "domain"]);
        if h.is_empty() {
            host_of(&pick_str(&["url", "link"]))
        } else {
            h
        }
    };
    if title.is_empty() && desc.is_empty() && image.is_empty() {
        return None;
    }
    Some(LinkMeta {
        title,
        desc,
        image,
        host,
    })
}

fn lookup_or_fetch_link_meta(store: &Entity<AppStore>, url: &str, cx: &mut App) -> Option<LinkMeta> {
    if let Ok(g) = link_cache().read() {
        if let Some(cached) = g.get(url) {
            return cached;
        }
    }
    let should_fetch = link_cache()
        .write()
        .map(|mut g| !g.map.contains_key(url) && g.inflight.insert(url.to_string()))
        .unwrap_or(false);
    if should_fetch {
        let u_bg = url.to_string();
        let u_key = url.to_string();
        let weak = store.downgrade();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let fetched = spawn_bg(async move {
                match api::parse_link_preview(&u_bg).await {
                    Ok(v) => meta_from_parse(&v),
                    Err(_) => None,
                }
            })
            .await
            .ok()
            .flatten();
            if let Ok(mut g) = link_cache().write() {
                g.inflight.remove(&u_key);
                g.insert(u_key, fetched);
            }
            let _ = weak.update(cx, |s, cx| {
                s.media_cache_rev = s.media_cache_rev.wrapping_add(1);
                cx.notify();
            });
        })
        .detach();
    }
    None
}

/// Dựng thẻ xem trước liên kết (`parselink` + Google Meet badge) bấm mở trình duyệt ngoài.
pub fn render_link_preview_card(
    store: &Entity<AppStore>,
    url: &str,
    fallback_title: Option<&str>,
    fallback_desc: Option<&str>,
    fallback_thumb: Option<&str>,
    pal: Palette,
    cx: &mut App,
) -> AnyElement {
    let lang = store.read(cx).lang();
    let is_meet = is_meet_url(url);
    let fb_title = fallback_title.map(str::trim).filter(|s| !s.is_empty());
    let fb_desc = fallback_desc.map(str::trim).filter(|s| !s.is_empty());
    let fb_thumb = fallback_thumb.map(str::trim).filter(|s| !s.is_empty());
    // Nếu Zalo `recommened.link` đã cấp sẵn tiêu đề kèm ảnh hoặc mô tả (vd. MoMo Quỹ, GitLab MR...)
    // thì hiển thị ngay (không bị parselink 403/trễ ghi đè hay trống mất nội dung).
    let meta = if fb_title.is_some() && (fb_thumb.is_some() || fb_desc.is_some()) {
        None
    } else {
        lookup_or_fetch_link_meta(store, url, cx)
    };

    let (title, desc, image, host) = match meta {
        Some(m) => (
            if m.title.is_empty() {
                fb_title.map(str::to_string).unwrap_or_else(|| host_of(url))
            } else {
                m.title
            },
            if m.desc.is_empty() {
                fb_desc.unwrap_or("").to_string()
            } else {
                m.desc
            },
            if m.image.is_empty() {
                fb_thumb.unwrap_or("").to_string()
            } else {
                m.image
            },
            if m.host.is_empty() {
                host_of(url)
            } else {
                m.host
            },
        ),
        None => (
            fb_title
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if is_meet {
                        "Google Meet".to_string()
                    } else {
                        host_of(url)
                    }
                }),
            fb_desc
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if is_meet {
                        t(
                            lang,
                            "Nhấn để mở liên kết họp ngoài trình duyệt",
                            "Click to open meeting link in browser",
                        )
                        .to_string()
                    } else {
                        String::new()
                    }
                }),
            fb_thumb.unwrap_or("").to_string(),
            host_of(url),
        ),
    };

    let open_label = if is_meet {
        t(lang, "Tham gia họp", "Join meeting")
    } else {
        t(lang, "Mở liên kết", "Open link")
    };
    let open_url = url.to_string();
    let seed = seed_hash(url);

    // UI chuẩn chat.zalo.me (khớp ảnh mẫu người dùng gửi):
    // banner bo góc 10px đầy chiều rộng bong bóng → tiêu đề đậm → mô tả gọn 2 dòng → domain xanh.
    let card_w = 340.0_f32;
    let mut card = div()
        .id(ElementId::Name(SharedString::from(format!(
            "link-prev-{seed:x}"
        ))))
        .w(px(card_w))
        .max_w_full()
        .min_w(px(0.0))
        .overflow_hidden()
        .mt(px(6.0))
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            crate::app::open_external(&open_url);
        })
        .flex()
        .flex_col()
        .gap(px(6.0));

    if !image.is_empty() {
        let banner_h = if let Some(hit) =
            crate::ui::common::request_image_for_store(store, &image, 640, 0, cx)
        {
            let sz = hit.size(0);
            let nw = (sz.width.0 as f32).max(1.0);
            let nh = (sz.height.0 as f32).max(1.0);
            ((card_w * nh) / nw).clamp(146.0, 200.0)
        } else {
            180.0
        };
        card = card.child(
            div()
                .w_full()
                .h(px(banner_h))
                .rounded(px(10.0))
                .overflow_hidden()
                .bg(pal.surface2)
                .border_1()
                .border_color(pal.line_soft)
                .child(render_async_img(
                    store, &image, 640, 0, card_w, banner_h, 10.0, pal, cx,
                )),
        );
    }

    let mut body = div().w_full().min_w(px(0.0)).flex().flex_col().gap(px(3.0));
    body = body.child(
        div()
            .w_full()
            .min_w(px(0.0))
            .text_size(px(14.0))
            .font_weight(FontWeight::BOLD)
            .line_height(px(19.0))
            .text_color(pal.text)
            .child(title),
    );
    if !desc.is_empty() {
        let short_desc = if desc.chars().count() > 118 {
            let cut: String = desc.chars().take(117).collect();
            format!("{}…", cut.trim_end())
        } else {
            desc
        };
        body = body.child(
            div()
                .w_full()
                .min_w(px(0.0))
                .text_size(px(12.5))
                .text_color(pal.muted)
                .line_height(px(17.5))
                .child(short_desc),
        );
    }
    if !host.is_empty() {
        body = body.child(
            div()
                .pt(px(1.0))
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if is_meet { hex(0x22c55e) } else { pal.accent_fg })
                .truncate()
                .child(host),
        );
    }
    if is_meet {
        body = body.child(
            div()
                .mt(px(4.0))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .bg(hexa(0x22c55e, 0.14))
                .border_1()
                .border_color(hexa(0x22c55e, 0.34))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hex(0x22c55e))
                .child(icon(IconKind::ExternalLink, 12.0, hex(0x22c55e)))
                .child(open_label),
        );
    }

    card.child(body).into_any_element()
}

fn norm_rich_label(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod link_preview_tests {
    use super::{extract_first_url, is_meet_url};

    #[test]
    fn tach_url_dau_tien_trong_text() {
        assert_eq!(
            extract_first_url("họp nhé https://meet.google.com/abc-defg-hij lúc 3h"),
            Some("https://meet.google.com/abc-defg-hij".into())
        );
        assert_eq!(
            extract_first_url("xem https://example.com/a."),
            Some("https://example.com/a".into())
        );
        assert_eq!(extract_first_url("không có link"), None);
        assert_eq!(extract_first_url("http://"), None);
    }

    #[test]
    fn meet_link_nhan_dien() {
        assert!(is_meet_url("https://meet.google.com/abc-defg-hij"));
        assert!(!is_meet_url("https://example.com/hop-ngay-mai"));
    }

    #[test]
    fn link_cache_bounded_and_clearable() {
        let mut cache = super::LinkCache::new();
        for i in 0..(super::LINK_CACHE_MAX + 20) {
            cache.insert(format!("https://example.com/{i}"), None);
        }
        assert_eq!(cache.map.len(), super::LINK_CACHE_MAX);
        assert!(cache.get("https://example.com/0").is_none());
        assert!(
            cache
                .get(&format!("https://example.com/{}", super::LINK_CACHE_MAX + 19))
                .is_some()
        );
    }
}
