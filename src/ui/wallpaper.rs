//! Cùng một lớp nền cho khung tin nhắn, bản xem trước và bộ chọn hình nền dùng chung.
use gpui::prelude::*;
use gpui::{
    div, img, AnyElement, App, Div, Entity, FontWeight, Image, ImageFormat, ObjectFit,
};
use gpui_component::tooltip::Tooltip;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

use super::common::{action_btn, modal_backdrop, modal_header};
use super::icons::{icon, IconKind};
use super::stepped_slider::{Scale, SteppedSlider};
use super::theme::{hexa, Palette};
use super::zoom::px;
use crate::app::wallpaper::{self, Change, Effects, Picture, Preset};
use crate::app::AppStore;
use crate::i18n::{t, Lang};

static PRESET_THUMBS: LazyLock<[Arc<Image>; Preset::ALL.len()]> = LazyLock::new(|| {
    Preset::ALL.map(|id| Arc::new(Image::from_bytes(ImageFormat::Svg, id.svg().to_vec())))
});

pub fn preset_thumb(idx: usize) -> Arc<Image> {
    PRESET_THUMBS[idx].clone()
}

pub fn preset_title(id: Preset, lang: Lang) -> &'static str {
    match id {
        Preset::TeaHills => t(lang, "Đồi trà", "Tea hills"),
        Preset::Harbour => t(lang, "Cửa biển", "Harbour"),
        Preset::Bamboo => t(lang, "Mành tre", "Bamboo"),
        Preset::Tide => t(lang, "Thuỷ triều", "Tide"),
        Preset::Courtyard => t(lang, "Hiên nắng", "Sunlit courtyard"),
    }
}

static DEFAULT_THUMB: LazyLock<Arc<Image>> = LazyLock::new(|| {
    const SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><polygon points="0,0 64,0 0,64" fill="#eef2f6"/><polygon points="64,0 64,64 0,64" fill="#1e293b"/><line x1="64" y1="0" x2="0" y2="64" stroke="#94a3b8" stroke-opacity="0.55" stroke-width="2"/></svg>"##;
    Arc::new(Image::from_bytes(ImageFormat::Svg, SVG.to_vec()))
});

/// Ô hình nền mặc định chia chéo 2 nửa sáng / tối phẳng đơn giản (cùng pipeline bo góc GPU với ảnh preset).
pub fn default_swatch_graphic(radius: f32) -> AnyElement {
    img(DEFAULT_THUMB.clone())
        .size_full()
        .rounded(px(radius))
        .object_fit(ObjectFit::Cover)
        .into_any_element()
}

pub fn background(picture: &Picture) -> Div {
    layer(picture, 0.0)
}

fn layer(picture: &Picture, radius: f32) -> Div {
    let effects = picture.effects;
    let opacity = f32::from(effects.opacity) / 100.0;
    let tint = f32::from(effects.brightness.unsigned_abs()) / 100.0;
    let color = if effects.brightness > 0 { 0xffffff } else { 0 };
    // Trộn lớp sáng/tối vào ảnh, giữ nguyên phần nền giao diện bên dưới.
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .overflow_hidden()
        .child(
            img(picture.image())
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .max_h_full()
                .max_w_full()
                .rounded(px(radius))
                .object_fit(ObjectFit::Cover)
                .opacity(opacity * (1.0 - tint) / (1.0 - opacity * tint)),
        )
        .when(tint > 0.0, |d| {
            d.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .rounded(px(radius))
                    .bg(hexa(color, opacity * tint)),
            )
        })
}

fn preview(picture: Option<&Picture>, pal: Palette, lang: Lang) -> Div {
    let bubble = |mine: bool, text: &'static str| {
        div().flex().w_full().when(mine, |d| d.justify_end()).child(
            div()
                .bg(if mine { pal.mine } else { pal.surface })
                .border_1()
                .border_color(if mine { pal.mine_border } else { pal.border })
                .text_color(pal.text)
                .rounded(px(12.0))
                .px(px(12.0))
                .py(px(8.0))
                .child(text),
        )
    };
    div()
        .relative()
        .w_full()
        .h(px(158.0))
        .flex_shrink_0()
        .rounded(px(12.0))
        .overflow_hidden()
        .border_1()
        .border_color(pal.border_strong)
        .bg(pal.chat_bg)
        .children(picture.map(|picture| layer(picture, 11.0)))
        .child(
            div()
                .size_full()
                .flex()
                .flex_col()
                .justify_center()
                .gap(px(9.0))
                .px(px(14.0))
                .child(
                    div().flex().justify_center().child(
                        div()
                            .px(px(12.0))
                            .py(px(3.5))
                            .rounded_full()
                            .bg(pal.surface)
                            .border_1()
                            .border_color(pal.border)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text2)
                            .child(t(lang, "Hôm nay", "Today")),
                    ),
                )
                .child(bubble(
                    false,
                    t(lang, "Chiều nay cà phê nhé?", "Coffee this afternoon?"),
                ))
                .child(bubble(
                    true,
                    t(lang, "Ok, hẹn bạn lúc 3 giờ!", "Sure, see you at 3!"),
                )),
        )
}

