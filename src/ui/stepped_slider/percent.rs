//! Inline percentage input for sliders that also accept values between presets.
use super::{px, Palette, SliderModel};
use gpui::prelude::*;
use gpui::{div, AnyElement, Context, Entity, Subscription, Window};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::Sizable as _;

pub(super) struct Editor {
    input: Entity<InputState>,
    max: i16,
    _events: Subscription,
}

fn parse_percent(text: &str, min: i16, max: i16) -> Option<i16> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // A pasted all-digit value can overflow i16. It still exceeds the upper limit.
    Some(text.parse::<i16>().unwrap_or(max).clamp(min, max))
}

impl SliderModel {
    pub(super) fn begin_edit(&mut self, max: i16, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            InputState::new(window, cx).validate(|text, _| text.bytes().all(|b| b.is_ascii_digit()))
        });
        let events = cx.subscribe_in(
            &input,
            window,
            |model, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    model.finish_edit(true, window, cx);
                }
            },
        );
        input.update(cx, |field, cx| {
            field.set_value(self.last_external.to_string(), window, cx);
            field.focus(window, cx);
            field.select_all(window, cx);
        });
        self.editor = Some(Editor {
            input,
            max,
            _events: events,
        });
        window.refresh();
    }

    fn finish_edit(&mut self, apply: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.take() else {
            return;
        };
        if apply && !self.disabled {
            let text = editor.input.read(cx).value();
            if let Some(value) = parse_percent(&text, self.steps[0], editor.max) {
                (self.on_change)(value, cx);
            }
        }
        window.refresh();
    }
}

impl Editor {
    pub(super) fn render(&self, model: Entity<SliderModel>, pal: Palette) -> AnyElement {
        let outside = model.clone();
        div()
            .id("slider-percent-input")
            .w(px(56.0))
            .h(px(24.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .rounded(px(6.5))
            .border_1()
            .border_color(pal.accent)
            .bg(pal.surface)
            .px(px(6.0))
            .text_size(px(12.0))
            .text_color(pal.text)
            // Clicking a non-focusable label does not emit InputEvent::Blur.
            .on_mouse_down_out(move |_, window, cx| {
                outside.update(cx, |m, cx| m.finish_edit(true, window, cx));
            })
            .capture_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    window.prevent_default();
                    model.update(cx, |m, cx| m.finish_edit(false, window, cx));
                }
            })
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.input)
                        .small()
                        .appearance(false)
                        .p_0()
                        .h(px(22.0))
                        .text_size(px(12.0)),
                ),
            )
            .child("%")
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::parse_percent;

    #[test]
    fn custom_percent_keeps_integer_values_and_clamps_to_limits() {
        for (text, expected) in [
            ("0", 80),
            ("95", 95),
            ("135", 135),
            ("151", 151),
            ("175", 175),
            ("200", 200),
            ("201", 200),
            ("99999", 200),
        ] {
            assert_eq!(parse_percent(text, 80, 200), Some(expected));
        }
        for invalid in ["", "abc", "99.5"] {
            assert_eq!(parse_percent(invalid, 80, 200), None);
        }
    }
}
