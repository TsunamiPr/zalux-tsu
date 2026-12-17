//! Phông giao diện đã thêm vào Zalux, dùng chung giữa các cửa sổ và tài khoản.
use std::{
    borrow::Cow,
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    sync::{Mutex, RwLock},
};

use gpui::{SharedString, TextSystem};
use sha2::{Digest, Sha256};
use ttf_parser::{name_id, Face};

const MAX_BYTES: usize = 8 * 1024 * 1024;
// GPUI giữ các phông đã đăng ký cho đến khi thoát. Không nạp lặp lại khi chọn lại.
const SESSION_BYTES: usize = 32 * 1024 * 1024;
static REGISTERED: Mutex<Vec<(String, usize)>> = Mutex::new(Vec::new());
static FAMILY: RwLock<Option<SharedString>> = RwLock::new(None);

pub(crate) fn family() -> Option<SharedString> {
    FAMILY.read().ok()?.clone()
}

// "custom" là bản sao custom.ttf từ phiên bản đầu của trình chọn phông.
pub(crate) fn is_custom(key: &str) -> bool {
    key == "custom"
        || key
            .strip_prefix("custom:")
            .is_some_and(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn saved_path(dir: &Path, key: &str) -> Result<std::path::PathBuf, FontError> {
    if !is_custom(key) {
        return Err(FontError::Invalid);
    }
    let id = key.strip_prefix("custom:").unwrap_or("custom");
    Ok(dir.join(format!("{id}.ttf")))
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Choice {
    pub key: String,
    pub name: String,
}

// Chỉ quét lần đầu mở menu, trên luồng nền. Không giữ byte hoặc đăng ký tất cả
// các phông với GPUI khi khởi động.
pub(crate) fn choices(dir: &Path) -> Vec<Choice> {
    let Ok(files) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<_> = files
        .flatten()
        .filter_map(|file| {
            if !file.file_type().ok()?.is_file() {
                return None;
            }
            let filename = file.file_name();
            let stem = filename.to_str()?.strip_suffix(".ttf")?;
            let key = if stem == "custom" {
                "custom".to_owned()
            } else {
                format!("custom:{stem}")
            };
            is_custom(&key).then(|| (file.metadata().and_then(|m| m.modified()).ok(), key))
        })
        .collect();
    files.sort();
    let mut result = Vec::new();
    for (_, key) in files {
        if let Ok(font) = FontFile::saved(dir, &key) {
            if font.builtin().is_none()
                && !result
                    .iter()
                    .any(|c: &Choice| c.name.eq_ignore_ascii_case(&font.name))
            {
                result.push(Choice {
                    key,
                    name: font.name,
                });
            }
        }
    }
    result
}

#[derive(Debug, PartialEq)]
pub(crate) enum FontError {
    Invalid,
    TooLarge,
    SessionFull,
    Io,
    Duplicate,
    Save,
}

pub(crate) struct FontFile {
    bytes: Vec<u8>,
    pub key: String,
    pub name: String,
    legacy_name: Option<String>,
    pub missing_vietnamese: bool,
}

impl FontFile {
    pub fn read(path: &Path) -> Result<Self, FontError> {
        if !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("ttf"))
            || !path.is_file()
        {
            return Err(FontError::Invalid);
        }
        let file = File::open(path).map_err(|_| FontError::Io)?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| FontError::Io)?;
        if bytes.len() > MAX_BYTES {
            return Err(FontError::TooLarge);
        }
        if !bytes.starts_with(&[0, 1, 0, 0]) && !bytes.starts_with(b"true") {
            return Err(FontError::Invalid);
        }
        let face = Face::parse(&bytes, 0).map_err(|_| FontError::Invalid)?;
        let mut alphabet = ('A'..='Z').chain('a'..='z').chain('0'..='9').chain([' ']);
        if face.tables().glyf.is_none() || !alphabet.all(|c| face.glyph_index(c).is_some()) {
            return Err(FontError::Invalid);
        }
        // DirectWrite và fontdb có thể chọn hai tên khác nhau trong cùng một tệp.
        let family = |id| {
            face.names()
                .into_iter()
                .filter(|n| n.name_id == id && n.is_unicode() && n.name.len() <= 512)
                .filter_map(|n| n.to_string())
                .filter(|s| !s.trim().is_empty() && !s.contains(char::is_control))
                .min_by_key(|s| !s.is_ascii())
        };
        let legacy_name = family(name_id::FAMILY);
        let name = family(name_id::TYPOGRAPHIC_FAMILY)
            .or_else(|| legacy_name.clone())
            .ok_or(FontError::Invalid)?;
        let missing_vietnamese = "ăâđêôơưàáãèéìíòóõùúýĩũĂÂĐÊÔƠƯÀÁÃÈÉÌÍÒÓÕÙÚÝĨŨ"
            .chars()
            .chain('Ạ'..='ỹ')
            .any(|c| face.glyph_index(c).is_none());
        Ok(Self {
            key: format!("custom:{:x}", Sha256::digest(&bytes)),
            bytes,
            name,
            legacy_name,
            missing_vietnamese,
        })
    }

    pub fn builtin(&self) -> Option<&'static str> {
        if self.name.eq_ignore_ascii_case("Inter") {
            Some("inter")
        } else if self.name.eq_ignore_ascii_case("Be Vietnam Pro") {
            Some("be_vietnam_pro")
        } else {
            None
        }
    }

    pub fn saved(dir: &Path, key: &str) -> Result<Self, FontError> {
        let path = saved_path(dir, key)?;
        if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
            return Err(FontError::Io);
        }
        let font = Self::read(&path)?;
        if key != "custom" && font.key != key {
            return Err(FontError::Invalid);
        }
        Ok(font)
    }

    pub fn register(mut self, text: &TextSystem) -> Result<Self, FontError> {
        let mut fonts = REGISTERED.lock().map_err(|_| FontError::Invalid)?;
        if !fonts.iter().any(|(hash, _)| hash == &self.key) {
            if fonts.iter().map(|(_, n)| n).sum::<usize>() + self.bytes.len() > SESSION_BYTES {
                return Err(FontError::SessionFull);
            }
            text.add_fonts(vec![Cow::Owned(self.bytes.clone())])
                .map_err(|_| FontError::Invalid)?;
            fonts.push((self.key.clone(), self.bytes.len()));
        }
        drop(fonts);
        let names = text.all_font_names();
        if !names.contains(&self.name) {
            self.name = self
                .legacy_name
                .take()
                .filter(|n| names.contains(n))
                .ok_or(FontError::Invalid)?;
        }
        Ok(self)
    }

    pub fn activate(&self) {
        *FAMILY.write().unwrap_or_else(|err| err.into_inner()) = Some(self.name.clone().into());
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        let path = saved_path(dir, &self.key).map_err(|_| std::io::ErrorKind::InvalidInput)?;
        if Self::saved(dir, &self.key).is_ok() {
            return Ok(());
        }
        fs::create_dir_all(dir)?;
        let temp = dir.join(format!(
            ".custom-{}-{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros()
        ));
        let mut file = File::create_new(&temp)?;
        let result = file.write_all(&self.bytes).and_then(|_| file.sync_all());
        drop(file);
        let result = result.and_then(|_| fs::rename(&temp, path));
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}

