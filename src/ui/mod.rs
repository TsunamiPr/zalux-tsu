//! Root GPUI Shell và điều phối toàn bộ giao diện Zalux (3-pane + Login + Overlays + Cửa sổ cuộc gọi).

#![deny(clippy::disallowed_methods)]

pub mod active_call_window;
pub mod app_lock;
pub mod bubbles;
pub mod call;
pub mod call_window;
pub mod chat;
pub mod common;
pub mod composer;
pub mod contacts;
pub mod features;
pub mod icons;
pub mod info;
pub mod lightbox;
pub mod login;
pub mod media;
pub mod menu;
pub mod mobile_dock;
pub mod modals;
pub mod picker;
pub mod profile;
pub mod rail;
pub mod reaction;
pub mod rich;
pub mod rows;
pub mod send_card_modal;
pub mod settings;
pub mod sidebar;
pub mod sidebar_edge;
pub mod contact_manager;
pub mod storage_modal;
pub mod theme;
pub mod stepped_slider;
pub mod wallpaper;
pub mod zoom;

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use crate::ui::zoom::{logical, px};
use gpui::{
    Animation, AnimationExt as _, BoxShadow, MouseButton, StatefulInteractiveElement as _,
    StyledImage as _, div, ease_out_quint, point,
    App, AppContext, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, Styled, Subscription, Window,
};

use crate::app::{chat_actions, AppEvent, AppStore};
use crate::system;

/// Ngưỡng thu gọn cột danh sách (sidebar) sang giao diện một khung mobile (< 900px).
const COMPACT_SIDEBAR_BP: f64 = 900.0;
pub(crate) const MOBILE_BP: f64 = COMPACT_SIDEBAR_BP;
/// Ngưỡng chuyển bảng Thông tin hội thoại (Info) sang ngăn kéo nổi phủ mép phải khung chat.
const OVERLAY_INFO_BP: f64 = 1160.0;

/// Cửa sổ chính của Zalux trên GPUI: chuyển đổi mượt giữa màn Đăng nhập QR và
/// Shell 3-pane, đồng thời gắn toàn bộ overlay tầng gốc.
pub struct RootShell {
    store: Entity<AppStore>,
    focus_handle: FocusHandle,
    sidebar: Entity<sidebar::SidebarView>,
    chat: Entity<chat::ChatPaneView>,
    composer: Entity<composer::ComposerView>,
    picker: Entity<picker::PickerView>,
    info: Entity<info::InfoPanelView>,
    contacts: Entity<contacts::ContactsPaneView>,
    create_group_modal: Entity<contacts::CreateGroupModalView>,
    invite_members_modal: Entity<contacts::InviteMembersModalView>,
    group_call_pick_modal: Entity<call::GroupCallPickModalView>,
    group_call_invite_modal: Entity<call::GroupCallInviteModalView>,
    send_card_modal: Entity<send_card_modal::SendCardModalView>,
    call_pill: Entity<call::CallPillView>,
    profile_modal: Entity<profile::ProfileModalView>,
    settings_modal: Entity<settings::SettingsModalView>,
    storage_modal: Entity<storage_modal::StorageModalView>,
    contact_manager: Entity<contact_manager::ContactManagerModalView>,
    lightbox: Entity<lightbox::LightboxView>,
    modals: Entity<modals::GlobalModalsView>,
    mobile_dock: Entity<mobile_dock::MobileDockView>,
    mobile_view: u8,
    mobile_view_gen: u64,
    pending_geom: Option<system::WindowGeom>,
    geom_save_seq: u64,
    last_title_unread: i64,
    last_window_title: String,
    last_viewport: (f64, f64),
    last_compact_layout: bool,
    last_show_info: bool,
    local_info_anim_gen: u64,
    prev_person_open: bool,
    prev_group_open: bool,
    last_theme: String,
    last_primary: String,
    raw_nav_hovered: bool,
    nav_hovered: bool,
    droplet_hovered: bool,
    peek_popover_hovered: bool,
    droplet_anim_mode: u8,
    droplet_anim_gen: u64,
    last_droplet_eject_gen: u64,
    last_droplet_absorb_gen: u64,
    last_liquid_cue_seq: u64,
    droplet_pulse: Option<(sidebar_edge::DropletPulseKind, std::time::Instant)>,
    active_bridges: Vec<sidebar_edge::LiquidBridgeState>,
    liquid_anim_running: bool,
    was_droplet_sprouted: bool,
    unread_peek_closing: bool,
    unread_peek_anim_gen: u64,
    floating_slide_progress: f32,
    floating_slide_target: f32,
    floating_slide_seq: u64,
    droplet_dragging: bool,
    droplet_drag_start_y: f32,
    droplet_drag_start_ratio: f32,
    droplet_drag_moved: bool,
    droplet_target_y_ratio: f32,
    droplet_y_ratio: f32,
    droplet_vel_y: f32,
    droplet_slime_skew: f32,
    droplet_slime_skew_vel: f32,
    slime_spring_running: bool,
    last_stage_h: f32,
    dock_slide_progress: f32,
    dock_slide_target: f32,
    dock_slide_seq: u64,
    hover_edge_seq: u64,
    _subs: Vec<Subscription>,
}

impl RootShell {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();

        let sidebar = cx.new(|cx| sidebar::SidebarView::new(store.clone(), window, cx));
        let chat = cx.new(|cx| chat::ChatPaneView::new(store.clone(), window, cx));
        let composer = cx.new(|cx| composer::ComposerView::new(store.clone(), window, cx));
        let picker = cx.new(|cx| picker::PickerView::new(store.clone(), window, cx));
        let info = cx.new(|cx| info::InfoPanelView::new(store.clone(), window, cx));
        let contacts = cx.new(|cx| contacts::ContactsPaneView::new(store.clone(), window, cx));
        let create_group_modal =
            cx.new(|cx| contacts::CreateGroupModalView::new(store.clone(), window, cx));
        let invite_members_modal =
            cx.new(|cx| contacts::InviteMembersModalView::new(store.clone(), window, cx));
        let group_call_pick_modal =
            cx.new(|cx| call::GroupCallPickModalView::new(store.clone(), window, cx));
        let group_call_invite_modal =
            cx.new(|cx| call::GroupCallInviteModalView::new(store.clone(), window, cx));
        let send_card_modal =
            cx.new(|cx| send_card_modal::SendCardModalView::new(store.clone(), window, cx));
        let call_pill = cx.new(|cx| call::CallPillView::new(store.clone(), cx));
        let profile_modal = cx.new(|cx| profile::ProfileModalView::new(store.clone(), window, cx));
        let settings_modal =
            cx.new(|cx| settings::SettingsModalView::new(store.clone(), window, cx));
        let storage_modal =
            cx.new(|cx| storage_modal::StorageModalView::new(store.clone(), window, cx));
        let contact_manager =
            cx.new(|cx| contact_manager::ContactManagerModalView::new(store.clone(), window, cx));
        let lightbox = cx.new(|cx| lightbox::LightboxView::new(store.clone(), cx));
        let modals = cx.new(|cx| modals::GlobalModalsView::new(store.clone(), window, cx));
        let mobile_dock = cx.new(|cx| mobile_dock::MobileDockView::new(store.clone(), cx));

        crate::app::wallpaper::sync(&store, cx);
        let mut subs = Vec::new();
        subs.push(cx.observe_in(&store, window, |this, _, window, cx| {
            crate::app::wallpaper::sync(&this.store, cx);
            let unread = this.store.read(cx).unread_total();
            if unread != this.last_title_unread {
                this.last_title_unread = unread;
                system::SystemManager::set_unread(unread);
            }
            window.refresh();
            cx.notify();
        }));

        subs.push(cx.subscribe_in(
            &store,
            window,
            |this, _store, ev: &AppEvent, window, cx| match ev {
                AppEvent::LoggedInChanged(logged_in) => {
                    if *logged_in {
                        let (w, h, max) = system::saved_chat_window_size();
                        window.resize(zoom::unscaled_window_size(w, h));
                        if max && !window.is_maximized() {
                            window.zoom_window();
                        }
                    } else {
                        if window.is_maximized() {
                            window.zoom_window();
                        }
                        window.resize(zoom::window_size(400.0, 640.0, window.display(cx).as_deref()));
                    }
                    cx.notify();
                }
                AppEvent::ZoomChanged => {
                    if !this.store.read(cx).logged_in && !window.is_maximized() {
                        window.resize(zoom::window_size(400.0, 640.0, window.display(cx).as_deref()));
                    }
                }
                AppEvent::StateChanged
                | AppEvent::ScrollChatBottom
                | AppEvent::ScrollChatToIndex(_)
                | AppEvent::ScrollSidebarTop
                | AppEvent::MediaCacheUpdated(_)
                | AppEvent::ComposerInsertText(_)
                | AppEvent::ComposerSetDraft(_) => {
                    cx.notify();
                }
                AppEvent::FocusMainWindow
                | AppEvent::TrayUnavailable
                | AppEvent::QuitApp
                | AppEvent::SyncIncomingCallWindow(_)
                | AppEvent::SyncActiveCallWindow(_)
                | AppEvent::FocusComposer => {}
            },
        ));

