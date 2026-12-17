//! Hình nền thuộc tài khoản, tách khỏi cache có thể dọn. Chỉ lưu tên tệp hoặc mã mẫu và hiệu ứng trong settings.
use super::Db;
use crate::vault;
use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Effects {
    pub opacity: u8,
    pub brightness: i8,
    pub blur: u8,
}

impl Default for Effects {
    fn default() -> Self {
        Self {
            opacity: 60,
            brightness: 0,
            blur: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    TeaHills,
    Harbour,
    Bamboo,
    Tide,
    Courtyard,
}

impl Preset {
    pub const ALL: [Preset; 5] = [
        Self::TeaHills,
        Self::Harbour,
        Self::Bamboo,
        Self::Tide,
        Self::Courtyard,
    ];

    // SVG đóng gói sẵn, không nhận đường dẫn hoặc SVG từ người dùng.
    pub fn svg(self) -> &'static [u8] {
        match self {
            Self::TeaHills => include_bytes!("../../../../assets/wallpapers/tea-hills.svg"),
            Self::Harbour => include_bytes!("../../../../assets/wallpapers/harbour.svg"),
            Self::Bamboo => include_bytes!("../../../../assets/wallpapers/bamboo.svg"),
            Self::Tide => include_bytes!("../../../../assets/wallpapers/tide.svg"),
            Self::Courtyard => include_bytes!("../../../../assets/wallpapers/courtyard.svg"),
        }
    }

    pub fn from_svg(bytes: &[u8]) -> Option<Self> {
        Self::ALL.into_iter().find(|id| id.svg() == bytes)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    File(String),
    Preset(Preset),
}

#[derive(Serialize, Deserialize)]
struct Metadata {
    #[serde(flatten)]
    source: Source,
    effects: Effects,
}

#[derive(Deserialize)]
struct Legacy {
    jpeg: String,
    effects: Effects,
}

fn valid_name(name: &str) -> bool {
    name.split_once('.').is_some_and(|(hash, ext)| {
        matches!(ext, "jpg" | "enc")
            && hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn file_name(uid: &str, jpeg: &[u8], ext: &str) -> String {
    let hash = Sha256::new()
        .chain_update(uid)
        .chain_update([0])
        .chain_update(jpeg)
        .finalize();
    format!("{hash:x}.{ext}")
}

fn cipher(uid: &str, master: &[u8; 32]) -> Aes256Gcm {
    let key = vault::derive_subkey(master, format!("wallpaper-v1:{uid}").as_bytes());
    Aes256Gcm::new((&key).into())
}

fn pack(uid: &str, jpeg: &[u8], master: Option<[u8; 32]>) -> Result<(String, Vec<u8>), String> {
    if jpeg.is_empty() || jpeg.len() as u64 > MAX_BYTES {
        return Err("Kích thước ảnh không hợp lệ".into());
    }
    if let Some(master) = master {
        let nonce = vault::random_bytes::<12>()?;
        let encrypted = cipher(uid, &master)
            .encrypt(Nonce::from_slice(&nonce), jpeg)
            .map_err(|e| e.to_string())?;
        let mut bytes = nonce.to_vec();
        bytes.extend_from_slice(&encrypted);
        Ok((file_name(uid, jpeg, "enc"), bytes))
    } else if vault::allow_unencrypted_storage() {
        Ok((file_name(uid, jpeg, "jpg"), jpeg.to_vec()))
    } else {
        Err("Không có khoá lưu hình nền".into())
    }
}

fn unpack(
    uid: &str,
    name: &str,
    bytes: Vec<u8>,
    master: Option<[u8; 32]>,
) -> Result<Vec<u8>, String> {
    let (jpeg, ext) = if name.ends_with(".enc") {
        let master = master.ok_or("Thiếu khoá hình nền")?;
        let (nonce, data) = bytes.split_at_checked(12).ok_or("Tệp hình nền bị lỗi")?;
        let plain = cipher(uid, &master)
            .decrypt(Nonce::from_slice(nonce), data)
            .map_err(|e| e.to_string())?;
        (plain, "enc")
    } else {
        (bytes, "jpg")
    };
    if jpeg.len() as u64 > MAX_BYTES || file_name(uid, &jpeg, ext) != name {
        return Err("Tệp hình nền không khớp".into());
    }
    Ok(jpeg)
}

fn setting(conn: &Connection, key: &str) -> Result<Option<String>, String> {
    conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
        r.get(0)
    })
    .optional()
    .map_err(|e| e.to_string())
}

// Chỉ xoá tệp do app tạo, sau khi ghi thành công và không còn nền nào dùng chung.
fn remove_unused(conn: &Connection, dir: &Path, name: &str) {
    if !valid_name(name) {
        return;
    }
    let used = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM settings WHERE key GLOB 'chat_wallpaper:*' AND instr(value, ?1) > 0)",
        [name], |r| r.get::<_, bool>(0));
    if matches!(used, Ok(false)) && fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        let _ = fs::remove_file(dir.join(name));
    }
}