pub fn visible(s: &AppStore) -> bool {
    s.active
        .as_deref()
        .and_then(|id| s.wallpaper.current(id))
        .is_some()
}

fn controls(
    store: &Entity<AppStore>,
    editor: &wallpaper::Editor,
    pal: Palette,
    lang: Lang,
) -> Div {
    let defaults = Effects::default();
    let effects = editor.effects;
    let inactive = editor.is_default();
    let disabled = editor.saving || inactive;

    let row = |id: &'static str,
               label,
               scale,
               steps: &'static [i16],
               value,
               default,
               format: fn(i16, Lang) -> String,
               apply: fn(&mut Effects, i16)| {
        let st = store.clone();
        SteppedSlider {
            id: id.into(),
            scale,
            label,
            inline: false,
            percent_input_max: None,
            steps,
            value,
            default,
            format,
            disabled,
            release_only: false,
            pal,
            lang,
            on_change: Rc::new(move |value, cx| {
                let Some(current_fx) = st
                    .read(cx)
                    .wallpaper
                    .editor
                    .as_ref()
                    .filter(|e| !e.is_default())
                    .map(|e| e.effects)
                else {
                    return;
                };
                let mut next = current_fx;
                apply(&mut next, value);
                if next != current_fx {
                    wallpaper::change(&st, Change::Adjust(next), cx);
                }
            }),
        }
    };

    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .bg(pal.surface2)
        .rounded(px(12.0))
        .border_1()
        .border_color(pal.border)
        .when(inactive, |d| d.opacity(0.48))
        .child(row(
            "wall-opacity",
            t(lang, "Độ đậm", "Opacity"),
            Scale::Progressive,
            &[20, 40, 60, 80, 100],
            effects.opacity.into(),
            defaults.opacity.into(),
            |v, _| format!("{v}%"),
            |fx, v| fx.opacity = v as u8,
        ))
        .child(div().h(px(1.0)).mx(px(12.0)).bg(pal.line_soft))
        .child(row(
            "wall-light",
            t(lang, "Độ sáng", "Brightness"),
            Scale::Bipolar,
            &[-50, -25, 0, 25, 50],
            effects.brightness.into(),
            defaults.brightness.into(),
            |v, _| {
                if v == 0 {
                    "0%".into()
                } else {
                    format!("{v:+}%")
                }
            },
            |fx, v| fx.brightness = v as i8,
        ))
        .child(div().h(px(1.0)).mx(px(12.0)).bg(pal.line_soft))
        .child(row(
            "wall-blur",
            t(lang, "Làm mờ", "Blur"),
            Scale::Progressive,
            &[0, 4, 8, 16],
            effects.blur.into(),
            defaults.blur.into(),
            |v, lang| {
                match v {
                    0 => t(lang, "Tắt", "Off"),
                    4 => t(lang, "Nhẹ", "Low"),
                    8 => t(lang, "Vừa", "Medium"),
                    _ => t(lang, "Mạnh", "High"),
                }
                .into()
            },
            |fx, v| fx.blur = v as u8,
        ))
}

fn swatches(store: &Entity<AppStore>, editor: &wallpaper::Editor, pal: Palette, lang: Lang) -> Div {
    let current = editor.selected_preset();
    let is_default = editor.is_default();
    let default_tip = if editor.per_chat() {
        t(lang, "Dùng nền chung", "Use default")
    } else {
        t(lang, "Mặc định", "Default")
    };
    let st_def = store.clone();

    let mut strip = div().flex().items_center().gap(px(6.0)).flex_shrink_0().child(
        div()
            .id("wall-preset-default")
            .size(px(28.0))
            .rounded(px(8.0))
            .overflow_hidden()
            .aria_label(default_tip)
            .tooltip(move |window, cx| Tooltip::new(default_tip).build(window, cx))
            .border_1()
            .border_color(pal.border_strong)
            .when(is_default, |d| {
                d.border_2().border_color(pal.accent).p(px(1.5))
            })
            .when(!editor.saving && !is_default, |d| {
                d.cursor_pointer()
                    .hover(move |h| h.border_color(pal.accent))
                    .on_click(move |_, _, cx| wallpaper::change(&st_def, Change::Reset, cx))
            })
            .child(default_swatch_graphic(if is_default { 5.0 } else { 7.0 })),
    );

    for (i, id) in Preset::ALL.into_iter().enumerate() {
        let title = preset_title(id, lang);
        let st = store.clone();
        let selected = current == Some(id);
        strip = strip.child(
            div()
                .id(("wall-preset", i))
                .size(px(28.0))
                .rounded(px(8.0))
                .overflow_hidden()
                .aria_label(title)
                .tooltip(move |window, cx| Tooltip::new(title).build(window, cx))
                .border_1()
                .border_color(pal.border_strong)
                .when(selected, |d| {
                    d.border_2().border_color(pal.accent).p(px(1.5))
                })
                .when(!editor.saving && !selected, |d| {
                    d.cursor_pointer()
                        .hover(move |h| h.border_color(pal.accent))
                        .on_click(move |_, _, cx| wallpaper::change(&st, Change::Preset(id), cx))
                })
                .child(
                    img(preset_thumb(i))
                        .size_full()
                        .rounded(px(if selected { 5.0 } else { 7.0 }))
                        .object_fit(ObjectFit::Cover),
                ),
        );
    }
    strip
}