pub(crate) fn directory() -> std::path::PathBuf {
    crate::system::window_state::shell_data_dir().join("fonts")
}

pub(crate) fn startup_font() -> Option<FontFile> {
    let key = crate::system::window_state::settings().font_family;
    if !is_custom(&key) {
        return None;
    }
    FontFile::saved(&directory(), &key).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zalux-font-{tag}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn import_keeps_internal_family_when_original_is_removed() {
        let dir = temp("copy");
        let source = dir.join("không-phải-tên-phông.TTF");
        fs::write(
            &source,
            include_bytes!("../../../assets/fonts/BeVietnamPro-Regular.ttf"),
        )
        .unwrap();
        let font = FontFile::read(&source).unwrap();
        assert_eq!(font.name, "Be Vietnam Pro");
        assert!(!font.missing_vietnamese);
        fs::remove_file(source).unwrap();
        font.save(&dir).unwrap();
        let saved = FontFile::saved(&dir, &font.key).unwrap();
        assert_eq!(saved.name, font.name);
        assert_eq!(saved.bytes, font.bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_invalid_and_large_fonts_without_replacing_last_good_copy() {
        let dir = temp("reject");
        let path = dir.join("input.ttf");
        let src = include_bytes!("../../../assets/fonts/Inter-Regular.ttf");
        fs::write(&path, src).unwrap();
        let original = FontFile::read(&path).unwrap();
        original.save(&dir).unwrap();
        fs::write(&path, &src[..64]).unwrap();
        assert!(matches!(FontFile::read(&path), Err(FontError::Invalid)));
        File::create(&path)
            .unwrap()
            .set_len(MAX_BYTES as u64 + 1)
            .unwrap();
        assert!(matches!(FontFile::read(&path), Err(FontError::TooLarge)));
        assert_eq!(FontFile::saved(&dir, &original.key).unwrap().name, "Inter");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn imported_families_survive_reselection_and_skip_duplicates_and_corrupt_copies() {
        let dir = temp("list");
        let file = dir.join("input.ttf");
        // Đổi tên trong dữ liệu kiểm thử, không cần thêm phông mới vào kho mã.
        let mut fonts = Vec::new();
        for family in ["TestA", "TestB"] {
            let mut bytes = include_bytes!("../../../assets/fonts/Inter-Regular.ttf").to_vec();
            let utf16 = |s: &str| {
                s.encode_utf16()
                    .flat_map(u16::to_be_bytes)
                    .collect::<Vec<_>>()
            };
            let original = utf16("Inter");
            let replacement = utf16(family);
            while let Some(index) = bytes.windows(original.len()).position(|w| w == original) {
                bytes[index..index + original.len()].copy_from_slice(&replacement);
            }
            fs::write(&file, bytes).unwrap();
            let font = FontFile::read(&file).unwrap();
            assert_eq!(font.name, family);
            font.save(&dir).unwrap();
            font.save(&dir).unwrap();
            fonts.push(font);
        }
        fs::remove_file(file).unwrap();
        let list = choices(&dir);
        assert_eq!(list.len(), 2);
        for font in &fonts {
            assert!(list
                .iter()
                .any(|entry| entry.key == font.key && entry.name == font.name));
            assert_eq!(FontFile::saved(&dir, &font.key).unwrap().bytes, font.bytes);
        }
        fs::write(saved_path(&dir, &fonts[0].key).unwrap(), &fonts[1].bytes).unwrap();
        assert_eq!(
            choices(&dir),
            [Choice {
                key: fonts[1].key.clone(),
                name: fonts[1].name.clone()
            }]
        );
        assert!(saved_path(&dir, "custom:../bad").is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
