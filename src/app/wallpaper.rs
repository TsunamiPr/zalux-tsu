//! Chỉ giữ nền chung, nền của chat đang mở và bản xem trước chưa lưu.
mod photo;

use gpui::{App, AsyncApp, Entity};
use std::time::Duration;

use super::{spawn_bg, tokio_rt, AppStore};
use crate::api;
use crate::i18n::t;
pub use photo::{Effects, Picture};
pub use zalo_app::db::wallpaper::Preset;

#[derive(Default)]
struct Slot {
    picture: Option<Picture>,
    loading: bool,
    failed: bool,
}

#[derive(Default)]
pub struct Wallpapers {
    uid: String,
    session_gen: u64,
    db_gen: u64,
    active: Option<String>,
    thread_seq: u64,
    common: Slot,
    thread: Slot,
    /// Bộ nhớ đệm nhẹ (tối đa 8 hội thoại gần nhất) để hình nền riêng hiện tức thì ở khung hình 0.
    thread_cache: Vec<(String, Option<Picture>)>,
    edit_seq: u64,
    quick_seq: u64,
    quick_saving: bool,
    pub editor: Option<Editor>,
}

#[derive(Default)]
pub struct Editor {
    tid: Option<String>,
    pub draft: Option<Picture>,
    pub effects: Effects,
    pub pending_preset: Option<Preset>,
    pub dirty: bool,
    picking: bool,
    pub saving: bool,
    source_seq: u64,
    blur_seq: u64,
    blur_cache: Vec<(u8, Picture)>,
}

impl Editor {
    pub fn per_chat(&self) -> bool {
        self.tid.is_some()
    }

    pub fn selected_preset(&self) -> Option<Preset> {
        self.pending_preset.or_else(|| {
            self.draft
                .as_ref()
                .and_then(|p| Preset::from_svg(p.source().0))
        })
    }

    pub fn is_default(&self) -> bool {
        self.draft.is_none() && self.pending_preset.is_none()
    }

    fn cache_picture(&mut self, pic: &Picture) {
        let blur = pic.rendered_blur();
        if let Some(entry) = self.blur_cache.iter_mut().find(|(b, _)| *b == blur) {
            entry.1 = pic.clone();
        } else {
            self.blur_cache.push((blur, pic.clone()));
        }
    }

    fn cached_blur(&self, blur: u8, current: &Picture) -> Option<&Picture> {
        self.blur_cache
            .iter()
            .find(|(b, p)| *b == blur && p.same_source(current))
            .map(|(_, p)| p)
    }
}

impl Wallpapers {
    fn slot(&mut self, per_chat: bool) -> &mut Slot {
        if per_chat {
            &mut self.thread
        } else {
            &mut self.common
        }
    }

    pub fn current(&self, tid: &str) -> Option<&Picture> {
        if !self.thread.loading && self.active.as_deref() == Some(tid) {
            if let Some(pic) = self.thread.picture.as_ref() {
                return Some(pic);
            }
        }
        if let Some((_, Some(pic))) = self.thread_cache.iter().find(|(id, _)| id == tid) {
            return Some(pic);
        }
        self.common.picture.as_ref()
    }

    fn cache_thread(&mut self, tid: &str, pic: Option<Picture>) {
        if let Some(pos) = self.thread_cache.iter().position(|(id, _)| id == tid) {
            self.thread_cache.remove(pos);
        }
        self.thread_cache.push((tid.to_owned(), pic));
        if self.thread_cache.len() > 8 {
            self.thread_cache.remove(0);
        }
    }

    pub fn common_preset(&self) -> Option<Preset> {
        self.common
            .picture
            .as_ref()
            .and_then(|p| Preset::from_svg(p.source().0))
    }

    pub fn common_is_default(&self) -> bool {
        self.common.picture.is_none()
    }

    pub fn common_is_custom(&self) -> bool {
        self.common.picture.is_some() && self.common_preset().is_none()
    }

    pub fn common_busy(&self) -> bool {
        self.common.loading || self.quick_saving
    }

    pub fn preview<'a>(&'a self, editor: &'a Editor) -> Option<&'a Picture> {
        editor.draft.as_ref().or_else(|| {
            if editor.per_chat() {
                self.common.picture.as_ref()
            } else {
                None
            }
        })
    }

    pub fn failed(&self, editor: &Editor) -> bool {
        !editor.dirty
            && if editor.per_chat() {
                self.thread.failed
            } else {
                self.common.failed
            }
    }
}

