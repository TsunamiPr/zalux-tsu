use super::*;
use crate::ui::theme::custom_font::{self, Choice, FontError, FontFile};

#[derive(Default)]
pub(super) struct Picker {
    pub(super) choices: Option<Vec<Choice>>,
    pending: Option<gpui::Task<()>>,
}

impl Picker {
    pub(super) fn cancel(&mut self) {
        self.pending.take();
    }
}

impl SettingsModalView {
    pub(super) fn load_font_choices(&mut self, cx: &mut Context<Self>) {
        if self.font_picker.choices.is_some() {
            return;
        }
        self.font_picker.pending = Some(cx.spawn(async move |this, cx| {
            let choices = crate::app::tokio_rt()
                .spawn_blocking(|| custom_font::choices(&custom_font::directory()))
                .await
                .unwrap_or_default();
            let _ = this.update(cx, |view, cx| {
                view.font_picker.choices = Some(choices);
                cx.notify();
            });
        }));
    }

    // Không truyền khoá khi người dùng bấm “Thêm phông chữ…”.
    pub(super) fn select_font(&mut self, key: Option<String>, cx: &mut Context<Self>) {
        self.font_dropdown_open = false;
        self.font_picker.cancel();
        cx.notify();
        if let Some(builtin) = key.as_ref().filter(|k| !custom_font::is_custom(k)) {
            apply_shell_patch(&self.store, json!({"font_family": builtin}), None, cx);
            cx.refresh_windows();
            return;
        }

        let s = self.store.read(cx);
        let lang = s.lang();
        let session = s.session_gen;
        let text = cx.text_system().clone();
        let choices = self.font_picker.choices.clone();
        self.font_picker.pending = Some(cx.spawn(async move |this, cx| {
            let source = if let Some(key) = key {
                Source::Saved(key)
            } else {
                let Some(file) = rfd::AsyncFileDialog::new()
                    .set_title(t(lang, "Thêm phông chữ", "Add font"))
                    .add_filter("TrueType", &["ttf"])
                    .pick_file()
                    .await
                else {
                    return;
                };
                Source::Import(file.path().to_owned())
            };
            let result = crate::app::tokio_rt()
                .spawn_blocking(move || prepare(source, choices, &text))
                .await
                .unwrap_or(Err(FontError::Invalid));
            let _ = this.update(cx, |view, cx| {
                let s = view.store.read(cx);
                if !s.settings_open || s.session_gen != session || view.tab != SettingsTab::General
                {
                    return;
                }
                let key = match result {
                    Ok(Selected::Builtin(key)) => key.to_owned(),
                    Ok(Selected::Custom { font, key, choices }) => {
                        view.font_picker.choices = Some(choices);
                        if font.missing_vietnamese {
                            view.store.update(cx, |s, cx| {
                                s.show_toast(
                                    t(
                                        lang,
                                        "Một số chữ tiếng Việt sẽ dùng phông dự phòng.",
                                        "Some Vietnamese letters will use a fallback font.",
                                    ),
                                    false,
                                    cx,
                                )
                            });
                        }
                        font.activate();
                        key
                    }
                    Err(err) => {
                        view.font_picker.choices = None;
                        view.store
                            .update(cx, |s, cx| s.show_toast(message(err, lang), true, cx));
                        cx.notify();
                        return;
                    }
                };
                apply_shell_patch(&view.store, json!({"font_family": key}), None, cx);
                cx.refresh_windows();
                cx.notify();
            });
        }));
    }
}

enum Source {
    Saved(String),
    Import(PathBuf),
}

enum Selected {
    Builtin(&'static str),
    Custom {
        font: FontFile,
        key: String,
        choices: Vec<Choice>,
    },
}

fn prepare(
    source: Source,
    choices: Option<Vec<Choice>>,
    text: &gpui::TextSystem,
) -> Result<Selected, FontError> {
    let dir = custom_font::directory();
    let mut choices = choices.unwrap_or_else(|| custom_font::choices(&dir));
    let (font, key) = match source {
        Source::Saved(key) => (FontFile::saved(&dir, &key)?.register(text)?, key),
        Source::Import(path) => {
            let font = FontFile::read(&path)?;
            if let Some(key) = font.builtin() {
                return Ok(Selected::Builtin(key));
            }
            // GPUI chọn theo họ phông. Mỗi họ chỉ xuất hiện một lần trong menu.
            let key = if let Some(existing) = choices
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(&font.name))
            {
                if existing.key != font.key
                    && (existing.key != "custom"
                        || FontFile::saved(&dir, "custom")?.key != font.key)
                {
                    return Err(FontError::Duplicate);
                }
                existing.key.clone()
            } else {
                choices.push(Choice {
                    key: font.key.clone(),
                    name: font.name.clone(),
                });
                font.key.clone()
            };
            let font = font.register(text)?;
            if key != "custom" {
                font.save(&dir).map_err(|_| FontError::Save)?;
            }
            (font, key)
        }
    };
    Ok(Selected::Custom { font, key, choices })
}

fn message(err: FontError, lang: Lang) -> &'static str {
    match err {
        FontError::Invalid => t(
            lang,
            "Chọn phông .ttf hợp lệ có chữ cái và chữ số.",
            "Choose a valid .ttf font with letters and digits.",
        ),
        FontError::TooLarge => t(
            lang,
            "Tệp phông chữ vượt quá 8 MB.",
            "Font file exceeds 8 MB.",
        ),
        FontError::SessionFull => t(
            lang,
            "Hãy mở lại Zalux để dùng thêm phông chữ.",
            "Restart Zalux to use more fonts.",
        ),
        FontError::Io => t(
            lang,
            "Không đọc được tệp phông chữ.",
            "Could not read the font file.",
        ),
        FontError::Save => t(
            lang,
            "Không lưu được phông chữ. Hãy kiểm tra quyền ghi.",
            "Could not save the font. Check write permissions.",
        ),
        FontError::Duplicate => t(
            lang,
            "Họ phông chữ này đã có trong danh sách.",
            "This font family is already in the list.",
        ),
    }
}
