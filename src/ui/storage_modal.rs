//! Modal Quản lý dữ liệu & dung lượng theo tài khoản:
//! - Biểu tượng `PieChart` đặc trưng, phân tầng màu chuẩn `/emil-design-eng` trên từng nút hành động.
//! - Progress bar phân tầng dung lượng tài khoản (Tệp & Media · Cache ảnh · Tệp cũ chưa gán · Tin nhắn DB)
//!   và dung lượng trống trên ổ đĩa (`statvfs`).
//! - Tự động ánh xạ ngược tệp đã tải về đúng hội thoại kèm danh sách tên tệp tiêu biểu + nút Mở thư mục
//!   trên từng mục để người dùng biết chắc mình đang dọn gì trước khi xoá (tuyệt đối không xoá tin nhắn).

use std::collections::HashSet;

use gpui::prelude::*;
use crate::ui::zoom::{logical, px};
use gpui::{
    AnyElement, AsyncApp, Context, ElementId, Entity, FontWeight, MouseButton, Render,
    SharedString, Subscription, Window, div,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tooltip::Tooltip;
use serde_json::json;
use zalo_app::media::AccountStorageSummary;

use crate::api;
use crate::app::{AppStore, spawn_bg};
use crate::i18n::{Lang, t};
use crate::system::window_state;
use crate::ui::common::{fmt_size, modal_backdrop, render_avatar};
use crate::ui::icons::{IconKind, icon};
use crate::ui::theme::{Palette, hex, hexa};

pub struct StorageModalView {
    store: Entity<AppStore>,
    search_input: Entity<InputState>,
    summary: Option<AccountStorageSummary>,
    loading: bool,
    scanning_deep: bool,
    scan_gen: u64,
    cleaning: bool,
    was_open: bool,
    /// `0` = Tất cả, `1` = Ảnh & Video, `2` = Tệp đính kèm.
    scope: usize,
    selected_threads: HashSet<String>,
    select_thumbs: bool,
    select_legacy: bool,
    _subs: Vec<Subscription>,
}

impl StorageModalView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let lang = store.read(cx).lang();
        let ph = t(
            lang,
            "Tìm hội thoại hoặc tên tệp…",
            "Search conversation or filename…",
        );
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder(ph));
        let sub = cx.subscribe(&search_input, |_this, _, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        Self {
            store,
            search_input,
            summary: None,
            loading: false,
            scanning_deep: false,
            scan_gen: 0,
            cleaning: false,
            was_open: false,
            scope: 0,
            selected_threads: HashSet::new(),
            select_thumbs: false,
            select_legacy: false,
            _subs: vec![sub],
        }
    }

    fn reload_summary(&mut self, cx: &mut Context<Self>) {
        if self.loading || (self.scanning_deep && self.summary.is_some()) {
            return;
        }
        self.scan_gen = self.scan_gen.wrapping_add(1);
        let gen = self.scan_gen;
        self.loading = true;
        self.scanning_deep = true;
        cx.notify();
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            // Pha 1 (< 5ms): hiển thị tức thì dung lượng ổ đĩa, DB và chỉ mục `local_files`.
            let fast = spawn_bg(async move {
                tokio::task::spawn_blocking(api::storage_summary_fast)
                    .await
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            let keep_going = this
                .update(cx, |view, cx| {
                    if view.scan_gen != gen {
                        return false;
                    }
                    view.loading = false;
                    view.summary = Some(fast);
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !keep_going {
                return;
            }
            // Pha 2 (nền): cộng thêm dung lượng cây `thumbs/`, tệp chưa đánh chỉ mục và `downloads/` cũ.
            let full = spawn_bg(async move {
                tokio::task::spawn_blocking(api::storage_summary)
                    .await
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            let _ = this.update(cx, |view, cx| {
                if view.scan_gen != gen {
                    return;
                }
                view.loading = false;
                view.scanning_deep = false;
                let valid: HashSet<String> =
                    full.threads.iter().map(|r| r.thread_id.clone()).collect();
                view.selected_threads.retain(|id| valid.contains(id));
                if full.thumbs_bytes == 0 {
                    view.select_thumbs = false;
                }
                if full.legacy_bytes == 0 {
                    view.select_legacy = false;
                }
                view.summary = Some(full);
                cx.notify();
            });
        })
        .detach();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.was_open = false;
        self.store.update(cx, |s, cx| {
            s.storage_modal_open = false;
            cx.notify();
        });
    }

    fn scope_str(&self) -> &'static str {
        match self.scope {
            1 => "images",
            2 => "files",
            _ => "all",
        }
    }

    fn thread_bytes_for_scope(&self, row: &zalo_app::media::ThreadStorageRow) -> u64 {
        match self.scope {
            1 => row.image_bytes,
            2 => row.file_bytes,
            _ => row.total_bytes,
        }
    }

    fn selected_total_bytes(&self) -> u64 {
        let Some(ref sum) = self.summary else {
            return 0;
        };
        let mut total: u64 = 0;
        for row in &sum.threads {
            if self.selected_threads.contains(&row.thread_id) {
                total = total.saturating_add(self.thread_bytes_for_scope(row));
            }
        }
        if self.select_thumbs {
            total = total.saturating_add(sum.thumbs_bytes);
        }
        if self.select_legacy {
            total = total.saturating_add(sum.legacy_bytes);
        }
        total
    }

    fn selected_item_count(&self) -> usize {
        let mut n = self.selected_threads.len();
        if self.select_thumbs {
            n += 1;
        }
        if self.select_legacy {
            n += 1;
        }
        n
    }

    fn all_selected(&self) -> bool {
        let Some(ref sum) = self.summary else {
            return false;
        };
        let visible_tids: Vec<&String> = sum
            .threads
            .iter()
            .filter(|r| self.thread_bytes_for_scope(r) > 0)
            .map(|r| &r.thread_id)
            .collect();
        let has_any = !visible_tids.is_empty() || sum.thumbs_bytes > 0 || sum.legacy_bytes > 0;
        if !has_any {
            return false;
        }
        let all_t = visible_tids
            .iter()
            .all(|tid| self.selected_threads.contains(*tid));
        let ok_th = sum.thumbs_bytes == 0 || self.select_thumbs;
        let ok_lg = sum.legacy_bytes == 0 || self.select_legacy;
        all_t && ok_th && ok_lg
    }

    fn toggle_select_all(&mut self, cx: &mut Context<Self>) {
        let Some(ref sum) = self.summary else {
            return;
        };
        if self.all_selected() {
            self.selected_threads.clear();
            self.select_thumbs = false;
            self.select_legacy = false;
        } else {
            self.selected_threads.clear();
            for row in &sum.threads {
                if self.thread_bytes_for_scope(row) > 0 {
                    self.selected_threads.insert(row.thread_id.clone());
                }
            }
            if sum.thumbs_bytes > 0 {
                self.select_thumbs = true;
            }
            if sum.legacy_bytes > 0 {
                self.select_legacy = true;
            }
        }
        cx.notify();
    }

    fn clear_selected(&mut self, cx: &mut Context<Self>) {
        if self.cleaning {
            return;
        }
        let tids: Vec<String> = self.selected_threads.iter().cloned().collect();
        let clear_thumbs = self.select_thumbs;
        let clear_legacy = self.select_legacy;
        if tids.is_empty() && !clear_thumbs && !clear_legacy {
            return;
        }
        let scope = self.scope_str().to_string();
        let store = self.store.clone();
        self.cleaning = true;
        cx.notify();

        cx.spawn(async move |this, cx: &mut AsyncApp| {
            let (removed, freed) = spawn_bg(async move {
                tokio::task::spawn_blocking(move || {
                    api::clear_account_storage(&tids, &scope, clear_thumbs, clear_legacy)
                })
                .await
                .unwrap_or((0, 0))
            })
            .await
            .unwrap_or((0, 0));

            if clear_thumbs {
                crate::app::media_cache::clear_cache();
            }

            let _ = cx.update(|cx| {
                store.update(cx, |s, cx| {
                    s.saved_files
                        .retain(|_, p| !p.trim().is_empty() && std::path::Path::new(p).exists());
                    let lang = s.lang();
                    let sz = fmt_bytes_nonempty(freed);
                    let msg = if lang.is_en() {
                        format!("Freed {sz} ({removed} files)")
                    } else {
                        format!("Đã giải phóng {sz} ({removed} tệp)")
                    };
                    s.show_toast(msg, false, cx);
                });
            });

            let _ = this.update(cx, |view, cx| {
                view.cleaning = false;
                view.selected_threads.clear();
                view.select_thumbs = false;
                view.select_legacy = false;
                view.reload_summary(cx);
            });
        })
        .detach();
    }

    fn pick_download_folder(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let lang = store.read(cx).lang();
        let title = t(
            lang,
            "Chọn thư mục tải xuống mặc định",
            "Choose default download folder",
        )
        .to_string();
        let cur_dir = window_state::effective_download_dir();
        cx.spawn(async move |_this, cx: &mut AsyncApp| {
            let picked = spawn_bg(async move {
                crate::app::pick_folder_native(&title, Some(&cur_dir)).await
            })
            .await
            .ok()
            .flatten();
            if let Some(dir) = picked {
                let _ = cx.update(|cx| {
                    let next = window_state::update_settings(&json!({ "download_dir": dir }));
                    store.update(cx, |s, cx| {
                        s.shell_settings = next;
                        let l = s.lang();
                        s.show_toast(
                            t(
                                l,
                                "Đã cập nhật thư mục tải xuống mặc định",
                                "Default download folder updated",
                            ),
                            false,
                            cx,
                        );
                    });
                });
            }
        })
        .detach();
    }
}

fn fmt_bytes_nonempty(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    let s = fmt_size(bytes as i64);
    if s.is_empty() {
        format!("{bytes} B")
    } else {
        s
    }
}

fn format_thread_breakdown(
    row: &zalo_app::media::ThreadStorageRow,
    scope: usize,
    lang: Lang,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if scope != 2 && row.image_count > 0 {
        let sz = fmt_bytes_nonempty(row.image_bytes);
        if lang.is_en() {
            parts.push(format!("{} media ({sz})", row.image_count));
        } else {
            parts.push(format!("{} ảnh/video ({sz})", row.image_count));
        }
    }
    if scope != 1 && row.file_count > 0 {
        let sz = fmt_bytes_nonempty(row.file_bytes);
        if lang.is_en() {
            parts.push(format!("{} files ({sz})", row.file_count));
        } else {
            parts.push(format!("{} tệp ({sz})", row.file_count));
        }
    }
    parts.join(" · ")
}

fn format_samples(samples: &[String], total_count: usize) -> String {
    if samples.is_empty() {
        return String::new();
    }
    let joined = samples
        .iter()
        .map(|s| {
            let mut ch: String = s.chars().take(28).collect();
            if s.chars().count() > 28 {
                ch.push('…');
            }
            ch
        })
        .collect::<Vec<_>>()
        .join(", ");
    if total_count > samples.len() {
        format!("{joined} +{}", total_count - samples.len())
    } else {
        joined
    }
}

fn checkbox_box(checked: bool, pal: Palette) -> AnyElement {
    div()
        .size(px(17.0))
        .rounded(px(5.0))
        .bg(if checked {
            pal.accent
        } else {
            gpui::transparent_black()
        })
        .border_1()
        .border_color(if checked {
            pal.accent
        } else {
            pal.border_strong
        })
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .when(checked, |el| {
            el.child(icon(IconKind::Check, 11.5, pal.accent_ink))
        })
        .into_any_element()
}

fn legend_dot(color: gpui::Hsla, label: String, pal: Palette) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(5.0))
        .child(div().size(px(8.0)).rounded_full().bg(color).flex_shrink_0())
        .child(
            div()
                .text_size(px(11.0))
                .text_color(pal.text2)
                .child(label),
        )
        .into_any_element()
}