/// Chỉ truy vấn lại khi đổi tài khoản hoặc hội thoại, không đọc SQLite lúc vẽ tin.
pub fn sync(store: &Entity<AppStore>, cx: &mut App) {
    let s = store.read(cx);
    if !s.logged_in || s.my_uid.is_empty() {
        return;
    }
    let db_gen = api::wallpaper_db_gen();
    let account_changed = s.wallpaper.uid != s.my_uid
        || s.wallpaper.session_gen != s.session_gen
        || s.wallpaper.db_gen != db_gen;
    if !account_changed && s.wallpaper.active == s.active {
        return;
    }
    let active = store.update(cx, |s, _| {
        let w = &mut s.wallpaper;
        if account_changed {
            *w = Wallpapers {
                uid: s.my_uid.clone(),
                session_gen: s.session_gen,
                db_gen,
                ..Default::default()
            };
        }
        w.thread_seq = w.thread_seq.wrapping_add(1);
        w.active.clone_from(&s.active);
        let cached = s
            .active
            .as_deref()
            .and_then(|tid| w.thread_cache.iter().find(|(id, _)| id == tid))
            .map(|(_, pic)| pic.clone());
        w.thread = match cached {
            Some(picture) => Slot {
                picture,
                loading: false,
                failed: false,
            },
            None => Slot::default(),
        };
        if w.editor.as_ref().is_some_and(Editor::per_chat) {
            w.editor = None;
        }
        s.active.clone()
    });
    if account_changed {
        load(store.clone(), None, cx);
    }
    if let Some(tid) = active {
        let has_cache = store
            .read(cx)
            .wallpaper
            .thread_cache
            .iter()
            .any(|(id, _)| id == &tid);
        if !has_cache {
            load(store.clone(), Some(tid), cx);
        }
    }
}

fn load(store: Entity<AppStore>, tid: Option<String>, cx: &mut App) {
    let per_chat = tid.is_some();
    let (uid, session, db_gen, seq) = store.update(cx, |s, _| {
        let w = &mut s.wallpaper;
        w.slot(per_chat).loading = true;
        (s.my_uid.clone(), s.session_gen, w.db_gen, w.thread_seq)
    });
    let valid = move |s: &AppStore| {
        s.logged_in
            && s.session_gen == session
            && s.wallpaper.db_gen == db_gen
            && api::wallpaper_db_gen() == db_gen
            && s.wallpaper.uid == s.my_uid
            && (!per_chat || (s.wallpaper.thread_seq == seq && s.active == s.wallpaper.active))
    };
    cx.spawn(async move |cx: &mut AsyncApp| {
        // Không giải mã cả loạt ảnh khi chuyển nhanh qua nhiều cuộc trò chuyện.
        if per_chat {
            cx.background_executor()
                .timer(Duration::from_millis(60))
                .await;
            if !store.read_with(cx, |s, _| valid(s)) {
                return;
            }
        }
        let tid_key = tid.clone();
        let result = tokio_rt()
            .spawn_blocking(move || {
                api::load_wallpaper(&uid, db_gen, tid.as_deref())
                    .map_err(|_| ())?
                    .map(|(source, effects)| Picture::render(source.into(), effects).ok_or(()))
                    .transpose()
            })
            .await
            .unwrap_or(Err(()));
        store.update(cx, |s, cx| {
            if valid(s) {
                let pic = result.as_ref().ok().cloned().flatten();
                if let Some(ref tid) = tid_key {
                    if result.is_ok() {
                        s.wallpaper.cache_thread(tid, pic.clone());
                    }
                }
                *s.wallpaper.slot(per_chat) = Slot {
                    loading: false,
                    failed: result.is_err(),
                    picture: pic,
                };
                cx.notify();
            }
        });
    })
    .detach();
}