impl Db {
    fn wallpaper_dir(&self) -> Option<PathBuf> {
        let path = self.current_path.lock().ok()?;
        Some(path.as_ref()?.parent()?.join("wallpapers"))
    }

    pub(super) fn wipe_wallpapers(&self) -> Result<(), String> {
        if self.current_owner_uid().is_some() {
            if let Some(dir) = self.wallpaper_dir() {
                match fs::remove_dir_all(dir) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn wallpaper_key(&self, uid: &str, db_gen: u64, tid: Option<&str>) -> Result<String, String> {
        if self.current_db_gen() != db_gen || !self.matches_owner(uid) {
            return Err("Tài khoản đã thay đổi".into());
        }
        Ok(match tid {
            Some(tid) => format!("chat_wallpaper:thread:{tid}"),
            None => "chat_wallpaper:default".into(),
        })
    }

    pub fn wallpaper(
        &self,
        uid: &str,
        db_gen: u64,
        tid: Option<&str>,
    ) -> Result<Option<(Vec<u8>, Effects)>, String> {
        let snapshot = self.with_bg_read(|conn| {
            let key = self.wallpaper_key(uid, db_gen, tid)?;
            setting(conn, &key).map(|raw| (raw, self.wallpaper_dir()))
        })??;
        let (Some(raw), dir) = snapshot else {
            return Ok(None);
        };
        if raw.len() > MAX_BYTES as usize {
            return Err("Dữ liệu ảnh quá lớn".into());
        }
        if let Ok(meta) = serde_json::from_str::<Metadata>(&raw) {
            let file = match meta.source {
                Source::Preset(id) => return Ok(Some((id.svg().to_vec(), meta.effects))),
                Source::File(file) => file,
            };
            let dir = dir.ok_or("Không có thư mục tài khoản")?;
            if !valid_name(&file) || !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                return Err("Đường dẫn hình nền không hợp lệ".into());
            }
            let path = dir.join(&file);
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= MAX_BYTES + 28)
            {
                return Err("Tệp hình nền không hợp lệ".into());
            }
            let mut bytes = Vec::new();
            fs::File::open(path)
                .and_then(|f| f.take(MAX_BYTES + 29).read_to_end(&mut bytes))
                .map_err(|e| e.to_string())?;
            let jpeg = unpack(uid, &file, bytes, vault::load_or_create_master_key())?;
            return Ok(Some((jpeg, meta.effects)));
        }
        // Tương thích bản thử trước đây. Chỉ thay thế nếu chưa có thao tác lưu mới.
        let old: Legacy = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let jpeg = STANDARD.decode(old.jpeg).map_err(|e| e.to_string())?;
        self.write_wallpaper(uid, db_gen, tid, Some((&jpeg, old.effects)), Some(&raw))?;
        Ok(Some((jpeg, old.effects)))
    }

    pub fn set_wallpaper(
        &self,
        uid: &str,
        db_gen: u64,
        tid: Option<&str>,
        data: Option<(&[u8], Effects)>,
    ) -> Result<(), String> {
        self.write_wallpaper(uid, db_gen, tid, data, None)
    }

    fn write_wallpaper(
        &self,
        uid: &str,
        db_gen: u64,
        tid: Option<&str>,
        data: Option<(&[u8], Effects)>,
        expected: Option<&str>,
    ) -> Result<(), String> {
        let key = self.wallpaper_key(uid, db_gen, tid)?;
        // Phiên chỉ có DB trong RAM vẫn dùng được mẫu dựng sẵn và đặt lại nền.
        let dir = self.wallpaper_dir();
        let mut tmp = None;
        let result = (|| -> Result<(), String> {
            // Mã hoá và ghi tệp tạm ngoài khoá SQLite. Không tạo lại thư mục tài khoản đã xoá.
            let meta = if let Some((bytes, effects)) = data {
                let source = if let Some(id) = Preset::from_svg(bytes) {
                    Source::Preset(id)
                } else {
                    let dir = dir.as_deref().ok_or("Không có thư mục tài khoản")?;
                    let (file, bytes) = pack(uid, bytes, vault::load_or_create_master_key())?;
                    self.wallpaper_key(uid, db_gen, tid)?;
                    match fs::create_dir(dir) {
                        Ok(()) => vault::set_dir_mode_0700(dir),
                        Err(e)
                            if e.kind() == std::io::ErrorKind::AlreadyExists
                                && fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) => {}
                        Err(e) => return Err(e.to_string()),
                    }
                    let path = dir.join(format!(
                        "{}.tmp",
                        vault::encode_hex(&vault::random_bytes::<16>()?)
                    ));
                    let mut f = fs::File::create_new(&path).map_err(|e| e.to_string())?;
                    vault::set_file_mode_0600(&path);
                    tmp = Some(path);
                    f.write_all(&bytes)
                        .and_then(|_| f.sync_all())
                        .map_err(|e| e.to_string())?;
                    Source::File(file)
                };
                Some(Metadata { source, effects })
            } else {
                None
            };

            let conn = self.lock()?;
            self.wallpaper_key(uid, db_gen, tid)?;
            let old = setting(&conn, &key)?;
            if expected.is_some() && old.as_deref() != expected {
                return Err("Hình nền đã thay đổi".into());
            }
            if let Some(meta) = &meta {
                let raw = serde_json::to_string(meta).map_err(|e| e.to_string())?;
                if let (Source::File(file), Some(path)) = (&meta.source, &tmp) {
                    fs::rename(path, path.with_file_name(file)).map_err(|e| e.to_string())?;
                }
                if let Err(e) = conn.execute(
                    "INSERT INTO settings (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    rusqlite::params![key, raw],
                ) {
                    if let (Source::File(file), Some(dir)) = (&meta.source, dir.as_deref()) {
                        remove_unused(&conn, dir, file);
                    }
                    return Err(e.to_string());
                }
            } else {
                conn.execute("DELETE FROM settings WHERE key = ?1", [&key])
                    .map_err(|e| e.to_string())?;
            }
            let previous = old.and_then(|s| serde_json::from_str::<Metadata>(&s).ok());
            if let (
                Some(dir),
                Some(Metadata {
                    source: Source::File(file),
                    ..
                }),
            ) = (dir.as_deref(), previous)
            {
                remove_unused(&conn, dir, &file);
            }
            Ok(())
        })();
        if let Some(path) = tmp {
            let _ = fs::remove_file(path);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encrypted_files_are_bound_to_the_account_and_reject_changes() {
        let key = Some([7; 32]);
        let (name, mut bytes) = pack("a", b"test", key).unwrap();
        assert!(valid_name(&name));
        assert!(!valid_name(&format!("../{name}")));
        assert!(!valid_name(&format!("..\\{name}")));
        assert!(!valid_name("photo.jpg"));
        assert_eq!(unpack("a", &name, bytes.clone(), key).unwrap(), b"test");
        assert!(unpack("b", &name, bytes.clone(), key).is_err());
        assert!(unpack("a", &name, bytes.clone(), None).is_err());
        bytes[13] ^= 1;
        assert!(unpack("a", &name, bytes, key).is_err());
    }

    #[test]
    fn wallpaper_preset_roundtrip_and_photo_cleanup() {
        let dir = std::env::temp_dir().join(format!(
            "zalux-wallpaper-{}",
            vault::encode_hex(&vault::random_bytes::<8>().unwrap())
        ));
        let db = Db::open_for_account(&dir, "123").unwrap();
        let g = db.current_db_gen();
        let root = dir.join("accounts/123/wallpapers");
        let key = "chat_wallpaper:default";
        let fx = Effects {
            opacity: 80,
            brightness: -25,
            blur: 4,
        };
        let preset = Some((Preset::TeaHills.svg(), fx));
        db.set_wallpaper("123", g, None, preset).unwrap();
        assert!(!root.exists());
        let raw = db.setting(key).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&raw).unwrap(),
            serde_json::json!({"preset":"tea_hills","effects":fx})
        );
        assert_eq!(
            db.wallpaper("123", g, None).unwrap(),
            Some((Preset::TeaHills.svg().to_vec(), fx))
        );
        let photo = Some((b"photo".as_slice(), fx));
        let chat = Some("chat");
        db.set_wallpaper("123", g, chat, photo).unwrap();
        db.set_wallpaper("123", g, None, photo).unwrap();
        db.set_wallpaper("123", g, chat, preset).unwrap();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        db.set_wallpaper("123", g, None, preset).unwrap();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        db.set_wallpaper("123", g, chat, None).unwrap();
        assert_eq!(db.wallpaper("123", g, chat).unwrap(), None);
        db.set_setting(key, &raw.replace("tea_hills", "../unknown"));
        assert!(db.wallpaper("123", g, None).is_err());

        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }
}
