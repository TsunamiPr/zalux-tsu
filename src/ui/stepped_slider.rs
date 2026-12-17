//! Thanh kéo phân nấc dùng chung (Flat 2.5D Filleted + vật lý lò xo + tooltip khi kéo).
mod percent;
mod track;

use super::icons::{icon, IconKind};
use super::theme::{hexa, Palette};
use crate::i18n::{t, Lang};
use crate::ui::zoom::{logical, px};
use gpui::prelude::*;
use gpui::{
    canvas, deferred, div, point, App, Bounds, BoxShadow, Context, DispatchPhase, ElementId,
    FontFeatures, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Window,
};
use std::rc::Rc;
use std::time::Instant;
pub use track::Scale;

type OnChange = Rc<dyn Fn(i16, &mut App)>;

struct SliderModel {
    pos: f32,
    vel: f32,
    target_pos: f32,
    plump: f32,
    locked_idx: usize,
    last_external: i16,
    editor: Option<percent::Editor>,
    dragging: bool,
    last_tick: Option<Instant>,
    track_bounds: Bounds<Pixels>,
    on_change: OnChange,
    steps: &'static [i16],
    default_idx: usize,
    release_only: bool,
    disabled: bool,
}

impl SliderModel {
    fn last(&self) -> usize {
        self.steps.len().saturating_sub(1)
    }

    fn step_physics(&mut self) -> bool {
        let last_f = self.last() as f32;
        let settled_already = (self.target_pos - self.pos).abs() < 0.002
            && self.vel.abs() < 0.005
            && self.plump < 0.004
            && !self.dragging;
        if settled_already {
            self.pos = self.target_pos.clamp(0.0, last_f);
            self.vel = 0.0;
            self.plump = 0.0;
            self.last_tick = None;
            return false;
        }

        let now = Instant::now();
        let dt = self
            .last_tick
            .map(|t| now.duration_since(t).as_secs_f32().min(0.032))
            .unwrap_or(0.016);
        self.last_tick = Some(now);

        let (stiffness, damping) = if self.dragging {
            (540.0_f32, 34.0_f32)
        } else {
            (350.0_f32, 24.0_f32)
        };
        self.vel =
            (self.vel + (self.target_pos - self.pos) * stiffness * dt) * (-damping * dt).exp();
        self.pos = (self.pos + self.vel * dt).clamp(0.0, last_f);
        self.plump *= (-13.0 * dt).exp();
        if self.plump < 0.004 {
            self.plump = 0.0;
        }

        let settled = (self.target_pos - self.pos).abs() < 0.002
            && self.vel.abs() < 0.005
            && self.plump == 0.0
            && !self.dragging;
        if settled {
            self.pos = self.target_pos.clamp(0.0, last_f);
            self.vel = 0.0;
            self.last_tick = None;
            false
        } else {
            true
        }
    }

    fn lock_to(&mut self, idx: usize, emit: bool) -> Option<(OnChange, i16)> {
        let next = idx.min(self.last());
        let changed = next != self.locked_idx || self.last_external != self.steps[next];
        self.locked_idx = next;
        self.target_pos = next as f32;
        if changed {
            self.plump = 1.0;
            if emit {
                return Some((self.on_change.clone(), self.steps[next]));
            }
        }
        None
    }

    fn pointer_update(&mut self, x_px: f32) -> Option<(OnChange, i16)> {
        let width = logical(self.track_bounds.size.width);
        let left = logical(self.track_bounds.left());
        if width <= 1.0 || self.last() == 0 {
            return None;
        }
        let (pulled, nearest_idx) = magnetic_pos(x_px, left, width, self.last());
        self.target_pos = pulled;
        if nearest_idx != self.locked_idx {
            self.locked_idx = nearest_idx;
            self.plump = 0.9;
            if !self.release_only {
                return Some((self.on_change.clone(), self.steps[nearest_idx]));
            }
        }
        None
    }
}

/// Dùng id riêng cho mỗi nguồn giá trị. Đổi id khi thay đối tượng đang chỉnh.
#[derive(IntoElement)]
pub struct SteppedSlider {
    pub id: ElementId,
    pub label: &'static str,
    pub inline: bool,
    /// Optional typed percentage limit, independent of the last slider preset.
    pub percent_input_max: Option<i16>,
    pub scale: Scale,
    pub steps: &'static [i16],
    pub value: i16,
    pub default: i16,
    pub format: fn(i16, Lang) -> String,
    pub on_change: OnChange,
    pub release_only: bool,
    pub disabled: bool,
    pub pal: Palette,
    pub lang: Lang,
}