pub fn render(store: &Entity<AppStore>, pal: Palette, lang: Lang, cx: &App) -> Option<AnyElement> {
    let w = &store.read(cx).wallpaper;
    let editor = w.editor.as_ref()?;
    let (title, hint) = if editor.per_chat() {
        (
            t(lang, "Hình nền trò chuyện", "Chat wallpaper"),
            t(
                lang,
                "Chỉ áp dụng cho cuộc trò chuyện này trên máy bạn.",
                "Only for this chat on this device.",
            ),
        )
    } else {
        (
            t(lang, "Hình nền chung", "Default chat wallpaper"),
            t(
                lang,
                "Áp dụng trên máy này cho các cuộc trò chuyện chưa có nền riêng.",
                "For chats without a custom wallpaper on this device.",
            ),
        )
    };
    let pick = store.clone();
    let actions = div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(swatches(store, editor, pal, lang))
        .child(
            div()
                .id("wall-pick")
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .rounded(px(8.5))
                .h(px(32.0))
                .px(px(11.0))
                .bg(pal.surface2)
                .border_1()
                .border_color(pal.border)
                .font_weight(FontWeight::MEDIUM)
                .text_size(px(12.5))
                .text_color(pal.text)
                .flex_shrink_0()
                .when(!editor.saving, |d| {
                    d.cursor_pointer()
                        .hover(move |h| h.bg(pal.surface3).border_color(pal.border_strong))
                        .on_click(move |_, _, cx| wallpaper::change(&pick, Change::Pick, cx))
                })
                .child(icon(IconKind::Image, 15.0, pal.accent_fg))
                .child(t(lang, "Chọn ảnh", "Choose image")),
        );

    let hint_text = if w.failed(editor) {
        t(
            lang,
            "Không đọc được nền đã lưu. Chọn ô mặc định hoặc ảnh mới.",
            "Saved wallpaper unavailable. Choose default or another image.",
        )
    } else {
        hint
    };

    // Luôn dựng đủ cả preview + dải ô chọn + khối 3 thanh kéo để chiều cao modal cố định 100%.
    let body = div()
        .id("wall-scroll")
        .overflow_y_scroll()
        .min_h_0()
        .flex()
        .flex_col()
        .px(px(16.0))
        .py(px(14.0))
        .gap(px(12.0))
        .text_size(px(13.0))
        .child(
            div()
                .text_size(px(12.5))
                .text_color(if w.failed(editor) {
                    pal.danger
                } else {
                    pal.text2
                })
                .child(hint_text),
        )
        .child(preview(w.preview(editor), pal, lang))
        .child(actions)
        .child(controls(store, editor, pal, lang));

    let close =
        |st: Entity<AppStore>| move |_: &mut gpui::Window, cx: &mut App| wallpaper::close(&st, cx);
    let cancel = store.clone();
    let save = store.clone();
    let enabled = editor.dirty;

    let footer = div()
        .flex()
        .flex_shrink_0()
        .justify_end()
        .items_center()
        .gap(px(8.0))
        .border_t_1()
        .border_color(pal.border)
        .px(px(16.0))
        .py(px(12.0))
        .child(action_btn(
            "wall-cancel",
            t(lang, "Huỷ", "Cancel"),
            false,
            false,
            pal,
            move |_, cx| wallpaper::close(&cancel, cx),
        ))
        .child(
            div()
                .id("wall-apply")
                .flex()
                .items_center()
                .justify_center()
                .px(px(14.0))
                .py(px(7.0))
                .rounded(px(9.0))
                .bg(if enabled { pal.accent } else { pal.surface3 })
                .text_color(if enabled { pal.accent_ink } else { pal.muted })
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .whitespace_nowrap()
                .when(enabled, |d| {
                    d.cursor_pointer()
                        .hover(move |s| s.bg(pal.accent2))
                        .on_click(move |_, _, cx| wallpaper::change(&save, Change::Save, cx))
                })
                .child(t(lang, "Áp dụng", "Apply")),
        );

    let card = div()
        .flex()
        .flex_col()
        .w(px(480.0))
        .max_w_full()
        .max_h_full()
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border_strong)
        .text_color(pal.text)
        .rounded(px(16.0))
        .overflow_hidden()
        .shadow_lg()
        .child(
            modal_header(title, pal, close(store.clone()))
                .py(px(13.0))
                .flex_shrink_0(),
        )
        .child(body)
        .child(footer);

    Some(modal_backdrop(
        "wallpaper-dialog",
        pal,
        close(store.clone()),
        card,
    ))
}