fn inspect_folder_btn(id: String, folder: String, lang: Lang, pal: Palette) -> AnyElement {
    let tip = t(lang, "Mở thư mục kiểm tra tệp", "Open folder to inspect files");
    div()
        .id(ElementId::Name(SharedString::from(id)))
        .size(px(26.0))
        .rounded(px(7.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .cursor_pointer()
        .hover(move |s| s.bg(pal.surface3))
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            crate::app::open_local(&folder);
        })
        .child(icon(IconKind::Folder, 12.5, pal.muted))
        .into_any_element()
}

impl Render for StorageModalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (open, lang, pal, me_name, threads, custom_dl_dir) = {
            let s = self.store.read(cx);
            (
                s.storage_modal_open,
                s.lang(),
                crate::ui::theme::palette(&s.shell_settings.theme),
                s.me.name.clone(),
                s.threads.clone(),
                s.shell_settings.download_dir.clone(),
            )
        };
        if !open {
            self.was_open = false;
            return div().into_any_element();
        }
        if !self.was_open {
            self.was_open = true;
            self.reload_summary(cx);
        }

        let vp = window.viewport_size();
        let max_w = (logical(vp.width) - 28.0).clamp(360.0, 580.0);
        let max_h = (logical(vp.height) - 48.0).clamp(440.0, 700.0);

        let effective_dl = window_state::effective_download_dir();
        let effective_dl_str = effective_dl.to_string_lossy().to_string();
        let is_custom_dl = !custom_dl_dir.trim().is_empty();

        let view_close_bg = cx.entity().clone();
        let view_close_hdr = cx.entity().clone();
        let view_refresh = cx.entity().clone();
        let view_pick_dl = cx.entity().clone();
        let view_all = cx.entity().clone();
        let view_clear = cx.entity().clone();

        let sum = self.summary.clone().unwrap_or_default();
        let app_used = sum
            .files_bytes
            .saturating_add(sum.thumbs_bytes)
            .saturating_add(sum.db_bytes)
            .saturating_add(sum.wallpaper_bytes)
            .saturating_add(sum.legacy_bytes);
        let selected_bytes = self.selected_total_bytes();
        let selected_cnt = self.selected_item_count();
        let all_checked = self.all_selected();

        let bar_total = app_used.max(1) as f64;
        let files_pct = (sum.files_bytes as f64 / bar_total * 100.0) as f32;
        let thumbs_pct = (sum.thumbs_bytes as f64 / bar_total * 100.0) as f32;
        let db_pct = (sum.db_bytes as f64 / bar_total * 100.0) as f32;
        let wallpaper_pct = (sum.wallpaper_bytes as f64 / bar_total * 100.0) as f32;
        let legacy_pct = (sum.legacy_bytes as f64 / bar_total * 100.0) as f32;

        let disk_used = sum.disk_total_bytes.saturating_sub(sum.disk_free_bytes);
        let disk_used_pct = if sum.disk_total_bytes > 0 {
            ((disk_used as f64 / sum.disk_total_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
        } else {
            0.0
        };

        let col_files = pal.accent;
        let col_thumbs = if pal.is_dark { hex(0xa78bfa) } else { hex(0x7c3aed) };
        let col_db = hex(0x64748b);
        let col_wallpaper = hex(0x0d9488);
        let col_legacy = hex(0xd97706);

        // Header chuẩn với icon PieChart nổi bật + bo 2 góc trên khớp viền modal
        let header = div()
            .w_full()
            .px(px(16.0))
            .py(px(12.0))
            .rounded_t(px(15.0))
            .bg(pal.surface)
            .border_b_1()
            .border_color(pal.border)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .child(
                        div()
                            .size(px(30.0))
                            .rounded(px(9.0))
                            .bg(hexa(0x8b5cf6, if pal.is_dark { 0.18 } else { 0.11 }))
                            .border_1()
                            .border_color(hexa(0x8b5cf6, 0.28))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(IconKind::PieChart, 15.5, col_thumbs)),
                    )
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(pal.text)
                            .child(t(
                                lang,
                                "Quản lý dữ liệu & dung lượng",
                                "Storage & Data Manager",
                            )),
                    ),
            )
            .child(
                div()
                    .id("storage-hdr-close")
                    .size(px(28.0))
                    .rounded(px(8.0))
                    .bg(pal.surface2)
                    .border_1()
                    .border_color(pal.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        view_close_hdr.update(cx, |this, cx| this.close(cx));
                    })
                    .child(icon(IconKind::Close, 14.0, pal.text2)),
            );

        // Thẻ tổng quan dung lượng & Progress bar
        let overview_card = div()
            .w_full()
            .p(px(14.0))
            .rounded(px(12.0))
            .bg(pal.surface2)
            .border_1()
            .border_color(pal.border)
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(pal.muted)
                                    .child(if me_name.trim().is_empty() {
                                        t(lang, "Tài khoản đang sử dụng", "Account storage usage")
                                            .to_string()
                                    } else if lang.is_en() {
                                        format!("Account ({me_name}) using")
                                    } else {
                                        format!("Tài khoản ({me_name}) đang dùng")
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(px(21.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(pal.text)
                                            .child(if self.loading && self.summary.is_none() {
                                                t(lang, "Đang quét…", "Scanning…").to_string()
                                            } else {
                                                fmt_bytes_nonempty(app_used)
                                            }),
                                    )
                                    .when(self.scanning_deep && self.summary.is_some(), |el| {
                                        el.child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(pal.muted)
                                                .child(t(
                                                    lang,
                                                    "Đang quét cache…",
                                                    "Scanning cache…",
                                                )),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_end()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(pal.muted)
                                            .child(t(lang, "Trống trên ổ đĩa", "Disk free")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.green)
                                            .child(if sum.disk_total_bytes > 0 {
                                                format!(
                                                    "{} / {}",
                                                    fmt_bytes_nonempty(sum.disk_free_bytes),
                                                    fmt_bytes_nonempty(sum.disk_total_bytes)
                                                )
                                            } else {
                                                "—".to_string()
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("storage-refresh-btn")
                                    .size(px(30.0))
                                    .rounded(px(8.0))
                                    .bg(hexa(0x0b7cff, if pal.is_dark { 0.14 } else { 0.08 }))
                                    .border_1()
                                    .border_color(hexa(0x0b7cff, 0.24))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |s| {
                                        s.bg(hexa(0x0b7cff, if pal.is_dark { 0.22 } else { 0.15 }))
                                    })
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(t(lang, "Quét lại dung lượng", "Rescan storage"))
                                            .build(window, cx)
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        view_refresh.update(cx, |this, cx| this.reload_summary(cx));
                                    })
                                    .child(icon(IconKind::Refresh, 13.5, pal.accent_fg)),
                            ),
                    ),
            )
            // Thanh Progress Bar 1: Cơ cấu dữ liệu Zalux
            .child(
                div()
                    .w_full()
                    .h(px(10.0))
                    .rounded_full()
                    .bg(pal.surface3)
                    .overflow_hidden()
                    .flex()
                    .when(sum.files_bytes > 0, |el| {
                        el.child(
                            div()
                                .h_full()
                                .w(gpui::relative((files_pct / 100.0).max(0.02)))
                                .bg(col_files),
                        )
                    })
                    .when(sum.thumbs_bytes > 0, |el| {
                        el.child(
                            div()
                                .h_full()
                                .w(gpui::relative((thumbs_pct / 100.0).max(0.02)))
                                .bg(col_thumbs),
                        )
                    })
                    .when(sum.legacy_bytes > 0, |el| {
                        el.child(
                            div()
                                .h_full()
                                .w(gpui::relative((legacy_pct / 100.0).max(0.02)))
                                .bg(col_legacy),
                        )
                    })
                    .when(sum.wallpaper_bytes > 0, |el| {
                        el.child(
                            div()
                                .h_full()
                                .w(gpui::relative((wallpaper_pct / 100.0).max(0.02)))
                                .bg(col_wallpaper),
                        )
                    })
                    .when(sum.db_bytes > 0, |el| {
                        el.child(
                            div()
                                .h_full()
                                .w(gpui::relative((db_pct / 100.0).max(0.02)))
                                .bg(col_db),
                        )
                    }),
            )
            // Chú thích từng phần màu
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(12.0))
                    .gap_y(px(4.0))
                    .child(legend_dot(
                        col_files,
                        format!(
                            "{}: {}",
                            t(lang, "Tệp & Media hội thoại", "Chat files & media"),
                            fmt_bytes_nonempty(sum.files_bytes)
                        ),
                        pal,
                    ))
                    .child(legend_dot(
                        col_thumbs,
                        format!(
                            "{}: {}",
                            t(lang, "Cache ảnh xem trước", "Preview image cache"),
                            fmt_bytes_nonempty(sum.thumbs_bytes)
                        ),
                        pal,
                    ))
                    .when(sum.legacy_bytes > 0, |el| {
                        el.child(legend_dot(
                            col_legacy,
                            format!(
                                "{}: {}",
                                t(lang, "Tệp cũ chưa gán", "Uncategorized old files"),
                                fmt_bytes_nonempty(sum.legacy_bytes)
                            ),
                            pal,
                        ))
                    })
                    .when(sum.wallpaper_bytes > 0, |el| {
                        el.child(legend_dot(
                            col_wallpaper,
                            format!(
                                "{}: {}",
                                t(lang, "Hình nền (giữ nguyên)", "Wallpapers (kept)"),
                                fmt_bytes_nonempty(sum.wallpaper_bytes)
                            ),
                            pal,
                        ))
                    })
                    .child(legend_dot(
                        col_db,
                        format!(
                            "{}: {}",
                            t(lang, "Tin nhắn DB (giữ nguyên)", "Messages DB (kept)"),
                            fmt_bytes_nonempty(sum.db_bytes)
                        ),
                        pal,
                    )),
            )
            // Thanh ổ đĩa hệ thống
            .when(sum.disk_total_bytes > 0, |el| {
                el.child(
                    div()
                        .pt(px(2.0))
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_size(px(10.5))
                                .text_color(pal.faint)
                                .child(t(lang, "Tình trạng ổ đĩa hệ thống", "System drive usage"))
                                .child(format!("{:.0}%", disk_used_pct)),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(5.0))
                                .rounded_full()
                                .bg(pal.surface3)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui::relative(disk_used_pct / 100.0))
                                        .bg(if disk_used_pct > 90.0 {
                                            pal.danger
                                        } else if disk_used_pct > 75.0 {
                                            hex(0xf59e0b)
                                        } else {
                                            pal.green
                                        }),
                                ),
                        ),
                )
            });

        // Thẻ thư mục tải xuống mặc định (các nút có icon + sắc độ rõ vai trò)
        let st_reset_dl = self.store.clone();
        let dl_open_path = effective_dl_str.clone();
        let dl_tip = effective_dl_str.clone();
        let download_dir_card = div()
            .w_full()
            .px(px(12.0))
            .py(px(10.0))
            .rounded(px(11.0))
            .bg(pal.surface2)
            .border_1()
            .border_color(pal.border)
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .size(px(30.0))
                    .rounded(px(8.0))
                    .bg(pal.accent_soft)
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .child(icon(IconKind::Download, 15.0, pal.accent_fg)),
            )
            .child(
                div()
                    .id("storage-dl-path")
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .tooltip(move |window, cx| Tooltip::new(dl_tip.clone()).build(window, cx))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text)
                                    .child(t(
                                        lang,
                                        "Thư mục tải xuống mặc định",
                                        "Default download folder",
                                    )),
                            )
                            .child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded_full()
                                    .bg(pal.accent_soft)
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.accent_fg)
                                    .child(if is_custom_dl {
                                        t(lang, "Tuỳ chỉnh", "Custom")
                                    } else {
                                        t(lang, "Mặc định OS", "OS Default")
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(pal.muted)
                            .truncate()
                            .child(effective_dl_str),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("storage-dl-change")
                            .px(px(9.0))
                            .py(px(5.5))
                            .rounded(px(8.0))
                            .bg(hexa(0x0b7cff, if pal.is_dark { 0.15 } else { 0.09 }))
                            .border_1()
                            .border_color(hexa(0x0b7cff, 0.25))
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.accent_fg)
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(hexa(0x0b7cff, if pal.is_dark { 0.24 } else { 0.16 }))
                            })
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                view_pick_dl.update(cx, |this, cx| this.pick_download_folder(cx));
                            })
                            .child(icon(IconKind::Folder, 12.5, pal.accent_fg))
                            .child(t(lang, "Đổi", "Change")),
                    )
                    .child(
                        div()
                            .id("storage-dl-open")
                            .px(px(9.0))
                            .py(px(5.5))
                            .rounded(px(8.0))
                            .bg(pal.surface)
                            .border_1()
                            .border_color(pal.border)
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text2)
                            .cursor_pointer()
                            .hover(move |s| s.bg(pal.surface3))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let _ = std::fs::create_dir_all(&dl_open_path);
                                crate::app::open_local(&dl_open_path);
                            })
                            .child(icon(IconKind::ExternalLink, 12.0, pal.text2))
                            .child(t(lang, "Mở", "Open")),
                    )
                    .when(is_custom_dl, |el| {
                        el.child(
                            div()
                                .id("storage-dl-reset")
                                .px(px(8.0))
                                .py(px(5.5))
                                .rounded(px(8.0))
                                .bg(pal.surface)
                                .border_1()
                                .border_color(pal.border)
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .text_size(px(11.0))
                                .text_color(pal.muted)
                                .cursor_pointer()
                                .hover(move |s| s.bg(pal.surface3))
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let next = window_state::update_settings(
                                        &json!({ "download_dir": "" }),
                                    );
                                    st_reset_dl.update(cx, |s, cx| {
                                        s.shell_settings = next;
                                        let l = s.lang();
                                        s.show_toast(
                                            t(
                                                l,
                                                "Đã khôi phục thư mục Downloads mặc định",
                                                "Restored default Downloads folder",
                                            ),
                                            false,
                                            cx,
                                        );
                                    });
                                })
                                .child(icon(IconKind::Refresh, 11.5, pal.muted))
                                .child(t(lang, "Mặc định", "Reset")),
                        )
                    }),
            );

        // Thanh lọc có icon & màu phân biệt + Chọn tất cả
        let scope_chip =
            |id: &'static str, idx_s: usize, ico: IconKind, label: &'static str, active: bool| {
                let v = cx.entity().clone();
                let (bg, border, fg) = if active {
                    match idx_s {
                        1 => (
                            hexa(0x8b5cf6, if pal.is_dark { 0.20 } else { 0.11 }),
                            hexa(0x8b5cf6, 0.45),
                            col_thumbs,
                        ),
                        2 => (
                            hexa(0x0ea5e9, if pal.is_dark { 0.20 } else { 0.11 }),
                            hexa(0x0ea5e9, 0.45),
                            if pal.is_dark { hex(0x38bdf8) } else { hex(0x0284c7) },
                        ),
                        _ => (pal.accent_soft, pal.accent, pal.accent_fg),
                    }
                } else {
                    (pal.surface2, pal.border, pal.text2)
                };
                div()
                    .id(id)
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded_full()
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(11.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(fg)
                    .cursor_pointer()
                    .hover(move |s| if active { s } else { s.bg(pal.surface3) })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        v.update(cx, |this, cx| {
                            this.scope = idx_s;
                            cx.notify();
                        });
                    })
                    .child(icon(ico, 12.0, fg))
                    .child(label)
            };

        let controls_row = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(scope_chip(
                        "st-scope-all",
                        0,
                        IconKind::PieChart,
                        t(lang, "Tất cả", "All"),
                        self.scope == 0,
                    ))
                    .child(scope_chip(
                        "st-scope-img",
                        1,
                        IconKind::Image,
                        t(lang, "Ảnh & Video", "Photos & Video"),
                        self.scope == 1,
                    ))
                    .child(scope_chip(
                        "st-scope-file",
                        2,
                        IconKind::File,
                        t(lang, "Tệp đính kèm", "Files"),
                        self.scope == 2,
                    )),
            )
            .child(
                div()
                    .id("st-select-all")
                    .px(px(9.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .bg(if all_checked {
                        pal.accent_soft
                    } else {
                        pal.surface2
                    })
                    .border_1()
                    .border_color(if all_checked { pal.accent } else { pal.border })
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(pal.surface3))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        view_all.update(cx, |this, cx| this.toggle_select_all(cx));
                    })
                    .child(checkbox_box(all_checked, pal))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if all_checked { pal.accent_fg } else { pal.text })
                            .child(if selected_cnt > 0 {
                                if lang.is_en() {
                                    format!("All ({selected_cnt})")
                                } else {
                                    format!("Chọn tất cả ({selected_cnt})")
                                }
                            } else {
                                t(lang, "Chọn tất cả", "Select all").to_string()
                            }),
                    ),
            );

        // Danh sách mục dọn dẹp (rõ ràng từng loại, có danh sách tên tệp & nút mở thư mục kiểm tra)
        let mut list_col = div().w_full().flex().flex_col().gap(px(6.0));
        let mut any_row = false;

        if sum.thumbs_bytes > 0 {
            any_row = true;
            let v_th = cx.entity().clone();
            let checked = self.select_thumbs;
            list_col = list_col.child(
                div()
                    .id("st-row-thumbs")
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.5))
                    .rounded(px(10.0))
                    .bg(if checked {
                        hexa(0x8b5cf6, if pal.is_dark { 0.16 } else { 0.09 })
                    } else {
                        pal.surface2
                    })
                    .border_1()
                    .border_color(if checked { col_thumbs } else { pal.border })
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        v_th.update(cx, |this, cx| {
                            this.select_thumbs = !this.select_thumbs;
                            cx.notify();
                        });
                    })
                    .child(checkbox_box(checked, pal))
                    .child(
                        div()
                            .size(px(34.0))
                            .rounded_full()
                            .bg(hexa(0x8b5cf6, 0.16))
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .child(icon(IconKind::Image, 15.5, col_thumbs)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(pal.text)
                                            .child(t(
                                                lang,
                                                "Cache ảnh xem trước",
                                                "Image preview cache",
                                            )),
                                    )
                                    .child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .rounded_full()
                                            .bg(hexa(0x22c55e, 0.14))
                                            .text_size(px(9.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(pal.green)
                                            .child(t(lang, "An toàn xoá", "Safe to clear")),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(pal.muted)
                                    .truncate()
                                    .child(if lang.is_en() {
                                        format!(
                                            "{} cached thumbnails · auto-reloads from Zalo when viewed",
                                            sum.thumbs_count
                                        )
                                    } else {
                                        format!(
                                            "{} ảnh thu nhỏ/đệm · tự tải lại từ Zalo khi mở xem",
                                            sum.thumbs_count
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .flex_shrink_0()
                            .child(fmt_bytes_nonempty(sum.thumbs_bytes)),
                    ),
            );
        }

        // Nhãn phân tách khu vực hội thoại + ô tìm kiếm nhanh hội thoại / tên tệp
        let query_raw = self.search_input.read(cx).value().trim().to_string();
        let query_low = query_raw.to_lowercase();
        let total_threads_in_scope = sum
            .threads
            .iter()
            .filter(|r| self.thread_bytes_for_scope(r) > 0)
            .count();

        let visible_threads: Vec<(usize, &zalo_app::media::ThreadStorageRow)> = sum
            .threads
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                if self.thread_bytes_for_scope(r) == 0 {
                    return false;
                }
                if query_low.is_empty() {
                    return true;
                }
                let th_name = threads
                    .iter()
                    .find(|th| th.id == r.thread_id)
                    .map(|th| th.name.as_str())
                    .unwrap_or("");
                th_name.to_lowercase().contains(&query_low)
                    || r.thread_id.to_lowercase().contains(&query_low)
                    || r.sample_files
                        .iter()
                        .any(|f| f.to_lowercase().contains(&query_low))
            })
            .collect();

        if total_threads_in_scope > 0 {
            let inp_clear = self.search_input.clone();
            let has_q = !query_raw.is_empty();
            list_col = list_col.child(
                div()
                    .pt(px(4.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .px(px(2.0))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.muted)
                            .child(if has_q {
                                if lang.is_en() {
                                    format!(
                                        "Conversations ({}/{})",
                                        visible_threads.len(),
                                        total_threads_in_scope
                                    )
                                } else {
                                    format!(
                                        "Hội thoại ({}/{})",
                                        visible_threads.len(),
                                        total_threads_in_scope
                                    )
                                }
                            } else if lang.is_en() {
                                format!(
                                    "Conversations with downloaded files ({})",
                                    total_threads_in_scope
                                )
                            } else {
                                format!(
                                    "Tệp & ảnh đã tải theo từng hội thoại ({})",
                                    total_threads_in_scope
                                )
                            }),
                    )
                    .child(
                        div()
                            .w(px(220.0))
                            .h(px(28.0))
                            .px(px(8.0))
                            .rounded(px(8.0))
                            .bg(pal.surface2)
                            .border_1()
                            .border_color(if has_q { pal.accent } else { pal.border })
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(icon(IconKind::Search, 12.5, pal.muted))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .child(Input::new(&self.search_input).appearance(false)),
                            )
                            .when(has_q, |el| {
                                el.child(
                                    div()
                                        .id("st-search-clear")
                                        .size(px(18.0))
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(pal.surface3))
                                        .on_click(move |_, window, cx| {
                                            cx.stop_propagation();
                                            inp_clear.update(cx, |inp, cx| {
                                                inp.set_value("", window, cx);
                                            });
                                        })
                                        .child(icon(IconKind::Close, 11.0, pal.muted)),
                                )
                            }),
                    ),
            );
            if has_q && visible_threads.is_empty() {
                list_col = list_col.child(
                    div()
                        .w_full()
                        .py(px(16.0))
                        .rounded(px(10.0))
                        .bg(pal.surface2)
                        .border_1()
                        .border_color(pal.border)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.0))
                        .text_color(pal.muted)
                        .child(t(
                            lang,
                            "Không tìm thấy hội thoại hoặc tệp khớp từ khoá",
                            "No matching conversation or file found",
                        )),
                );
            }
        }

        for (i, row) in visible_threads {
            let shown_bytes = self.thread_bytes_for_scope(row);
            any_row = true;
            let th_opt = threads.iter().find(|th| th.id == row.thread_id);
            let title = if row.thread_id == "_general" {
                t(lang, "Tệp chung / chưa phân hội thoại", "General / uncategorized").to_string()
            } else {
                th_opt
                    .map(|th| th.name.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| row.thread_id.clone())
            };
            let avatar = th_opt.map(|th| th.avatar.clone()).unwrap_or_default();
            let checked = self.selected_threads.contains(&row.thread_id);
            let tid_toggle = row.thread_id.clone();
            let v_row = cx.entity().clone();
            let breakdown = format_thread_breakdown(row, self.scope, lang);
            let sample_line = format_samples(&row.sample_files, row.image_count + row.file_count);
            let folder_path = row.folder_path.clone();

            list_col = list_col.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!("st-th-{i}"))))
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.5))
                    .rounded(px(10.0))
                    .bg(if checked { pal.accent_soft } else { pal.surface2 })
                    .border_1()
                    .border_color(if checked { pal.accent } else { pal.border })
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        v_row.update(cx, |this, cx| {
                            if !this.selected_threads.remove(&tid_toggle) {
                                this.selected_threads.insert(tid_toggle.clone());
                            }
                            cx.notify();
                        });
                    })
                    .child(checkbox_box(checked, pal))
                    .child(render_avatar(
                        &self.store,
                        &avatar,
                        &title,
                        34.0,
                        false,
                        pal,
                        cx,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .gap(px(1.5))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text)
                                    .truncate()
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(pal.text2)
                                    .truncate()
                                    .child(breakdown),
                            )
                            .when(!sample_line.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(pal.faint)
                                        .truncate()
                                        .child(sample_line),
                                )
                            }),
                    )
                    .when(!folder_path.is_empty(), |el| {
                        el.child(inspect_folder_btn(
                            format!("st-th-dir-{i}"),
                            folder_path,
                            lang,
                            pal,
                        ))
                    })
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .flex_shrink_0()
                            .child(fmt_bytes_nonempty(shown_bytes)),
                    ),
            );
        }

        // Các tệp cũ trong downloads/ không khớp hội thoại nào (hiển thị rõ tên tệp + nút mở thư mục kiểm tra!)
        if sum.legacy_bytes > 0 {
            any_row = true;
            let v_lg = cx.entity().clone();
            let checked = self.select_legacy;
            let leg_samples = format_samples(&sum.legacy_samples, sum.legacy_count);
            let leg_dir = sum.legacy_dir.clone();
            list_col = list_col.child(
                div()
                    .id("st-row-legacy")
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.5))
                    .rounded(px(10.0))
                    .bg(if checked {
                        hexa(0xf59e0b, if pal.is_dark { 0.16 } else { 0.10 })
                    } else {
                        pal.surface2
                    })
                    .border_1()
                    .border_color(if checked { col_legacy } else { pal.border })
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        v_lg.update(cx, |this, cx| {
                            this.select_legacy = !this.select_legacy;
                            cx.notify();
                        });
                    })
                    .child(checkbox_box(checked, pal))
                    .child(
                        div()
                            .size(px(34.0))
                            .rounded_full()
                            .bg(hexa(0xf59e0b, 0.16))
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .child(icon(IconKind::Folder, 15.5, col_legacy)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .gap(px(1.5))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text)
                                    .child(t(
                                        lang,
                                        "Tệp tải cũ chưa gán hội thoại",
                                        "Uncategorized legacy downloads",
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(pal.text2)
                                    .child(if lang.is_en() {
                                        format!(
                                            "{} files (click folder icon to inspect)",
                                            sum.legacy_count
                                        )
                                    } else {
                                        format!(
                                            "{} tệp · bấm biểu tượng thư mục để kiểm tra trước",
                                            sum.legacy_count
                                        )
                                    }),
                            )
                            .when(!leg_samples.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(pal.faint)
                                        .truncate()
                                        .child(leg_samples),
                                )
                            }),
                    )
                    .when(!leg_dir.is_empty(), |el| {
                        el.child(inspect_folder_btn(
                            "st-legacy-dir".to_string(),
                            leg_dir,
                            lang,
                            pal,
                        ))
                    })
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.text)
                            .flex_shrink_0()
                            .child(fmt_bytes_nonempty(sum.legacy_bytes)),
                    ),
            );
        }

        if !any_row {
            list_col = list_col.child(
                div()
                    .w_full()
                    .py(px(28.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .child(icon(IconKind::PieChart, 24.0, pal.faint))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(pal.muted)
                            .child(if self.loading {
                                t(
                                    lang,
                                    "Đang quét dữ liệu tài khoản…",
                                    "Scanning account storage…",
                                )
                            } else {
                                t(
                                    lang,
                                    "Chưa có tệp hoặc ảnh cục bộ nào để dọn",
                                    "No local files or cached images to clear",
                                )
                            }),
                    ),
            );
        }

        let can_clear = selected_bytes > 0 && !self.cleaning;
        let clear_label = if self.cleaning {
            t(lang, "Đang dọn…", "Clearing…").to_string()
        } else if selected_bytes > 0 {
            if lang.is_en() {
                format!("Clear selected ({})", fmt_bytes_nonempty(selected_bytes))
            } else {
                format!("Dọn đã chọn ({})", fmt_bytes_nonempty(selected_bytes))
            }
        } else {
            t(lang, "Dọn dữ liệu đã chọn", "Clear selected").to_string()
        };

        let footer = div()
            .w_full()
            .px(px(16.0))
            .py(px(11.0))
            .rounded_b(px(15.0))
            .border_t_1()
            .border_color(pal.border)
            .bg(pal.surface)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon(IconKind::Shield, 13.5, pal.green))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(11.0))
                            .text_color(pal.muted)
                            .child(t(
                                lang,
                                "Chỉ xoá tệp & ảnh cục bộ — toàn bộ tin nhắn và tệp trong Downloads được giữ nguyên.",
                                "Only clears local app cache/files — messages and ~/Downloads files are untouched.",
                            )),
                    ),
            )
            .child(
                div()
                    .id("st-clear-selected")
                    .px(px(13.0))
                    .py(px(7.5))
                    .rounded(px(9.0))
                    .bg(if can_clear { pal.danger } else { pal.surface2 })
                    .border_1()
                    .border_color(if can_clear { pal.danger } else { pal.border })
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if can_clear { hex(0xffffff) } else { pal.faint })
                    .when(can_clear, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.opacity(0.9))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                view_clear.update(cx, |this, cx| this.clear_selected(cx));
                            })
                    })
                    .child(icon(
                        IconKind::Trash,
                        13.5,
                        if can_clear { hex(0xffffff) } else { pal.faint },
                    ))
                    .child(clear_label),
            );

        let card = div()
            .w(px(max_w))
            .max_w(px(max_w))
            .max_h(px(max_h))
            .rounded(px(16.0))
            .bg(pal.surface)
            .border_1()
            .border_color(pal.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("storage-modal-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(overview_card)
                    .child(download_dir_card)
                    .child(controls_row)
                    .child(list_col),
            )
            .child(footer);

        modal_backdrop(
            "storage-modal-backdrop",
            pal,
            move |_, cx| {
                view_close_bg.update(cx, |this, cx| this.close(cx));
            },
            card,
        )
    }
}

pub fn render_storage_modal(view: &Entity<StorageModalView>) -> AnyElement {
    view.clone().into_any_element()
}