/// Áp dụng và lưu nhanh hình nền chung (Mặc định hoặc một mẫu SVG) ngay từ Thiết lập → Chung.
pub fn quick_set_common(store: &Entity<AppStore>, preset: Option<Preset>, cx: &mut App) {
    let store = store.clone();
    let Some((uid, session, db_gen, seq, effects)) = store.update(cx, |s, cx| {
        if !s.logged_in || s.my_uid.is_empty() || s.wallpaper.common.loading {
            return None;
        }
        let w = &mut s.wallpaper;
        if preset.is_none() && w.common.picture.is_none() && !w.common.failed {
            return None;
        }
        if preset.is_some() && w.common_preset() == preset {
            return None;
        }
        w.quick_seq = w.quick_seq.wrapping_add(1);
        w.quick_saving = true;
        let effects = w
            .common
            .picture
            .as_ref()
            .map(|p| p.effects)
            .unwrap_or_default();
        cx.notify();
        Some((s.my_uid.clone(), s.session_gen, w.db_gen, w.quick_seq, effects))
    }) else {
        return;
    };

    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = spawn_bg(async move {
            tokio::task::spawn_blocking(move || match preset {
                None => {
                    api::save_wallpaper(&uid, db_gen, None, None).map_err(|_| ())?;
                    Ok(None)
                }
                Some(id) => {
                    let pic = Picture::render(id.svg().into(), effects).ok_or(())?;
                    api::save_wallpaper(&uid, db_gen, None, Some(pic.source())).map_err(|_| ())?;
                    Ok(Some(pic))
                }
            })
            .await
            .map_err(|_| ())?
        })
        .await
        .unwrap_or(Err(()));

        store.update(cx, |s, cx| {
            let w = &mut s.wallpaper;
            if !s.logged_in
                || s.session_gen != session
                || w.db_gen != db_gen
                || api::wallpaper_db_gen() != db_gen
                || w.uid != s.my_uid
                || w.quick_seq != seq
            {
                return;
            }
            w.quick_saving = false;
            match result {
                Ok(picture) => {
                    w.common = Slot {
                        picture,
                        ..Default::default()
                    };
                }
                Err(()) => {
                    s.show_toast(
                        t(
                            s.lang(),
                            "Không lưu được hình nền",
                            "Could not save wallpaper",
                        ),
                        true,
                        cx,
                    );
                }
            }
            cx.notify();
        });
    })
    .detach();
}

pub fn open(store: &Entity<AppStore>, tid: Option<String>, cx: &mut App) {
    store.update(cx, |s, cx| {
        s.close_popovers();
        let w = &mut s.wallpaper;
        if tid.is_some() && tid != w.active {
            return;
        }
        let slot = w.slot(tid.is_some());
        if slot.loading {
            s.show_toast(
                t(
                    s.lang(),
                    "Đang tải hình nền, thử lại sau giây lát",
                    "Wallpaper is still loading. Please try again.",
                ),
                false,
                cx,
            );
            return;
        }
        let draft = slot.picture.clone();
        let effects = draft.as_ref().map(|p| p.effects).unwrap_or_default();
        w.edit_seq = w.edit_seq.wrapping_add(1);
        let mut editor = Editor {
            tid,
            draft,
            effects,
            ..Default::default()
        };
        if let Some(ref pic) = editor.draft {
            let initial = pic.clone();
            editor.cache_picture(&initial);
        }
        w.editor = Some(editor);
        cx.notify();
    });
}

pub fn close(store: &Entity<AppStore>, cx: &mut App) {
    store.update(cx, |s, cx| {
        if !s.wallpaper.editor.as_ref().is_some_and(|e| e.saving) {
            s.wallpaper.editor = None;
            cx.notify();
        }
    });
}

#[derive(Clone, Copy)]
pub enum Change {
    Pick,
    Preset(Preset),
    Adjust(Effects),
    Reset,
    Save,
}

