//! UI dimensions use design pixels. GPUI supplies viewport and pointer coordinates
//! in window pixels, already adjusted for the monitor's DPI.
#![allow(clippy::disallowed_methods)] // The only UI module that converts to native GPUI pixels.
use std::cell::Cell;

use gpui::{size, App, Entity, InputPreference, Keystroke, Pixels, PlatformDisplay, Size, Window};

use crate::app::{AppEvent, AppStore};
use crate::system::{window_state::ShellSettings, SystemManager};

thread_local! {
    // All Zalux windows render on the same GPUI thread.
    static SCALE: Cell<f32> = const { Cell::new(1.0) };
}

pub fn px(value: f32) -> Pixels {
    gpui::px(value * SCALE.get())
}

pub fn logical(value: Pixels) -> f32 {
    f32::from(value) / SCALE.get()
}

pub fn unscaled_window_size(w: f64, h: f64) -> Size<Pixels> {
    size(gpui::px(w as f32), gpui::px(h as f32))
}

pub fn unscaled_window_origin(x: f64, y: f64) -> gpui::Point<Pixels> {
    gpui::point(gpui::px(x as f32), gpui::px(y as f32))
}

/// Root normally sets the rem size during frame preparation. Native popups
/// without a component Root need the same value before laying out their children.
pub fn sync_rem_size(window: &mut Window, cx: &App) {
    let rem = gpui_component::Theme::global(cx).font_size;
    if window.rem_size() != rem {
        window.set_rem_size(rem);
    }
}

/// Only for windows sized to their content. Saved desktop geometry is already
/// in window pixels and must never be multiplied again on restore.
pub fn window_size(w: f64, h: f64, display: Option<&dyn PlatformDisplay>) -> Size<Pixels> {
    let desired = size(px(w as f32), px(h as f32));
    match display {
        Some(display) => desired.min(&display.visible_bounds().size),
        None => desired,
    }
}

#[derive(Clone, Copy)]
enum Zoom {
    In,
    Out,
    Reset,
}

impl Zoom {
    fn shortcut(key: &Keystroke) -> Option<Self> {
        let mods = key.modifiers;
        if !(mods.control || mods.platform) || mods.alt {
            return None;
        }
        match key.key.as_str() {
            "+" | "=" | "add" => Some(Self::In),
            "-" | "_" | "subtract" => Some(Self::Out),
            "0" if !mods.shift => Some(Self::Reset),
            _ => None,
        }
    }

    fn percent(self, current: i16) -> i16 {
        let steps = ShellSettings::ZOOM_STEPS;
        match self {
            Self::In => steps
                .iter()
                .copied()
                .find(|&p| p > current)
                .unwrap_or(current),
            Self::Out => steps
                .iter()
                .copied()
                .rfind(|&p| p < current)
                .unwrap_or(ShellSettings::MIN_ZOOM),
            Self::Reset => ShellSettings::DEFAULT_ZOOM,
        }
    }
}

pub fn set_percent(store: &Entity<AppStore>, percent: i16, cx: &mut App) {
    let percent = percent.clamp(ShellSettings::MIN_ZOOM, ShellSettings::MAX_ZOOM);
    if store.read(cx).shell_settings.ui_zoom == percent {
        return;
    }
    SystemManager::update_shell_settings(serde_json::json!({ "ui_zoom": percent }));
    SCALE.set(percent as f32 / 100.0);
    let theme = store.update(cx, |s, cx| {
        s.shell_settings.ui_zoom = percent;
        cx.emit(AppEvent::ZoomChanged);
        cx.notify();
        s.shell_settings.theme.clone()
    });
    super::theme::sync_gpui_component_theme(&theme, None, cx);
}

pub fn init(store: Entity<AppStore>, cx: &mut App) {
    SCALE.set(store.read(cx).shell_settings.ui_zoom as f32 / 100.0);
    cx.intercept_keystrokes(move |event, window, cx| {
        if event.input_preference == InputPreference::CharacterInput {
            return;
        }
        if let Some(zoom) = Zoom::shortcut(&event.keystroke) {
            cx.stop_propagation();
            window.prevent_default();
            let percent = zoom.percent(store.read(cx).shell_settings.ui_zoom);
            set_percent(&store, percent, cx);
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_leave_unmodified_keys_and_altgr_for_text_or_photos() {
        let mut key = Keystroke::parse("ctrl-=").unwrap();
        assert!(matches!(Zoom::shortcut(&key), Some(Zoom::In)));
        key.modifiers.alt = true;
        assert!(Zoom::shortcut(&key).is_none());
        key.modifiers = Default::default();
        assert!(Zoom::shortcut(&key).is_none());
        key.modifiers.platform = true;
        key.key = "0".into();
        assert!(matches!(Zoom::shortcut(&key), Some(Zoom::Reset)));
    }

    #[test]
    fn zoom_scales_layout_and_inverts_pointer_coordinates() {
        SCALE.set(1.5);
        assert_eq!(px(14.0), gpui::px(21.0));
        assert_eq!(logical(gpui::px(900.0)), 600.0);
        assert_eq!(logical(px(25.0)), 25.0);
        SCALE.set(1.0);
    }

    #[test]
    fn saved_desktop_geometry_is_independent_of_zoom() {
        SCALE.set(2.0);
        let origin = unscaled_window_origin(-800.0, 75.0);
        let dimensions = unscaled_window_size(960.0, 640.0);
        SCALE.set(1.0);
        assert_eq!(origin, gpui::point(px(-800.0), px(75.0)));
        assert_eq!(dimensions, size(px(960.0), px(640.0)));
    }

    #[test]
    fn zoom_steps_stop_at_limits_and_reset() {
        for pair in ShellSettings::ZOOM_STEPS.windows(2) {
            assert_eq!(Zoom::In.percent(pair[0]), pair[1]);
            assert_eq!(Zoom::Out.percent(pair[1]), pair[0]);
        }
        for (custom, lower, upper) in [(95, 90, 100), (115, 110, 125), (135, 125, 150)] {
            assert_eq!(Zoom::In.percent(custom), upper);
            assert_eq!(Zoom::Out.percent(custom), lower);
        }
        assert_eq!(Zoom::In.percent(150), 150);
        for custom in [151, 175, 200] {
            assert_eq!(Zoom::In.percent(custom), custom);
            assert_eq!(Zoom::Out.percent(custom), 150);
            assert_eq!(Zoom::Reset.percent(custom), 100);
        }
        assert_eq!(Zoom::Out.percent(80), 80);
        assert_eq!(Zoom::Reset.percent(140), 100);
    }
}