fn nearest(steps: &[i16], value: i16) -> usize {
    steps
        .iter()
        .enumerate()
        .min_by_key(|(_, v)| v.abs_diff(value))
        .map_or(0, |(i, _)| i)
}

// Interpolate between uneven presets without rounding a typed percentage.
fn position(steps: &[i16], value: i16) -> f32 {
    let hi = steps.partition_point(|&step| step < value);
    if hi == 0 {
        return 0.0;
    }
    if hi == steps.len() {
        return (hi - 1) as f32;
    }
    let lo = hi - 1;
    lo as f32 + f32::from(value.abs_diff(steps[lo])) / f32::from(steps[hi].abs_diff(steps[lo]))
}

#[cfg(test)]
fn index(position: f32, steps: &[i16]) -> usize {
    position.round().clamp(0.0, (steps.len() - 1) as f32) as usize
}

/// Độ kéo nam châm giữ đầu kéo hơi căng về phía nấc gần nhất giống demo HTML.
fn magnetic_pos(x: f32, left: f32, width: f32, last: usize) -> (f32, usize) {
    let pad = track::TRACK_PAD_X;
    let span = (width - pad * 2.0).max(20.0);
    let raw = ((x - left - pad) / span).clamp(0.0, 1.0) * last as f32;
    let snapped = raw.round().clamp(0.0, last as f32);
    let delta = raw - snapped;
    let pulled =
        (snapped + delta.signum() * (delta.abs() * 2.0).powf(1.45) * 0.5).clamp(0.0, last as f32);
    (pulled, snapped as usize)
}