        subs.push(cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            system::SystemManager::set_window_focused(active);
            if !active {
                this.cancel_droplet_drag(cx);
            } else if this.store.read(cx).logged_in {
                if this.store.read(cx).app_lock.locked() {
                    return;
                }
                chat_actions::mark_active_read_now(this.store.clone(), cx);
            }
        }));

        subs.push(cx.observe_window_bounds(window, |this, window, cx| {
            let geom = system::window_geometry(window);
            if this.store.read(cx).logged_in && geom.0 >= 500.0 && geom.1 >= 560.0 {
                this.pending_geom = Some(geom);
                this.geom_save_seq = this.geom_save_seq.wrapping_add(1);
                let seq = this.geom_save_seq;
                cx.spawn(async move |weak, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(400))
                        .await;
                    let to_save = weak
                        .update(cx, |this, _cx| {
                            if this.geom_save_seq == seq {
                                this.pending_geom.take()
                            } else {
                                None
                            }
                        })
                        .ok()
                        .flatten();
                    if let Some(geom) = to_save {
                        let _ = crate::app::spawn_bg(async move {
                            system::SystemManager::save_window_geometry(geom);
                        })
                        .await;
                    }
                })
                .detach();
            }
        }));

        subs.push(cx.observe_window_appearance(window, |this, window, cx| {
            let changed = theme::sync_window_appearance(window.appearance());
            let cur_theme = this.store.read(cx).shell_settings.theme.clone();
            if changed && cur_theme.eq_ignore_ascii_case("system") {
                theme::sync_gpui_component_theme(&cur_theme, Some(window), cx);
                cx.notify();
            }
        }));

        let (initial_theme, initial_primary, initial_drop_y, initial_collapsed) = {
            let s = store.read(cx);
            (
                s.shell_settings.theme.clone(),
                s.shell_settings.primary_color.clone(),
                s.shell_settings.sidebar_droplet_y_ratio.clamp(0.12, 0.88),
                s.desktop_sidebar_collapsed,
            )
        };
        let initial_dock_p = if initial_collapsed { 0.0 } else { 1.0 };
        theme::set_primary_color(&initial_primary);
        theme::sync_window_appearance(window.appearance());
        theme::sync_gpui_component_theme(&initial_theme, Some(window), cx);

        Self {
            store,
            focus_handle,
            sidebar,
            chat,
            composer,
            picker,
            info,
            contacts,
            create_group_modal,
            invite_members_modal,
            group_call_pick_modal,
            group_call_invite_modal,
            send_card_modal,
            call_pill,
            profile_modal,
            settings_modal,
            storage_modal,
            contact_manager,
            lightbox,
            modals,
            mobile_dock,
            mobile_view: 0,
            mobile_view_gen: 0,
            pending_geom: None,
            geom_save_seq: 0,
            last_title_unread: -1,
            last_window_title: String::new(),
            last_viewport: (0.0, 0.0),
            last_compact_layout: false,
            last_show_info: false,
            local_info_anim_gen: 0,
            prev_person_open: false,
            prev_group_open: false,
            last_theme: initial_theme,
            last_primary: initial_primary,
            raw_nav_hovered: false,
            nav_hovered: false,
            droplet_hovered: false,
            peek_popover_hovered: false,
            droplet_anim_mode: 0,
            droplet_anim_gen: 0,
            last_droplet_eject_gen: 0,
            last_droplet_absorb_gen: 0,
            last_liquid_cue_seq: 0,
            droplet_pulse: None,
            active_bridges: Vec::new(),
            liquid_anim_running: false,
            was_droplet_sprouted: false,
            unread_peek_closing: false,
            unread_peek_anim_gen: 0,
            floating_slide_progress: 0.0,
            floating_slide_target: 0.0,
            floating_slide_seq: 0,
            droplet_dragging: false,
            droplet_drag_start_y: 0.0,
            droplet_drag_start_ratio: initial_drop_y,
            droplet_drag_moved: false,
            droplet_target_y_ratio: initial_drop_y,
            droplet_y_ratio: initial_drop_y,
            droplet_vel_y: 0.0,
            droplet_slime_skew: 0.0,
            droplet_slime_skew_vel: 0.0,
            slime_spring_running: false,
            last_stage_h: 640.0,
            dock_slide_progress: initial_dock_p,
            dock_slide_target: initial_dock_p,
            dock_slide_seq: 0,
            hover_edge_seq: 0,
            _subs: subs,
        }
    }

    /// Vòng chạy 120Hz cho cầu chất lỏng Metaball (Split / Join) và nhịp co giãn giọt nước (Eject / Absorb / Hover),
    /// tự ngủ về `0% CPU` ngay khi mọi hoạt ảnh kết thúc.
    fn start_liquid_anim_loop(&mut self, cx: &mut Context<Self>) {
        if self.liquid_anim_running {
            return;
        }
        self.liquid_anim_running = true;
        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(8))
                    .await;
                let now = std::time::Instant::now();
                let keep_going = weak
                    .update(cx, |this, cx| {
                        this.active_bridges.retain(|br| br.raw_t(now) < 1.0);
                        if let Some((kind, t0)) = this.droplet_pulse {
                            let elapsed = now.saturating_duration_since(t0).as_secs_f32();
                            if sidebar_edge::droplet_pulse_scales(kind, elapsed).is_none() {
                                this.droplet_pulse = None;
                            }
                        }
                        cx.notify();
                        if this.active_bridges.is_empty() && this.droplet_pulse.is_none() {
                            this.liquid_anim_running = false;
                            false
                        } else {
                            true
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    fn trigger_droplet_pulse(
        &mut self,
        kind: sidebar_edge::DropletPulseKind,
        delay_ms: u64,
        cx: &mut Context<Self>,
    ) {
        if delay_ms == 0 {
            self.droplet_pulse = Some((kind, std::time::Instant::now()));
            self.start_liquid_anim_loop(cx);
            return;
        }
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay_ms))
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.droplet_pulse = Some((kind, std::time::Instant::now()));
                this.start_liquid_anim_loop(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn spawn_liquid_bridge(
        &mut self,
        mode: crate::app::LiquidBridgeKind,
        bubble_center_y: f32,
        cx: &mut Context<Self>,
    ) {
        if self.active_bridges.len() >= 8 {
            self.active_bridges.remove(0);
        }
        self.active_bridges
            .push(sidebar_edge::LiquidBridgeState::new(mode, bubble_center_y));
        self.start_liquid_anim_loop(cx);
    }

    /// Khởi chạy vòng vật lý lò xo slime 120Hz (bám Y mềm + rung thạch khi thả tay, tự ngủ về 0% CPU khi dừng).
    fn start_slime_spring(&mut self, cx: &mut Context<Self>) {
        if self.slime_spring_running {
            return;
        }
        self.slime_spring_running = true;
        cx.spawn(async move |weak, cx| {
            let mut last = std::time::Instant::now();
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(8))
                    .await;
                let now = std::time::Instant::now();
                let dt = now.duration_since(last).as_secs_f32().clamp(0.004, 0.032);
                last = now;
                let keep_going = weak
                    .update(cx, |this, cx| {
                        let settled = sidebar_edge::step_slime_spring(
                            dt,
                            this.droplet_dragging,
                            this.last_stage_h,
                            this.droplet_target_y_ratio,
                            &mut this.droplet_y_ratio,
                            &mut this.droplet_vel_y,
                            &mut this.droplet_slime_skew,
                            &mut this.droplet_slime_skew_vel,
                        );
                        cx.notify();
                        if settled {
                            this.slime_spring_running = false;
                            false
                        } else {
                            true
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Trượt mượt thanh Rail + Sidebar cố định (`0.0 <-> 1.0`, 260ms 120Hz `ease_drawer`),
    /// hỗ trợ đảo chiều ngay giữa chừng khi người dùng bấm nhanh hoặc nhấn `Ctrl+B`.
    fn start_dock_slide(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        let target = if collapsed { 0.0f32 } else { 1.0f32 };
        self.dock_slide_target = target;
        let from = self.dock_slide_progress;
        if (from - target).abs() < 0.002 {
            self.dock_slide_progress = target;
            return;
        }
        self.dock_slide_seq = self.dock_slide_seq.wrapping_add(1);
        let seq = self.dock_slide_seq;
        let total_secs = 0.26f32 * (from - target).abs().clamp(0.35, 1.0);
        cx.spawn(async move |weak, cx| {
            let start = std::time::Instant::now();
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(8))
                    .await;
                let t = (start.elapsed().as_secs_f32() / total_secs).clamp(0.0, 1.0);
                let eased = sidebar_edge::ease_drawer(t);
                let val = from + (target - from) * eased;
                let keep_going = weak
                    .update(cx, |this, cx| {
                        if this.dock_slide_seq != seq {
                            return false;
                        }
                        this.dock_slide_progress = if t >= 1.0 { target } else { val };
                        cx.notify();
                        t < 1.0
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Mở (hoặc hủy đang đóng) popup xem nhanh tin chưa đọc bên cạnh giọt nước.
    fn open_unread_peek(&mut self, cx: &mut Context<Self>) {
        let already_open = self.store.read(cx).unread_peek_open;
        if !already_open || self.unread_peek_closing {
            self.unread_peek_closing = false;
            self.unread_peek_anim_gen = self.unread_peek_anim_gen.wrapping_add(1);
            self.store.update(cx, |s, cx| {
                s.unread_peek_open = true;
                cx.notify();
            });
            cx.notify();
        }
    }

    /// Đóng mượt popup xem nhanh tin chưa đọc (fade + trượt nhẹ 170ms rồi mới gỡ khỏi cây).
    fn begin_close_unread_peek(&mut self, cx: &mut Context<Self>) {
        if !self.store.read(cx).unread_peek_open || self.unread_peek_closing {
            return;
        }
        self.unread_peek_closing = true;
        self.unread_peek_anim_gen = self.unread_peek_anim_gen.wrapping_add(1);
        let gen = self.unread_peek_anim_gen;
        cx.notify();
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(175))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.unread_peek_closing && this.unread_peek_anim_gen == gen {
                    this.unread_peek_closing = false;
                    this.store.update(cx, |s, cx| {
                        if s.unread_peek_open {
                            s.unread_peek_open = false;
                            cx.notify();
                        }
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Trượt mượt ngăn kéo Rail + Sidebar nổi (`0.0 <-> 1.0`, 240ms 120Hz `ease_drawer`)
    /// giúp cả mở và đóng (màn hẹp lẫn Hover mép) đều trượt liền mạch và giọt nước bám khít theo mép.
    fn start_floating_slide(&mut self, open: bool, cx: &mut Context<Self>) {
        let target = if open { 1.0f32 } else { 0.0f32 };
        self.floating_slide_target = target;
        let from = self.floating_slide_progress;
        if (from - target).abs() < 0.002 {
            self.floating_slide_progress = target;
            return;
        }
        self.floating_slide_seq = self.floating_slide_seq.wrapping_add(1);
        let seq = self.floating_slide_seq;
        let total_secs = (if open { 0.24f32 } else { 0.21f32 }) * (from - target).abs().clamp(0.35, 1.0);
        cx.spawn(async move |weak, cx| {
            let start = std::time::Instant::now();
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(8))
                    .await;
                let t = (start.elapsed().as_secs_f32() / total_secs).clamp(0.0, 1.0);
                let eased = sidebar_edge::ease_drawer(t);
                let val = from + (target - from) * eased;
                let keep_going = weak
                    .update(cx, |this, cx| {
                        if this.floating_slide_seq != seq {
                            return false;
                        }
                        this.floating_slide_progress = if t >= 1.0 { target } else { val };
                        cx.notify();
                        t < 1.0
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Mobile (< 900px): quay về danh sách hội thoại (kích hoạt khi bấm giọt nước Back).
    fn mobile_back_to_list(&mut self, cx: &mut Context<Self>) {
        self.unread_peek_closing = false;
        self.store.update(cx, |s, cx| {
            s.active = None;
            s.show_info = false;
            s.chat_menu = false;
            s.unread_peek_open = false;
            cx.notify();
        });
    }

    /// Mở ngăn kéo Rail + Sidebar nổi khi đang thu gọn (desktop đã thu gọn).
    fn open_floating_drawer(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).mobile_layout {
            self.mobile_back_to_list(cx);
            return;
        }
        let (effective_collapsed, already_open) = {
            let s = self.store.read(cx);
            (
                s.compact_layout || s.desktop_sidebar_collapsed,
                s.collapsed_drawer_open,
            )
        };
        if !effective_collapsed {
            return;
        }
        if !already_open {
            self.unread_peek_closing = false;
            self.store.update(cx, |s, cx| {
                s.collapsed_drawer_open = true;
                s.unread_peek_open = false;
                if s.compact_layout {
                    s.show_info = false;
                }
                s.sidebar_drawer_gen = s.sidebar_drawer_gen.wrapping_add(1);
                cx.notify();
            });
            self.start_floating_slide(true, cx);
            cx.notify();
        }
    }

    /// Đóng mượt ngăn kéo Rail + Sidebar nổi (trượt ngược 120Hz về mép trái `x = 0`).
    fn begin_close_floating_drawer(&mut self, cx: &mut Context<Self>) {
        let was_open = self.store.read(cx).collapsed_drawer_open;
        if !was_open {
            return;
        }
        self.raw_nav_hovered = false;
        self.nav_hovered = false;
        self.droplet_hovered = false;
        self.store.update(cx, |s, cx| {
            s.collapsed_drawer_open = false;
            s.side_filter_open = false;
            cx.notify();
        });
        self.start_floating_slide(false, cx);
        cx.notify();
    }

    /// Kiểm tra xem sidebar đang mở popover/menu nổi nào cần giữ ngăn kéo hover không tự đóng.
    /// Bao gồm cả search đang bật (bug UX: drawer hover tự đóng khi pointer rời bounds
    /// trong lúc gõ/đọc kết quả → input bị tháo khỏi cây, mất focus).
    fn has_sidebar_blocking_popover(&self, cx: &App) -> bool {
        let s = self.store.read(cx);
        s.side_filter_open
            || s.search_open
            || s.thread_menu.is_some()
            || s.side_ctx.is_some()
            || self.sidebar.read(cx).has_open_popover()
    }

    /// Huỷ trạng thái kéo giọt nước an toàn (khi mất focus cửa sổ, nhấn Escape hoặc đăng xuất).
    fn cancel_droplet_drag(&mut self, cx: &mut Context<Self>) {
        if !self.droplet_dragging {
            return;
        }
        let moved = self.droplet_drag_moved;
        self.droplet_dragging = false;
        self.droplet_drag_moved = false;
        self.droplet_hovered = false;
        self.hover_edge_seq = self.hover_edge_seq.wrapping_add(1);
        if moved {
            let ratio = self.droplet_target_y_ratio.clamp(0.12, 0.88);
            let updated = system::SystemManager::update_shell_settings(
                serde_json::json!({ "sidebar_droplet_y_ratio": ratio }),
            );
            self.store.update(cx, |s, _| {
                s.shell_settings = updated;
            });
        }
        self.start_slime_spring(cx);
        cx.notify();
    }

    /// Xử lý hoàn tất kéo giọt nước lên/xuống hoặc bấm đóng/mở (idempotent, chạy từ cả `droplet` lẫn lớp capture toàn cửa sổ).
    fn finish_droplet_drag_or_click(&mut self, cx: &mut Context<Self>) {
        if !self.droplet_dragging {
            return;
        }
        self.droplet_dragging = false;
        // Hủy mọi timer rời hover phát sinh do lớp drag-capture phủ tạm trong lúc kéo
        self.hover_edge_seq = self.hover_edge_seq.wrapping_add(1);
        if self.droplet_drag_moved {
            self.droplet_hovered = false;
            let ratio = self.droplet_target_y_ratio.clamp(0.12, 0.88);
            let updated = system::SystemManager::update_shell_settings(
                serde_json::json!({ "sidebar_droplet_y_ratio": ratio }),
            );
            self.store.update(cx, |s, _| {
                s.shell_settings = updated;
            });
            // Giữ lò xo chạy tiếp ~300ms để tạo độ rung thạch (jelly wobble) mềm rồi tự ngủ
            self.start_slime_spring(cx);
        } else {
            self.droplet_slime_skew = 0.0;
            self.droplet_slime_skew_vel = 0.0;
            if self.store.read(cx).mobile_layout {
                self.mobile_back_to_list(cx);
                cx.notify();
                return;
            }
            let (is_narrow, was_collapsed, was_drawer) = {
                let s = self.store.read(cx);
                (
                    s.compact_layout,
                    s.desktop_sidebar_collapsed,
                    s.collapsed_drawer_open,
                )
            };
            if !is_narrow && !was_collapsed {
                self.nav_hovered = false;
                self.droplet_hovered = false;
                self.store.update(cx, |s, cx| {
                    s.set_desktop_sidebar_collapsed(true);
                    cx.notify();
                });
                let updated = system::SystemManager::update_shell_settings(
                    serde_json::json!({ "sidebar_collapsed": true }),
                );
                self.store.update(cx, |s, _| s.shell_settings = updated);
            } else if was_drawer {
                self.begin_close_floating_drawer(cx);
            } else if is_narrow {
                // Màn hẹp (< 900px): bấm giọt mở ngăn kéo nổi (Rail + Sidebar) đồng nhất với desktop thu gọn
                self.open_floating_drawer(cx);
            } else {
                self.store.update(cx, |s, cx| {
                    s.set_desktop_sidebar_collapsed(false);
                    cx.notify();
                });
                let updated = system::SystemManager::update_shell_settings(
                    serde_json::json!({ "sidebar_collapsed": false }),
                );
                self.store.update(cx, |s, _| s.shell_settings = updated);
            }
        }
        cx.notify();
    }

    fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let ctrl_or_cmd = event.keystroke.modifiers.control || event.keystroke.modifiers.platform;
        let shift = event.keystroke.modifiers.shift;

        if key == "escape" {
            if self.droplet_dragging {
                self.cancel_droplet_drag(cx);
                cx.stop_propagation();
                return;
            }
            if self.store.read(cx).settings_open
                && self.settings_modal.update(cx, |m, cx| m.handle_escape(cx))
            {
                cx.stop_propagation();
                return;
            }
            if self.sidebar.update(cx, |s, cx| s.handle_escape(cx)) {
                cx.stop_propagation();
                return;
            }
            crate::system::sound::stop_preview();
            let had_modal_or_popover = self.store.update(cx, |s, cx| {
                if s.playing_voice_url.is_some() {
                    s.playing_voice_url = None;
                    s.playing_voice_started_at = None;
                    cx.notify();
                }
                let any = s.lightbox.is_some()
                    || s.msg_menu.is_some()
                    || s.thread_menu.is_some()
                    || s.side_ctx.is_some()
                    || s.side_filter_open
                    || s.react_for.is_some()
                    || s.chat_menu
                    || s.sticker_open
                    || s.settings_open
                    || s.sync_open
                    || s.storage_modal_open
                    || s.contact_manager_open.is_some()
                    || s.label_manager_open
                    || s.profile_modal_open
                    || s.person_card.is_some()
                    || s.group_popup_open
                    || s.forward_for.is_some()
                    || s.forward_batch.is_some()
                    || s.forward_media.is_some()
                    || s.poll_modal_open
                    || s.reminder_modal_open
                    || s.todo_modal_open
                    || s.poll_detail_modal.is_some()
                    || s.hide_conv_for.is_some()
                    || s.confirm_thread_act.is_some()
                    || s.add_to_group_for.is_some()
                    || s.reminder_detail.is_some()
                    || s.sticker_preview_pack.is_some()
                    || s.msg_preview_modal.is_some()
                    || s.logout_confirm
                    || s.react_detail.is_some()
                    || s.msg_detail.is_some()
                    || s.create_group_open
                    || s.invite_group_open
                    || s.group_call_pick_open
                    || s.group_call_invite_open
                    || s.send_card_open;
                if any {
                    s.close_overlay_modals();
                    cx.notify();
                    return true;
                }
                if s.select_mode {
                    s.select_mode = false;
                    s.selected_msgs.clear();
                    cx.notify();
                    return true;
                }
                if s.chat_search_open {
                    s.chat_search_open = false;
                    s.chat_search_q.clear();
                    s.chat_search_hits.clear();
                    cx.notify();
                    return true;
                }
                if s.search_open {
                    s.search_open = false;
                    s.search.clear();
                    s.pin_check_query.clear();
                    s.pin_matched_tids.clear();
                    s.pin_check_gen = s.pin_check_gen.wrapping_add(1);
                    s.search_msg_filter = None;
                    s.global_msg_search_hits.clear();
                    cx.notify();
                    return true;
                }
                if s.show_info {
                    s.show_info = false;
                    cx.notify();
                    return true;
                }
                if s.compact_sidebar_open {
                    s.compact_sidebar_open = false;
                    cx.notify();
                    return true;
                }
                false
            });
            if !had_modal_or_popover {
                if self.mobile_dock.update(cx, |d, cx| d.close_avatar_menu(cx)) {
                    cx.stop_propagation();
                    return;
                }
                let (drawer_open, peek_open) = {
                    let s = self.store.read(cx);
                    (s.collapsed_drawer_open, s.unread_peek_open)
                };
                if drawer_open {
                    self.begin_close_floating_drawer(cx);
                    cx.stop_propagation();
                    return;
                }
                if peek_open {
                    self.begin_close_unread_peek(cx);
                    cx.stop_propagation();
                    return;
                }
            }
            if had_modal_or_popover {
                cx.stop_propagation();
            }
            return;
        }

        if ctrl_or_cmd && !shift && key.eq_ignore_ascii_case("q") {
            self.store.update(cx, |_, cx| {
                cx.emit(AppEvent::QuitApp);
            });
            cx.stop_propagation();
            return;
        }

        if ctrl_or_cmd && !shift && key.eq_ignore_ascii_case("b") {
            let (logged_in, is_mobile, rail_tab, has_active, compact, drawer_open) = {
                let s = self.store.read(cx);
                (
                    s.logged_in,
                    s.mobile_layout,
                    s.rail_tab,
                    s.active.is_some(),
                    s.compact_layout,
                    s.collapsed_drawer_open,
                )
            };
            if logged_in {
                if is_mobile {
                    if rail_tab == 0 && has_active {
                        self.mobile_back_to_list(cx);
                    }
                } else if compact {
                    if drawer_open {
                        self.begin_close_floating_drawer(cx);
                    } else {
                        self.open_floating_drawer(cx);
                    }
                } else {
                    let next_collapsed = self.store.update(cx, |s, cx| {
                        let next = !s.desktop_sidebar_collapsed;
                        s.set_desktop_sidebar_collapsed(next);
                        cx.notify();
                        next
                    });
                    let updated = system::SystemManager::update_shell_settings(
                        serde_json::json!({ "sidebar_collapsed": next_collapsed }),
                    );
                    self.store.update(cx, |s, _| {
                        s.shell_settings = updated;
                    });
                }
                cx.stop_propagation();
            }
            return;
        }

        if ctrl_or_cmd && key.eq_ignore_ascii_case("f") {
            let (logged_in, has_active, rail_tab, need_drawer) = {
                let s = self.store.read(cx);
                (
                    s.logged_in,
                    s.active.is_some(),
                    s.rail_tab,
                    s.compact_layout || s.desktop_sidebar_collapsed,
                )
            };
            if logged_in {
                if has_active && rail_tab == 0 {
                    self.store.update(cx, |s, cx| {
                        s.chat_search_open = !s.chat_search_open;
                        if !s.chat_search_open {
                            s.chat_search_q.clear();
                            s.chat_search_hits.clear();
                        }
                        cx.notify();
                    });
                } else {
                    self.store.update(cx, |s, cx| {
                        s.rail_tab = 0;
                        s.search_open = true;
                        if need_drawer {
                            s.show_info = false;
                        }
                        cx.notify();
                    });
                    if need_drawer {
                        self.open_floating_drawer(cx);
                    }
                }
                cx.stop_propagation();
            }
            return;
        }

        if ctrl_or_cmd && key.eq_ignore_ascii_case("k") {
            let (logged_in, need_drawer) = {
                let s = self.store.read(cx);
                (
                    s.logged_in,
                    s.compact_layout || s.desktop_sidebar_collapsed,
                )
            };
            if logged_in {
                self.store.update(cx, |s, cx| {
                    s.rail_tab = 0;
                    s.search_open = true;
                    if need_drawer {
                        s.show_info = false;
                    }
                    cx.notify();
                });
                if need_drawer {
                    self.open_floating_drawer(cx);
                }
                cx.stop_propagation();
            }
            return;
        }

        if (ctrl_or_cmd && key == ",") || (ctrl_or_cmd && shift && key.eq_ignore_ascii_case("p")) {
            if self.store.read(cx).logged_in {
                self.store.update(cx, |s, cx| {
                    s.settings_open = !s.settings_open;
                    if s.settings_open {
                        s.sticker_open = false;
                    }
                    cx.notify();
                });
                cx.stop_propagation();
            }
            let _ = window;
        }
    }
}

impl Focusable for RootShell {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Thanh chuyển mục Danh bạ (Bạn bè / Nhóm / Lời mời / Tìm SĐT) cho chế độ một khung mobile.
fn render_mobile_contacts_tabs(
    store: &Entity<AppStore>,
    pal: theme::Palette,
    lang: crate::i18n::Lang,
    cx: &mut App,
) -> gpui::AnyElement {
    let (tab, incoming_n) = {
        let s = store.read(cx);
        let inc = s.incoming_reqs.iter().filter(|r| r.incoming).count();
        (s.contacts_tab, inc)
    };
    let req_label = if incoming_n > 0 {
        format!("{} ({incoming_n})", crate::i18n::t(lang, "Lời mời", "Requests"))
    } else {
        crate::i18n::t(lang, "Lời mời", "Requests").to_string()
    };
    let items: [(usize, String); 4] = [
        (0, crate::i18n::t(lang, "Bạn bè", "Friends").to_string()),
        (1, crate::i18n::t(lang, "Nhóm", "Groups").to_string()),
        (2, req_label),
        (3, crate::i18n::t(lang, "Tìm SĐT", "Phone").to_string()),
    ];
    let mut row = div()
        .id("mobile-contacts-tabs")
        .w_full()
        .flex_shrink_0()
        .px(px(12.0))
        .py(px(8.0))
        .gap(px(6.0))
        .flex()
        .flex_row()
        .items_center()
        .bg(pal.bg2)
        .border_b_1()
        .border_color(pal.line_soft);
    for (idx, label) in items {
        let st = store.clone();
        let active = tab == idx;
        row = row.child(
            div()
                .id(("mobile-contacts-tab", idx))
                .flex_1()
                .py(px(6.0))
                .px(px(6.0))
                .rounded_full()
                .border_1()
                .border_color(if active {
                    pal.accent_border
                } else {
                    gpui::transparent_black()
                })
                .bg(if active {
                    pal.accent_soft
                } else {
                    gpui::transparent_black()
                })
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .font_weight(if active {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::MEDIUM
                })
                .text_color(if active { pal.accent_fg } else { pal.text2 })
                .cursor_pointer()
                .hover(move |s| s.bg(if active { pal.accent_soft } else { pal.surface2 }))
                .on_click(move |_, _, cx| {
                    st.update(cx, |s, cx| {
                        s.contacts_tab = idx;
                        cx.notify();
                    });
                    if idx == 0 {
                        crate::app::social_actions::load_contacts_now(st.clone(), cx);
                    } else if idx == 2 {
                        crate::app::social_actions::load_friend_requests_now(st.clone(), cx);
                    }
                })
                .child(label),
        );
    }
    row.into_any_element()
}

/// Thanh tiêu đề + vùng kéo đổi kích thước dự phòng (Client-Side Decorations)
/// chỉ hiển thị khi compositor Wayland (ví dụ GNOME/Mutter trên Ubuntu 26) từ chối
/// Server-Side Decorations (`Decorations::Client`). Không bao giờ hiện trên Windows/macOS/KDE/X11.
fn render_csd_titlebar(title: &str, pal: theme::Palette, window: &Window) -> gpui::AnyElement {
    let is_max = window.is_maximized();
    let logo_el = if let Some(logo) = crate::app::media_cache::zalux_logo() {
        gpui::img(gpui::ImageSource::Render(logo))
            .size(px(16.0))
            .rounded(px(4.0))
            .object_fit(gpui::ObjectFit::Cover)
            .into_any_element()
    } else {
        div()
            .size(px(14.0))
            .rounded(px(4.0))
            .bg(pal.accent)
            .into_any_element()
    };

    let ctrl_btn = |id: &'static str,
                    glyph: &'static str,
                    danger: bool,
                    on_click: Box<dyn Fn(&mut Window, &mut App) + 'static>| {
        div()
            .id(id)
            .w(px(36.0))
            .h(px(28.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(13.0))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(pal.text2)
            .cursor_pointer()
            .hover(move |s| {
                if danger {
                    s.bg(pal.danger).text_color(theme::hex(0xffffff))
                } else {
                    s.bg(pal.surface3).text_color(pal.text)
                }
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                on_click(window, cx);
            })
            .child(glyph)
    };

    div()
        .id("zalux-csd-titlebar")
        .w_full()
        .h(px(34.0))
        .flex_shrink_0()
        .px(px(10.0))
        .bg(pal.bg2)
        .border_b_1()
        .border_color(pal.border)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .on_mouse_down(MouseButton::Left, |ev, window, _| {
            if ev.click_count == 2 {
                window.zoom_window();
            } else {
                window.start_window_move();
            }
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .min_w_0()
                .child(logo_el)
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(pal.text)
                        .truncate()
                        .child(title.to_string()),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .flex_shrink_0()
                .child(ctrl_btn(
                    "csd-win-min",
                    "−",
                    false,
                    Box::new(|window, _| window.minimize_window()),
                ))
                .child(ctrl_btn(
                    "csd-win-max",
                    if is_max { "❐" } else { "□" },
                    false,
                    Box::new(|window, _| window.zoom_window()),
                ))
                .child(ctrl_btn(
                    "csd-win-close",
                    "×",
                    true,
                    Box::new(|window, _| window.remove_window()),
                )),
        )
        .into_any_element()
}

fn append_csd_resize_handles(mut root: gpui::Stateful<gpui::Div>) -> gpui::Stateful<gpui::Div> {
    use gpui::{CursorStyle, ResizeEdge};
    let edge = px(5.0);
    let corner = px(10.0);
    root = root
        .child(
            div()
                .id("csd-resize-t")
                .absolute()
                .top_0()
                .left(corner)
                .right(corner)
                .h(edge)
                .cursor(CursorStyle::ResizeUpDown)
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_resize(ResizeEdge::Top);
                }),
        )
        .child(
            div()
                .id("csd-resize-b")
                .absolute()
                .bottom_0()
                .left(corner)
                .right(corner)
                .h(edge)
                .cursor(CursorStyle::ResizeUpDown)
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_resize(ResizeEdge::Bottom);
                }),
        )
        .child(
            div()
                .id("csd-resize-l")
                .absolute()
                .left_0()
                .top(corner)
                .bottom(corner)
                .w(edge)
                .cursor(CursorStyle::ResizeLeftRight)
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_resize(ResizeEdge::Left);
                }),
        )
        .child(
            div()
                .id("csd-resize-r")
                .absolute()
                .right_0()
                .top(corner)
                .bottom(corner)
                .w(edge)
                .cursor(CursorStyle::ResizeLeftRight)
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_resize(ResizeEdge::Right);
                }),
        )
        .child(
            div()
                .id("csd-resize-tl")
                .absolute()
                .top_0()
                .left_0()
                .size(corner)
                .cursor(CursorStyle::ResizeUpLeftDownRight)
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_resize(ResizeEdge::TopLeft);
                }),
        )
        .child(
            div()
                .id("csd-resize-tr")
                .absolute()
                .top_0()
                .right_0()
                .size(corner)
                .cursor(CursorStyle::ResizeUpRightDownLeft)
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_resize(ResizeEdge::TopRight);
                }),
        )
        .child(
            div()
                .id("csd-resize-bl")
                .absolute()
                .bottom_0()
                .left_0()
                .size(corner)
                .cursor(CursorStyle::ResizeUpRightDownLeft)
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_resize(ResizeEdge::BottomLeft);
                }),
        )
        .child(
            div()
                .id("csd-resize-br")
                .absolute()
                .bottom_0()
                .right_0()
                .size(corner)
                .cursor(CursorStyle::ResizeUpLeftDownRight)
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    cx.stop_propagation();
                    window.start_window_resize(ResizeEdge::BottomRight);
                }),
        );
    root
}

impl Render for RootShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        zoom::sync_rem_size(window, cx);
        // Giải phóng ngay GPU Texture Atlas của các ảnh đã bị đuổi khỏi LRU hoặc sau khi đóng Lightbox.
        let _ = crate::app::media_cache::flush_dropped_images_in_window(window, cx);

        // Đồng bộ viewport + tiêu đề unread + theme gpui-component.
        let vp = window.viewport_size();
        let vw = logical(vp.width) as f64;
        let vh = logical(vp.height) as f64;
        let first_layout_frame = self.last_viewport.0 < 1.0;
        if (vw - self.last_viewport.0).abs() > 1.0 || (vh - self.last_viewport.1).abs() > 1.0 {
            self.last_viewport = (vw, vh);
            self.store.update(cx, |s, _| {
                s.viewport = (vw, vh);
            });
        }

        let is_compact = vw > 100.0 && vw < COMPACT_SIDEBAR_BP;
        let is_mobile = vw > 100.0 && vw < MOBILE_BP;
        let info_overlay = vw > 100.0 && vw < OVERLAY_INFO_BP;
        if first_layout_frame && is_compact {
            self.dock_slide_progress = 0.0;
            self.dock_slide_target = 0.0;
        }
        if is_compact != self.last_compact_layout || self.store.read(cx).mobile_layout != is_mobile
        {
            self.last_compact_layout = is_compact;
            self.store.update(cx, |s, _| {
                s.compact_layout = is_compact;
                s.mobile_layout = is_mobile;
                s.compact_sidebar_open = false;
                if is_mobile || (!is_compact && !s.desktop_sidebar_collapsed) {
                    s.collapsed_drawer_open = false;
                }
            });
            if !is_mobile {
                self.mobile_dock.update(cx, |d, cx| {
                    d.close_avatar_menu(cx);
                });
            }
        }

        let (logged_in, me_name, theme_name, primary_color, rail_tab, has_active, show_info,
            compact_sidebar_open, desktop_sidebar_collapsed, collapsed_drawer_open,
            unread_peek_open, info_drawer_gen, droplet_eject_gen, droplet_absorb_gen,
            pending_liquid_cues, total_visible_unread, peek_bubbles, sidebar_reveal_mode, drop_w, drop_h, drop_full,
            drop_color_mode, cfg_drop_y_ratio, bubble_ttl_ms, bubble_timer_bar, sticker_open, toast, toast_error,
            person_card, group_popup_open, create_group_open, invite_group_open,
            group_call_pick_open, group_call_invite_open, profile_modal_open,
            settings_open, sync_open, storage_modal_open, contact_manager_open, lightbox_open,
            send_card_open, lang) = {
            let s = self.store.read(cx);
            (
                s.logged_in,
                s.me.name.trim().to_string(),
                s.shell_settings.theme.clone(),
                s.shell_settings.primary_color.clone(),
                s.rail_tab,
                s.active.is_some(),
                s.show_info,
                s.compact_sidebar_open,
                s.desktop_sidebar_collapsed,
                s.collapsed_drawer_open,
                s.unread_peek_open,
                s.info_drawer_gen,
                s.droplet_eject_gen,
                s.droplet_absorb_gen,
                s.pending_liquid_cues.clone(),
                s.total_visible_unread(),
                s.collapsed_peek_bubbles.clone(),
                s.shell_settings.sidebar_reveal_mode.clone(),
                s.shell_settings.sidebar_droplet_width,
                s.shell_settings.sidebar_droplet_height,
                s.shell_settings.sidebar_droplet_fullness,
                s.shell_settings.sidebar_droplet_color.clone(),
                s.shell_settings.sidebar_droplet_y_ratio,
                s.shell_settings.sidebar_bubble_ttl_ms,
                s.shell_settings.sidebar_bubble_timer_bar,
                s.sticker_open,
                s.toast.clone(),
                s.toast_error,
                s.person_card.clone(),
                s.group_popup_open,
                s.create_group_open,
                s.invite_group_open,
                s.group_call_pick_open,
                s.group_call_invite_open,
                s.profile_modal_open,
                s.settings_open,
                s.sync_open,
                s.storage_modal_open,
                s.contact_manager_open.is_some(),
                s.lightbox.is_some(),
                s.send_card_open,
                s.lang(),
            )
        };

        let clamped_cfg_drop_y = cfg_drop_y_ratio.clamp(0.12, 0.88);
        if !self.droplet_dragging
            && !self.slime_spring_running
            && (self.droplet_y_ratio - clamped_cfg_drop_y).abs() > 0.001
        {
            self.droplet_y_ratio = clamped_cfg_drop_y;
            self.droplet_target_y_ratio = clamped_cfg_drop_y;
        }

        if self.droplet_dragging && (!logged_in || !window.is_window_active()) {
            self.droplet_dragging = false;
            self.droplet_drag_moved = false;
            self.droplet_hovered = false;
        }

        let unread_peek_open = if unread_peek_open && total_visible_unread == 0 {
            self.peek_popover_hovered = false;
            self.unread_peek_closing = false;
            self.store.update(cx, |s, _| {
                s.unread_peek_open = false;
            });
            false
        } else {
            unread_peek_open
        };

        if theme_name != self.last_theme || primary_color != self.last_primary {
            self.last_theme = theme_name.clone();
            self.last_primary = primary_color.clone();
            theme::set_primary_color(&primary_color);
            theme::sync_gpui_component_theme(&theme_name, Some(window), cx);
        }

        if self.store.read(cx).app_lock.mode != crate::app::app_lock::Mode::Ready {
            if self.last_window_title != "Zalux" {
                self.last_window_title = "Zalux".to_string();
                window.set_window_title("Zalux");
            }
            return app_lock::render(&self.store, &self.focus_handle, window, cx);
        }

        let title = if logged_in && !me_name.is_empty() {
            format!("Zalux - {me_name}")
        } else {
            "Zalux".to_string()
        };
        if title != self.last_window_title {
            self.last_window_title = title.clone();
            window.set_window_title(&title);
        }

        let pal = theme::palette(&theme_name);
        let emoji_fallbacks = theme::emoji_font_fallbacks();
        let needs_csd = matches!(window.window_decorations(), gpui::Decorations::Client { .. });

        if !logged_in {
            let mut login_root = div()
                .id("zalux-root-login")
                .track_focus(&self.focus_handle)
                .on_key_down(cx.listener(Self::on_key_down))
                .relative()
                .flex()
                .flex_col()
                .size_full()
                .font_family(theme::current_ui_font_family())
                .bg(pal.bg)
                .text_color(pal.text)
                .when(needs_csd, |d| d.child(render_csd_titlebar(&title, pal, window)))
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(login::render_login(&self.store, window, cx)),
                )
                .when(!toast.is_empty(), |d| {
                    d.child(common::toast_banner(&toast, toast_error, pal))
                });
            if needs_csd && !window.is_maximized() {
                login_root = append_csd_resize_handles(login_root);
            }
            login_root = app_lock::track(login_root, &self.store, cx);
            login_root.text_style().font_fallbacks = Some(emoji_fallbacks);
            return login_root.into_any_element();
        }

        let with_info = show_info && rail_tab != 1 && has_active;
        let show_info_overlay = with_info && info_overlay;

        if show_info_overlay && !self.last_show_info {
            self.local_info_anim_gen = self.local_info_anim_gen.wrapping_add(1);
            if compact_sidebar_open || collapsed_drawer_open {
                self.store.update(cx, |s, _| {
                    s.compact_sidebar_open = false;
                    s.collapsed_drawer_open = false;
                });
            }
        }
        self.last_show_info = show_info_overlay;

        let info_anim_key = info_drawer_gen.wrapping_add(self.local_info_anim_gen);
        let composer_el = self.composer.clone().into_any_element();
        let picker_el = if sticker_open {
            Some(self.picker.clone().into_any_element())
        } else {
            None
        };
        let chat_el = self
            .chat
            .update(cx, |v, cx| v.render_pane(composer_el, picker_el, window, cx));

        let call_bar = call::render_call_bar(&self.store, window, cx);

        let has_call_bar = call_bar.is_some();
        let stage_h_f32 = (vh as f32 - if needs_csd { 34.0 } else { 0.0 } - if has_call_bar { 44.0 } else { 0.0 }).max(320.0);
        self.last_stage_h = stage_h_f32;
        let effective_collapsed = is_compact || desktop_sidebar_collapsed;
        if !effective_collapsed && self.floating_slide_progress > 0.002 {
            // Bàn giao mượt tiến độ từ ngăn kéo nổi sang docked để không bao giờ gắn 2 SidebarView cùng lúc.
            self.dock_slide_progress = self.dock_slide_progress.max(self.floating_slide_progress);
            self.floating_slide_progress = 0.0;
            self.floating_slide_target = 0.0;
            self.floating_slide_seq = self.floating_slide_seq.wrapping_add(1);
        } else if effective_collapsed && collapsed_drawer_open && self.dock_slide_progress > 0.002 {
            self.floating_slide_progress = self.floating_slide_progress.max(self.dock_slide_progress);
            self.dock_slide_progress = 0.0;
            self.dock_slide_target = 0.0;
            self.dock_slide_seq = self.dock_slide_seq.wrapping_add(1);
        }
        if effective_collapsed != (self.dock_slide_target < 0.5) {
            self.start_dock_slide(effective_collapsed, cx);
        }
        let want_floating = effective_collapsed && collapsed_drawer_open;
        if want_floating != (self.floating_slide_target > 0.5) {
            self.start_floating_slide(want_floating, cx);
        }
        let mut root = div()
            .id("zalux-root-shell")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_move(cx.listener(move |this, ev: &gpui::MouseMoveEvent, _, cx| {
                if !this.droplet_dragging {
                    return;
                }
                if ev.pressed_button != Some(MouseButton::Left) {
                    this.finish_droplet_drag_or_click(cx);
                    return;
                }
                let y = logical(ev.position.y);
                let dy = y - this.droplet_drag_start_y;
                if dy.abs() >= 5.0 {
                    this.droplet_drag_moved = true;
                }
                this.droplet_target_y_ratio =
                    (this.droplet_drag_start_ratio + dy / this.last_stage_h).clamp(0.12, 0.88);
                this.start_slime_spring(cx);
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.finish_droplet_drag_or_click(cx);
            }))
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .font_family(theme::current_ui_font_family())
            .bg(pal.bg)
            .text_color(pal.text);
        root = app_lock::track(root, &self.store, cx);
        root.text_style().font_fallbacks = Some(emoji_fallbacks);

        if needs_csd {
            root = root.child(render_csd_titlebar(&title, pal, window));
        }

        if let Some(bar) = call_bar {
            root = root.child(bar);
        }

        // Bố cục chính thống nhất cho cả màn rộng & màn hẹp (#31):
        // - Màn rộng (>= 900px) & không thu gọn: Rail | Sidebar | Contacts / Chat [+ Info] + giọt `<` khi hover sidebar
        // - Màn rộng thu gọn HOẶC màn hẹp (< 900px): ẩn cả Rail + Sidebar; giọt nước slime bám mép trái `x = 0`
        //   (kéo dọc đàn hồi, đổi màu khi có unread, Quick Unread Peek, Stack Bubble tin mới & ngăn kéo nổi trượt mượt)
        let eff_vw = if vw > 100.0 { vw } else { self.last_viewport.0 };
        let sb_w = sidebar::compute_sidebar_width(is_compact, eff_vw);
        let nav_panel_w = 64.0 + sb_w;
        let dock_p = self.dock_slide_progress.clamp(0.0, 1.0);
        let float_p = self.floating_slide_progress.clamp(0.0, 1.0);
        let show_docked_nav = dock_p > 0.002 && !is_mobile;
        let show_floating_nav = !show_docked_nav && float_p > 0.002 && !is_mobile;
        let nav_open_p = if show_docked_nav { dock_p } else { float_p };
        let nav_sliding = (show_docked_nav && dock_p < 0.998) || (show_floating_nav && float_p < 0.998);
        let nav_visually_open = (show_docked_nav && dock_p > 0.5) || (show_floating_nav && float_p > 0.5);

        let mut body = div()
            .relative()
            .flex()
            .flex_row()
            .flex_1()
            .min_h(px(0.0))
            .min_w(px(0.0))
            .overflow_hidden();

        if show_docked_nav {
            let nav_w = nav_panel_w * dock_p;
            let shift_x = -nav_panel_w * (1.0 - dock_p);
            let nav_docked = div()
                .id("desktop-nav-docked")
                .w(px(nav_w))
                .h_full()
                .flex_shrink_0()
                .overflow_hidden()
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    this.raw_nav_hovered = *hovered;
                    if this.droplet_dragging {
                        return;
                    }
                    if *hovered {
                        this.hover_edge_seq = this.hover_edge_seq.wrapping_add(1);
                        if !this.nav_hovered {
                            this.nav_hovered = true;
                            cx.notify();
                        }
                    } else {
                        this.hover_edge_seq = this.hover_edge_seq.wrapping_add(1);
                        let seq = this.hover_edge_seq;
                        cx.spawn(async move |weak, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(160))
                                .await;
                            let _ = weak.update(cx, |this, cx| {
                                if this.hover_edge_seq == seq
                                    && !this.raw_nav_hovered
                                    && !this.droplet_hovered
                                    && !this.droplet_dragging
                                {
                                    this.nav_hovered = false;
                                    cx.notify();
                                }
                            });
                        })
                        .detach();
                    }
                }))
                .child(
                    div()
                        .w(px(nav_panel_w))
                        .h_full()
                        .ml(px(shift_x))
                        .flex()
                        .flex_row()
                        .child(rail::render_rail(&self.store, window, cx))
                        .child(self.sidebar.clone()),
                );
            body = body.child(nav_docked);
        }

        let mut main_stage = div()
            .relative()
            .flex()
            .flex_row()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .overflow_hidden();

        if rail_tab == 1 {
            main_stage = main_stage.child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .overflow_hidden()
                    .child(self.contacts.clone()),
            );
        } else {
            main_stage = main_stage.child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .overflow_hidden()
                    .child(chat_el),
            );
            if with_info && !info_overlay {
                main_stage = main_stage.child(info::render_info_panel(&self.info));
            }
        }

        let scrim_col = theme::hexa(0x000000, if pal.is_dark { 0.44 } else { 0.22 });

        // Bảng Thông tin hội thoại nổi overlay phủ mép phải màn chat khi khung hẹp (< 1160px).
        if show_info_overlay {
            let st_dismiss = self.store.clone();
            let scrim = div()
                .id("overlay-info-scrim")
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .right_0()
                .bg(scrim_col)
                .occlude()
                .on_scroll(|_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    st_dismiss.update(cx, |s, cx| {
                        s.show_info = false;
                        cx.notify();
                    });
                })
                .with_animation(
                    ("overlay-info-scrim-in", info_anim_key),
                    Animation::new(Duration::from_millis(180)).with_easing(ease_out_quint()),
                    |el, delta| el.opacity(delta),
                );

            let drawer = div()
                .id("overlay-info-drawer")
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .h_full()
                .occlude()
                .on_scroll(|_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .shadow(vec![BoxShadow {
                    color: theme::hexa(0x000000, if pal.is_dark { 0.52 } else { 0.18 }),
                    offset: point(px(-10.0), px(0.0)),
                    blur_radius: px(28.0),
                    spread_radius: px(0.0),
                    inset: false,
                }])
                .child(info::render_info_panel(&self.info))
                .with_animation(
                    ("overlay-info-drawer-in", info_anim_key),
                    Animation::new(Duration::from_millis(210)).with_easing(ease_out_quint()),
                    |el, delta| {
                        el.opacity(0.28 + 0.72 * delta)
                            .mr(px(-(1.0 - delta) * 32.0))
                    },
                );

            main_stage = main_stage.child(scrim).child(drawer);
        }

        // Chế độ một khung mobile (< 900px): Danh sách <-> Hội thoại + viên nang điều hướng nổi.
        let mobile_chat_open = is_mobile && rail_tab == 0 && has_active;
        let mobile_show_stage = mobile_chat_open || (is_mobile && rail_tab == 1);
        if is_mobile {
            let view_code = if mobile_chat_open {
                2
            } else if rail_tab == 1 {
                3
            } else {
                1
            };
            let prev_view = self.mobile_view;
            if view_code != prev_view {
                self.mobile_view = view_code;
                self.mobile_view_gen = self.mobile_view_gen.wrapping_add(1);
                if mobile_chat_open {
                    self.mobile_dock.update(cx, |d, cx| d.reset_hidden_for_chat(cx));
                } else if prev_view == 2 {
                    // Vừa Back từ hội thoại về danh sách → cho dock trượt nổi từ dưới đáy lên.
                    self.mobile_dock
                        .update(cx, |d, cx| d.reveal_from_bottom(true, cx));
                } else {
                    self.mobile_dock
                        .update(cx, |d, cx| d.reveal_from_bottom(false, cx));
                }
            }
            let view_el: gpui::AnyElement = if mobile_show_stage {
                if rail_tab == 1 {
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(render_mobile_contacts_tabs(&self.store, pal, lang, cx))
                        .child(div().flex_1().min_h(px(0.0)).w_full().child(main_stage))
                        .into_any_element()
                } else {
                    main_stage.into_any_element()
                }
            } else {
                self.sidebar.clone().into_any_element()
            };
            let dock_scroll = self.mobile_dock.clone();
            let st_scroll = self.store.clone();
            let sb_scroll = self.sidebar.clone();
            let ct_scroll = self.contacts.clone();
            let pane_wrap = div()
                .relative()
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .overflow_hidden()
                .bg(if mobile_chat_open {
                    pal.chat_bg
                } else {
                    pal.bg2
                })
                .when(!mobile_chat_open, |d| {
                    d.on_scroll(move |ev: &gpui::ScrollEvent, _, cx| {
                        let (blocked, tab) = {
                            let s = st_scroll.read(cx);
                            (s.side_filter_open || s.has_blocking_modal(), s.rail_tab)
                        };
                        if blocked {
                            return;
                        }
                        let can_hide = if tab == 1 {
                            ct_scroll.read(cx).active_mobile_list_scrollable(cx)
                        } else {
                            sb_scroll.read(cx).active_mobile_list_scrollable(cx)
                        };
                        let dy = match ev.delta {
                            gpui::ScrollDelta::Lines(p) => p.y * 28.0,
                            gpui::ScrollDelta::Pixels(p) => logical(p.y),
                        };
                        dock_scroll
                            .update(cx, |dock, cx| dock.handle_list_scroll(dy, can_hide, cx));
                    })
                })
                .child(view_el);
            let pane_el: gpui::AnyElement = if cx.reduce_motion() || self.mobile_view_gen <= 1 {
                pane_wrap.into_any_element()
            } else {
                // Trượt mượt ở 100% độ sáng (không giảm opacity để hình nền chat không chớp sáng tối).
                let enter_from = if mobile_chat_open { 24.0 } else { -14.0 };
                div()
                    .relative()
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .overflow_hidden()
                    .bg(if mobile_chat_open {
                        pal.bg2
                    } else {
                        pal.chat_bg
                    })
                    .child(
                        pane_wrap
                            .when(mobile_chat_open, |d| {
                                d.shadow(vec![BoxShadow {
                                    color: theme::hexa(
                                        0x000000,
                                        if pal.is_dark { 0.32 } else { 0.12 },
                                    ),
                                    offset: point(px(-8.0), px(0.0)),
                                    blur_radius: px(20.0),
                                    spread_radius: px(0.0),
                                    inset: false,
                                }])
                            })
                            .with_animation(
                                ("mobile-view-slide", self.mobile_view_gen),
                                Animation::new(Duration::from_millis(180))
                                    .with_easing(ease_out_quint()),
                                move |el, t| el.left(px(enter_from * (1.0 - t))),
                            ),
                    )
                    .into_any_element()
            };
            body = body.child(pane_el);
        } else {
            body = body.child(main_stage);
        }

        // --- Lớp nổi thống nhất cho chế độ ẩn/mở Sidebar + Rail & Giọt nước Back trên mobile ---
        if !is_mobile || mobile_chat_open {
            let geom = sidebar_edge::DropletGeom::from_settings(
                drop_w,
                drop_h,
                drop_full,
                self.droplet_slime_skew,
            );
            let drop_center_y =
                sidebar_edge::droplet_center_y(self.droplet_y_ratio, geom.height, stage_h_f32);
            let drop_left = nav_panel_w * nav_open_p;
            let is_hover_mode = sidebar_reveal_mode == "hover" && !is_mobile;
            let use_primary_dye = drop_color_mode == "primary";

            // 1) Ngăn kéo Rail + Sidebar nổi trượt 120Hz liên tục (cả mở lẫn đóng ở màn hẹp & Hover mép)
            if !unread_peek_open && self.unread_peek_closing {
                self.unread_peek_closing = false;
            }
            if show_floating_nav {
                let float_shift_x = -nav_panel_w * (1.0 - float_p);
                let mut scrim = div()
                    .id("desktop-collapsed-scrim")
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .bg(scrim_col)
                    .opacity(float_p);
                if want_floating {
                    scrim = scrim
                        .occlude()
                        .on_scroll(|_, _, cx| cx.stop_propagation())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.begin_close_floating_drawer(cx);
                            }),
                        );
                }

                let drawer = div()
                    .id("desktop-floating-nav-drawer")
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(float_shift_x))
                    .w(px(nav_panel_w))
                    .h_full()
                    .flex()
                    .flex_row()
                    .occlude()
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        this.raw_nav_hovered = *hovered;
                        if this.droplet_dragging {
                            return;
                        }
                        this.nav_hovered = *hovered;
                        if *hovered {
                            this.hover_edge_seq = this.hover_edge_seq.wrapping_add(1);
                        } else {
                            this.hover_edge_seq = this.hover_edge_seq.wrapping_add(1);
                            let seq = this.hover_edge_seq;
                            cx.spawn(async move |weak, cx| {
                                cx.background_executor()
                                    .timer(Duration::from_millis(220))
                                    .await;
                                let _ = weak.update(cx, |this, cx| {
                                    let (hover_mode_now, drawer_open_now) = {
                                        let s = this.store.read(cx);
                                        (
                                            s.shell_settings.sidebar_reveal_mode == "hover",
                                            s.collapsed_drawer_open,
                                        )
                                    };
                                    if this.hover_edge_seq == seq
                                        && !this.raw_nav_hovered
                                        && !this.droplet_hovered
                                        && !this.droplet_dragging
                                    {
                                        this.nav_hovered = false;
                                        if hover_mode_now
                                            && drawer_open_now
                                            && !this.has_sidebar_blocking_popover(cx)
                                        {
                                            this.begin_close_floating_drawer(cx);
                                        } else {
                                            cx.notify();
                                        }
                                    }
                                });
                            })
                            .detach();
                        }
                        cx.notify();
                    }))
                    .shadow(vec![BoxShadow {
                        color: theme::hexa(0x000000, if pal.is_dark { 0.54 * float_p } else { 0.18 * float_p }),
                        offset: point(px(10.0), px(0.0)),
                        blur_radius: px(28.0),
                        spread_radius: px(0.0),
                        inset: false,
                    }])
                    .child(rail::render_rail(&self.store, window, cx))
                    .child(self.sidebar.clone());

                body = body.child(scrim).child(drawer);
            }

            // 2) Khi đang thu gọn hoàn toàn: dải cảm ứng mép trái (Mode Hover), cầu Metaball, Quick Unread Peek & Stack Bubble tin mới
            if effective_collapsed && !show_floating_nav {
                for cue in &pending_liquid_cues {
                    if cue.seq > self.last_liquid_cue_seq {
                        self.last_liquid_cue_seq = cue.seq;
                        let stack_h =
                            (cue.stack_len.max(1) as f32) * sidebar_edge::PEEK_SLOT_PITCH - 8.0;
                        let safe_top = sidebar_edge::clamp_safe_top(
                            drop_center_y - sidebar_edge::PEEK_SLOT_H * 0.5,
                            stack_h,
                            stage_h_f32,
                        );
                        let bubble_cy = safe_top
                            + (cue.slot_idx as f32) * sidebar_edge::PEEK_SLOT_PITCH
                            + sidebar_edge::PEEK_SLOT_H * 0.5;
                        self.spawn_liquid_bridge(cue.kind, bubble_cy, cx);
                        if cue.kind == crate::app::LiquidBridgeKind::Join {
                            self.trigger_droplet_pulse(
                                sidebar_edge::DropletPulseKind::Absorb,
                                190,
                                cx,
                            );
                        }
                    }
                }
                if droplet_eject_gen != self.last_droplet_eject_gen {
                    self.last_droplet_eject_gen = droplet_eject_gen;
                    self.trigger_droplet_pulse(sidebar_edge::DropletPulseKind::Eject, 0, cx);
                }
                if is_hover_mode {
                    let strip = div()
                        .id("desktop-left-hover-strip")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(px(14.0))
                        .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                            this.hover_edge_seq = this.hover_edge_seq.wrapping_add(1);
                            let seq = this.hover_edge_seq;
                            if *hovered && !this.droplet_dragging {
                                cx.spawn(async move |weak, cx| {
                                    cx.background_executor()
                                        .timer(Duration::from_millis(90))
                                        .await;
                                    let _ = weak.update(cx, |this, cx| {
                                        if this.hover_edge_seq == seq && !this.droplet_dragging {
                                            this.open_floating_drawer(cx);
                                        }
                                    });
                                })
                                .detach();
                            }
                        }));
                    body = body.child(strip);
                }

                let show_unread_peek =
                    unread_peek_open && total_visible_unread > 0 && !self.droplet_dragging;
                if show_unread_peek {
                    let view_peek_h = cx.entity().clone();
                    let view_peek_expand = cx.entity().clone();
                    let st_expand = self.store.clone();
                    if let Some(peek_el) = sidebar_edge::render_unread_peek_popover(
                        &self.store,
                        geom.width,
                        drop_center_y,
                        stage_h_f32,
                        self.unread_peek_closing,
                        self.unread_peek_anim_gen,
                        lang,
                        pal,
                        move |hovered, _, cx| {
                            view_peek_h.update(cx, |this, cx| {
                                this.peek_popover_hovered = *hovered;
                                this.hover_edge_seq = this.hover_edge_seq.wrapping_add(1);
                                let seq = this.hover_edge_seq;
                                if *hovered {
                                    if this.unread_peek_closing {
                                        this.open_unread_peek(cx);
                                    }
                                } else {
                                    cx.spawn(async move |weak, cx| {
                                        cx.background_executor()
                                            .timer(Duration::from_millis(160))
                                            .await;
                                        let _ = weak.update(cx, |this, cx| {
                                            if this.hover_edge_seq == seq
                                                && !this.peek_popover_hovered
                                                && !this.droplet_hovered
                                            {
                                                this.begin_close_unread_peek(cx);
                                            }
                                        });
                                    })
                                    .detach();
                                }
                            });
                        },
                        move |_, cx| {
                            if is_compact {
                                view_peek_expand.update(cx, |this, cx| {
                                    this.open_floating_drawer(cx);
                                });
                            } else {
                                st_expand.update(cx, |s, cx| {
                                    s.set_desktop_sidebar_collapsed(false);
                                    cx.notify();
                                });
                                let updated = system::SystemManager::update_shell_settings(
                                    serde_json::json!({ "sidebar_collapsed": false }),
                                );
                                st_expand.update(cx, |s, _| s.shell_settings = updated);
                            }
                        },
                        cx,
                    ) {
                        body = body.child(peek_el);
                    }
                } else if !peek_bubbles.is_empty() || !self.active_bridges.is_empty() {
                    let bridge_base_rgb = if use_primary_dye {
                        pal.accent_rgb
                    } else {
                        0xe11d48
                    };
                    if let Some(br_el) = sidebar_edge::render_liquid_bridges(
                        &self.active_bridges,
                        geom.width,
                        geom.height,
                        drop_center_y,
                        stage_h_f32,
                        bridge_base_rgb,
                        pal.accent_rgb,
                    ) {
                        body = body.child(br_el);
                    }
                    if let Some(stack_el) = sidebar_edge::render_peek_bubble_stack(
                        &self.store,
                        &peek_bubbles,
                        geom.width,
                        drop_center_y,
                        stage_h_f32,
                        bubble_ttl_ms,
                        bubble_timer_bar,
                        pal,
                        cx,
                    ) {
                        body = body.child(stack_el);
                    }
                }
            } else {
                if let Some(last_cue) = pending_liquid_cues.last() {
                    self.last_liquid_cue_seq = self.last_liquid_cue_seq.max(last_cue.seq);
                }
                self.last_droplet_eject_gen = droplet_eject_gen;
                if !self.active_bridges.is_empty() {
                    self.active_bridges.clear();
                }
            }

            // 3) Tay nắm giọt nước đàn hồi (bám liền mép phải sidebar khi mở/trượt, cho phép giữ kéo lên xuống ở mọi trạng thái)
            let sprouted = !nav_visually_open
                || nav_sliding
                || want_floating
                || self.nav_hovered
                || self.droplet_hovered
                || self.droplet_dragging;
            if sprouted && !self.was_droplet_sprouted {
                self.droplet_anim_mode = 0;
                self.droplet_anim_gen = self.droplet_anim_gen.wrapping_add(1);
            } else if !sprouted && self.was_droplet_sprouted {
                self.droplet_anim_mode = 3;
                self.droplet_anim_gen = self.droplet_anim_gen.wrapping_add(1);
            }
            if droplet_absorb_gen != self.last_droplet_absorb_gen {
                self.last_droplet_absorb_gen = droplet_absorb_gen;
                if sprouted
                    && !nav_visually_open
                    && total_visible_unread > 0
                    && self.active_bridges.is_empty()
                {
                    self.trigger_droplet_pulse(sidebar_edge::DropletPulseKind::Absorb, 0, cx);
                }
            }
            self.was_droplet_sprouted = sprouted;

            let now_pulse = std::time::Instant::now();
            let pulse_scale = self
                .droplet_pulse
                .and_then(|(kind, t0)| {
                    sidebar_edge::droplet_pulse_scales(
                        kind,
                        now_pulse.saturating_duration_since(t0).as_secs_f32(),
                    )
                })
                .unwrap_or((1.0, 1.0));

            let view_down = cx.entity().clone();
            let view_up = cx.entity().clone();
            let view_hover = cx.entity().clone();
            let droplet_el = sidebar_edge::render_slime_droplet(
                geom,
                drop_left,
                drop_center_y,
                nav_visually_open,
                is_mobile && mobile_chat_open,
                sprouted,
                total_visible_unread,
                use_primary_dye,
                self.droplet_hovered,
                self.droplet_dragging,
                pulse_scale,
                self.droplet_anim_mode,
                self.droplet_anim_gen,
                pal,
                move |ev, _, cx| {
                    let y = logical(ev.position.y);
                    view_down.update(cx, |this, cx| {
                        this.droplet_dragging = true;
                        this.droplet_drag_start_y = y;
                        this.droplet_drag_start_ratio = this.droplet_target_y_ratio;
                        this.droplet_drag_moved = false;
                        this.unread_peek_closing = false;
                        this.store.update(cx, |s, _| {
                            s.unread_peek_open = false;
                        });
                        this.start_slime_spring(cx);
                        cx.notify();
                    });
                },
                move |_, _, cx| {
                    view_up.update(cx, |this, cx| {
                        this.finish_droplet_drag_or_click(cx);
                    });
                },
                move |hovered, _, cx| {
                    view_hover.update(cx, |this, cx| {
                        if this.droplet_dragging {
                            return;
                        }
                        let entering_hover = *hovered && !this.droplet_hovered;
                        this.droplet_hovered = *hovered;
                        if entering_hover && !this.droplet_dragging {
                            this.droplet_anim_mode = 1;
                            this.trigger_droplet_pulse(
                                sidebar_edge::DropletPulseKind::HoverBounce,
                                0,
                                cx,
                            );
                        }
                        this.hover_edge_seq = this.hover_edge_seq.wrapping_add(1);
                        let seq = this.hover_edge_seq;
                        if *hovered {
                            if effective_collapsed && !show_floating_nav && !this.droplet_dragging {
                                if is_hover_mode {
                                    cx.spawn(async move |weak, cx| {
                                        cx.background_executor()
                                            .timer(Duration::from_millis(85))
                                            .await;
                                        let _ = weak.update(cx, |this, cx| {
                                            if this.hover_edge_seq == seq && this.droplet_hovered {
                                                this.open_floating_drawer(cx);
                                            }
                                        });
                                    })
                                    .detach();
                                } else if total_visible_unread > 0 {
                                    this.open_unread_peek(cx);
                                }
                            }
                        } else {
                            cx.spawn(async move |weak, cx| {
                                cx.background_executor()
                                    .timer(Duration::from_millis(160))
                                    .await;
                                let _ = weak.update(cx, |this, cx| {
                                    if this.hover_edge_seq == seq
                                        && !this.droplet_hovered
                                        && !this.droplet_dragging
                                    {
                                        if !this.raw_nav_hovered {
                                            this.nav_hovered = false;
                                            let (hover_mode_now, drawer_open_now) = {
                                                let s = this.store.read(cx);
                                                (
                                                    s.shell_settings.sidebar_reveal_mode == "hover",
                                                    s.collapsed_drawer_open,
                                                )
                                            };
                                            if hover_mode_now
                                                && drawer_open_now
                                                && !this.has_sidebar_blocking_popover(cx)
                                            {
                                                this.begin_close_floating_drawer(cx);
                                            } else {
                                                cx.notify();
                                            }
                                        }
                                        if !this.peek_popover_hovered {
                                            this.begin_close_unread_peek(cx);
                                        }
                                    }
                                });
                            })
                            .detach();
                        }
                        cx.notify();
                    });
                },
            );
            body = body.child(droplet_el);
        }

        if is_mobile && !mobile_chat_open {
            body = body.child(self.mobile_dock.clone());
        }

        root = root.child(body);

        // --- Tab nổi cuộc gọi đang diễn ra neo mép phải khung chat (hover bung chi tiết, kéo lên/xuống) ---
        root = root.child(self.call_pill.clone());

        // Lớp bắt chuột toàn cửa sổ trong lúc đang giữ/kéo giọt nước (nằm trên cùng của `root`,
        // trên cả titlebar, scrim, drawer, sidebar, chat & call pill để kéo lên/xuống mượt ở mọi chế độ).
        if self.droplet_dragging {
            let drag_capture = div()
                .id("droplet-drag-capture")
                .absolute()
                .inset_0()
                .occlude()
                .cursor(gpui::CursorStyle::ClosedHand)
                .on_mouse_move(cx.listener(|this, ev: &gpui::MouseMoveEvent, _, cx| {
                    if !this.droplet_dragging {
                        return;
                    }
                    if ev.pressed_button != Some(MouseButton::Left) {
                        this.finish_droplet_drag_or_click(cx);
                        return;
                    }
                    cx.stop_propagation();
                    let y = logical(ev.position.y);
                    let dy = y - this.droplet_drag_start_y;
                    if dy.abs() >= 5.0 {
                        this.droplet_drag_moved = true;
                    }
                    this.droplet_target_y_ratio = (this.droplet_drag_start_ratio
                        + dy / this.last_stage_h)
                        .clamp(0.12, 0.88);
                    this.start_slime_spring(cx);
                }))
                .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.finish_droplet_drag_or_click(cx);
                }))
                .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| {
                    this.finish_droplet_drag_or_click(cx);
                }));
            root = root.child(drag_capture);
        }

        // --- Dropdown Phân loại nổi tầng RootShell (backdrop toàn cửa sổ chặn cả chuột trái/phải,
        // nằm DƯỚI mọi Context Menu và Modal toàn cục để không bao giờ đè lên Modal/Menu khác) ---
        {
            let sidebar_visible = if is_mobile {
                !mobile_chat_open && rail_tab == 0
            } else {
                nav_visually_open
            };
            let top_px = (if needs_csd { 34.0 } else { 0.0 })
                + (if has_call_bar { 42.0 } else { 0.0 })
                + 90.0;
            let left_px = if is_mobile { 10.0 } else { 64.0 + 10.0 };
            if sidebar_visible {
                if let Some(ov) = sidebar::render_side_filter_overlay(
                    &self.store,
                    left_px,
                    top_px,
                    (sb_w - 20.0).max(240.0),
                    cx,
                ) {
                    root = root.child(ov);
                }
            }
        }

        // Theo dõi chu kỳ đóng/mở Popup người / nhóm để tự reset chế độ sửa inline khi đóng bằng Esc/ngoài khung.
        let person_open_now = person_card.is_some();
        if self.prev_person_open && !person_open_now {
            info::mark_person_popup_closed();
        }
        self.prev_person_open = person_open_now;
        if self.prev_group_open && !group_popup_open {
            info::mark_group_popup_closed();
        }
        self.prev_group_open = group_popup_open;

        // --- Tầng Popover & Context Menu gốc (không bao giờ bị cắt bởi overflow) ---
        if let Some(m) = menu::render_message_menu(&self.store, window, cx) {
            root = root.child(m);
        }
        if let Some(m) = menu::render_thread_context_menu(&self.store, window, cx) {
            root = root.child(m);
        }
        if let Some(m) = menu::render_side_context_menu(&self.store, window, cx) {
            root = root.child(gpui::deferred(m).with_priority(65));
        }
        if let Some(m) = menu::render_quick_react_bar(&self.store, window, cx) {
            root = root.child(gpui::deferred(m).with_priority(65));
        }

        // --- Card hồ sơ người / nhóm (deferred 45: nổi trên Quản lý bạn bè/nhóm ở 35, dưới Lightbox ở 55) ---
        if let Some(person) = person_card.as_ref() {
            root = root.child(
                gpui::deferred(info::render_person_card(&self.store, person, window, cx))
                    .with_priority(45),
            );
        }
        if group_popup_open {
            root = root.child(
                gpui::deferred(info::render_group_card(&self.store, window, cx))
                    .with_priority(45),
            );
        }

        // --- Tầng Modal toàn cục ---
        root = root.child(modals::render_global_modals(&self.modals));
        if let Some(m) = menu::render_reaction_detail(&self.store, window, cx) {
            root = root.child(gpui::deferred(m).with_priority(65));
        }
        if let Some(m) = menu::render_message_detail(&self.store, window, cx) {
            root = root.child(m);
        }
        if create_group_open {
            root = root.child(self.create_group_modal.clone());
        }
        if invite_group_open {
            root = root.child(self.invite_members_modal.clone());
        }
        if group_call_pick_open {
            root = root.child(self.group_call_pick_modal.clone());
        }
        if group_call_invite_open {
            root = root.child(self.group_call_invite_modal.clone());
        }
        if send_card_open {
            root = root.child(self.send_card_modal.clone());
        }
        if profile_modal_open {
            root = root.child(profile::render_profile_modal(&self.profile_modal));
        }
        if settings_open {
            root = root.child(settings::render_settings_modal(&self.settings_modal));
        }
        if sync_open {
            root = root.child(settings::render_sync_modal(&self.store, window, cx));
        }
        if storage_modal_open {
            root = root.child(
                gpui::deferred(storage_modal::render_storage_modal(&self.storage_modal))
                    .with_priority(35),
            );
        }
        if contact_manager_open {
            root = root.child(
                gpui::deferred(contact_manager::render_contact_manager_modal(
                    &self.contact_manager,
                ))
                .with_priority(35),
            );
        }

        // --- Lightbox ảnh/video toàn màn hình (deferred 55: nổi trên PersonCard 45 & chat 8,
        // đồng thời vẫn cho phép popup cảm xúc & chi tiết cảm xúc chung ở tầng 65 nổi phía trên) ---
        if lightbox_open {
            root = root.child(gpui::deferred(lightbox::render_lightbox(&self.lightbox)).with_priority(55));
        }

        if let Some(dialog) = wallpaper::render(&self.store, pal, lang, cx) {
            let st = self.store.clone();
            root = root.capture_key_down(move |event, _, cx| {
                if event.keystroke.key == "escape" {
                    crate::app::wallpaper::close(&st, cx);
                }
                cx.stop_propagation();
            });
            root = root.child(gpui::deferred(dialog).with_priority(60));
        }

        // --- Toast thông báo ---
        if !toast.is_empty() {
            root = root.child(gpui::deferred(common::toast_banner(&toast, toast_error, pal)).with_priority(75));
        }

        if needs_csd && !window.is_maximized() {
            root = append_csd_resize_handles(root);
        }

        root.into_any_element()
    }
}