pub fn change(store: &Entity<AppStore>, change: Change, cx: &mut App) {
    let store = store.clone();
    // Xử lý Làm mờ (Blur) trực tiếp không khóa thanh kéo: coalescing theo blur_seq + cache 4 mức.
    if let Change::Adjust(effects) = change {
        let blur_job = store.update(cx, |s, cx| {
            let w = &mut s.wallpaper;
            let e = w.editor.as_mut()?;
            if e.saving {
                return None;
            }
            e.effects = effects;
            e.dirty = true;
            let Some(current) = e.draft.clone() else {
                cx.notify();
                return None;
            };
            if current.rendered_blur() == effects.blur {
                if let Some(d) = e.draft.as_mut() {
                    d.effects = effects;
                }
                cx.notify();
                return None;
            }
            // Kiểm tra cache mức mờ trong phiên chỉnh (kéo qua lại tức thì 0ms).
            if let Some(cached) = e.cached_blur(effects.blur, &current).cloned() {
                e.blur_seq = e.blur_seq.wrapping_add(1);
                e.draft = Some(cached.with_effects(effects));
                cx.notify();
                return None;
            }
            // Lưu ảnh đang có vào cache trước khi render mức mờ mới.
            e.cache_picture(&current);
            // Cập nhật ngay `draft.effects` để slider/badge/Save phản ánh giá trị mới nhất.
            if let Some(d) = e.draft.as_mut() {
                d.effects = effects;
            }
            e.blur_seq = e.blur_seq.wrapping_add(1);
            cx.notify();
            Some((
                current,
                effects,
                w.edit_seq,
                e.blur_seq,
                s.session_gen,
                s.my_uid.clone(),
                w.db_gen,
            ))
        });

        if let Some((base, target_effects, edit_seq, blur_seq, session, uid, db_gen)) = blur_job {
            cx.spawn(async move |cx: &mut AsyncApp| {
                let rendered = spawn_bg(async move {
                    tokio::task::spawn_blocking(move || base.adjust(target_effects))
                        .await
                        .ok()
                        .flatten()
                })
                .await
                .ok()
                .flatten();

                let Some(rendered) = rendered else { return };
                store.update(cx, |s, cx| {
                    let w = &mut s.wallpaper;
                    if !s.logged_in
                        || s.session_gen != session
                        || w.db_gen != db_gen
                        || api::wallpaper_db_gen() != db_gen
                        || w.uid != uid
                        || w.edit_seq != edit_seq
                    {
                        return;
                    }
                    let Some(e) = &mut w.editor else { return };
                    let same = e
                        .draft
                        .as_ref()
                        .is_some_and(|d| d.same_source(&rendered));
                    if !same {
                        return;
                    }
                    e.cache_picture(&rendered);
                    if e.blur_seq == blur_seq {
                        let latest_effects = e
                            .draft
                            .as_ref()
                            .map(|d| d.effects)
                            .unwrap_or(target_effects);
                        e.draft = Some(rendered.with_effects(latest_effects));
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        return;
    }

    // Đổi mẫu nền SVG mượt không bật `busy`: highlight ngay lập tức, không nháy nút Áp dụng.
    if let Change::Preset(id) = change {
        let preset_job = store.update(cx, |s, cx| {
            let w = &mut s.wallpaper;
            let e = w.editor.as_mut()?;
            if e.saving {
                return None;
            }
            let effects = e.effects;
            e.pending_preset = Some(id);
            e.dirty = true;
            e.source_seq = e.source_seq.wrapping_add(1);
            e.blur_seq = e.blur_seq.wrapping_add(1);
            e.blur_cache.clear();
            cx.notify();
            Some((
                effects,
                w.edit_seq,
                e.source_seq,
                s.session_gen,
                s.my_uid.clone(),
                w.db_gen,
            ))
        });

        if let Some((effects, edit_seq, source_seq, session, uid, db_gen)) = preset_job {
            cx.spawn(async move |cx: &mut AsyncApp| {
                let rendered = spawn_bg(async move {
                    tokio::task::spawn_blocking(move || Picture::render(id.svg().into(), effects))
                        .await
                        .ok()
                        .flatten()
                })
                .await
                .ok()
                .flatten();

                let follow_up_blur = store.update(cx, |s, cx| {
                    let w = &mut s.wallpaper;
                    if !s.logged_in
                        || s.session_gen != session
                        || w.db_gen != db_gen
                        || api::wallpaper_db_gen() != db_gen
                        || w.uid != uid
                        || w.edit_seq != edit_seq
                    {
                        return None;
                    }
                    let e = w.editor.as_mut()?;
                    if e.source_seq != source_seq {
                        return None;
                    }
                    e.pending_preset = None;
                    if let Some(picture) = rendered {
                        let latest_effects = e.effects;
                        let needs_blur = latest_effects.blur != picture.rendered_blur();
                        let pic = picture.with_effects(latest_effects);
                        e.cache_picture(&pic);
                        e.draft = Some(pic);
                        cx.notify();
                        return needs_blur.then_some(latest_effects);
                    }
                    None
                });
                if let Some(latest_effects) = follow_up_blur {
                    cx.update(|cx| self::change(&store, Change::Adjust(latest_effects), cx));
                }
            })
            .detach();
        }
        return;
    }

    let Some((tid, draft, editor_effects, pending_preset, seq, source_seq, session, uid, db_gen)) =
        store.update(cx, |s, cx| {
            let w = &mut s.wallpaper;
            let e = w.editor.as_mut()?;
            if e.saving || (matches!(change, Change::Save) && !e.dirty) {
                return None;
            }
            if matches!(change, Change::Pick) && e.picking {
                return None;
            }
            cx.notify();
            if matches!(change, Change::Reset) {
                e.draft = None;
                e.effects = Effects::default();
                e.pending_preset = None;
                e.dirty = true;
                e.source_seq = e.source_seq.wrapping_add(1);
                e.blur_cache.clear();
                e.blur_seq = e.blur_seq.wrapping_add(1);
                return None;
            }
            if matches!(change, Change::Pick) {
                e.picking = true;
            } else if matches!(change, Change::Save) {
                e.saving = true;
            }
            Some((
                e.tid.clone(),
                e.draft.clone(),
                e.effects,
                e.pending_preset,
                w.edit_seq,
                e.source_seq,
                s.session_gen,
                s.my_uid.clone(),
                w.db_gen,
            ))
        })
    else {
        return;
    };
    let title = t(store.read(cx).lang(), "Chọn hình nền", "Choose wallpaper");
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = spawn_bg(async move {
            let path = if matches!(change, Change::Pick) {
                let file = rfd::AsyncFileDialog::new()
                    .set_title(title)
                    .add_filter("JPEG, PNG, WebP", &["jpeg", "jpg", "png", "webp"])
                    .pick_file()
                    .await;
                let Some(file) = file else { return Ok(None) };
                Some(file.path().to_owned())
            } else {
                None
            };
            tokio::task::spawn_blocking(move || match change {
                Change::Pick => Picture::import(&path.ok_or(())?).map(Some).ok_or(()),
                Change::Save => {
                    let final_pic = if let Some(preset) = pending_preset {
                        Some(Picture::render(preset.svg().into(), editor_effects).ok_or(())?)
                    } else {
                        match draft {
                            Some(p) if p.rendered_blur() != editor_effects.blur => {
                                Some(p.adjust(editor_effects).ok_or(())?)
                            }
                            Some(p) => Some(p.with_effects(editor_effects)),
                            None => None,
                        }
                    };
                    let value = final_pic.as_ref().map(Picture::source);
                    api::save_wallpaper(&uid, db_gen, tid.as_deref(), value).map_err(|_| ())?;
                    Ok(final_pic)
                }
                Change::Preset(_) | Change::Adjust(_) | Change::Reset => unreachable!(),
            })
            .await
            .map_err(|_| ())?
        })
        .await
        .unwrap_or(Err(()));
        store.update(cx, |s, cx| {
            let w = &mut s.wallpaper;
            if !s.logged_in
                || s.session_gen != session
                || w.db_gen != db_gen
                || api::wallpaper_db_gen() != db_gen
                || w.uid != s.my_uid
                || w.edit_seq != seq
            {
                return;
            }
            let Some(e) = &mut w.editor else { return };
            if matches!(change, Change::Pick) {
                e.picking = false;
            }
            if matches!(change, Change::Save) {
                e.saving = false;
            }
            match result {
                Ok(picture) if matches!(change, Change::Save) => {
                    let per_chat = e.per_chat();
                    let saved_tid = e.tid.clone();
                    if let Some(tid) = saved_tid {
                        w.cache_thread(&tid, picture.clone());
                    }
                    *w.slot(per_chat) = Slot {
                        picture,
                        ..Default::default()
                    };
                    w.editor = None;
                }
                Ok(Some(picture)) => {
                    if e.source_seq == source_seq {
                        e.pending_preset = None;
                        e.source_seq = e.source_seq.wrapping_add(1);
                        e.blur_cache.clear();
                        e.blur_seq = e.blur_seq.wrapping_add(1);
                        e.cache_picture(&picture);
                        e.effects = picture.effects;
                        e.draft = Some(picture);
                        e.dirty = true;
                    }
                }
                Ok(None) => {}
                Err(()) => {
                    let msg = if matches!(change, Change::Save) {
                        t(
                            s.lang(),
                            "Không lưu được hình nền",
                            "Could not save wallpaper",
                        )
                    } else {
                        t(
                            s.lang(),
                            "Không đọc được ảnh. Chọn JPEG, PNG hoặc WebP tối đa 16 MB, 24 MP.",
                            "Cannot load image. Choose a JPEG, PNG or WebP up to 16 MB and 24 MP.",
                        )
                    };
                    s.show_toast(msg, true, cx);
                }
            }
            cx.notify();
        });
    })
    .detach();
}