impl RenderOnce for SteppedSlider {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            label,
            inline,
            percent_input_max,
            steps,
            scale,
            value,
            default,
            format,
            on_change,
            release_only,
            disabled,
            pal,
            lang,
        } = self;
        if steps.len() < 2 {
            return div().into_any_element();
        }

        let reset_idx = nearest(steps, default);
        let model = window.use_keyed_state(id.clone(), cx, |_, _: &mut Context<SliderModel>| {
            let init_idx = nearest(steps, value);
            let pos = position(steps, value);
            SliderModel {
                pos,
                vel: 0.0,
                target_pos: pos,
                plump: 0.0,
                locked_idx: init_idx,
                last_external: value,
                editor: None,
                dragging: false,
                last_tick: None,
                track_bounds: Bounds::default(),
                on_change: on_change.clone(),
                steps,
                default_idx: reset_idx,
                release_only,
                disabled,
            }
        });

        let (idx, pos, plump, dragging, track_w, needs_frame) = model.update(cx, |m, _| {
            m.on_change = on_change.clone();
            m.steps = steps;
            m.default_idx = reset_idx;
            m.release_only = release_only;
            m.disabled = disabled;
            if disabled && m.dragging {
                m.dragging = false;
                m.target_pos = m.locked_idx as f32;
            }
            if m.last_external != value {
                m.last_external = value;
                m.editor = None;
                if !m.dragging {
                    m.locked_idx = nearest(steps, value);
                    m.target_pos = position(steps, value);
                    m.plump = 0.85;
                }
            }
            let needs_frame = m.step_physics();
            (
                m.locked_idx.min(steps.len() - 1),
                m.pos,
                m.plump,
                m.dragging,
                logical(m.track_bounds.size.width),
                needs_frame,
            )
        });

        if needs_frame {
            window.request_animation_frame();
        }

        let last = steps.len() - 1;
        let shown = if dragging { steps[idx] } else { value };
        let modified = !disabled && shown != default;
        let can_reset = modified;
        let value_text = format(shown, lang);
        let tip_text = value_text.clone();

        let track = track::Track {
            scale,
            last,
            default: reset_idx,
            pos,
            plump,
            dragging,
            disabled,
        };

        let model_paint = model.clone();
        let model_reset = model.clone();
        let model_edit = model.clone();

        // Tooltip nổi bám theo đầu kéo khi đang kéo chuột.
        let drag_tooltip = if dragging && track_w > 1.0 {
            let fake_bounds = Bounds {
                origin: point(px(0.0), px(0.0)),
                size: gpui::size(px(track_w), px(36.0)),
            };
            let cur_x = track::Track::x_for_pos(fake_bounds, last, pos);
            let wrap_w = 72.0_f32;
            let left = cur_x - wrap_w * 0.5;
            Some(
                deferred(
                    div()
                        .absolute()
                        .top(px(-20.0))
                        .left(px(left))
                        .w(px(wrap_w))
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(6.0))
                                .bg(pal.surface3)
                                .border_1()
                                .border_color(pal.border_strong)
                                .shadow(vec![BoxShadow {
                                    color: hexa(0x000000, if pal.is_dark { 0.42 } else { 0.16 }),
                                    offset: point(px(0.0), px(4.0)),
                                    blur_radius: px(12.0),
                                    spread_radius: px(0.0),
                                    inset: false,
                                }])
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_features(FontFeatures(vec![("tnum".into(), 1)].into()))
                                .text_color(pal.text)
                                .whitespace_nowrap()
                                .child(tip_text),
                        ),
                )
                .with_priority(80),
            )
        } else {
            None
        };

        div()
            .id(id)
            .w_full()
            .flex()
            .items_center()
            .h(px(if inline { 33.0 } else { 46.0 }))
            .gap(px(10.0))
            .when(!inline, |row| {
                row.px(px(12.0)).child(
                    div()
                        .w(px(74.0))
                        .flex_shrink_0()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if disabled { pal.muted } else { pal.text })
                        .child(label),
                )
            })
            .child(
                div()
                    .relative()
                    // Align the first dot with the leading edge of the settings controls.
                    .when(inline, |track| track.ml(px(5.0 - track::TRACK_PAD_X)))
                    .flex_1()
                    .min_w_0()
                    .h(px(36.0))
                    .flex()
                    .items_center()
                    .when(!disabled, |d| d.cursor_pointer())
                    .children(drag_tooltip)
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, _, window, cx| {
                                model_paint.update(cx, |m, _| {
                                    m.track_bounds = bounds;
                                });
                                track.paint(bounds, pal, window);

                                // Bắt mouse down trong vùng thanh kéo (hỗ trợ double-click đặt lại mặc định).
                                let m_down = model_paint.clone();
                                window.on_mouse_event(
                                    move |ev: &MouseDownEvent, phase, window, cx| {
                                        if phase != DispatchPhase::Bubble
                                            || ev.button != MouseButton::Left
                                            || !bounds.contains(&ev.position)
                                        {
                                            return;
                                        }
                                        let (handled, emit) = m_down.update(cx, |m, _| {
                                            if m.disabled {
                                                return (false, None);
                                            }
                                            if ev.click_count >= 2 {
                                                m.dragging = false;
                                                (true, m.lock_to(m.default_idx, true))
                                            } else {
                                                m.dragging = true;
                                                (true, m.pointer_update(logical(ev.position.x)))
                                            }
                                        });
                                        if let Some((cb, val)) = emit {
                                            cb(val, cx);
                                        }
                                        if handled {
                                            cx.stop_propagation();
                                            window.refresh();
                                        }
                                    },
                                );

                                // Bắt mouse move toàn cửa sổ khi đang kéo để không rớt giữa chừng.
                                let m_move = model_paint.clone();
                                window.on_mouse_event(
                                    move |ev: &MouseMoveEvent, phase, window, cx| {
                                        if phase != DispatchPhase::Bubble {
                                            return;
                                        }
                                        let (moved, emit) = m_move.update(cx, |m, _| {
                                            if !m.dragging || m.disabled {
                                                return (false, None);
                                            }
                                            (true, m.pointer_update(logical(ev.position.x)))
                                        });
                                        if let Some((cb, val)) = emit {
                                            cb(val, cx);
                                        }
                                        if moved {
                                            window.refresh();
                                        }
                                    },
                                );

                                // Bắt mouse up toàn cửa sổ để kết thúc kéo và snap mượt về nấc.
                                let m_up = model_paint.clone();
                                window.on_mouse_event(
                                    move |ev: &MouseUpEvent, phase, window, cx| {
                                        if phase != DispatchPhase::Bubble
                                            || ev.button != MouseButton::Left
                                        {
                                            return;
                                        }
                                        let (ended, emit) = m_up.update(cx, |m, _| {
                                            if !m.dragging {
                                                return (false, None);
                                            }
                                            m.dragging = false;
                                            m.target_pos = m.locked_idx as f32;
                                            m.plump = m.plump.max(0.6);
                                            let emit = if m.release_only && !m.disabled {
                                                Some((m.on_change.clone(), m.steps[m.locked_idx]))
                                            } else {
                                                None
                                            };
                                            (true, emit)
                                        });
                                        if let Some((cb, val)) = emit {
                                            cb(val, cx);
                                        }
                                        if ended {
                                            window.refresh();
                                        }
                                    },
                                );
                            },
                        )
                        .size_full(),
                    ),
            )
            .child(if let Some(editor) = &model.read(cx).editor {
                editor.render(model.clone(), pal)
            } else {
                div()
                    .id("slider-value")
                    .w(px(56.0))
                    .h(px(24.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.5))
                    .bg(if modified {
                        pal.accent_soft
                    } else {
                        pal.surface
                    })
                    .border_1()
                    .border_color(if modified {
                        pal.accent_border
                    } else {
                        pal.border
                    })
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .font_features(FontFeatures(vec![("tnum".into(), 1)].into()))
                    .text_color(if modified { pal.accent_fg } else { pal.text2 })
                    .when_some(percent_input_max.filter(|_| !disabled), |badge, max| {
                        badge
                            .cursor_text()
                            .aria_label(label)
                            .hover(|s| s.border_color(pal.accent))
                            .on_click(move |_, window, cx| {
                                model_edit.update(cx, |m, cx| m.begin_edit(max, window, cx));
                            })
                    })
                    .child(value_text)
                    .into_any_element()
            })
            .child(
                div()
                    .id("reset")
                    .size(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .opacity(if can_reset { 1.0 } else { 0.26 })
                    .aria_label(t(lang, "Đặt lại", "Reset"))
                    .when(can_reset, |d| {
                        d.cursor_pointer()
                            .hover(move |h| h.bg(pal.accent_soft).border_color(pal.accent_border))
                            .on_click(move |_, window, cx| {
                                let emit = model_reset.update(cx, |m, _| {
                                    m.dragging = false;
                                    m.lock_to(reset_idx, true)
                                });
                                if let Some((cb, val)) = emit {
                                    cb(val, cx);
                                }
                                window.refresh();
                            })
                    })
                    .child(icon(
                        IconKind::Refresh,
                        14.0,
                        if can_reset { pal.accent_fg } else { pal.faint },
                    )),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{index, magnetic_pos, nearest, position};

    #[test]
    fn typed_zoom_sits_between_the_neighboring_presets() {
        let steps = crate::system::window_state::ShellSettings::ZOOM_STEPS;
        assert_eq!(steps, &[80, 90, 100, 110, 125, 150]);
        assert_eq!(position(steps, 200), position(steps, 150));
        assert_eq!(position(steps, 95), 1.5);
        assert_eq!(position(steps, 135), 4.4);
        for (i, step) in steps.iter().enumerate() {
            assert_eq!(position(steps, *step), i as f32);
        }
    }

    #[test]
    fn clamps_rounded_slider_positions() {
        let steps = [0, 4, 8, 16];
        assert_eq!(index(-0.9, &steps), 0);
        assert_eq!(index(1.999, &steps), 2);
        assert_eq!(index(4.2, &steps), 3);
    }

    #[test]
    fn steps_cover_uneven_ranges_and_defaults() {
        let steps = [0, 4, 8, 16];
        assert_eq!(nearest(&steps, -1), 0);
        assert_eq!(nearest(&steps, 7), 2);
        assert_eq!(nearest(&steps, 16), 3);
        assert_eq!(nearest(&steps, 17), 3);
        assert_eq!(nearest(&[-50, -25, 0, 25, 50], 0), 2);
        assert_eq!(nearest(&[80, 90, 100, 110, 125, 150], 100), 2);
    }

    #[test]
    fn magnetic_pull_snaps_near_steps_and_clamps_bounds() {
        let (p0, i0) = magnetic_pos(0.0, 10.0, 200.0, 4);
        assert_eq!(i0, 0);
        assert_eq!(p0, 0.0);

        let (p4, i4) = magnetic_pos(500.0, 10.0, 200.0, 4);
        assert_eq!(i4, 4);
        assert_eq!(p4, 4.0);

        // Mid-way to step 2 stays monotonically pulled toward nearest step.
        let (pm, im) = magnetic_pos(110.0, 10.0, 200.0, 4);
        assert_eq!(im, 2);
        assert!((pm - 2.0).abs() < 0.05);
    }
}
