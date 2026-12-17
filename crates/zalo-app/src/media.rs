//! Quản lý tệp đính kèm, hình ảnh, thumbnail và tải lên theo phân đoạn trong hội thoại.
//!
//! Các điểm vào chính:
//! - `thread_media()` → `{photos:[{url,thumb,href,type}], files:[{title,href,size,description}]}`
//! - `photo_thumb()` → đường dẫn file JPEG đã scale (cache `<data_dir>/thumbs`)
//! - `send_file()` → upload chunk 2MB lên `tt-files` (`photo_original/upload` cho
//!   ảnh, `asyncfile/upload` cho file/video) rồi gửi `photo_original/send` /
//!   `asyncfile/msg`; phát `upload-progress` từng chunk.
//! - `send_voice()` → WAV PCM → Opus 16k mono (zalo-media); upload voice còn TODO
//!   (cần xác định container + endpoint `message/voice/upload`).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::core::AppCore;

/// Khử trùng tải HTTP đồng thời cho cùng 1 URL ảnh (bubble + lightbox + trùng avatar).
fn photo_raw_lock(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 2048 {
        guard.retain(|_, v| Arc::strong_count(v) > 1);
    }
    guard
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Kiểm tra nhanh magic bytes có phải định dạng chuẩn mà crate `image` giải mã trực tiếp
/// (JPEG / PNG / WebP / GIF / BMP) hay không — bỏ qua bước giải mã & nén lại PNG cực chậm.
fn is_native_image_bytes(b: &[u8]) -> bool {
    if b.len() < 12 {
        return false;
    }
    // JPEG
    if b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF {
        return true;
    }
    // PNG
    if &b[..8] == b"\x89PNG\r\n\x1a\n" {
        return true;
    }
    // WebP (RIFF....WEBP)
    if &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return true;
    }
    // GIF
    if &b[..6] == b"GIF89a" || &b[..6] == b"GIF87a" {
        return true;
    }
    // BMP
    if &b[..2] == b"BM" {
        return true;
    }
    false
}

/// Ghi `DynamicImage` ra PNG với chế độ nén nhanh (`CompressionType::Fast` + `FilterType::Sub`):
/// nhanh gấp 8–15× so với `save_with_format(ImageFormat::Png)` mặc định.
fn encode_fast_png_bytes(img: &image::DynamicImage) -> Result<Vec<u8>, String> {
    use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
    use image::ImageEncoder as _;

    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = Vec::with_capacity((w as usize * h as usize).min(2 * 1024 * 1024));
    let enc = PngEncoder::new_with_quality(&mut out, CompressionType::Fast, PngFilter::Sub);
    enc.write_image(&rgba, w, h, image::ExtendedColorType::Rgba8)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

/// Giới hạn kích thước tệp ảnh tải về bộ nhớ đệm.
const MAX_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_THUMB_WIDTH: u32 = 560;
const MIN_THUMB_WIDTH: u32 = 120;
const MAX_THUMB_WIDTH: u32 = 2400;

/// Kích thước mỗi mảnh tải lên (`up_file` chunk 2 MB).
pub const UPLOAD_CHUNK_BYTES: usize = 2 * 1024 * 1024;
/// Giới hạn file gửi — TODO verify với `settings.features.sharefile` của session
/// (hiện là giá trị bảo thủ thường gặp ở client Zalo).
pub const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_VIDEO_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_VOICE_BYTES: u64 = 5 * 1024 * 1024;

/// Thông báo lỗi trả về khi định dạng tệp hợp lệ nhưng luồng tải lên trực tiếp chưa hỗ trợ.
/// Giữ chuỗi ổn định để test offline + script kiểm tra đúng nhánh.
pub const UPLOAD_CAPTURE_TODO: &str = "chưa có capture upload (up_file/media_store) — xem docs/protocol-map.md §7.6 TODO capture acc phụ";

/// Metadata gom cụm nhiều ảnh thành một album (`groupLayoutId`, `totalItemInGroup`, `idInGroup`),
/// giúp các thiết bị nhận hiển thị nhóm ảnh gửi cùng lúc trong một khung album thống nhất.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhotoGroupMeta {
    pub group_layout_id: String,
    pub id_in_group: usize,
    pub total_item_in_group: usize,
}

/// Metadata chuẩn Zalo PC khi gửi một thư mục nén `.zip` qua `asyncfile/msg` (`fType = 2`,
/// `fdata = {"type":1,"cntImg":...,"total":...,"ver":2,"suffix":"[ZaloPC_Folder]"}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderSendMeta {
    pub total_files: usize,
    pub image_count: usize,
    /// Thư mục gốc trên máy người gửi (lưu vào `local_files` để bấm mở ngay thư mục gốc).
    pub source_dir: Option<PathBuf>,
}

/// Chuỗi JSON `fdata` chuẩn Zalo PC cho tin nhắn thư mục (`fType = 2`).
pub fn build_folder_fdata(total_files: usize, image_count: usize) -> String {
    json!({
        "type": 1,
        "cntImg": image_count,
        "total": total_files,
        "ver": 2,
        "suffix": "[ZaloPC_Folder]",
    })
    .to_string()
}

/// Kiểm tra đường dẫn tệp có phải ảnh tĩnh gom được vào cụm album (không gồm GIF/video).
pub fn is_groupable_image_path(path: &str) -> bool {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "bmp" | "heic" | "heif" | "avif" | "jxl"
    )
}

/// Loại file gửi (nhận dạng theo đuôi, không sniff content).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadKind {
    Image,
    Video,
    Voice,
    File,
}

impl UploadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            UploadKind::Image => "image",
            UploadKind::Video => "video",
            UploadKind::Voice => "voice",
            UploadKind::File => "file",
        }
    }

    pub fn size_limit(self) -> u64 {
        match self {
            UploadKind::Image => MAX_IMAGE_BYTES,
            UploadKind::Video => MAX_VIDEO_BYTES,
            UploadKind::Voice => MAX_VOICE_BYTES,
            UploadKind::File => MAX_FILE_BYTES,
        }
    }
}

/// Kế hoạch upload đã validate local: loại, dung lượng, md5 toàn file + từng
/// chunk 2MB, kích thước ảnh (nếu là ảnh).
#[derive(Debug, Clone)]
pub struct UploadPlan {
    pub kind: UploadKind,
    pub size: u64,
    pub chunks: u64,
    pub md5: String,
    pub chunk_md5: Vec<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
}

impl AppCore {
    /// Thư mục cache ảnh hiển thị riêng cho tài khoản hiện tại (`accounts/<uid>/thumbs`).
    pub fn account_thumbs_dir(&self) -> PathBuf {
        self.account_data_dir().join("thumbs")
    }

    /// Thư mục kho tệp/media cục bộ riêng cho tài khoản hiện tại (`accounts/<uid>/files`).
    pub fn account_files_dir(&self) -> PathBuf {
        self.account_data_dir().join("files")
    }

    /// Ảnh/video + file + link trong một hội thoại (đọc từ SQLite local trên blocking pool
    /// với index `idx_messages_thread_ts_id`, không chặn luồng Tokio hay UI).
    pub async fn thread_media(&self, thread_id: &str) -> Result<Value, String> {
        let db = self.db.clone();
        let data_dir = self.data_dir.clone();
        let tid = thread_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Value, String> {
            let rows = db.with_read(
                |conn| -> Result<Vec<(String, String, String, i64, String, String)>, String> {
                    let mut out: Vec<(String, String, String, i64, String, String)> = Vec::new();
                    let queries = [
                        // 1) Ảnh & Video riêng biệt — tin nhắn chữ không bao giờ đẩy video/ảnh cũ khỏi kho lưu trữ.
                        "SELECT COALESCE(msg_type,''), text, COALESCE(content,''), ts,
                                COALESCE(msg_id,''), COALESCE(cli_msg_id,'')
                         FROM messages
                         WHERE thread_id=?1
                           AND msg_type IN ('chat.photo','chat.doodle','chat.video.msg','chat.video','chat.video.live.msg')
                           AND COALESCE(trashed,0)=0 AND COALESCE(hidden,0)=0
                         ORDER BY ts DESC, id DESC LIMIT 3000",
                        // 2) Tệp tin riêng biệt.
                        "SELECT COALESCE(msg_type,''), text, COALESCE(content,''), ts,
                                COALESCE(msg_id,''), COALESCE(cli_msg_id,'')
                         FROM messages
                         WHERE thread_id=?1
                           AND msg_type IN ('share.file','chat.file')
                           AND COALESCE(trashed,0)=0 AND COALESCE(hidden,0)=0
                         ORDER BY ts DESC, id DESC LIMIT 1500",
                        // 3) Liên kết / thẻ web (cả tin có URL lẫn thẻ recommended/webcontent/link).
                        "SELECT COALESCE(msg_type,''), text, COALESCE(content,''), ts,
                                COALESCE(msg_id,''), COALESCE(cli_msg_id,'')
                         FROM messages
                         WHERE thread_id=?1
                           AND COALESCE(trashed,0)=0 AND COALESCE(hidden,0)=0
                           AND msg_type NOT IN ('chat.delete','chat.undo','chat.photo','chat.doodle','chat.video.msg','chat.video','chat.video.live.msg','share.file','chat.file')
                           AND (
                               msg_type IN ('chat.recommended','chat.list.action','chat.webcontent','chat.webcontent.v2','chat.link')
                               OR text LIKE '%http://%'
                               OR text LIKE '%https://%'
                           )
                         ORDER BY ts DESC, id DESC LIMIT 1000",
                    ];
                    for sql in queries {
                        let mut stmt = conn.prepare_cached(sql).map_err(|e| e.to_string())?;
                        let iter = stmt
                            .query_map(rusqlite::params![tid], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                    r.get::<_, i64>(3)?,
                                    r.get::<_, String>(4)?,
                                    r.get::<_, String>(5)?,
                                ))
                            })
                            .map_err(|e| e.to_string())?;
                        out.extend(iter.flatten());
                    }
                    Ok(out)
                },
            )??;
            let mut val = media_from_rows_with_meta(rows, Some(&data_dir));
            // Ưu tiên tra cứu kho `local_files` theo tài khoản (không trùng tên chéo nhóm/tài khoản).
            if let Some(arr) = val.get_mut("files").and_then(|x| x.as_array_mut()) {
                for item in arr.iter_mut() {
                    let href = item.get("href").and_then(|x| x.as_str()).unwrap_or("");
                    if href.is_empty() {
                        continue;
                    }
                    let fk = media_file_key(href);
                    if let Some(lf) = db.lookup_local_file(&fk) {
                        item["synced"] = json!(true);
                        item["local_path"] = json!(lf.local_path);
                    }
                }
            }
            Ok(val)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// File đã tải về máy cho một (title, href) — ưu tiên tra cứu kho riêng tài khoản (`local_files`),
    /// fallback thư mục `downloads/` cũ để tương thích êm với dữ liệu đã tải trước đó.
    /// Lưu ánh xạ một thư mục đã giải nén trên máy vào `local_files` (`kind = "folder"`).
    pub fn register_local_folder(
        &self,
        thread_id: &str,
        url: &str,
        folder_name: &str,
        local_dir: &Path,
        size_bytes: u64,
    ) {
        let fk = media_file_key(url);
        if fk.is_empty() || !local_dir.is_dir() {
            return;
        }
        let abs = std::fs::canonicalize(local_dir).unwrap_or_else(|_| local_dir.to_path_buf());
        let now = now_ms();
        self.db.upsert_local_file(&crate::db::LocalFileRow {
            file_key: fk,
            thread_id: thread_id.trim().to_string(),
            msg_id: String::new(),
            kind: "folder".to_string(),
            file_name: folder_name.to_string(),
            local_path: abs.to_string_lossy().to_string(),
            size_bytes,
            downloaded_at: now,
            last_accessed_at: now,
        });
    }

    pub fn saved_file(&self, title: &str, href: &str) -> Option<String> {
        let fk = media_file_key(href);
        if let Some(row) = self.db.lookup_local_file(&fk) {
            return Some(row.local_path);
        }
        local_saved_path(&self.data_dir, title, href)
    }

    /// Đường dẫn file JSON lưu ánh xạ URL → bản đã lưu ngoài kho nội bộ (Save-As,
    /// Downloads, thư mục người dùng chọn, folder giải nén) theo từng tài khoản.
    /// `uid` tường minh để tác vụ nền không ghi nhầm tài khoản sau khi đăng xuất/đổi acc.
    fn saved_file_records_path(&self, uid: &str) -> PathBuf {
        let uid = uid.trim();
        if !uid.is_empty() {
            if let Some(dir) = crate::db::account_dir(&self.data_dir, uid) {
                return dir.join("saved_files.json");
            }
        }
        self.account_data_dir().join("saved_files.json")
    }

    /// Nạp lại các bản ghi đã lưu ngoài kho; bỏ entry nếu file/thư mục không còn tồn tại.
    pub fn load_saved_file_records(&self, uid: &str) -> std::collections::HashMap<String, String> {
        let Ok(raw) = std::fs::read_to_string(self.saved_file_records_path(uid)) else {
            return Default::default();
        };
        let map: std::collections::HashMap<String, String> =
            serde_json::from_str(&raw).unwrap_or_default();
        map.into_iter()
            .filter(|(u, p)| !u.trim().is_empty() && !p.trim().is_empty() && Path::new(p).exists())
            .collect()
    }

    /// Ghi nhớ đường dẫn đã lưu cho `url` (ghi bền qua restart/đăng nhập lại).
    /// Read-modify-write được tuần tự hoá để nhiều ảnh album lưu xong cùng lúc không mất entry.
    pub fn remember_saved_file_record(&self, uid: &str, url: &str, local_path: &str) {
        let url = url.trim();
        let local_path = local_path.trim();
        if url.is_empty() || local_path.is_empty() {
            return;
        }
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        let _guard = LOCK.get_or_init(|| std::sync::Mutex::new(())).lock().ok();
        let path = self.saved_file_records_path(uid);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
            crate::vault::set_dir_mode_0700(dir);
        }
        let mut map: std::collections::HashMap<String, String> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        // Dọn entry cũ có file đã bị xoá/di chuyển để file JSON không phình vô hạn.
        map.retain(|_, p| Path::new(p).exists());
        map.insert(url.to_string(), local_path.to_string());
        let Ok(raw) = serde_json::to_string(&map) else {
            return;
        };
        let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
        if std::fs::write(&tmp, raw).is_ok() {
            crate::vault::set_file_mode_0600(&tmp);
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    /// Tải ảnh gốc tối ưu tốc độ (zero re-encode cho JPEG/PNG/WebP/GIF/BMP) và lưu cache đĩa
    /// riêng cho tài khoản tại `accounts/<uid>/thumbs/<key>-orig.bin`.
    ///
    /// - Một lần tải HTTP dùng chung cho mọi kích thước (bubble 960px, sidebar 160px, lightbox gốc)
    ///   nhờ lưu nguyên byte nén gốc thay vì giải mã → resize Lanczos3 → nén lại PNG 5MB.
    /// - Ảnh định dạng lạ (`.jxl` / `.avif` / `.heic`) được giải mã 1 lần rồi lưu dạng Fast-PNG.
    /// - Khử trùng đồng thời per-URL để tránh tải trùng khi nhiều widget cùng yêu cầu.
    pub async fn photo_raw(&self, url: &str) -> Result<Vec<u8>, String> {
        let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
        if parsed.scheme() != "https" {
            return Err("chỉ tải ảnh https".into());
        }
        if !photo_host_allowed(parsed.host_str().unwrap_or("")) {
            return Err("host ảnh không hợp lệ".into());
        }
        if parsed.path().ends_with("/default") {
            return Err("avatar mặc định trống".into());
        }

        let dir = self.account_thumbs_dir();
        let legacy_dir = self.data_dir.join("thumbs");
        let key = cache_key(url, 0);
        let legacy_key = legacy_cache_key(url, 0);
        let cache_path = dir.join(format!("{key}-orig.bin"));
        let legacy_acct_path = dir.join(format!("{legacy_key}-orig.bin"));

        // Fast-path đọc thẳng từ cache SHA-256 của tài khoản; fallback đọc khoá `DefaultHasher` cũ
        // hoặc thư mục `thumbs/` cũ để không mất cache ảnh đã tải trước khi nâng cấp.
        for cand in [&cache_path, &legacy_acct_path] {
            if let Ok(bytes) = tokio::fs::read(cand).await {
                if !bytes.is_empty() {
                    return Ok(bytes);
                }
            }
        }
        if legacy_dir != dir {
            for k in [&key, &legacy_key] {
                let legacy_path = legacy_dir.join(format!("{k}-orig.bin"));
                if let Ok(bytes) = tokio::fs::read(&legacy_path).await {
                    if !bytes.is_empty() {
                        return Ok(bytes);
                    }
                }
            }
        }

        let lock = photo_raw_lock(&key);
        let _guard = lock.lock().await;

        // Re-check sau khi lấy lock phòng trường hợp request song song vừa tải xong.
        for cand in [&cache_path, &legacy_acct_path] {
            if let Ok(bytes) = tokio::fs::read(cand).await {
                if !bytes.is_empty() {
                    return Ok(bytes);
                }
            }
        }

        let _ = tokio::fs::create_dir_all(&dir).await;

        let client = self.http_client()?;
        let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("tải ảnh: HTTP {}", resp.status()));
        }
        let raw = read_body_capped(resp, MAX_BYTES)
            .await
            .map_err(|e| format!("tải ảnh: {e}"))?;
        if raw.is_empty() {
            return Err("ảnh rỗng hoặc quá lớn".into());
        }

        // Nhánh siêu nhanh (99% ảnh JPEG/PNG/WebP/GIF): trả & cache nguyên byte gốc, 0 re-encode!
        let final_bytes: Vec<u8> = if is_native_image_bytes(&raw) {
            raw.to_vec()
        } else {
            // Codec đặc biệt (.jxl / .avif / .heic): giải mã 1 lần sang Fast-PNG.
            let dir_bg = dir.clone();
            let key_bg = key.clone();
            let raw_vec = raw.to_vec();
            tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
                let tmp = dir_bg.join(format!("{key_bg}-{}.src", nonce()));
                std::fs::write(&tmp, &raw_vec).map_err(|e| e.to_string())?;
                let decoded = decode_any_image(&tmp);
                let _ = std::fs::remove_file(&tmp);
                let img = decoded?;
                encode_fast_png_bytes(&img)
            })
            .await
            .map_err(|e| e.to_string())??
        };

        // Ghi cache đĩa atomic (lỗi ghi đĩa không làm fail việc hiển thị ảnh).
        let tmp_out = dir.join(format!("{key}-{}.bin.tmp", nonce()));
        if tokio::fs::write(&tmp_out, &final_bytes).await.is_ok() {
            if tokio::fs::rename(&tmp_out, &cache_path).await.is_err() {
                let _ = tokio::fs::remove_file(&tmp_out).await;
            }
        }

        Ok(final_bytes)
    }

    /// Tải ảnh Zalo, scale bằng pure-Rust `image`, cache `<data_dir>/thumbs`.
    ///
    /// Chỉ cho phép **https** + host CDN Zalo (`.zdn.vn`/`.zadn.vn`) để tránh SSRF.
    /// Trả về đường dẫn tệp PNG thumbnail đã thu phóng trong bộ nhớ đệm.
    pub async fn photo_thumb(&self, url: &str, width: u32) -> Result<PathBuf, String> {
        let w = normalize_width(width);
        let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
        if parsed.scheme() != "https" {
            return Err("chỉ tải ảnh https".into());
        }
        if !photo_host_allowed(parsed.host_str().unwrap_or("")) {
            return Err("host ảnh không hợp lệ".into());
        }
        if parsed.path().ends_with("/default") {
            return Err("avatar mặc định trống".into());
        }

        let dir = self.account_thumbs_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let key = cache_key(url, w);
        let legacy_key = legacy_cache_key(url, w);
        // PNG để giữ alpha (ảnh JXL/PNG có alpha không lưu được JPEG).
        let out = dir.join(format!("{key}-{w}.png"));
        if let Ok(md) = std::fs::metadata(&out) {
            if md.len() > 0 {
                return Ok(out);
            }
        }
        let legacy_out = dir.join(format!("{legacy_key}-{w}.png"));
        if let Ok(md) = std::fs::metadata(&legacy_out) {
            if md.len() > 0 {
                return Ok(legacy_out);
            }
        }

        let client = self.http_client()?;
        let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("tải ảnh: HTTP {}", resp.status()));
        }
        let bytes = read_body_capped(resp, MAX_BYTES)
            .await
            .map_err(|e| format!("tải ảnh: {e}"))?;

        let tmp = dir.join(format!("{key}-{w}-{}.src", nonce()));
        std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;

        let out_tmp = dir.join(format!("{key}-{w}-{}.png.tmp", nonce()));
        let tmp_for_task = tmp.clone();
        let out_for_task = out_tmp.clone();
        // Decode/scale ảnh trên blocking pool bằng pure-Rust `image` + `jxl-oxide` (hỗ trợ đầy đủ
        // PNG/JPEG/WebP/GIF/BMP và JPEG XL `.jxl` từ CDN Zalo; fallback `ffmpeg` cho codec lạ, 0 GTK/GDK).
        // Không bao giờ upscale ảnh gốc nhỏ hơn `w` để tránh làm mờ ảnh avatar/cover khi mở lightbox.
        let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let img = decode_any_image(&tmp_for_task)?;
            let final_img = if img.width() <= w {
                img
            } else {
                let filter = if w <= 256 {
                    image::imageops::FilterType::Triangle
                } else {
                    image::imageops::FilterType::CatmullRom
                };
                img.resize(w, u32::MAX, filter)
            };
            let png = encode_fast_png_bytes(&final_img)?;
            std::fs::write(&out_for_task, png).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?;

        let _ = std::fs::remove_file(&tmp);
        if let Err(e) = res {
            let _ = std::fs::remove_file(&out_tmp);
            return Err(e);
        }

        // Rename atomic để request đồng thời không đọc file dở.
        std::fs::rename(&out_tmp, &out).map_err(|e| e.to_string())?;
        Ok(out)
    }

    /// Tải và cache nguyên gốc dải sprite sticker động (`sprite?eid={id}&size=130`) không nén/resize
    /// để giữ đủ các khung hình ngang (`frames = width / height`). Trả `(path, width, height)`.
    pub async fn sticker_sprite_raw(&self, id: i64) -> Result<(PathBuf, u32, u32), String> {
        if id <= 0 {
            return Err("sticker id không hợp lệ".into());
        }
        let dir = self.account_thumbs_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        for ext in ["webp", "png"] {
            let existing = dir.join(format!("stk-sprite-{id}.{ext}"));
            if let Ok(md) = std::fs::metadata(&existing) {
                if md.len() > 0 {
                    if let Ok((w, h)) = image::image_dimensions(&existing) {
                        return Ok((existing, w, h));
                    }
                }
            }
        }
        let url = format!("https://zalo-api.zadn.vn/api/emoticon/sprite?eid={id}&size=130");
        let client = self.http_client()?;
        let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("sprite HTTP {}", resp.status()));
        }
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let bytes = read_body_capped(resp, MAX_BYTES)
            .await
            .map_err(|e| format!("sprite: {e}"))?;
        if bytes.is_empty() {
            return Err("sprite rỗng".into());
        }
        let ext = if ctype.contains("webp")
            || (bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
        {
            "webp"
        } else {
            "png"
        };
        let out = dir.join(format!("stk-sprite-{id}.{ext}"));
        let tmp = dir.join(format!("stk-sprite-{id}-{}.{ext}", nonce()));
        // Đọc kích thước trực tiếp từ magic bytes trong RAM (tránh `image_dimensions(&tmp)` lỗi khi đuôi `.tmp`).
        let dims = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .map_err(|e| e.to_string())?
            .into_dimensions()
            .map_err(|e| e.to_string());
        match dims {
            Ok((w, h)) if w > 0 && h > 0 => {
                std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
                std::fs::rename(&tmp, &out).map_err(|e| e.to_string())?;
                Ok((out, w, h))
            }
            Ok(_) => Err("kích thước sprite không hợp lệ".into()),
            Err(e) => Err(e),
        }
    }

    /// Lưu nguyên vẹn một media Zalo về máy ("Lưu về máy" trong menu tin nhắn).
    /// Tải và lưu tệp/media vào kho cục bộ theo tài khoản (`accounts/<uid>/files/<thread>/<key>/<name>`).
    /// - Không giới hạn dung lượng 32MB (stream trực tiếp từng chunk 64KB ra đĩa, hỗ trợ file hàng trăm MB/GB).
    /// - Giữ NGUYÊN tên file gốc sạch đẹp trong thư mục con `<key_12>/` để không bao giờ ghi đè/mở nhầm bản cũ.
    /// - Ghi chỉ mục vào bảng SQLite `local_files` để đồng bộ trạng thái & quản lý dung lượng theo hội thoại.
    pub async fn save_for_thread(
        &self,
        thread_id: &str,
        msg_id: &str,
        kind: &str,
        url: &str,
        file_name: &str,
    ) -> Result<PathBuf, String> {
        let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
        if parsed.scheme() != "https" {
            return Err("chỉ lưu link https".into());
        }
        if !photo_host_allowed(parsed.host_str().unwrap_or("")) {
            return Err("host media không hợp lệ".into());
        }

        let fk = media_file_key(url);
        if let Some(existing) = self.db.lookup_local_file(&fk) {
            // #84: cache lookup phải kiểm tra file còn tồn tại và > 0 byte — file rác
            // (đứt ngang giữa chừng / HTML lỗi CDN) được cache trước đây sẽ làm video
            // không phát vĩnh viễn; bỏ entry hỏng để tải lại ngay bên dưới.
            let valid = std::fs::metadata(&existing.local_path)
                .map(|md| md.len() > 0)
                .unwrap_or(false);
            if valid {
                return Ok(PathBuf::from(existing.local_path));
            }
            self.db.delete_local_file_entry(&fk);
        }

        let name = sanitize_download_name(file_name, parsed.path());
        if name.is_empty() {
            return Err("tên file không hợp lệ".into());
        }
        let thread_seg = sanitize_thread_dir(thread_id);
        let key_seg = short_key_hash(&fk);
        let legacy_key_seg = legacy_short_key_hash(&fk);
        let dest_dir = self.account_files_dir().join(&thread_seg).join(&key_seg);
        let legacy_dest_path = self
            .account_files_dir()
            .join(&thread_seg)
            .join(&legacy_key_seg)
            .join(&name);
        let (final_path, size_bytes) = if let Ok(md) = std::fs::metadata(&legacy_dest_path) {
            if md.len() > 0 {
                (legacy_dest_path, md.len())
            } else {
                let p = dest_dir.join(&name);
                let sz = self.stream_download_to_path(url, &p).await?;
                (p, sz)
            }
        } else {
            let dest_path = dest_dir.join(&name);
            let sz = if let Ok(md) = std::fs::metadata(&dest_path) {
                if md.len() > 0 {
                    md.len()
                } else {
                    self.stream_download_to_path(url, &dest_path).await?
                }
            } else {
                self.stream_download_to_path(url, &dest_path).await?
            };
            (dest_path, sz)
        };

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let resolved_kind = if kind.trim().is_empty() {
            infer_media_kind(&name, parsed.path())
        } else {
            kind.trim()
        };
        self.db.upsert_local_file(&crate::db::LocalFileRow {
            file_key: fk,
            thread_id: thread_id.trim().to_string(),
            msg_id: msg_id.trim().to_string(),
            kind: resolved_kind.to_string(),
            file_name: name,
            local_path: final_path.to_string_lossy().to_string(),
            size_bytes,
            downloaded_at: now,
            last_accessed_at: now,
        });

        Ok(final_path)
    }

    /// Giữ chữ ký cũ tương thích mọi caller: lưu vào kho tài khoản hiện tại (không giới hạn 32MB).
    pub async fn save_original(&self, url: &str, file_name: &str) -> Result<PathBuf, String> {
        self.save_for_thread("", "", "", url, file_name).await
    }

    /// #84: buộc tải lại media — xoá entry cache (`local_files`) + các file cache
    /// nội bộ của `file_key` rồi gọi lại `save_for_thread`. Dùng cho nút "Tải lại"
    /// trên lightbox video khi cache/file rác làm phát thất bại.
    pub async fn force_redownload_media(
        &self,
        thread_id: &str,
        msg_id: &str,
        kind: &str,
        url: &str,
        file_name: &str,
    ) -> Result<PathBuf, String> {
        let fk = media_file_key(url);
        let root = self.account_files_dir();
        let mut cache_dirs: Vec<PathBuf> = Vec::new();

        if let Some(existing) = self.db.lookup_local_file(&fk) {
            let path = PathBuf::from(&existing.local_path);
            // Thư mục thực tế đang giữ file là nguồn chuẩn — không phụ thuộc
            // `thread_id` caller truyền vào (có thể rỗng/khác hội thoại gốc).
            if let Some(parent) = path.parent() {
                if parent.starts_with(&root) && parent != root {
                    cache_dirs.push(parent.to_path_buf());
                }
            }
            // Xoá file trước; lỗi thật (bị khoá/quyền) phải báo lên caller và giữ
            // nguyên DB entry để lần retry sau còn dọn đúng đường dẫn.
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("không xoá được cache video cũ: {e}")),
            }
            // Thư mục key legacy/thread cũ (nếu khác thư mục hiện tại).
            let mut owners: Vec<&str> = vec![existing.thread_id.as_str(), thread_id];
            owners.sort_unstable();
            owners.dedup();
            for owner in owners {
                let thread_seg = sanitize_thread_dir(owner);
                for key in [short_key_hash(&fk), legacy_short_key_hash(&fk)] {
                    let dir = root.join(&thread_seg).join(key);
                    if dir.is_dir() && !cache_dirs.iter().any(|d| d == &dir) {
                        cache_dirs.push(dir);
                    }
                }
            }
        } else {
            // Không có entry DB: vẫn dọn vị trí mà `save_for_thread` sẽ ghi tới.
            let thread_seg = sanitize_thread_dir(thread_id);
            for key in [short_key_hash(&fk), legacy_short_key_hash(&fk)] {
                let dir = root.join(&thread_seg).join(key);
                if dir.is_dir() {
                    cache_dirs.push(dir);
                }
            }
        }

        for dir in cache_dirs {
            // Nếu xoá thất bại (file bị khoá/không quyền) phải báo lên caller —
            // không âm thầm để `save_for_thread` trả lại file rác đã cache (#84).
            if let Err(e) = std::fs::remove_dir_all(&dir) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!("không xoá được cache video cũ: {e}"));
                }
            }
        }
        self.db.delete_local_file_entry(&fk);
        self.save_for_thread(thread_id, msg_id, kind, url, file_name)
            .await
    }

    /// Xuất (Save As) tệp/media ra đường dẫn do người dùng chọn (ví dụ `~/Downloads/...`):
    /// - Hỗ trợ `data:image/<mime>;base64,...` (ví dụ mã QR chuyển khoản offline) ghi thẳng ra đĩa không cần mạng.
    /// - Nếu file đã tồn tại trong kho tài khoản (`local_files`), copy tức thì (0 tốn mạng).
    /// - Nếu chưa có, stream trực tiếp từ CDN Zalo ra đường dẫn đích (không giới hạn 32MB).
    /// - TUYỆT ĐỐI KHÔNG ghi đè đường dẫn kho nội bộ trong `local_files` bằng đường dẫn xuất ra ngoài
    ///   (`dest_path` ngoài `accounts/<uid>/files/`), tránh làm gãy liên kết nội bộ khi người dùng xoá/di chuyển file ở Downloads.
    pub async fn export_media_to_path(
        &self,
        thread_id: &str,
        url: &str,
        dest_path: &Path,
    ) -> Result<PathBuf, String> {
        if let Some((_, bytes)) = decode_data_image_uri(url) {
            if let Some(parent) = dest_path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let tmp = dest_path.with_extension(format!("part.{}", nonce()));
            if let Err(e) = tokio::fs::write(&tmp, &bytes).await {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e.to_string());
            }
            if let Err(e) = tokio::fs::rename(&tmp, dest_path).await {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e.to_string());
            }
            return Ok(dest_path.to_path_buf());
        }
        let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
        if parsed.scheme() != "https" {
            return Err("chỉ lưu link https".into());
        }
        if !photo_host_allowed(parsed.host_str().unwrap_or("")) {
            return Err("host media không hợp lệ".into());
        }
        if let Some(parent) = dest_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }
        let fk = media_file_key(url);
        let mut copied_size: Option<u64> = None;
        if let Some(existing) = self.db.lookup_local_file(&fk) {
            let src = PathBuf::from(&existing.local_path);
            if src.is_file() {
                if src != dest_path {
                    let tmp = dest_path.with_extension(format!("part.{}", nonce()));
                    tokio::fs::copy(&src, &tmp)
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Err(e) = tokio::fs::rename(&tmp, dest_path).await {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        return Err(e.to_string());
                    }
                }
                copied_size = std::fs::metadata(dest_path).ok().map(|m| m.len());
            }
        }
        let size_bytes = match copied_size {
            Some(sz) => sz,
            None => self.stream_download_to_path(url, dest_path).await?,
        };

        // Chỉ ghi vào `local_files` nếu đích nằm ngay trong kho nội bộ `accounts/<uid>/files/`;
        // đường dẫn xuất ra ngoài ("Save As") không bao giờ được ghi đè đường dẫn kho quản lý nội bộ.
        let files_root = self.account_files_dir();
        if dest_path.starts_with(&files_root) {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let fname = dest_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let kind = infer_media_kind(&fname, parsed.path());
            self.db.upsert_local_file(&crate::db::LocalFileRow {
                file_key: fk,
                thread_id: thread_id.trim().to_string(),
                msg_id: String::new(),
                kind: kind.to_string(),
                file_name: fname,
                local_path: dest_path.to_string_lossy().to_string(),
                size_bytes,
                downloaded_at: now,
                last_accessed_at: now,
            });
        }

        Ok(dest_path.to_path_buf())
    }

    /// Tải nguyên vẹn media Zalo vào thư mục đích `dir` (streaming không giới hạn 32MB),
    /// hoặc giải mã trực tiếp `data:image/<mime>;base64,...` (như mã QR chuyển khoản offline).
    pub(crate) async fn save_original_to_dir(
        &self,
        url: &str,
        file_name: &str,
        dir: &Path,
    ) -> Result<PathBuf, String> {
        if let Some((ext, bytes)) = decode_data_image_uri(url) {
            tokio::fs::create_dir_all(dir)
                .await
                .map_err(|e| e.to_string())?;
            let fallback = format!("image.{ext}");
            let mut name = sanitize_download_name(file_name, &fallback);
            if name.is_empty() {
                name = fallback;
            }
            let out = dir.join(&name);
            tokio::fs::write(&out, &bytes)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(out);
        }
        let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
        if parsed.scheme() != "https" {
            return Err("chỉ lưu link https".into());
        }
        if !photo_host_allowed(parsed.host_str().unwrap_or("")) {
            return Err("host media không hợp lệ".into());
        }

        let name = sanitize_download_name(file_name, parsed.path());
        if name.is_empty() {
            return Err("tên file không hợp lệ".into());
        }
        let out = dir.join(&name);
        if let Ok(md) = std::fs::metadata(&out) {
            if md.len() > 0 {
                return Ok(out);
            }
        }
        let _ = self.stream_download_to_path(url, &out).await?;
        Ok(out)
    }

    /// Stream trực tiếp từng chunk từ CDN Zalo ra file `.part` trên đĩa rồi rename atomic:
    /// - Không nạp cả file vào RAM (hỗ trợ tệp/video nặng hàng trăm MB / GB).
    /// - Không timeout tổng 90s; chỉ timeout 60s nếu kết nối đứng im không nhận được chunk mới.
    async fn stream_download_to_path(&self, url: &str, dest_path: &Path) -> Result<u64, String> {
        use tokio::io::AsyncWriteExt as _;

        let parent = dest_path
            .parent()
            .ok_or_else(|| "đường dẫn đích không hợp lệ".to_string())?;
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;

        let cookie_hdr = self
            .session_parts()
            .ok()
            .map(|p| p.cookies.trim().to_string())
            .unwrap_or_default();
        let client = zalo_core::proxy::client_builder()
            .connect_timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| e.to_string())?;
        let mut req = client
            .get(url)
            .header("Referer", "https://chat.zalo.me/")
            .header(
                "User-Agent",
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) ZaloPC/26.0 Chrome/126.0.0.0 Safari/537.36",
            );
        if !cookie_hdr.is_empty() {
            req = req.header("Cookie", cookie_hdr);
        }
        let mut resp = req.send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("tải media: HTTP {}", resp.status()));
        }
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if let Err(reason) = validate_media_content_type(dest_path, &ct) {
            return Err(reason);
        }

        let tmp = parent.join(format!(".{}.part", nonce()));
        let file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| e.to_string())?;
        let mut writer = tokio::io::BufWriter::with_capacity(64 * 1024, file);
        let mut total: u64 = 0;
        let mut head_buf: Vec<u8> = Vec::with_capacity(32);

        loop {
            let next_chunk = match tokio::time::timeout(Duration::from_secs(60), resp.chunk()).await
            {
                Ok(chunk) => chunk,
                Err(_) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return Err("quá thời gian chờ dữ liệu tải xuống".to_string());
                }
            };
            match next_chunk {
                Ok(Some(chunk)) => {
                    if head_buf.len() < 32 {
                        let need = 32 - head_buf.len();
                        let take = need.min(chunk.len());
                        head_buf.extend_from_slice(&chunk[..take]);
                    }
                    if let Err(e) = writer.write_all(&chunk).await {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        return Err(e.to_string());
                    }
                    total = total.saturating_add(chunk.len() as u64);
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return Err(e.to_string());
                }
            }
        }
        if let Err(e) = writer.flush().await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.to_string());
        }
        drop(writer);
        if let Err(reason) = validate_downloaded_media_header(dest_path, &head_buf, total) {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(reason);
        }
        if let Err(e) = tokio::fs::rename(&tmp, dest_path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.to_string());
        }
        Ok(total)
    }

    /// Tự động di chuyển (1 lần, an toàn) các tệp đã tải trong `downloads/` cũ khớp với hội thoại
    /// trong `zalo-lite.db` vào đúng thư mục riêng `accounts/<uid>/files/<thread_id>/<key>/<tên_gốc>`
    /// và ghi chỉ mục `local_files`. Sau khi chuyển, bấm Mở thư mục của hội thoại nào sẽ mở đúng
    /// thư mục riêng của hội thoại đó.
    pub fn migrate_legacy_downloads(&self) -> usize {
        self.migrate_legacy_downloads_with_map(None).0
    }

    fn migrate_legacy_downloads_with_map(
        &self,
        precomputed_map: Option<&HashMap<String, (String, String)>>,
    ) -> (usize, Option<HashMap<String, (String, String)>>) {
        if self.current_uid().is_none() {
            return (0, None);
        }
        let legacy_dl = self.data_dir.join("downloads");
        if !legacy_dl.is_dir() {
            return (0, None);
        }
        let entries: Vec<std::fs::DirEntry> = match std::fs::read_dir(&legacy_dl) {
            Ok(rd) => rd.flatten().filter(|e| e.path().is_file()).collect(),
            Err(_) => return (0, None),
        };
        if entries.is_empty() {
            return (0, None);
        }
        let owned_map;
        let name_map = match precomputed_map {
            Some(m) => m,
            None => {
                owned_map = self.build_legacy_download_thread_map();
                &owned_map
            }
        };
        if name_map.is_empty() {
            return (0, precomputed_map.is_none().then(|| HashMap::new()));
        }
        let files_root = self.account_files_dir();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let mut moved = 0usize;

        for ent in entries {
            let src = ent.path();
            let name = ent.file_name().to_string_lossy().to_string();
            let Some((tid, href)) = name_map.get(&name) else {
                continue;
            };
            let fk = if !href.is_empty() {
                media_file_key(href)
            } else {
                format!("legacy://{tid}/{name}")
            };
            let thread_seg = sanitize_thread_dir(tid);
            let key_seg = short_key_hash(&fk);
            let dest_dir = files_root.join(&thread_seg).join(&key_seg);
            if std::fs::create_dir_all(&dest_dir).is_err() {
                continue;
            }
            let dest = dest_dir.join(&name);
            let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
            let ok = if dest.is_file() && std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0) > 0 {
                // Đã có bản tại đích → xoá bản trùng ở `downloads/` cũ.
                let _ = std::fs::remove_file(&src);
                true
            } else if std::fs::rename(&src, &dest).is_ok() {
                true
            } else if std::fs::copy(&src, &dest).is_ok() {
                let _ = std::fs::remove_file(&src);
                true
            } else {
                false
            };
            if ok {
                let kind = infer_media_kind(&name, href);
                self.db.upsert_local_file(&crate::db::LocalFileRow {
                    file_key: fk,
                    thread_id: tid.clone(),
                    msg_id: String::new(),
                    kind: kind.to_string(),
                    file_name: name,
                    local_path: dest.to_string_lossy().to_string(),
                    size_bytes: sz,
                    downloaded_at: now,
                    last_accessed_at: now,
                });
                moved += 1;
            }
        }
        (moved, None)
    }

    /// Pha 1 siêu nhanh (`< 5ms`): đọc ngay dung lượng ổ đĩa, dung lượng DB SQLite và chỉ mục
    /// `local_files` (chạy trên `bg_read_conn`, không đi bộ cây `thumbs/` hay `downloads/`)
    /// để Modal Quản lý dung lượng hiển thị tức thì ngay cả trên Windows NTFS có nhiều ảnh đệm.
    pub fn storage_summary_fast(&self) -> AccountStorageSummary {
        let acc_dir = self.account_data_dir();
        let uid = self.current_uid().unwrap_or_default();
        let (disk_total_bytes, disk_free_bytes) = disk_space_of(&acc_dir);
        let db_path = acc_dir.join("zalo-lite.db");
        let db_bytes = file_len(&db_path)
            + file_len(&acc_dir.join("zalo-lite.db-wal"))
            + file_len(&acc_dir.join("zalo-lite.db-shm"));
        let thumbs_dir = self.account_thumbs_dir();
        let files_root = self.account_files_dir();
        let legacy_dl = self.data_dir.join("downloads");

        let mut by_thread: HashMap<String, ThreadStorageRow> = HashMap::new();
        let mut thread_samples: HashMap<String, Vec<(u64, String)>> = HashMap::new();
        let mut files_bytes: u64 = 0;
        let mut files_count: usize = 0;

        for row in self.db.list_local_files() {
            let p = PathBuf::from(&row.local_path);
            if !p.starts_with(&files_root) {
                continue;
            }
            let actual = row.size_bytes;
            let tid = if row.thread_id.trim().is_empty() {
                "_general".to_string()
            } else {
                row.thread_id.clone()
            };
            let folder_hint = files_root
                .join(sanitize_thread_dir(&tid))
                .to_string_lossy()
                .to_string();
            let nm = if !row.file_name.is_empty() {
                row.file_name.clone()
            } else {
                p.file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            };
            files_bytes = files_bytes.saturating_add(actual);
            files_count += 1;
            let entry = by_thread.entry(tid.clone()).or_insert_with(|| ThreadStorageRow {
                thread_id: tid.clone(),
                image_bytes: 0,
                file_bytes: 0,
                image_count: 0,
                file_count: 0,
                total_bytes: 0,
                sample_files: Vec::new(),
                folder_path: folder_hint.clone(),
            });
            if matches!(row.kind.as_str(), "image" | "video") {
                entry.image_bytes = entry.image_bytes.saturating_add(actual);
                entry.image_count += 1;
            } else {
                entry.file_bytes = entry.file_bytes.saturating_add(actual);
                entry.file_count += 1;
            }
            entry.total_bytes = entry.image_bytes.saturating_add(entry.file_bytes);
            if !nm.is_empty() {
                thread_samples.entry(tid).or_default().push((actual, nm));
            }
        }

        for (tid, mut items) in thread_samples {
            items.sort_by(|a, b| b.0.cmp(&a.0));
            if let Some(row) = by_thread.get_mut(&tid) {
                row.sample_files = items.into_iter().take(3).map(|(_, n)| n).collect();
            }
        }
        let mut threads: Vec<ThreadStorageRow> = by_thread.into_values().collect();
        threads.sort_by(|a, b| b.total_bytes.cmp(&a.total_bytes));

        AccountStorageSummary {
            account_uid: uid,
            disk_total_bytes,
            disk_free_bytes,
            db_bytes,
            wallpaper_bytes: dir_usage(&acc_dir.join("wallpapers"), false).0,
            thumbs_bytes: 0,
            thumbs_count: 0,
            files_bytes,
            files_count,
            legacy_bytes: 0,
            legacy_count: 0,
            legacy_samples: Vec::new(),
            legacy_dir: legacy_dl.to_string_lossy().to_string(),
            thumbs_dir: thumbs_dir.to_string_lossy().to_string(),
            threads,
        }
    }

    /// Thống kê dung lượng chi tiết của tài khoản hiện tại + dung lượng ổ đĩa:
    /// - Chỉ xây `build_legacy_download_thread_map()` tối đa 1 lần duy nhất nếu `downloads/` có tệp.
    /// - Gộp toàn bộ cache ảnh xem trước (`accounts/<uid>/thumbs` + `thumbs/` cũ) vào 1 mục rõ ràng.
    pub fn storage_summary(&self) -> AccountStorageSummary {
        let legacy_dl = self.data_dir.join("downloads");
        let legacy_has_files = legacy_dl.is_dir()
            && std::fs::read_dir(&legacy_dl)
                .ok()
                .map(|mut rd| {
                    rd.any(|e| {
                        e.ok()
                            .and_then(|x| x.file_type().ok())
                            .is_some_and(|ft| ft.is_file())
                    })
                })
                .unwrap_or(false);
        let legacy_name_map: Option<HashMap<String, (String, String)>> = if legacy_has_files {
            let map = self.build_legacy_download_thread_map();
            let _ = self.migrate_legacy_downloads_with_map(Some(&map));
            Some(map)
        } else {
            None
        };
        let acc_dir = self.account_data_dir();
        let uid = self.current_uid().unwrap_or_default();
        let (disk_total_bytes, disk_free_bytes) = disk_space_of(&acc_dir);

        // 1. Dung lượng SQLite DB (luôn được bảo vệ, không bị xoá khi dọn file)
        let db_path = acc_dir.join("zalo-lite.db");
        let db_bytes = file_len(&db_path)
            + file_len(&acc_dir.join("zalo-lite.db-wal"))
            + file_len(&acc_dir.join("zalo-lite.db-shm"));

        // 2. Cache ảnh xem trước (`accounts/<uid>/thumbs` + `thumbs/` cũ — đều là ảnh đệm tự sinh)
        let thumbs_dir = self.account_thumbs_dir();
        let legacy_th = self.data_dir.join("thumbs");
        let (acc_th_b, acc_th_c) = dir_usage(&thumbs_dir, false);
        let (leg_th_b, leg_th_c) = if legacy_th != thumbs_dir {
            dir_usage(&legacy_th, true)
        } else {
            (0, 0)
        };
        let thumbs_bytes = acc_th_b.saturating_add(leg_th_b);
        let thumbs_count = acc_th_c + leg_th_c;

        // 3. Kho tệp & media theo từng hội thoại (chỉ tính trong `accounts/<uid>/files/` +
        //    các tệp `downloads/` cũ khớp được hội thoại trong `zalo-lite.db`).
        let files_root = self.account_files_dir();
        let mut by_thread: HashMap<String, ThreadStorageRow> = HashMap::new();
        let mut thread_samples: HashMap<String, Vec<(u64, String)>> = HashMap::new();
        let mut tracked_paths: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        let mut files_bytes: u64 = 0;
        let mut files_count: usize = 0;

        let mut add_thread_file =
            |tid: String, kind: &str, name: String, sz: u64, folder_hint: String| {
                files_bytes = files_bytes.saturating_add(sz);
                files_count += 1;
                let entry = by_thread.entry(tid.clone()).or_insert_with(|| ThreadStorageRow {
                    thread_id: tid.clone(),
                    image_bytes: 0,
                    file_bytes: 0,
                    image_count: 0,
                    file_count: 0,
                    total_bytes: 0,
                    sample_files: Vec::new(),
                    folder_path: folder_hint.clone(),
                });
                if entry.folder_path.is_empty() && !folder_hint.is_empty() {
                    entry.folder_path = folder_hint;
                }
                if matches!(kind, "image" | "video") {
                    entry.image_bytes = entry.image_bytes.saturating_add(sz);
                    entry.image_count += 1;
                } else {
                    entry.file_bytes = entry.file_bytes.saturating_add(sz);
                    entry.file_count += 1;
                }
                entry.total_bytes = entry.image_bytes.saturating_add(entry.file_bytes);
                if !name.is_empty() {
                    thread_samples.entry(tid).or_default().push((sz, name));
                }
            };

        for row in self.db.list_local_files() {
            let p = PathBuf::from(&row.local_path);
            if !p.starts_with(&files_root) {
                continue;
            }
            let actual = match std::fs::metadata(&p) {
                Ok(md) if md.is_file() => md.len(),
                _ => continue,
            };
            tracked_paths.insert(p.clone());
            let tid = if row.thread_id.trim().is_empty() {
                "_general".to_string()
            } else {
                row.thread_id.clone()
            };
            let folder_hint = files_root
                .join(sanitize_thread_dir(&tid))
                .to_string_lossy()
                .to_string();
            let nm = if !row.file_name.is_empty() {
                row.file_name.clone()
            } else {
                p.file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            };
            add_thread_file(tid, &row.kind, nm, actual, folder_hint);
        }

        // Quét bổ sung mọi file nằm trong `accounts/<uid>/files/<tid>/` chưa có trong `local_files`.
        if let Ok(rd) = std::fs::read_dir(&files_root) {
            for ent in rd.flatten() {
                let Ok(ft) = ent.file_type() else {
                    continue;
                };
                if !ft.is_dir() {
                    continue;
                }
                let tdir = ent.path();
                let tid = ent.file_name().to_string_lossy().to_string();
                let folder_hint = tdir.to_string_lossy().to_string();
                let mut stack = vec![tdir];
                while let Some(cur) = stack.pop() {
                    if let Ok(sub) = std::fs::read_dir(&cur) {
                        for item in sub.flatten() {
                            let Ok(ift) = item.file_type() else {
                                continue;
                            };
                            let p = item.path();
                            if ift.is_dir() {
                                stack.push(p);
                            } else if ift.is_file() && !tracked_paths.contains(&p) {
                                let sz = item.metadata().map(|m| m.len()).unwrap_or(0);
                                let name = item.file_name().to_string_lossy().to_string();
                                let kind = infer_media_kind(&name, &name);
                                add_thread_file(tid.clone(), kind, name, sz, folder_hint.clone());
                            }
                        }
                    }
                }
            }
        }

        // 4. Quét `downloads/` cũ: tái sử dụng bảng ánh xạ đã dựng (0% quét DB lặp lần 2).
        let mut legacy_bytes: u64 = 0;
        let mut legacy_count: usize = 0;
        let mut legacy_samples_raw: Vec<(u64, String)> = Vec::new();
        if let Some(ref name_to_thread) = legacy_name_map {
            let legacy_dl_str = legacy_dl.to_string_lossy().to_string();
            if let Ok(rd) = std::fs::read_dir(&legacy_dl) {
                for ent in rd.flatten() {
                    let Ok(ft) = ent.file_type() else {
                        continue;
                    };
                    if !ft.is_file() {
                        continue;
                    }
                    let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
                    let name = ent.file_name().to_string_lossy().to_string();
                    let kind = infer_media_kind(&name, &name);
                    if let Some((tid, _)) = name_to_thread.get(&name) {
                        add_thread_file(tid.clone(), kind, name, sz, legacy_dl_str.clone());
                    } else {
                        legacy_bytes = legacy_bytes.saturating_add(sz);
                        legacy_count += 1;
                        legacy_samples_raw.push((sz, name));
                    }
                }
            }
        }

        for (tid, mut items) in thread_samples {
            items.sort_by(|a, b| b.0.cmp(&a.0));
            if let Some(row) = by_thread.get_mut(&tid) {
                row.sample_files = items.into_iter().take(3).map(|(_, n)| n).collect();
            }
        }
        legacy_samples_raw.sort_by(|a, b| b.0.cmp(&a.0));
        let legacy_samples: Vec<String> = legacy_samples_raw
            .into_iter()
            .take(3)
            .map(|(_, n)| n)
            .collect();

        let mut threads: Vec<ThreadStorageRow> = by_thread.into_values().collect();
        threads.sort_by(|a, b| b.total_bytes.cmp(&a.total_bytes));

        AccountStorageSummary {
            account_uid: uid,
            disk_total_bytes,
            disk_free_bytes,
            db_bytes,
            wallpaper_bytes: dir_usage(&acc_dir.join("wallpapers"), false).0,
            thumbs_bytes,
            thumbs_count,
            files_bytes,
            files_count,
            legacy_bytes,
            legacy_count,
            legacy_samples,
            legacy_dir: legacy_dl.to_string_lossy().to_string(),
            thumbs_dir: thumbs_dir.to_string_lossy().to_string(),
            threads,
        }
    }

    /// Xây bảng ánh xạ `tên_file_sanitized -> (thread_id, href)` từ bảng `messages` để nhận diện
    /// & di chuyển chính xác các tệp đã tải trong `downloads/` cũ về đúng thư mục riêng từng hội thoại.
    fn build_legacy_download_thread_map(&self) -> HashMap<String, (String, String)> {
        let mut map: HashMap<String, (String, String)> = HashMap::new();
        let rows: Vec<(String, String, String)> = self
            .db
            .with_bg_read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT thread_id, COALESCE(text,''), COALESCE(content,'')
                     FROM (
                         SELECT thread_id, text, content, msg_type
                         FROM messages
                         ORDER BY ts DESC, id DESC LIMIT 25000
                     )
                     WHERE msg_type IN ('chat.file','share.file','chat.photo','chat.doodle','chat.video.msg','chat.video','chat.gif')",
                )?;
                let it = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?;
                Ok::<_, rusqlite::Error>(it.flatten().collect())
            })
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();

        for (tid, text, content) in rows {
            if tid.trim().is_empty() {
                continue;
            }
            let c = serde_json::from_str::<Value>(&content).unwrap_or(Value::Null);
            let href = c.get("href").and_then(|x| x.as_str()).unwrap_or("");
            let thumb = c.get("thumb").and_then(|x| x.as_str()).unwrap_or("");
            let title = c
                .get("title")
                .and_then(|x| x.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&text);

            for url_cand in [href, thumb] {
                if url_cand.is_empty() {
                    continue;
                }
                let url_path = url::Url::parse(url_cand)
                    .ok()
                    .map(|u| u.path().to_string())
                    .unwrap_or_default();
                let by_title = sanitize_download_name(title, &url_path);
                if !by_title.is_empty() {
                    map.entry(by_title)
                        .or_insert_with(|| (tid.clone(), url_cand.to_string()));
                }
                if let Some(seg) = url_path.rsplit('/').next().filter(|s| !s.is_empty()) {
                    let by_seg = sanitize_download_name(seg, &url_path);
                    if !by_seg.is_empty() {
                        map.entry(by_seg)
                            .or_insert_with(|| (tid.clone(), url_cand.to_string()));
                    }
                }
            }
        }
        map
    }

    /// Dọn dữ liệu tệp/ảnh theo danh sách hội thoại đã chọn (+ tuỳ chọn dọn cache ảnh & tệp cũ chưa gán).
    /// TUYỆT ĐỐI chỉ xoá file/cache trên đĩa — KHÔNG xoá tin nhắn hay hội thoại trong `zalo-lite.db`.
    pub fn clear_account_storage(
        &self,
        thread_ids: &[String],
        scope: &str,
        clear_thumbs: bool,
        clear_legacy: bool,
    ) -> (usize, u64) {
        let mut removed: usize = 0;
        let mut freed: u64 = 0;

        let kind_filter = match scope {
            "images" => Some("images"),
            "files" => Some("files"),
            _ => None,
        };

        // Map `"_general"` sang cả `""` lẫn `"_general"` trong DB.
        let mut db_tids: Vec<String> = Vec::new();
        for t in thread_ids {
            if t == "_general" {
                db_tids.push(String::new());
                db_tids.push("_general".to_string());
            } else {
                db_tids.push(t.clone());
            }
        }

        let files_root = self.account_files_dir();
        let deleted_rows =
            self.db
                .delete_local_files_for_threads(&db_tids, kind_filter, Some(&files_root));
        for (lp, fallback_sz) in deleted_rows {
            let p = PathBuf::from(&lp);
            // Bảo vệ tuyệt đối tệp người dùng tự lưu ra ngoài (vd ~/Downloads): chỉ xoá trong `accounts/<uid>/files/`.
            if !p.starts_with(&files_root) {
                continue;
            }
            let sz = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(fallback_sz);
            if std::fs::remove_file(&p).is_ok() {
                removed += 1;
                freed = freed.saturating_add(sz);
                prune_empty_parents(&p, &files_root);
            }
        }

        // Quét xoá bổ sung file nằm trong `accounts/<uid>/files/<tid>/` chưa có trong `local_files`.
        for tid in thread_ids {
            let tdir = files_root.join(sanitize_thread_dir(tid));
            if !tdir.is_dir() {
                continue;
            }
            let (r, f) = remove_matching_files_in_dir(&tdir, kind_filter);
            removed += r;
            freed = freed.saturating_add(f);
            prune_empty_dir_tree(&tdir);
        }

        // Xoá các tệp trong `downloads/` cũ thuộc các hội thoại đã chọn (hoặc chưa gán khi `clear_legacy`).
        let legacy_dl = self.data_dir.join("downloads");
        if legacy_dl.is_dir() && (!thread_ids.is_empty() || clear_legacy) {
            let selected_set: std::collections::HashSet<&str> =
                thread_ids.iter().map(String::as_str).collect();
            let name_to_thread = self.build_legacy_download_thread_map();
            if let Ok(rd) = std::fs::read_dir(&legacy_dl) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if !p.is_file() {
                        continue;
                    }
                    let name = ent.file_name().to_string_lossy().to_string();
                    let k = infer_media_kind(&name, &name);
                    let kind_ok = match kind_filter {
                        Some("images") => matches!(k, "image" | "video"),
                        Some("files") => !matches!(k, "image" | "video"),
                        _ => true,
                    };
                    let should_del = match name_to_thread.get(&name) {
                        Some((tid, _)) => kind_ok && selected_set.contains(tid.as_str()),
                        None => clear_legacy,
                    };
                    if should_del {
                        let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
                        if std::fs::remove_file(&p).is_ok() {
                            removed += 1;
                            freed = freed.saturating_add(sz);
                        }
                    }
                }
            }
        }

        if clear_thumbs {
            let (r, f) = clear_dir_files(&self.account_thumbs_dir(), false);
            removed += r;
            freed = freed.saturating_add(f);
            let legacy_th = self.data_dir.join("thumbs");
            if legacy_th != self.account_thumbs_dir() {
                let (r2, f2) = clear_dir_files(&legacy_th, true);
                removed += r2;
                freed = freed.saturating_add(f2);
            }
        }

        (removed, freed)
    }

    /// Gửi file/ảnh (A1 thật): upload chunk 2MB lên `up_file` rồi gửi message
    /// `photo_original/send` (ảnh) hoặc `asyncfile/msg` (file/video).
    /// Sử dụng cặp endpoint tải lên theo mảnh và chốt bản tin:
    /// (`/api/message/asyncfile/upload|msg`, `/api/message/photo_original/upload|send`).
    pub async fn send_file(&self, thread_id: &str, path: &str) -> Result<Value, String> {
        self.send_file_with_caption(thread_id, path, "").await
    }

    /// Gửi ảnh/tệp kèm tuỳ chọn chữ chú thích (`desc` của Zalo `photo_original/send`).
    pub async fn send_file_with_caption(
        &self,
        thread_id: &str,
        path: &str,
        caption: &str,
    ) -> Result<Value, String> {
        self.send_file_with_options(thread_id, path, caption, None).await
    }

    /// Gửi ảnh/tệp kèm chú thích và tuỳ chọn metadata gom cụm ảnh (`PhotoGroupMeta`).
    pub async fn send_file_with_options(
        &self,
        thread_id: &str,
        path: &str,
        caption: &str,
        photo_group: Option<&PhotoGroupMeta>,
    ) -> Result<Value, String> {
        self.send_file_internal(thread_id, path, caption, photo_group, None)
            .await
    }

    /// Gửi thư mục đã nén `.zip` với đúng metadata thư mục Zalo PC (`fType = 2`, `fdata`).
    pub async fn send_folder(
        &self,
        thread_id: &str,
        zip_path: &str,
        folder: &FolderSendMeta,
    ) -> Result<Value, String> {
        self.send_file_internal(thread_id, zip_path, "", None, Some(folder))
            .await
    }

    async fn send_file_internal(
        &self,
        thread_id: &str,
        path: &str,
        caption: &str,
        photo_group: Option<&PhotoGroupMeta>,
        folder: Option<&FolderSendMeta>,
    ) -> Result<Value, String> {
        let p = std::path::PathBuf::from(path);
        let p_plan = p.clone();
        let plan = tokio::task::spawn_blocking(move || plan_upload(&p_plan))
            .await
            .map_err(|e| format!("lập kế hoạch gửi tệp: {e}"))??;
        if plan.kind == UploadKind::Voice {
            return Err("file âm thanh: dùng send_voice".into());
        }
        let parts = self.session_parts()?;
        let guard = self.session_guard_for_uid(parts.uid.clone());
        let up = self.upload_chunks(thread_id, &p, &plan, &parts).await?;
        self.send_uploaded_message(
            thread_id,
            &p,
            &plan,
            &up,
            &parts,
            &guard,
            caption,
            photo_group,
            folder,
        )
        .await
    }

    /// Upload từng chunk 2MB: multipart `chunkContent` + `params` mã hoá ở query.
    async fn upload_chunks(
        &self,
        thread_id: &str,
        path: &std::path::Path,
        plan: &UploadPlan,
        parts: &crate::core::SessionParts,
    ) -> Result<Value, String> {
        use tokio::io::AsyncReadExt as _;
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|e| format!("không đọc được file: {e}"))?;
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        let is_group = self.is_group(thread_id);
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["file"])
            .unwrap_or_else(|| "https://tt-files-wpa.chat.zalo.me".to_string());
        let base = if is_group { "/api/group" } else { "/api/message" };
        let up_path = if plan.kind == UploadKind::Image {
            format!("{base}/photo_original/upload")
        } else {
            format!("{base}/asyncfile/upload")
        };
        let type_param = if is_group { "11" } else { "2" };
        let upload_id = upload_id(thread_id);
        let client_id = now_ms();
        let ua = parts
            .ctx
            .user_agent
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(zalo_core::context::DEFAULT_USER_AGENT);
        let client = self.upload_http_client()?;
        let mut last = json!({});
        let mut buf = vec![0u8; UPLOAD_CHUNK_BYTES];
        let mut chunk_idx = 0usize;
        loop {
            // Đọc luồng từng khối 2 MB thay vì nạp cả tệp 1 GB vào RAM
            let mut filled = 0usize;
            while filled < UPLOAD_CHUNK_BYTES {
                let n = file
                    .read(&mut buf[filled..])
                    .await
                    .map_err(|e| format!("không đọc được file: {e}"))?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            let chunk = &buf[..filled];
            let i = chunk_idx;
            chunk_idx += 1;
            let mut params = json!({
                "totalChunk": plan.chunks,
                "fileName": file_name,
                "clientId": client_id,
                "totalSize": plan.size,
                "imei": parts.imei,
                "isE2EE": 0,
                "jxl": 0,
                "chunkId": (i + 1) as u64,
            });
            if is_group {
                params["grid"] = json!(thread_id);
            } else {
                params["toid"] = json!(thread_id);
            }
            let enc = zalo_core::crypto::encode_aes_secret(
                &parts.secret,
                params.to_string().as_bytes(),
            )
            .map_err(|e| e.to_string())?;
            let url = format!(
                "{host}{up_path}?type={type_param}&zpw_ver={}&zpw_type={}&params={}",
                parts.ctx.api_version,
                parts.ctx.api_type,
                pct_encode(&enc)
            );
            let boundary = format!("----ZaloLiteBoundary{}", nonce());
            let body = multipart_chunk(&boundary, "chunkContent", &file_name, chunk);
            let mut resp_opt = None;
            let mut last_err: Option<String> = None;
            for attempt in 0..3u32 {
                match client
                    .post(&url)
                    .header("user-agent", ua)
                    .header("origin", "https://chat.zalo.me")
                    .header("referer", "https://chat.zalo.me/")
                    .header("cookie", &parts.cookies)
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(body.clone())
                    .send()
                    .await
                {
                    Ok(r) => {
                        resp_opt = Some(r);
                        break;
                    }
                    Err(e) => {
                        last_err = Some(format!("upload chunk: {}", e.without_url()));
                        if attempt < 2 {
                            tokio::time::sleep(Duration::from_millis(300 * (attempt as u64 + 1)))
                                .await;
                        }
                    }
                }
            }
            let resp = resp_opt.ok_or_else(|| {
                last_err.unwrap_or_else(|| "upload chunk: lỗi kết nối".to_string())
            })?;
            if !resp.status().is_success() {
                return Err(format!("upload chunk HTTP {}", resp.status()));
            }
            let v: Value = resp
                .json()
                .await
                .map_err(|e| format!("upload chunk json: {}", e.without_url()))?;
            let decoded = zalo_core::api::pc_decode_envelope(&parts.secret, &v)
                .map_err(|e| e.to_string())?;
            if let Some(ec) = decoded.get("error_code").and_then(|x| x.as_i64()) {
                if ec != 0 {
                    let msg = decoded
                        .get("error_message")
                        .and_then(|x| x.as_str())
                        .unwrap_or("upload bị từ chối");
                    return Err(format!("upload chunk lỗi ({ec}): {msg}"));
                }
            }
            // Envelope giải ra còn bọc `data`; lấy phần trong cho đồng nhất.
            last = decoded
                .get("data")
                .cloned()
                .unwrap_or(decoded);
            self.emit(
                "upload-progress",
                json!({"id": upload_id, "done": (i + 1) as u64, "total": plan.chunks}),
            );
        }
        if std::env::var("ZALO_SIDECAR_DEBUG").is_ok() {
            eprintln!("[upload] chunk result: {last}");
        }
        Ok(last)
    }

    /// Gửi message tham chiếu file vừa upload (ảnh: `photo_original/send`,
    /// file/video: `asyncfile/msg`).
    #[allow(clippy::too_many_arguments)]
    async fn send_uploaded_message(
        &self,
        thread_id: &str,
        source_path: &std::path::Path,
        plan: &UploadPlan,
        up: &Value,
        parts: &crate::core::SessionParts,
        guard: &crate::core::SessionGuard,
        caption: &str,
        photo_group: Option<&PhotoGroupMeta>,
        folder: Option<&FolderSendMeta>,
    ) -> Result<Value, String> {
        let is_group = self.is_group(thread_id);
        let base = if is_group { "/api/group" } else { "/api/message" };
        let host = zalo_core::api::resolve_host(&self.service_map_value(), &["file"])
            .unwrap_or_else(|| "https://tt-files-wpa.chat.zalo.me".to_string());
        let mut ctx = parts.ctx.clone();
        ctx.api_type = zalo_core::context::PC_API_TYPE;
        ctx.api_version = zalo_core::context::PC_API_VERSION;
        match plan.kind {
            UploadKind::Image => {
                let width = plan.width.ok_or_else(|| "không đọc được kích thước ảnh".to_string())?;
                let height = plan.height.ok_or_else(|| "không đọc được kích thước ảnh".to_string())?;
                // Guard phòng thủ #82: wire rule Zalo chỉ cho phép `desc` trên TẤM ảnh
                // duy nhất. Album (totalItemInGroup > 1) phải để `desc` rỗng — caption
                // gửi riêng bằng tin nhắn text.
                let desc = if photo_group
                    .map(|g| g.total_item_in_group > 1)
                    .unwrap_or(false)
                {
                    String::new()
                } else {
                    caption.trim().to_string()
                };
                let mut p = json!({
                    "photoId": up.get("photoId").cloned().unwrap_or(Value::Null),
                    "clientId": now_ms().to_string(),
                    "desc": desc,
                    "width": width,
                    "height": height,
                    "rawUrl": up.get("normalUrl").cloned().unwrap_or(Value::Null),
                    "hdUrl": up.get("hdUrl").cloned().unwrap_or(Value::Null),
                    "thumbUrl": up.get("thumbUrl").cloned().unwrap_or(Value::Null),
                    "hdSize": plan.size.to_string(),
                    "imei": parts.imei,
                    "zsource": -1,
                    "ttl": 0,
                    "jcp": "{\"convertible\":\"jxl\"}",
                });
                if let Some(pg) = photo_group.filter(|g| g.total_item_in_group > 1 && !g.group_layout_id.is_empty()) {
                    p["groupLayoutId"] = json!(pg.group_layout_id);
                    p["idInGroup"] = json!(pg.id_in_group);
                    p["isGroupLayout"] = json!(1);
                    p["totalItemInGroup"] = json!(pg.total_item_in_group);
                    p["extMsgProp"] = json!(
                        json!({"groupMediaMsg": {"groupLayoutId": pg.group_layout_id}}).to_string()
                    );
                }
                if is_group {
                    p["grid"] = json!(thread_id);
                    p["oriUrl"] = up.get("normalUrl").cloned().unwrap_or(Value::Null);
                } else {
                    p["toid"] = json!(thread_id);
                    p["normalUrl"] = up.get("normalUrl").cloned().unwrap_or(Value::Null);
                }
                let path = format!("{base}/photo_original/send");
                let resp = zalo_core::api::pc_post(
                    &ctx,
                    &parts.secret,
                    &host,
                    &path,
                    &p,
                    Some(&parts.cookies),
                )
                .await
                .map_err(|e| e.to_string())?;
                if let Some(ec) = resp.get("error_code").and_then(|x| x.as_i64()) {
                    if ec != 0 {
                        let msg = resp
                            .get("error_message")
                            .and_then(|x| x.as_str())
                            .unwrap_or("gửi ảnh thất bại");
                        return Err(format!("gửi ảnh lỗi ({ec}): {msg}"));
                    }
                }
                let cli = p
                    .get("clientId")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string();
                let mut params_meta = json!({
                    "width": width,
                    "height": height,
                    "hd": up.get("hdUrl").cloned().unwrap_or(Value::Null),
                    "rawUrl": up.get("normalUrl").cloned().unwrap_or(Value::Null),
                    "hdSize": plan.size,
                });
                if let Some(pg) = photo_group.filter(|g| g.total_item_in_group > 1 && !g.group_layout_id.is_empty()) {
                    params_meta["is_group_layout"] = json!(1);
                    params_meta["group_layout_id"] = json!(pg.group_layout_id);
                    params_meta["id_in_group"] = json!(pg.id_in_group);
                    params_meta["total_item_in_group"] = json!(pg.total_item_in_group);
                }
                if self.check_session_guard(guard) {
                    self.cache_sent_media(
                        thread_id,
                        "chat.photo",
                        &cli,
                        json!({
                            "title": desc,
                            "description": desc,
                            "href": up.get("normalUrl").cloned().unwrap_or(Value::Null),
                            "thumb": up.get("thumbUrl").cloned().unwrap_or(Value::Null),
                            "normalUrl": up.get("normalUrl").cloned().unwrap_or(Value::Null),
                            "hdUrl": up.get("hdUrl").cloned().unwrap_or(Value::Null),
                            "thumbUrl": up.get("thumbUrl").cloned().unwrap_or(Value::Null),
                            "params": params_meta.to_string(),
                        }),
                        &resp,
                    );
                }
                return Ok(resp);
            }
            _ => {
                let file_name = source_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file")
                    .to_string();
                let ext = source_path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let file_id = up
                    .get("fileId")
                    .and_then(|x| match x {
                        Value::String(s) => {
                            let t = s.trim();
                            (!t.is_empty()).then(|| t.to_string())
                        }
                        Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    })
                    .unwrap_or_default();
                // fileUrl chỉ có trong WS `file_done` (cmd 601) sau khi upload xong.
                let file_url = match up
                    .get("fileUrl")
                    .or_else(|| up.get("url"))
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(u) => u.to_string(),
                    None => {
                        if file_id.is_empty() {
                            return Err("máy chủ không trả fileId hợp lệ sau khi tải lên".into());
                        }
                        self.wait_file_done(&file_id).await.ok_or_else(|| {
                            "hết thời gian chờ xác nhận tệp từ máy chủ Zalo (file_done)".to_string()
                        })?
                    }
                };
                let (f_type, file_count, fdata) = if let Some(fm) = folder {
                    (
                        2i64,
                        fm.total_files,
                        build_folder_fdata(fm.total_files, fm.image_count),
                    )
                } else {
                    (1i64, 0usize, "{}".to_string())
                };
                let mut p = json!({
                    "fileId": up.get("fileId").cloned().unwrap_or(Value::Null),
                    "checksum": plan.md5,
                    "checksumSha": "",
                    "extention": ext,
                    "fileExt": ext,
                    "totalSize": plan.size,
                    "fileSize": plan.size.to_string(),
                    "fileName": file_name,
                    "clientId": up.get("clientFileId").cloned().unwrap_or(json!(now_ms())),
                    "fType": f_type,
                    "fileCount": file_count,
                    "fdata": fdata,
                    "fileUrl": file_url,
                    "zsource": -1,
                    "ttl": 0,
                });
                if is_group {
                    p["grid"] = json!(thread_id);
                } else {
                    p["toid"] = json!(thread_id);
                }
                let api_path = format!("{base}/asyncfile/msg");
                let resp = zalo_core::api::pc_post(
                    &ctx,
                    &parts.secret,
                    &host,
                    &api_path,
                    &p,
                    Some(&parts.cookies),
                )
                .await
                .map_err(|e| e.to_string())?;
                if let Some(ec) = resp.get("error_code").and_then(|x| x.as_i64()) {
                    if ec != 0 {
                        let msg = resp
                            .get("error_message")
                            .and_then(|x| x.as_str())
                            .unwrap_or("gửi tệp thất bại");
                        return Err(format!("gửi tệp lỗi ({ec}): {msg}"));
                    }
                }
                let cli = p
                    .get("clientId")
                    .map(|x| match x {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default();
                if self.check_session_guard(guard) {
                    let (link_path, is_folder_link) = match folder.and_then(|f| f.source_dir.as_deref()) {
                        Some(dir) if dir.is_dir() => (dir, true),
                        _ => (source_path, false),
                    };
                    self.link_sent_local_file(
                        thread_id,
                        link_path,
                        &file_name,
                        plan.size,
                        &ext,
                        plan.kind,
                        is_folder_link,
                        &file_url,
                        &cli,
                        &resp,
                    );
                    self.cache_sent_media(
                        thread_id,
                        if plan.kind == UploadKind::Video {
                            "chat.video.msg"
                        } else {
                            "share.file"
                        },
                        &cli,
                        json!({
                            "href": p.get("fileUrl").cloned().unwrap_or(Value::Null),
                            "title": p.get("fileName").cloned().unwrap_or(Value::Null),
                            "params": p.to_string(),
                        }),
                        &resp,
                    );
                }
                Ok(resp)
            }
        }
    }

    /// Liên kết ngay tệp vừa upload thành công (`file_url`) với đường dẫn cục bộ trên máy trong bảng
    /// `local_files`, giúp bong bóng tệp vừa gửi mở được tức thì mà không hỏi tải lại từ CDN (`[HIGH-07]`).
    #[allow(clippy::too_many_arguments)]
    fn link_sent_local_file(
        &self,
        thread_id: &str,
        source_path: &Path,
        file_name: &str,
        file_size: u64,
        ext: &str,
        upload_kind: UploadKind,
        is_folder_link: bool,
        file_url: &str,
        cli_msg_id: &str,
        resp: &Value,
    ) {
        if let Some(ec) = resp.get("error_code").and_then(Value::as_i64) {
            if ec != 0 {
                return;
            }
        }
        let fk = media_file_key(file_url);
        let valid_src = if is_folder_link {
            source_path.is_dir()
        } else {
            source_path.is_file()
        };
        if fk.is_empty() || !valid_src {
            return;
        }
        let msg_id = extract_sent_msg_id(resp);
        let eff_msg_id = if !msg_id.is_empty() {
            msg_id
        } else {
            cli_msg_id.trim().to_string()
        };
        let abs_src = std::fs::canonicalize(source_path).unwrap_or_else(|_| source_path.to_path_buf());
        let resolved_kind = if is_folder_link {
            "folder"
        } else if upload_kind == UploadKind::Video {
            "video"
        } else if !ext.is_empty() {
            infer_media_kind(&format!("x.{ext}"), file_url)
        } else {
            infer_media_kind(file_name, file_url)
        };
        let now = now_ms();
        self.db.upsert_local_file(&crate::db::LocalFileRow {
            file_key: fk,
            thread_id: thread_id.trim().to_string(),
            msg_id: eff_msg_id,
            kind: resolved_kind.to_string(),
            file_name: file_name.to_string(),
            local_path: abs_src.to_string_lossy().to_string(),
            size_bytes: file_size,
            downloaded_at: now,
            last_accessed_at: now,
        });
    }

    /// Ghi tin media vừa gửi vào SQLite để history/UI thấy ngay (1-1 history
    /// đọc local, không gọi server) và cập nhật preview `conversations` đồng bộ.
    fn cache_sent_media(
        &self,
        thread_id: &str,
        msg_type: &str,
        cli_msg_id: &str,
        content: Value,
        resp: &Value,
    ) {
        if let Some(ec) = resp.get("error_code").and_then(Value::as_i64) {
            if ec != 0 {
                return;
            }
        }
        let msg_id = extract_sent_msg_id(resp);
        let cli = if cli_msg_id.trim().is_empty() {
            None
        } else {
            Some(cli_msg_id.trim())
        };
        let ts = now_ms();
        let fallback_label = crate::chat::media_label(msg_type);
        let display_text: String = match msg_type {
            "share.file" | "chat.file" => content
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback_label)
                .to_string(),
            "chat.photo" => content
                .get("description")
                .or_else(|| content.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback_label)
                .to_string(),
            _ => fallback_label.to_string(),
        };
        let me_uid = self.current_uid().unwrap_or_default();
        let _ = self.db.cache_message_with_uid(
            thread_id,
            true,
            &me_uid,
            &me_uid,
            &display_text,
            ts,
            if msg_id.is_empty() {
                None
            } else {
                Some(msg_id.as_str())
            },
            cli,
            msg_type,
            &content.to_string(),
        );
        let ctype = if self.is_group(thread_id) {
            "group"
        } else if self.send2me_id().as_deref() == Some(thread_id) {
            "cloud"
        } else {
            "user"
        };
        let preview_label: String = display_text.chars().take(120).collect();
        self.db.update_conversation_last(
            thread_id,
            ctype,
            &preview_label,
            msg_type,
            ts,
            &msg_id,
            cli.unwrap_or(""),
        );
    }

    /// Chờ WS `file_done` cho `fileId` (tối đa 30s) để lấy fileUrl.
    /// Upload asyncfile trả `fileId` ngay nhưng URL đến sau qua control.
    async fn wait_file_done(&self, file_id: &str) -> Option<String> {
        self.wait_file_done_with_timeout(file_id, Duration::from_secs(30))
            .await
    }

    async fn wait_file_done_with_timeout(
        &self,
        file_id: &str,
        timeout: Duration,
    ) -> Option<String> {
        struct UploadWaiterGuard {
            waiters: std::sync::Arc<
                std::sync::Mutex<
                    std::collections::HashMap<String, tokio::sync::oneshot::Sender<String>>,
                >,
            >,
            key: String,
        }
        impl Drop for UploadWaiterGuard {
            fn drop(&mut self) {
                if let Ok(mut map) = crate::core::AppCore::lock(&self.waiters) {
                    map.remove(&self.key);
                }
            }
        }

        if file_id.is_empty() {
            return None;
        }
        const EARLY_TTL: Duration = Duration::from_secs(120);
        let (tx, rx) = tokio::sync::oneshot::channel();
        if let Ok(mut map) = crate::core::AppCore::lock(&self.upload_waiters) {
            if let Ok(mut early) = crate::core::AppCore::lock(&self.upload_early_done) {
                let now = std::time::Instant::now();
                early.retain(|_, (_, at)| now.saturating_duration_since(*at) < EARLY_TTL);
                if let Some((url, _)) = early.remove(file_id) {
                    return Some(url);
                }
            }
            map.insert(file_id.to_string(), tx);
        } else {
            return None;
        }
        let _guard = UploadWaiterGuard {
            waiters: self.upload_waiters.clone(),
            key: file_id.to_string(),
        };
        tokio::time::timeout(timeout, rx)
            .await
            .ok()
            .and_then(|r| r.ok())
    }

    /// Gửi tin thoại (A2). WAV PCM → Opus 16k mono qua `zalo-media`
    /// (đúng tham số thoại Zalo), phát `upload-progress`, rồi cùng TODO upload
    /// như `send_file` khi kết nối đường truyền tải tệp âm thanh.
    pub async fn send_voice(&self, thread_id: &str, path: &str) -> Result<Value, String> {
        let src = std::path::Path::new(path);
        let packets = prepare_voice_packets(src)?;
        let upload_id = upload_id(thread_id);
        let total = packets.len() as u64;
        for (i, _) in packets.iter().enumerate() {
            self.emit(
                "upload-progress",
                json!({"id": upload_id, "done": (i + 1) as u64, "total": total}),
            );
        }
        let _ = packets;
        Err(UPLOAD_CAPTURE_TODO.into())
    }
}

fn normalize_width(width: u32) -> u32 {
    if width == 0 {
        DEFAULT_THUMB_WIDTH
    } else {
        width.clamp(MIN_THUMB_WIDTH, MAX_THUMB_WIDTH)
    }
}

fn extract_sent_msg_id(resp: &Value) -> String {
    resp.pointer("/data/msgId")
        .or_else(|| resp.pointer("/data/msg_id"))
        .or_else(|| resp.get("msgId"))
        .map(|x| match x {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        })
        .filter(|s| !s.is_empty() && s != "0")
        .unwrap_or_default()
}

fn canonical_cache_url_parts(url: &str) -> (&str, Vec<(&str, &str)>) {
    // Chỉ loại bỏ các tham số query đổi động theo phiên (`key`, `time`, `sig`,
    // `expires`, `token`…); GIỮ NGUYÊN các tham số định danh tài nguyên như
    // `eid`/`size`/`id`/`sid`/`cid` (vd. `/api/emoticon/sticker/webpc?eid=26236&size=130`)
    // để mọi sticker có cache đĩa tách biệt hoàn toàn!
    let (base, query_opt) = match url.split_once('?') {
        Some((b, q)) => (b, Some(q.split('#').next().unwrap_or(q))),
        None => (url.split('#').next().unwrap_or(url), None),
    };
    let mut kept: Vec<(&str, &str)> = Vec::new();
    if let Some(q) = query_opt {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let kl = k.to_ascii_lowercase();
            if matches!(
                kl.as_str(),
                "key"
                    | "time"
                    | "t"
                    | "ts"
                    | "expires"
                    | "expire"
                    | "sig"
                    | "signature"
                    | "token"
                    | "_"
            ) {
                continue;
            }
            kept.push((k, v));
        }
        kept.sort_unstable();
    }
    (base, kept)
}

fn hex_prefix(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Khoá cache ảnh trên đĩa cố định tuyệt đối xuyên phiên bản Rust toolchain (`SHA-256` 24 hex = 96-bit).
fn cache_key(url: &str, width: u32) -> String {
    let (base, kept) = canonical_cache_url_parts(url);
    let mut hasher = Sha256::new();
    hasher.update(base.as_bytes());
    if !kept.is_empty() {
        hasher.update(b"?");
        for (k, v) in kept {
            hasher.update(k.as_bytes());
            hasher.update(b"=");
            hasher.update(v.as_bytes());
            hasher.update(b"&");
        }
    }
    hasher.update(b"|w=");
    hasher.update(width.to_le_bytes());
    let digest = hasher.finalize();
    hex_prefix(&digest[..12])
}

/// Khoá `DefaultHasher` cũ dùng làm fallback chỉ-đọc trên đĩa để không mất cache ảnh đã tải trước nâng cấp.
fn legacy_cache_key(url: &str, width: u32) -> String {
    let (base, kept) = canonical_cache_url_parts(url);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    base.hash(&mut h);
    if !kept.is_empty() {
        b'?'.hash(&mut h);
        for (k, v) in kept {
            k.hash(&mut h);
            b'='.hash(&mut h);
            v.hash(&mut h);
            b'&'.hash(&mut h);
        }
    }
    width.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Chỉ host CDN Zalo & OA chính thức (VNG/Zalo/Báo Mới); kiểm tra cả host gốc và subdomain.
/// Thêm `zalo.me` — file Zalo nhiều khi nằm trên `*.chat.zalo.me`/
/// `tt-files-wpa.chat.zalo.me` (asyncfile), trước đây bị chặn
/// "host media không hợp lệ" với tin đồng bộ từ điện thoại.
pub fn photo_host_allowed(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    matches!(
        h.as_str(),
        "zdn.vn"
            | "zadn.vn"
            | "dlfl.vn"
            | "dlmd.me"
            | "zedcdn.me"
            | "bmcdn.me"
            | "zaloapp.com"
            | "giphy.com"
            | "zalo.me"
            | "img.vietqr.io"
            | "tile.openstreetmap.org"
    ) || h.ends_with(".zdn.vn")
        || h.ends_with(".zadn.vn")
        || h.ends_with(".dlfl.vn")
        || h.ends_with(".dlmd.me")
        || h.ends_with(".zedcdn.me")
        || h.ends_with(".bmcdn.me")
        || h.ends_with(".zaloapp.com")
        || h.ends_with(".giphy.com")
        || h.ends_with(".tenor.com")
        || h.ends_with(".zalo.me")
}

/// Giải mã mọi định dạng ảnh từ CDN Zalo không cần GTK/GDK:
/// 1. Pure-Rust `image` (PNG / JPEG / WebP / GIF / BMP)
/// 2. Pure-Rust `jxl-oxide` (JPEG XL `.jxl` — định dạng ảnh mặc định của CDN Zalo!)
/// 3. Fallback `ffmpeg` cho các định dạng ngoại lệ (AVIF / HEIF / ...).
fn decode_any_image(path: &std::path::Path) -> Result<image::DynamicImage, String> {
    if let Ok(reader) = image::ImageReader::open(path).and_then(|r| r.with_guessed_format()) {
        if let Ok(img) = reader.decode() {
            return Ok(img);
        }
    }

    if let Ok(img) = decode_jxl_image(path) {
        return Ok(img);
    }

    // Fallback cuối cho AVIF/HEIF nếu hệ thống có `ffmpeg`.
    let mut ff_cmd = std::process::Command::new(zalo_media::video::ffmpeg_executable());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        ff_cmd.creation_flags(0x0800_0000);
    }
    // `-protocol_whitelist file`: chỉ cho ffmpeg đọc file cục bộ — byte ảnh do người
    // gửi kiểm soát (vd playlist HLS / `concat:`) không thể khiến ffmpeg tự mở
    // kết nối mạng.
    if let Ok(out) = ff_cmd
        .args(["-y", "-v", "error", "-protocol_whitelist", "file", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-f", "image2pipe", "-vcodec", "png", "-"])
        .output()
    {
        if out.status.success() && !out.stdout.is_empty() {
            if let Ok(img) = image::load_from_memory(&out.stdout) {
                return Ok(img);
            }
        }
    }

    Err("không giải mã được ảnh".into())
}

/// Chuẩn hoá tệp ảnh vừa tải về từ CDN Zalo (vd `.jxl`, `.heic`, `.avif`, không đuôi,
/// hoặc `.jpg` nhưng thực chất chứa byte JPEG XL) sang `.jpg`/`.png` tiêu chuẩn trong `tmp_dir`
/// để `plan_upload` + `send_file` luôn nhận diện `UploadKind::Image` và gửi qua `photo_original/send`
/// (hiện đầy đủ preview trong My Documents / Cloud thay vì rơi thành tệp đính kèm).
pub(crate) fn normalize_image_for_upload(path: &Path, tmp_dir: &Path) -> PathBuf {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    // Đã là ảnh tiêu chuẩn mà `image` đọc được kích thước → giữ nguyên không mã hoá lại.
    if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp")
        && image_dimensions(path).0.is_some()
    {
        return path.to_path_buf();
    }

    // Kiểm tra xem tệp có phải là ảnh thực thụ hay không (qua đuôi ảnh hoặc magic bytes).
    let ext_looks_image = matches!(
        ext.as_str(),
        "" | "jxl" | "heic" | "heif" | "avif" | "jfif" | "jpg" | "jpeg" | "png" | "webp" | "bmp" | "bin"
    );
    let magic_looks_image = std::fs::File::open(path)
        .ok()
        .and_then(|mut f| {
            use std::io::Read as _;
            let mut hdr = [0u8; 16];
            let n = f.read(&mut hdr).ok()?;
            let b = &hdr[..n];
            let is_jxl = (b.len() >= 2 && b[0] == 0xFF && b[1] == 0x0A)
                || (b.len() >= 12 && &b[..12] == b"\x00\x00\x00\x0cJXL \r\n\x87\n");
            let is_std = image::guess_format(b).is_ok();
            Some(is_jxl || is_std)
        })
        .unwrap_or(false);

    if !ext_looks_image && !magic_looks_image {
        return path.to_path_buf();
    }

    let Ok(img) = decode_any_image(path) else {
        return path.to_path_buf();
    };
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("zalux-cloud");
    let has_alpha = img.color().has_alpha();
    if has_alpha {
        let out = tmp_dir.join(format!("{stem}-upload.png"));
        if img.save_with_format(&out, image::ImageFormat::Png).is_ok() {
            return out;
        }
    } else {
        let out = tmp_dir.join(format!("{stem}-upload.jpg"));
        let rgb = img.to_rgb8();
        if let Ok(mut f) = std::fs::File::create(&out) {
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut f, 92);
            if enc.encode_image(&rgb).is_ok() {
                return out;
            }
        }
    }
    path.to_path_buf()
}

fn decode_jxl_image(path: &std::path::Path) -> Result<image::DynamicImage, String> {
    let jxl = jxl_oxide::JxlImage::builder()
        .open(path)
        .map_err(|e| format!("jxl open: {e}"))?;
    let render = jxl.render_frame(0).map_err(|e| format!("jxl render: {e}"))?;
    let fb = render.image_all_channels();
    let w = fb.width() as u32;
    let h = fb.height() as u32;
    let ch = fb.channels();
    let buf = fb.buf();
    if w == 0 || h == 0 || ch == 0 {
        return Err("jxl rỗng".into());
    }
    let to_u8 = |v: f32| -> u8 { (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8 };
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px in buf.chunks_exact(ch) {
        match ch {
            1 => {
                let g = to_u8(px[0]);
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
            2 => {
                let g = to_u8(px[0]);
                rgba.extend_from_slice(&[g, g, g, to_u8(px[1])]);
            }
            3 => {
                rgba.extend_from_slice(&[to_u8(px[0]), to_u8(px[1]), to_u8(px[2]), 255]);
            }
            _ => {
                rgba.extend_from_slice(&[
                    to_u8(px[0]),
                    to_u8(px[1]),
                    to_u8(px[2]),
                    to_u8(px[3]),
                ]);
            }
        }
    }
    image::RgbaImage::from_raw(w, h, rgba)
        .map(image::DynamicImage::ImageRgba8)
        .ok_or_else(|| "jxl rgba buffer sai kích thước".into())
}

/// Tra cứu file đã lưu trong `downloads/` theo (title, href) — cùng quy tắc
/// đặt tên với `save_original` (media tabs cũng dùng). Trả đường tuyệt đối khi
/// file tồn tại trên đĩa; `None` = chưa từng tải về.
pub fn local_saved_path(data_dir: &std::path::Path, title: &str, href: &str) -> Option<String> {
    let url_path = url::Url::parse(href)
        .ok()
        .map(|u| u.path().to_string())
        .unwrap_or_default();
    let safe_name = sanitize_download_name(title, &url_path);
    if safe_name.is_empty() {
        return None;
    }
    let cand = data_dir.join("downloads").join(&safe_name);
    cand.is_file().then(|| cand.to_string_lossy().to_string())
}

/// Tên file an toàn cho "Lưu về máy": bỏ path separators, ký tự điều khiển,
/// ký tự window-quan trọng, rút ngắn độ dài; đuôi lấy từ URL nếu tên thiếu.
/// Trả rỗng khi không dừng lại được tên hợp lệ nào.
pub fn sanitize_download_name(name: &str, url_path: &str) -> String {
    let mut base = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect::<String>()
        .trim()
        .trim_matches('.')
        .to_string();

    // Đuôi thật từ URL (bỏ query); rút gọn để chống đuôi giả lập.
    let url_ext = url_path
        .rsplit_once('.')
        .and_then(|(_, e)| {
            let e = e.split(['?', '#']).next().unwrap_or("");
            let ok = !e.is_empty()
                && e.len() <= 8
                && e.chars().all(|c| c.is_ascii_alphanumeric());
            ok.then(|| e.to_ascii_lowercase())
        })
        .unwrap_or_default();

    if !url_ext.is_empty() {
        let has_ext = base.rsplit_once('.').is_some_and(|(b, e)| {
            !b.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric())
        });
        if !has_ext {
            if !base.is_empty() {
                base = format!("{base}.{url_ext}");
            } else {
                base = format!("media.{url_ext}");
            }
        }
    }

    if base.is_empty() {
        return String::new();
    }
    const MAX: usize = 120;
    let cut: String = base.chars().take(MAX).collect();
    cut.trim_matches('.').to_string()
}

/// Đọc body HTTP theo từng chunk, dừng và báo lỗi ngay khi vượt `limit` byte
/// (không đệm toàn bộ body vào RAM như `Response::bytes()`).
pub(crate) async fn read_body_capped(mut res: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    if res.content_length().is_some_and(|n| n > limit as u64) {
        return Err("body vượt giới hạn".into());
    }
    let mut out = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        if out.len() + chunk.len() > limit {
            return Err("body vượt giới hạn".into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Tạo thư mục tạm mới với tên ngẫu nhiên (CSPRNG) bằng `create_dir` — lỗi nếu
/// đã tồn tại, nên user khác trên máy không thể tạo trước để cài sẵn file — quyền
/// 0700 trên Unix.
pub(crate) fn create_private_temp_dir(prefix: &str) -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    for _ in 0..8 {
        let mut rnd = [0u8; 16];
        getrandom::fill(&mut rnd).map_err(|e| format!("CSPRNG lỗi: {e}"))?;
        let suffix: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let dir = base.join(format!("{prefix}-{suffix}"));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("không tạo được thư mục tạm: {e}")),
        }
    }
    Err("không tạo được thư mục tạm".into())
}

fn nonce() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Percent-encode cho giá trị `params` trên query string.
fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Tạo thân multipart một trường nhị phân (`chunkContent`) cho từng mảnh tệp tải lên.
fn multipart_chunk(boundary: &str, field: &str, filename: &str, bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + 256);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// Gom ảnh/file từ các dòng `(msg_type, text, content_json)` (mới → cũ).
/// Tách hàm thuần để test mapping không cần DB.
#[cfg_attr(not(test), allow(dead_code))]
fn media_from_rows(rows: Vec<(String, String, String)>) -> Value {
    let with_ts = rows.into_iter().map(|(a, b, c)| (a, b, c, 0i64)).collect();
    media_from_rows_with_ts(with_ts, None)
}

fn file_ext_badge(title: &str, href: &str) -> String {
    let from_title = Path::new(title)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty() && s.len() <= 5);
    if let Some(ext) = from_title {
        return ext;
    }
    if let Ok(u) = url::Url::parse(href) {
        if let Some(ext) = Path::new(u.path())
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty() && s.len() <= 5)
        {
            return ext;
        }
    }
    "FILE".to_string()
}

fn extract_http_urls(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in text.split_whitespace() {
        let trimmed = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | ',' | ';'));
        if (trimmed.starts_with("https://") || trimmed.starts_with("http://")) && trimmed.len() > 10 {
            let clean = trimmed.trim_end_matches(['.', '!', '?']).to_string();
            if !out.contains(&clean) {
                out.push(clean);
            }
        }
    }
    out
}

fn host_of_url(raw: &str) -> String {
    url::Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default()
}

#[cfg_attr(not(test), allow(dead_code))]
fn media_from_rows_with_ts(
    rows: Vec<(String, String, String, i64)>,
    data_dir: Option<&Path>,
) -> Value {
    let with_meta = rows
        .into_iter()
        .map(|(a, b, c, ts)| (a, b, c, ts, String::new(), String::new()))
        .collect();
    media_from_rows_with_meta(with_meta, data_dir)
}

fn media_from_rows_with_meta(
    rows: Vec<(String, String, String, i64, String, String)>,
    data_dir: Option<&Path>,
) -> Value {
    let mut photos: Vec<Value> = Vec::new();
    let mut files: Vec<Value> = Vec::new();
    let mut links: Vec<Value> = Vec::new();
    let mut seen_photo = std::collections::HashSet::new();
    let mut seen_file = std::collections::HashSet::new();
    let mut seen_link = std::collections::HashSet::new();

    for (mt, text, content, ts, msg_id, cli_id) in rows {
        let c = serde_json::from_str::<Value>(&content).unwrap_or(Value::Null);
        match mt.as_str() {
            // GIF Zalo (`chat.gif`) được tính như sticker — KHÔNG gom vào mục Ảnh/Video.
            "chat.photo" | "chat.doodle" | "chat.video.msg" | "chat.video" | "chat.video.live.msg" => {
                let params_val = match c.get("params") {
                    Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
                    Some(v @ Value::Object(_)) => Some(v.clone()),
                    _ => None,
                };
                let pick_http = |v: Option<&Value>, k: &str| -> Option<String> {
                    v.and_then(|o| o.get(k))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
                        .map(str::to_string)
                };
                let thumb_owned = c
                    .get("thumb")
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| pick_http(params_val.as_ref(), "thumb"))
                    .or_else(|| pick_http(params_val.as_ref(), "thumbUrl"))
                    .unwrap_or_default();
                let thumb = thumb_owned.as_str();
                let raw_href = c.get("href").and_then(|x| x.as_str()).unwrap_or("").trim();
                let is_photo = matches!(mt.as_str(), "chat.photo" | "chat.doodle");
                let best_href = if is_photo {
                    pick_http(Some(&c), "hdUrl")
                        .or_else(|| pick_http(params_val.as_ref(), "hd"))
                        .or_else(|| pick_http(params_val.as_ref(), "hdUrl"))
                        .or_else(|| pick_http(Some(&c), "oriUrl"))
                        .or_else(|| pick_http(params_val.as_ref(), "oriUrl"))
                        .or_else(|| pick_http(Some(&c), "rawUrl"))
                        .or_else(|| pick_http(params_val.as_ref(), "rawUrl"))
                } else {
                    (!raw_href.is_empty())
                        .then(|| raw_href.to_string())
                        .or_else(|| pick_http(Some(&c), "hdUrl"))
                        .or_else(|| pick_http(Some(&c), "rawUrl"))
                        .or_else(|| pick_http(params_val.as_ref(), "fileUrl"))
                        .or_else(|| pick_http(params_val.as_ref(), "videoUrl"))
                        .or_else(|| pick_http(params_val.as_ref(), "href"))
                        .or_else(|| pick_http(params_val.as_ref(), "url"))
                        .or_else(|| {
                            let raw_c = content.trim();
                            (raw_c.starts_with("https://") || raw_c.starts_with("http://"))
                                .then(|| raw_c.to_string())
                        })
                };
                let href: &str = best_href.as_deref().unwrap_or(raw_href);
                let url = if !thumb.is_empty() { thumb } else { href };
                if !url.is_empty() && seen_photo.insert(url.to_string()) {
                    photos.push(json!({
                        "url": url,
                        "thumb": if thumb.is_empty() { url } else { thumb },
                        "href": if href.is_empty() { url } else { href },
                        "type": mt,
                        "ts": ts,
                        "msg_id": msg_id,
                        "cli_id": cli_id,
                    }));
                }
            }
            "share.file" | "chat.file" => {
                let title = c
                    .get("title")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&text)
                    .to_string();
                let href = c
                    .get("href")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let key = format!("{title}|{href}");
                let size = c
                    .get("params")
                    .and_then(|x| x.as_str())
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|p| p.get("fileSize").and_then(|x| x.as_i64()))
                    .or_else(|| c.get("fileSize").and_then(|x| x.as_i64()))
                    .unwrap_or(0);
                if !title.is_empty() && seen_file.insert(key) {
                    let ext = file_ext_badge(&title, &href);
                    let (synced, local_path) = data_dir
                        .and_then(|base| local_saved_path(base, &title, &href))
                        .map(|p| (true, p))
                        .unwrap_or((false, String::new()));
                    files.push(json!({
                        "title": title,
                        "href": href,
                        "size": size,
                        "description": c
                            .get("description")
                            .and_then(|x| x.as_str())
                            .unwrap_or(""),
                        "ts": ts,
                        "ext": ext,
                        "synced": synced,
                        "local_path": local_path,
                        "msg_id": msg_id,
                        "cli_id": cli_id,
                    }));
                }
            }
            "chat.recommended" | "chat.list.action" | "chat.webcontent" | "chat.webcontent.v2" | "chat.link" => {
                let href = c.get("href").and_then(|x| x.as_str()).unwrap_or("").trim();
                let action = c.get("action").and_then(|x| x.as_str()).unwrap_or("");
                if !href.is_empty()
                    && (href.starts_with("https://") || href.starts_with("http://"))
                    && !action.to_ascii_lowercase().contains("call")
                    && seen_link.insert(href.to_string())
                {
                    let title = c
                        .get("title")
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(href)
                        .to_string();
                    let thumb = c.get("thumb").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    links.push(json!({
                        "url": href,
                        "title": title,
                        "host": host_of_url(href),
                        "thumb": thumb,
                        "ts": ts,
                        "msg_id": msg_id,
                        "cli_id": cli_id,
                    }));
                }
            }
            _ => {
                for u in extract_http_urls(&text) {
                    if seen_link.insert(u.clone()) {
                        let host = host_of_url(&u);
                        links.push(json!({
                            "url": u,
                            "title": u,
                            "host": host,
                            "thumb": "",
                            "ts": ts,
                            "msg_id": msg_id,
                            "cli_id": cli_id,
                        }));
                    }
                }
            }
        }
    }
    json!({ "photos": photos, "files": files, "links": links })
}

/// Cache dir cho thumbnail (`<data_dir>/thumbs`). Dùng trong test/UI nếu cần.
pub fn thumbs_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("thumbs")
}

/// Nhận dạng loại upload theo đuôi file (không sniff content).
/// Trả `Err` khi đuôi trống hoặc path không có tên file.
pub fn kind_of(path: &Path) -> Result<UploadKind, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .ok_or_else(|| "file thiếu đuôi mở rộng".to_string())?;
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" => Ok(UploadKind::Image),
        "mp4" | "mov" | "avi" | "mkv" | "webm" => Ok(UploadKind::Video),
        "opus" | "ogg" | "mp3" | "m4a" | "wav" | "amr" => Ok(UploadKind::Voice),
        _ => Ok(UploadKind::File),
    }
}

/// Validate file + đo đạc local cho upload (không chạm mạng):
/// tồn tại, trong giới hạn loại, md5 toàn file + từng chunk 2MB,
/// kích thước ảnh qua pure-Rust `image` (`imageMetadataGetter` ở client Zalo).
pub fn plan_upload(path: &Path) -> Result<UploadPlan, String> {
    let md = std::fs::metadata(path).map_err(|e| format!("không đọc được file: {e}"))?;
    if !md.is_file() {
        return Err("không phải file".into());
    }
    let size = md.len();
    if size == 0 {
        return Err("file rỗng".into());
    }
    let kind = kind_of(path)?;
    if size > kind.size_limit() {
        return Err(format!(
            "file quá lớn ({} byte, giới hạn {} loại {})",
            size,
            kind.size_limit(),
            kind.as_str()
        ));
    }
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| format!("không đọc được file: {e}"))?;
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
    let mut total_ctx = md5::Context::new();
    let mut chunk_ctx = md5::Context::new();
    let mut chunk_md5 = Vec::new();
    let mut chunk_filled = 0usize;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("không đọc được file: {e}"))?;
        if n == 0 {
            break;
        }
        total_ctx.consume(&buf[..n]);
        let mut offset = 0usize;
        while offset < n {
            let take = (UPLOAD_CHUNK_BYTES - chunk_filled).min(n - offset);
            chunk_ctx.consume(&buf[offset..offset + take]);
            chunk_filled += take;
            offset += take;
            if chunk_filled == UPLOAD_CHUNK_BYTES {
                chunk_md5.push(format!("{:x}", chunk_ctx.compute()));
                chunk_ctx = md5::Context::new();
                chunk_filled = 0;
            }
        }
    }
    if chunk_filled > 0 {
        chunk_md5.push(format!("{:x}", chunk_ctx.compute()));
    }
    let md5 = format!("{:x}", total_ctx.compute());
    let chunks = chunk_md5.len() as u64;
    let (width, height) = if kind == UploadKind::Image {
        image_dimensions(path)
    } else {
        (None, None)
    };
    Ok(UploadPlan {
        kind,
        size,
        chunks,
        md5,
        chunk_md5,
        width,
        height,
    })
}

/// Kích thước ảnh (width/height), tương đương `imageMetadataGetter` của client Zalo.
/// `None` khi không decode được.
fn image_dimensions(path: &Path) -> (Option<i32>, Option<i32>) {
    match image::ImageReader::open(path)
        .ok()
        .and_then(|r| r.with_guessed_format().ok())
        .and_then(|r| r.into_dimensions().ok())
    {
        Some((w, h)) if w > 0 && h > 0 => (Some(w as i32), Some(h as i32)),
        _ => (None, None),
    }
}

/// Mã upload id cho event `upload-progress`.
fn upload_id(thread_id: &str) -> String {
    format!(
        "{thread_id}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    )
}

/// Chuẩn bị gói Opus cho tin thoại (A2): đọc WAV PCM → mono → resample 16kHz
/// → encode từng frame 20ms bằng `zalo-media` (đúng tham số thoại Zalo:
/// 16kHz mono). File `.opus`/`.ogg` có sẵn thì validate đuôi + trả rỗng
/// (chờ đóng gói container khi gửi). Các định dạng khác có thể chuyển mã qua `ffmpeg`.
pub fn prepare_voice_packets(path: &Path) -> Result<Vec<Vec<u8>>, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "opus" | "ogg" => {
            let md =
                std::fs::metadata(path).map_err(|e| format!("không đọc được file: {e}"))?;
            if md.len() == 0 || md.len() > MAX_VOICE_BYTES {
                return Err("file voice không hợp lệ/quá lớn".into());
            }
            Ok(Vec::new())
        }
        "wav" => encode_wav_to_opus(path),
        _ => Err("voice chỉ nhận .wav (PCM) hoặc .opus/.ogg; định dạng khác cần ffmpeg (TODO)".into()),
    }
}

/// WAV PCM16 → Opus packets. Hỗ trợ mono/stereo, mọi sample rate
/// (resample linear về 16kHz qua `zalo-media`). Frame cuối thiếu được pad 0.
fn encode_wav_to_opus(path: &Path) -> Result<Vec<Vec<u8>>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("không đọc được file: {e}"))?;
    if bytes.len() > MAX_VOICE_BYTES as usize + 44 {
        return Err("file voice quá lớn".into());
    }
    let (pcm_mono, rate) = parse_wav_mono16(&bytes)?;
    if pcm_mono.is_empty() {
        return Err("file voice rỗng".into());
    }
    // i16 → f32 → resample 16k → i16.
    let float_in: Vec<f32> = pcm_mono.iter().map(|s| *s as f32 / 32768.0).collect();
    let resampled = zalo_media::audio::resample_linear(&float_in, rate, 16000);
    let pcm16: Vec<i16> = resampled
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
        .collect();
    let mut enc = zalo_media::audio::OpusEncoder::new().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for frame in pcm16.chunks(zalo_media::audio::FRAME_SAMPLES) {
        let mut buf = [0i16; zalo_media::audio::FRAME_SAMPLES];
        buf[..frame.len()].copy_from_slice(frame);
        out.push(enc.encode(&buf).map_err(|e| e.to_string())?);
    }
    if out.is_empty() {
        return Err("file voice rỗng".into());
    }
    Ok(out)
}

/// Parse WAV PCM16 (header 44 byte tối thiểu) → (mẫu mono, sample rate).
/// Stereo gộp trung bình 2 kênh.
fn parse_wav_mono16(bytes: &[u8]) -> Result<(Vec<i16>, u32), String> {
    if bytes.len() < 44 {
        return Err("không phải WAV PCM16".into());
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("không phải WAV PCM16".into());
    }
    let channels = u16::from_le_bytes([bytes[22], bytes[23]]);
    let rate = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
    let bits = u16::from_le_bytes([bytes[34], bytes[35]]);
    if bits != 16 || (channels != 1 && channels != 2) || rate == 0 {
        return Err("chỉ hỗ trợ WAV PCM16 mono/stereo".into());
    }
    if &bytes[36..40] != b"data" {
        return Err("WAV không có chunk data".into());
    }
    let data_len = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]) as usize;
    let start = 44usize;
    let end = start.saturating_add(data_len).min(bytes.len());
    if end <= start {
        return Err("file voice rỗng".into());
    }
    let raw = &bytes[start..end];
    let mut mono = Vec::with_capacity(raw.len() / (2 * channels as usize));
    if channels == 1 {
        for c in raw.chunks_exact(2) {
            mono.push(i16::from_le_bytes([c[0], c[1]]));
        }
    } else {
        for c in raw.chunks_exact(4) {
            let l = i16::from_le_bytes([c[0], c[1]]) as i32;
            let r = i16::from_le_bytes([c[2], c[3]]) as i32;
            mono.push(((l + r) / 2) as i16);
        }
    }
    Ok((mono, rate))
}

/// Thống kê dung lượng theo từng hội thoại trong kho tài khoản (`accounts/<uid>/files/` + `downloads/` khớp DB).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ThreadStorageRow {
    pub thread_id: String,
    pub image_bytes: u64,
    pub file_bytes: u64,
    pub image_count: usize,
    pub file_count: usize,
    pub total_bytes: u64,
    pub sample_files: Vec<String>,
    pub folder_path: String,
}

/// Tổng quan dung lượng sử dụng của tài khoản hiện tại + ổ đĩa chứa dữ liệu.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct AccountStorageSummary {
    pub account_uid: String,
    pub disk_total_bytes: u64,
    pub disk_free_bytes: u64,
    pub db_bytes: u64,
    #[serde(default)]
    pub wallpaper_bytes: u64,
    pub thumbs_bytes: u64,
    pub thumbs_count: usize,
    pub files_bytes: u64,
    pub files_count: usize,
    pub legacy_bytes: u64,
    pub legacy_count: usize,
    pub legacy_samples: Vec<String>,
    pub legacy_dir: String,
    pub thumbs_dir: String,
    pub threads: Vec<ThreadStorageRow>,
}

/// Khoá URL ổn định cho tệp/media (bỏ query chữ ký tạm `?key=&sig=&ts=`).
pub fn media_file_key(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let (base, query_opt) = match trimmed.split_once('?') {
        Some((b, q)) => (b, Some(q.split('#').next().unwrap_or(q))),
        None => (trimmed.split('#').next().unwrap_or(trimmed), None),
    };
    let mut kept: Vec<(&str, &str)> = Vec::new();
    if let Some(q) = query_opt {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let kl = k.to_ascii_lowercase();
            if matches!(
                kl.as_str(),
                "key" | "time" | "t" | "ts" | "expires" | "expire" | "sig" | "signature" | "token" | "_"
            ) {
                continue;
            }
            kept.push((k, v));
        }
        kept.sort_unstable();
    }
    if kept.is_empty() {
        base.to_string()
    } else {
        let q: Vec<String> = kept.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
        format!("{base}?{}", q.join("&"))
    }
}

fn short_key_hash(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    hex_prefix(&digest[..6])
}

fn legacy_short_key_hash(key: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    format!("{:012x}", h.finish() & 0xffff_ffff_ffff)
}

fn sanitize_thread_dir(thread_id: &str) -> String {
    let clean: String = thread_id
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    if clean.is_empty() {
        "_general".to_string()
    } else {
        clean
    }
}

fn infer_media_kind(name: &str, url_path: &str) -> &'static str {
    let check = |s: &str| {
        s.rsplit_once('.')
            .map(|(_, e)| e.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase())
            .unwrap_or_default()
    };
    let ext = {
        let e = check(name);
        if e.is_empty() {
            check(url_path)
        } else {
            e
        }
    };
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "heic" | "heif" | "avif" | "jxl" => {
            "image"
        }
        "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" => "video",
        _ => "file",
    }
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path)
        .map(|m| if m.is_file() { m.len() } else { 0 })
        .unwrap_or(0)
}

fn is_protected_asset(name: &str) -> bool {
    name.starts_with("zalo-emoji-") && name.ends_with(".ttf")
}

fn dir_usage(dir: &Path, skip_protected: bool) -> (u64, usize) {
    if !dir.is_dir() {
        return (0, 0);
    }
    let mut bytes: u64 = 0;
    let mut count: usize = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(&cur) {
            for ent in rd.flatten() {
                // Dùng `file_type()` (0 syscall trên Windows NTFS, đọc thẳng từ `WIN32_FIND_DATAW`)
                // thay vì gọi `p.is_dir()` + `p.is_file()` + `ent.metadata()` (= 3 syscall/tệp).
                let Ok(ft) = ent.file_type() else {
                    continue;
                };
                if ft.is_dir() {
                    stack.push(ent.path());
                } else if ft.is_file() {
                    if skip_protected {
                        let nm = ent.file_name();
                        if is_protected_asset(&nm.to_string_lossy()) {
                            continue;
                        }
                    }
                    bytes = bytes.saturating_add(ent.metadata().map(|m| m.len()).unwrap_or(0));
                    count += 1;
                }
            }
        }
    }
    (bytes, count)
}

fn clear_dir_files(dir: &Path, skip_protected: bool) -> (usize, u64) {
    if !dir.is_dir() {
        return (0, 0);
    }
    let mut removed = 0usize;
    let mut freed = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(&cur) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file() {
                    if skip_protected {
                        let nm = ent.file_name().to_string_lossy().to_string();
                        if is_protected_asset(&nm) {
                            continue;
                        }
                    }
                    let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
                    if std::fs::remove_file(&p).is_ok() {
                        removed += 1;
                        freed = freed.saturating_add(sz);
                    }
                }
            }
        }
    }
    (removed, freed)
}

fn remove_matching_files_in_dir(dir: &Path, kind_filter: Option<&str>) -> (usize, u64) {
    let mut removed = 0usize;
    let mut freed = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(&cur) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file() {
                    let nm = ent.file_name().to_string_lossy().to_string();
                    let k = infer_media_kind(&nm, &nm);
                    let ok = match kind_filter {
                        Some("images") => matches!(k, "image" | "video"),
                        Some("files") => !matches!(k, "image" | "video"),
                        _ => true,
                    };
                    if ok {
                        let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
                        if std::fs::remove_file(&p).is_ok() {
                            removed += 1;
                            freed = freed.saturating_add(sz);
                        }
                    }
                }
            }
        }
    }
    (removed, freed)
}

fn prune_empty_parents(file_path: &Path, stop_at: &Path) {
    let mut cur = file_path.parent();
    while let Some(dir) = cur {
        if dir == stop_at || !dir.starts_with(stop_at) {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

fn prune_empty_dir_tree(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                prune_empty_dir_tree(&p);
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

#[cfg(unix)]
fn disk_space_of(path: &Path) -> (u64, u64) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let mut probe = path;
    while !probe.exists() {
        match probe.parent() {
            Some(p) => probe = p,
            None => return (0, 0),
        }
    }
    let Ok(cpath) = CString::new(probe.as_os_str().as_bytes()) else {
        return (0, 0);
    };
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(cpath.as_ptr(), &mut st) == 0 {
            let frsize = if st.f_frsize > 0 {
                st.f_frsize as u64
            } else {
                st.f_bsize as u64
            };
            let total = (st.f_blocks as u64).saturating_mul(frsize);
            let avail = (st.f_bavail as u64).saturating_mul(frsize);
            return (total, avail);
        }
    }
    (0, 0)
}

#[cfg(target_os = "windows")]
fn disk_space_of(path: &Path) -> (u64, u64) {
    use std::os::windows::ffi::OsStrExt as _;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    let mut probe = path;
    while !probe.exists() {
        match probe.parent() {
            Some(p) => probe = p,
            None => return (0, 0),
        }
    }
    let wide: Vec<u16> = probe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut avail: u64 = 0;
    let mut total: u64 = 0;
    let mut free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free)
    };
    if ok != 0 {
        (total, avail)
    } else {
        (0, 0)
    }
}

#[cfg(not(any(unix, target_os = "windows")))]
fn disk_space_of(_path: &Path) -> (u64, u64) {
    (0, 0)
}

/// Tạo đường dẫn đích không ghi đè trong thư mục tải xuống của người dùng:
/// nếu `dir/ten.ext` đã tồn tại → tự đánh số `dir/ten (1).ext`, `dir/ten (2).ext`...
pub fn next_available_download_path(dir: &Path, desired_name: &str) -> PathBuf {
    let safe = sanitize_download_name(desired_name, "");
    let base_name = if safe.is_empty() {
        "download".to_string()
    } else {
        safe
    };
    let first = dir.join(&base_name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match base_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() && e.len() <= 8 => (s, Some(e)),
        _ => (base_name.as_str(), None),
    };
    for n in 1..=9999u32 {
        let cand_name = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let cand = dir.join(&cand_name);
        if !cand.exists() {
            return cand;
        }
    }
    dir.join(format!("{stem} ({})", nonce()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn next_available_download_path_increments_on_collision() {
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("zalo-dl-dedupe-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p0 = next_available_download_path(&dir, "baocao.pdf");
        assert_eq!(p0.file_name().unwrap(), "baocao.pdf");
        std::fs::write(&p0, b"v1").unwrap();

        let p1 = next_available_download_path(&dir, "baocao.pdf");
        assert_eq!(p1.file_name().unwrap(), "baocao (1).pdf");
        std::fs::write(&p1, b"v2").unwrap();

        let p2 = next_available_download_path(&dir, "baocao.pdf");
        assert_eq!(p2.file_name().unwrap(), "baocao (2).pdf");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wallpaper_counts_once_and_survives_cache_cleanup_and_reopen() {
        let (core, dir) = test_core("wallpaper");
        core.db.switch_account(&dir, "1001").unwrap();
        let g = core.db.current_db_gen();
        let data = Some((b"image".as_slice(), crate::db::wallpaper::Effects::default()));
        core.db.set_wallpaper("1001", g, None, data).unwrap();
        core.db.set_wallpaper("1001", g, Some("t1"), data).unwrap();
        assert_eq!(core.storage_summary_fast().wallpaper_bytes, 5);
        let summary = core.storage_summary();
        assert_eq!(summary.wallpaper_bytes, 5);
        assert_eq!(summary.files_bytes, 0);
        core.clear_account_storage(&["t1".into()], "all", true, true);
        drop(core);
        let db = crate::db::Db::open_for_account(&dir, "1001").unwrap();
        let saved = db.wallpaper("1001", db.current_db_gen(), Some("t1")).unwrap();
        assert_eq!(saved.unwrap().0, b"image");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_account_storage_removes_only_files_and_keeps_messages() {
        let (core, dir) = test_core("storage-clear");
        core.ctx.lock().unwrap().uid = Some("u100".into());
        core.db.cache_message("t1", "in", "Alice", "hello", 1000, Some("m1"), Some("c1"), "webchat", "");
        let fdir = core.account_files_dir().join("t1").join("abcdef012345");
        std::fs::create_dir_all(&fdir).unwrap();
        let fpath = fdir.join("baocao.pdf");
        std::fs::write(&fpath, vec![42u8; 2048]).unwrap();
        core.db.upsert_local_file(&crate::db::LocalFileRow {
            file_key: "https://f20.zdn.vn/1/baocao.pdf".into(),
            thread_id: "t1".into(),
            msg_id: "m1".into(),
            kind: "file".into(),
            file_name: "baocao.pdf".into(),
            local_path: fpath.to_string_lossy().into_owned(),
            size_bytes: 2048,
            downloaded_at: 1000,
            last_accessed_at: 1000,
        });

        let sum = core.storage_summary();
        assert_eq!(sum.files_bytes, 2048);
        assert_eq!(sum.threads.len(), 1);
        assert_eq!(sum.threads[0].thread_id, "t1");

        let (removed, freed) = core.clear_account_storage(&["t1".into()], "all", false, false);
        assert_eq!(removed, 1);
        assert_eq!(freed, 2048);
        assert!(!fpath.exists());
        // Tin nhắn trong SQLite PHẢI còn nguyên 100%!
        let msg_count: i64 = core
            .db
            .with_read(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM messages WHERE thread_id='t1'",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(msg_count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_core(tag: &str) -> (AppCore, PathBuf) {
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("zalo-app-media-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.clone(), tx).expect("AppCore::new");
        (core, dir)
    }

    #[test]
    fn host_allowlist_only_zalo_cdn() {
        for ok in [
            "zdn.vn",
            "zadn.vn",
            "photo.zdn.vn",
            "a.b.zadn.vn",
            // File Zalo thường nằm trên *.chat.zalo.me (sync từ điện thoại).
            "zalo.me",
            "tt-files-wpa.chat.zalo.me",
            "dlfl.vn",
            "file-stal-13.dlfl.vn",
            "dlmd.me",
            "video-stal-35.dlmd.me",
        ] {
            assert!(photo_host_allowed(ok), "{ok} phải được phép");
        }
        for bad in [
            "evilzdn.vn",
            "zdn.vn.evil.com",
            "zalo.me.evil.com",
            "",
            "cdn.example.com",
        ] {
            assert!(!photo_host_allowed(bad), "{bad} không được phép");
        }
    }

    #[test]
    fn thumb_width_is_clamped_and_zero_uses_default() {
        assert_eq!(normalize_width(0), DEFAULT_THUMB_WIDTH);
        assert_eq!(normalize_width(1), MIN_THUMB_WIDTH);
        assert_eq!(normalize_width(560), 560);
        assert_eq!(normalize_width(9999), MAX_THUMB_WIDTH);
    }

    #[test]
    fn cache_key_depends_on_url_and_width() {
        assert_eq!(
            cache_key("https://a.zdn.vn/x.jpg", 560),
            cache_key("https://a.zdn.vn/x.jpg", 560)
        );
        assert_ne!(
            cache_key("https://a.zdn.vn/x.jpg", 560),
            cache_key("https://a.zdn.vn/x.jpg", 300)
        );
        assert_ne!(
            cache_key("https://a.zdn.vn/x.jpg", 560),
            cache_key("https://a.zdn.vn/y.jpg", 560)
        );
        // Sticker URLs cùng path `/webpc` nhưng khác `?eid=` PHẢI có cache_key khác nhau!
        assert_ne!(
            cache_key("https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid=26236&size=130", 130),
            cache_key("https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid=26237&size=130", 130)
        );
        // Avatar query động (`?key=...&time=...`) vẫn trúng cùng 1 cache.
        assert_eq!(
            cache_key("https://s120-ava-talk.zadn.vn/a.jpg?key=abc&time=111", 96),
            cache_key("https://s120-ava-talk.zadn.vn/a.jpg?key=xyz&time=222", 96)
        );
    }

    #[test]
    fn media_mapping_matches_tauri_shape() {
        let rows = vec![
            (
                "chat.photo".to_string(),
                "[Ảnh]".to_string(),
                r#"{"thumb":"https://a.zdn.vn/t.jpg","href":"https://a.zdn.vn/f.jpg"}"#
                    .to_string(),
            ),
            // trùng URL ảnh → dedupe
            (
                "chat.photo".to_string(),
                "[Ảnh]".to_string(),
                r#"{"thumb":"https://a.zdn.vn/t.jpg","href":"https://a.zdn.vn/f.jpg"}"#
                    .to_string(),
            ),
            // GIF: ưu tiên href .gif thay vì thumb .p
            (
                "chat.gif".to_string(),
                "[GIF]".to_string(),
                r#"{"thumb":"https://a.zdn.vn/g.p","href":"https://a.zdn.vn/g.gif"}"#
                    .to_string(),
            ),
            (
                "share.file".to_string(),
                "report.pdf".to_string(),
                r#"{"title":"report.pdf","href":"https://a.zdn.vn/r.pdf","params":"{\"fileSize\":123}"}"#
                    .to_string(),
            ),
            // file không title → fallback text
            (
                "share.file".to_string(),
                "no-title.bin".to_string(),
                r#"{"href":"https://a.zdn.vn/n.bin"}"#.to_string(),
            ),
            ("chat.text".to_string(), "hi".to_string(), "".to_string()),
        ];
        let v = media_from_rows(rows);
        let photos = v["photos"].as_array().unwrap();
        let files = v["files"].as_array().unwrap();
        assert_eq!(photos.len(), 1, "phải dedupe ảnh trùng và loại chat.gif khỏi Ảnh/Video");
        assert_eq!(photos[0]["url"], "https://a.zdn.vn/t.jpg");
        assert_eq!(photos[0]["type"], "chat.photo");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["title"], "report.pdf");
        assert_eq!(files[0]["size"], 123);
        assert_eq!(files[0]["ext"], "PDF");
        assert_eq!(files[1]["title"], "no-title.bin");
        assert_eq!(files[1]["ext"], "BIN");
    }

    #[test]
    fn media_from_rows_with_ts_detects_synced_files_and_links() {
        let dir = std::env::temp_dir().join(format!(
            "zalux-media-sync-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dl = dir.join("downloads");
        std::fs::create_dir_all(&dl).unwrap();
        std::fs::write(dl.join("MR-547-review.md"), b"# review").unwrap();

        let rows = vec![
            (
                "share.file".to_string(),
                "MR-547-review.md".to_string(),
                r#"{"title":"MR-547-review.md","href":"https://f.zdn.vn/a.md","params":"{\"fileSize\":2048}"}"#.to_string(),
                1_700_000_000_000i64,
            ),
            (
                "share.file".to_string(),
                "unsynced.zip".to_string(),
                r#"{"title":"unsynced.zip","href":"https://f.zdn.vn/b.zip"}"#.to_string(),
                1_700_000_001_000i64,
            ),
            (
                "chat.recommended".to_string(),
                "Zalux Docs".to_string(),
                r#"{"title":"Zalux Docs","href":"https://example.com/docs","thumb":"https://example.com/icon.png"}"#.to_string(),
                1_700_000_002_000i64,
            ),
        ];
        let v = media_from_rows_with_ts(rows, Some(&dir));
        let files = v["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["synced"], true);
        assert_eq!(files[0]["ext"], "MD");
        assert_eq!(files[1]["synced"], false);
        let links = v["links"].as_array().unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0]["host"], "example.com");
        assert_eq!(links[0]["title"], "Zalux Docs");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_mapping_ignores_invalid_content_and_empty_urls() {
        let rows = vec![
            (
                "chat.photo".to_string(),
                "[Ảnh]".to_string(),
                "not-json".to_string(),
            ),
            (
                "chat.photo".to_string(),
                "[Ảnh]".to_string(),
                "{}".to_string(),
            ),
            ("share.file".to_string(), "".to_string(), "{}".to_string()),
        ];
        let v = media_from_rows(rows);
        assert_eq!(v["photos"].as_array().unwrap().len(), 0);
        assert_eq!(v["files"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn thread_media_reads_sqlite_and_scopes_thread() {
        let (core, dir) = test_core("thread");
        core.db.cache_message(
            "t1",
            "them",
            "An",
            "[Ảnh]",
            1_000,
            Some("m1"),
            Some("c1"),
            "chat.photo",
            r#"{"thumb":"https://a.zdn.vn/t.jpg","href":"https://a.zdn.vn/f.jpg"}"#,
        );
        core.db
            .cache_message(            "t1", "me", "", "hello", 2_000, None, None, "chat.text", "");
        core.db.cache_message(
            "t2",
            "them",
            "Bình",
            "[Ảnh]",
            3_000,
            Some("m2"),
            Some("c2"),
            "chat.photo",
            r#"{"thumb":"https://a.zdn.vn/other.jpg"}"#,
        );
        let v = core.thread_media("t1").await.expect("thread_media");
        let photos = v["photos"].as_array().unwrap();
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0]["url"], "https://a.zdn.vn/t.jpg");
        assert_eq!(v["files"].as_array().unwrap().len(), 0);
        assert!(core.thread_media("missing").await.unwrap()["photos"]
            .as_array()
            .unwrap()
            .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn photo_thumb_rejects_bad_scheme_and_host_before_network() {
        let (core, dir) = test_core("thumb");
        let e = core
            .photo_thumb("http://a.zdn.vn/x.jpg", 560)
            .await
            .unwrap_err();
        assert_eq!(e, "chỉ tải ảnh https");
        let e = core
            .photo_thumb("https://evil.example.com/x.jpg", 560)
            .await
            .unwrap_err();
        assert_eq!(e, "host ảnh không hợp lệ");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn send_file_rejects_missing_file_before_capture_todo() {
        let (core, dir) = test_core("file");
        let e = core
            .send_file("t1", "/duong/khong/ton/tai/x.pdf")
            .await
            .unwrap_err();
        assert!(
            e.contains("không đọc được file"),
            "file thiếu phải báo lỗi file, nhận: {e}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn send_file_valid_file_requires_login_before_upload() {
        let (core, dir) = test_core("file2");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core_ev = AppCore::new(dir.clone(), tx).expect("AppCore::new");
        let p = dir.join("note.pdf");
        std::fs::write(&p, b"hello upload").unwrap();
        let e = core_ev
            .send_file("t1", p.to_str().unwrap())
            .await
            .unwrap_err();
        // File hợp lệ: dừng ở kiểm tra phiên trước khi chạm mạng.
        assert!(e.contains("đăng nhập"), "unexpected: {e}");
        let _ = core;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn send_voice_rejects_unsupported_format() {
        let (core, dir) = test_core("voice");
        let p = dir.join("clip.mp3");
        std::fs::write(&p, b"fake").unwrap();
        let e = core
            .send_voice("t1", p.to_str().unwrap())
            .await
            .unwrap_err();
        assert!(e.contains("ffmpeg"), "unexpected: {e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kind_detection_by_extension() {
        use std::path::Path;
        assert_eq!(kind_of(Path::new("a.JPG")).unwrap(), UploadKind::Image);
        assert_eq!(kind_of(Path::new("a.mp4")).unwrap(), UploadKind::Video);
        assert_eq!(kind_of(Path::new("a.opus")).unwrap(), UploadKind::Voice);
        assert_eq!(kind_of(Path::new("a.pdf")).unwrap(), UploadKind::File);
        assert!(kind_of(Path::new("noext")).is_err());
    }

    #[test]
    fn plan_upload_hashes_chunks_and_limits_size() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-media-plan-{}-{}",
            std::process::id(),
            nonce()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.bin");
        let data = vec![7u8; UPLOAD_CHUNK_BYTES + 10];
        std::fs::write(&p, &data).unwrap();
        let plan = plan_upload(&p).expect("plan");
        assert_eq!(plan.kind, UploadKind::File);
        assert_eq!(plan.size, data.len() as u64);
        assert_eq!(plan.chunks, 2);
        assert_eq!(plan.chunk_md5.len(), 2);
        assert_eq!(plan.md5, format!("{:x}", md5::compute(&data)));
        assert!(plan.width.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_upload_rejects_empty_and_oversize() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-media-limits-{}-{}",
            std::process::id(),
            nonce()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("e.png");
        std::fs::write(&empty, b"").unwrap();
        assert!(plan_upload(&empty).is_err());
        // Giả giới hạn ảnh bằng file .jpg vượt MAX_IMAGE_BYTES (sparse, không tốn RAM).
        let big = dir.join("big.jpg");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_IMAGE_BYTES + 1).unwrap();
        let e = plan_upload(&big).unwrap_err();
        assert!(e.contains("quá lớn"), "unexpected: {e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tạo WAV PCM16 mono tối giản (header 44 byte) cho test encode.
    fn write_test_wav(path: &Path, rate: u32, samples: &[i16]) {
        let mut v = Vec::new();
        let data_len = (samples.len() * 2) as u32;
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&(36 + data_len).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // PCM
        v.extend_from_slice(&1u16.to_le_bytes()); // mono
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * 2).to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            v.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, v).unwrap();
    }

    #[test]
    fn wav_to_opus_encodes_16k_mono_frames() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-media-wav-{}-{}",
            std::process::id(),
            nonce()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // 8kHz 0.1s sóng sine → resample lên 16k → 5 frame 20ms.
        let samples: Vec<i16> = (0..800)
            .map(|i| ((i as f32 * 0.1).sin() * 20000.0) as i16)
            .collect();
        let p = dir.join("sine.wav");
        write_test_wav(&p, 8000, &samples);
        let packets = prepare_voice_packets(&p).expect("encode");
        assert_eq!(packets.len(), 5, "0.1s @16k = 5 frame");
        assert!(packets.iter().all(|pkt| !pkt.is_empty()));
        // .opus có sẵn thì validate đuôi, không encode lại.
        let o = dir.join("ready.opus");
        std::fs::write(&o, b"OpusHeadfake").unwrap();
        assert!(prepare_voice_packets(&o).expect("opus").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wav_parser_rejects_non_wav() {
        assert!(parse_wav_mono16(b"ngan").is_err());
        assert!(prepare_voice_packets(std::path::Path::new("x.mp3")).is_err());
    }

    #[test]
    fn ten_luu_ve_may_an_toan() {
        // Bỏ path separator + ký tự window-quan trọng + đuôi chấm đầu tên.
        assert_eq!(sanitize_download_name("../a:b?c.jpg", ""), "_a_b_c.jpg");
        // Đuôi lấy từ URL khi tên thiếu đuôi.
        assert_eq!(
            sanitize_download_name("ảnh hóa học", "/f/chem.png?w=1"),
            "ảnh hóa học.png"
        );
        // Đuôi URL quá dài / lạ → không thêm.
        assert_eq!(sanitize_download_name("tệp", "/f/tệp.exeXXXXXX"), "tệp");
        // Giữ đuôi có sẵn trong tên.
        assert_eq!(sanitize_download_name("báo cáo.pdf", "/x/bc.pdf"), "báo cáo.pdf");
        // Chỉ dấu chấm → rỗng.
        assert_eq!(sanitize_download_name("...", ""), "");
        assert_eq!(sanitize_download_name("", ""), "");
        // Rút ngắn tên dài.
        let long = "x".repeat(200);
        let out = sanitize_download_name(&long, "");
        assert_eq!(out.chars().count(), 120);
    }

    #[test]
    fn plan_upload_streaming_md5_matches_exact_chunk_boundaries() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-media-stream-md5-{}-{}",
            std::process::id(),
            nonce()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("exact2mb.bin");
        // Đúng 2 MiB với dữ liệu biến thiên để kiểm tra MD5 tổng & từng chunk theo streaming BufReader.
        let data: Vec<u8> = (0..UPLOAD_CHUNK_BYTES).map(|i| (i % 251) as u8).collect();
        std::fs::write(&p, &data).unwrap();
        let plan = plan_upload(&p).expect("plan exact chunk");
        assert_eq!(plan.chunks, 1);
        assert_eq!(plan.chunk_md5.len(), 1);
        let expected = format!("{:x}", md5::compute(&data));
        assert_eq!(plan.md5, expected);
        assert_eq!(plan.chunk_md5[0], expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wait_file_done_cleans_waiter_on_timeout_and_cancel() {
        let dir = std::env::temp_dir().join(format!(
            "zalo-app-media-waiter-{}-{}",
            std::process::id(),
            nonce()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let core = AppCore::new(dir.clone(), tx).expect("core");

        // 1) Timeout phải tự dọn key khỏi `upload_waiters`.
        let res = core
            .wait_file_done_with_timeout("fid_timeout", Duration::from_millis(10))
            .await;
        assert!(res.is_none());
        assert!(
            !AppCore::lock(&core.upload_waiters)
                .unwrap()
                .contains_key("fid_timeout"),
            "waiter phải bị xoá sau khi timeout"
        );

        // 2) Huỷ future giữa chừng (drop) cũng phải tự dọn key qua RAII Drop guard.
        {
            use std::future::Future;
            let fut = core.wait_file_done_with_timeout("fid_cancel", Duration::from_secs(30));
            let mut fut = std::pin::pin!(fut);
            std::future::poll_fn(|cx| {
                let _ = fut.as_mut().poll(cx);
                std::task::Poll::Ready(())
            })
            .await;
            assert!(
                AppCore::lock(&core.upload_waiters)
                    .unwrap()
                    .contains_key("fid_cancel"),
                "waiter phải đã đăng ký khi đang chờ"
            );
        }
        assert!(
            !AppCore::lock(&core.upload_waiters)
                .unwrap()
                .contains_key("fid_cancel"),
            "waiter phải bị xoá khi future bị drop/huỷ"
        );

        // 3) Sự kiện `file_done` đến TRƯỚC khi `wait_file_done` đăng ký (tệp rất nhẹ)
        //    phải được trả ngay từ `upload_early_done` mà không bị treo chờ timeout.
        core.resolve_upload_file_done("fid_early", "https://f48.zdn.vn/fast.txt".into());
        let started = std::time::Instant::now();
        let early_res = core
            .wait_file_done_with_timeout("fid_early", Duration::from_secs(5))
            .await;
        assert_eq!(early_res.as_deref(), Some("https://f48.zdn.vn/fast.txt"));
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "early file_done phải trả tức thì, không chờ timeout"
        );
        assert!(
            !AppCore::lock(&core.upload_early_done)
                .unwrap()
                .contains_key("fid_early"),
            "early entry phải bị tiêu thụ sau khi đọc"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_fdata_and_register_local_folder_roundtrip() {
        let parsed: Value = serde_json::from_str(&build_folder_fdata(17, 2)).unwrap();
        assert_eq!(parsed["type"], 1);
        assert_eq!(parsed["cntImg"], 2);
        assert_eq!(parsed["total"], 17);
        assert_eq!(parsed["ver"], 2);
        assert_eq!(parsed["suffix"], "[ZaloPC_Folder]");

        let (core, dir) = test_core("folder-local");
        let sent_dir = dir.join("my_project");
        std::fs::create_dir_all(&sent_dir).unwrap();
        let url = "https://file-stal-21.dlfl.vn/no/abc/plan.zip";
        core.register_local_folder("t1", url, "my_project", &sent_dir, 4096);
        let found = core.saved_file("my_project.zip", url).expect("folder saved");
        assert!(Path::new(&found).is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_file_records_persist_and_drop_missing_paths() {
        let (core, dir) = test_core("saved-records");
        let chosen = dir.join("chosen");
        std::fs::create_dir_all(&chosen).unwrap();
        let photo = chosen.join("a.jpg");
        std::fs::write(&photo, b"jpg-bytes").unwrap();
        let url = "https://photo.zdn.vn/album/a.jpg";
        core.remember_saved_file_record("", url, photo.to_str().unwrap());
        // Entry trỏ file không tồn tại phải bị lọc khi nạp lại (không hiện "đã lưu" ma).
        let missing = dir.join("missing.jpg");
        core.remember_saved_file_record("", "https://photo.zdn.vn/album/missing.jpg", missing.to_str().unwrap());
        let map = core.load_saved_file_records("");
        assert_eq!(map.get(url).map(String::as_str), photo.to_str());
        assert!(!map.contains_key("https://photo.zdn.vn/album/missing.jpg"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cache_key_uses_deterministic_sha256_and_reads_legacy_fallback() {
        let (core, dir) = test_core("sha256-fallback");
        core.ctx.lock().unwrap().uid = Some("u_sha".into());
        let url = "https://photo.zdn.vn/abc/test.jpg?key=dynamic1&sig=dynamic2";
        let sha_k = cache_key(url, 0);
        assert_eq!(sha_k.len(), 24, "SHA-256 hex prefix 12 bytes = 24 chars");

        // Ghi sẵn file cache theo khoá `DefaultHasher` cũ -> `photo_raw` phải đọc trúng ngay không chạm mạng.
        let legacy_k = legacy_cache_key(url, 0);
        let thumbs = core.account_thumbs_dir();
        std::fs::create_dir_all(&thumbs).unwrap();
        let legacy_file = thumbs.join(format!("{legacy_k}-orig.bin"));
        std::fs::write(&legacy_file, b"\xFF\xD8\xFF\xE0legacy-jpeg-bytes").unwrap();

        let got = core.photo_raw(url).await.expect("fallback legacy cache hit");
        assert_eq!(got, b"\xFF\xD8\xFF\xE0legacy-jpeg-bytes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn export_media_to_path_preserves_managed_local_file_entry() {
        let (core, dir) = test_core("save-as-preserve");
        core.ctx.lock().unwrap().uid = Some("u_exp".into());
        let url = "https://f20.zdn.vn/files/baocao-quy4.pdf?key=tmp123";
        let fk = media_file_key(url);

        let managed_dir = core.account_files_dir().join("t1").join(short_key_hash(&fk));
        std::fs::create_dir_all(&managed_dir).unwrap();
        let managed_path = managed_dir.join("baocao-quy4.pdf");
        std::fs::write(&managed_path, b"PDF-MANAGED-CONTENT").unwrap();
        let managed_str = managed_path.to_string_lossy().into_owned();

        core.db.upsert_local_file(&crate::db::LocalFileRow {
            file_key: fk.clone(),
            thread_id: "t1".into(),
            msg_id: "m100".into(),
            kind: "file".into(),
            file_name: "baocao-quy4.pdf".into(),
            local_path: managed_str.clone(),
            size_bytes: 19,
            downloaded_at: 1000,
            last_accessed_at: 1000,
        });

        let external_dest = dir.join("external-downloads").join("exported-copy.pdf");
        let out = core
            .export_media_to_path("t1", url, &external_dest)
            .await
            .expect("export_media_to_path");
        assert_eq!(out, external_dest);
        assert_eq!(std::fs::read(&external_dest).unwrap(), b"PDF-MANAGED-CONTENT");

        // Đường dẫn quản lý nội bộ trong `local_files` PHẢI giữ nguyên, không bị ghi đè sang `external-downloads`.
        let row = core.db.lookup_local_file(&fk).expect("managed row kept");
        assert_eq!(row.local_path, managed_str);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sent_file_links_local_source_and_preserves_filename_and_me_uid() {
        let (core, dir) = test_core("sent-file-link");
        core.db.switch_account(&dir, "1000555").expect("switch_account");
        core.ctx.lock().unwrap().uid = Some("1000555".into());

        let src_file = dir.join("HopDong2026.pdf");
        std::fs::write(&src_file, b"CONTRACT-DATA-2026").unwrap();
        let cdn_url = "https://tt-files-wpa.chat.zalo.me/async/HopDong2026.pdf?sig=xyz";
        let resp = json!({"error_code": 0, "data": {"msgId": "99887766"}});

        core.link_sent_local_file(
            "t_partner",
            &src_file,
            "HopDong2026.pdf",
            18,
            "pdf",
            UploadKind::File,
            false,
            cdn_url,
            "1700000123",
            &resp,
        );
        core.cache_sent_media(
            "t_partner",
            "share.file",
            "1700000123",
            json!({
                "href": cdn_url,
                "title": "HopDong2026.pdf",
            }),
            &resp,
        );

        // 1) Tệp vừa gửi phải mở được ngay từ máy qua `saved_file` không cần tải lại từ CDN.
        let linked = core
            .saved_file("HopDong2026.pdf", cdn_url)
            .expect("phải liên kết ngay đường dẫn cục bộ");
        assert!(std::path::Path::new(&linked).is_file());

        // 2) `messages` lưu đúng tên tệp thật và `senderUid == me_uid` (không phải "Bạn" hay "[Tệp]").
        let hist = core.db.history("t_partner", None, None, 10).expect("history");
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0]["text"], "HopDong2026.pdf");
        assert_eq!(hist[0]["senderUid"], "1000555");

        // 3) Preview hội thoại trên sidebar cũng giữ tên tệp thật thay vì "[Tệp]".
        let conv = core
            .db
            .conversations()
            .into_iter()
            .find(|c| c.id == "t_partner")
            .expect("conversation row");
        assert_eq!(conv.last_text, "HopDong2026.pdf");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_image_for_upload_converts_misnamed_image_to_uploadable_image_and_leaves_docs_alone() {
        let dir = std::env::temp_dir().join(format!(
            "zalux-norm-img-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // Ảnh thật lưu với đuôi `.jxl` / `.bin` (hoặc không đuôi) phải được chuẩn hoá thành `UploadKind::Image`.
        let fake_jxl = dir.join("photo_cdn.jxl");
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([10, 120, 240]));
        img.save_with_format(&fake_jxl, image::ImageFormat::Png).unwrap();
        assert_eq!(kind_of(&fake_jxl).unwrap(), UploadKind::File);

        let normalized = normalize_image_for_upload(&fake_jxl, &dir);
        let plan = plan_upload(&normalized).expect("plan normalized image");
        assert_eq!(plan.kind, UploadKind::Image);
        assert_eq!(plan.width, Some(4));
        assert_eq!(plan.height, Some(4));

        // Tệp tài liệu thật phải giữ nguyên là `UploadKind::File`.
        let doc = dir.join("BaoCao.pdf");
        std::fs::write(&doc, b"%PDF-1.7 dummy").unwrap();
        let kept = normalize_image_for_upload(&doc, &dir);
        assert_eq!(kept, doc);
        assert_eq!(plan_upload(&kept).unwrap().kind, UploadKind::File);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_from_rows_supports_live_video_and_params_video_url() {
        let rows = vec![
            (
                "chat.video.live.msg".to_string(),
                "[Video]".to_string(),
                r#"{"params":"{\"fileUrl\":\"https://cdn.zalo.me/v1.mp4\",\"thumb\":\"https://cdn.zalo.me/t1.jpg\"}"}"#
                    .to_string(),
                2000i64,
                "m1".to_string(),
                "c1".to_string(),
            ),
            (
                "chat.video.msg".to_string(),
                "[Video]".to_string(),
                r#"{"params":{"videoUrl":"https://cdn.zalo.me/v2.mp4","thumbUrl":"https://cdn.zalo.me/t2.jpg"}}"#
                    .to_string(),
                1000i64,
                "m2".to_string(),
                "c2".to_string(),
            ),
        ];
        let val = media_from_rows_with_meta(rows, None);
        let photos = val["photos"].as_array().expect("photos array");
        assert_eq!(photos.len(), 2);
        assert_eq!(photos[0]["type"], "chat.video.live.msg");
        assert_eq!(photos[0]["href"], "https://cdn.zalo.me/v1.mp4");
        assert_eq!(photos[0]["thumb"], "https://cdn.zalo.me/t1.jpg");
        assert_eq!(photos[1]["href"], "https://cdn.zalo.me/v2.mp4");
        assert_eq!(photos[1]["thumb"], "https://cdn.zalo.me/t2.jpg");
    }

    #[test]
    fn decode_data_image_uri_handles_valid_and_invalid_inputs() {
        use base64::Engine as _;
        let payload = b"\x89PNG\r\n\x1a\nfake-png-bytes";
        let uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(payload)
        );
        assert_eq!(data_image_ext(&uri), Some("png"));
        let (ext, decoded) = decode_data_image_uri(&uri).expect("decode png data uri");
        assert_eq!(ext, "png");
        assert_eq!(decoded, payload);

        assert_eq!(data_image_ext("data:image/jpeg;base64,AAAA"), Some("jpg"));
        assert_eq!(data_image_ext("https://example.com/a.png"), None);
        assert!(decode_data_image_uri("data:image/svg+xml;base64,PHN2Zz4=").is_none());
        assert!(decode_data_image_uri("data:image/png;base64,!!!not-base64!!!").is_none());
    }

    #[tokio::test]
    async fn export_and_save_original_support_data_image_uri() {
        use base64::Engine as _;
        let (core, dir) = test_core("data-uri-export");
        let payload = b"\x89PNG\r\n\x1a\nqr-offline-test";
        let uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(payload)
        );

        let dest = dir.join("downloads").join("bank-qr.png");
        let exported = core
            .export_media_to_path("t1", &uri, &dest)
            .await
            .expect("export data uri");
        assert_eq!(exported, dest);
        assert_eq!(std::fs::read(&exported).unwrap(), payload);

        let cloud_tmp = dir.join("cloud-tmp");
        let saved = core
            .save_original_to_dir(&uri, "anh.png", &cloud_tmp)
            .await
            .expect("save data uri to dir");
        assert_eq!(saved, cloud_tmp.join("anh.png"));
        assert_eq!(std::fs::read(&saved).unwrap(), payload);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_download_validators_reject_html_json_and_truncated_videos() {
        let mp4 = Path::new("/tmp/clip.mp4");
        assert!(validate_media_content_type(mp4, "video/mp4").is_ok());
        assert!(validate_media_content_type(mp4, "application/octet-stream").is_ok());
        assert!(validate_media_content_type(mp4, "text/html; charset=utf-8").is_err());
        assert!(validate_media_content_type(mp4, "text/plain; charset=utf-8").is_err());
        assert!(validate_media_content_type(mp4, "application/json").is_err());
        assert!(validate_downloaded_media_header(mp4, b"<html>403</html>", 16).is_err());
        assert!(validate_downloaded_media_header(mp4, b"\xEF\xBB\xBF<!DOCTYPE html>", 120).is_err());
        assert!(validate_downloaded_media_header(mp4, b"{ \"error\": -1 }", 120).is_err());
        assert!(validate_downloaded_media_header(mp4, b"{\"error\":-1}", 120).is_err());
        assert!(validate_downloaded_media_header(Path::new("/tmp/a.jpg"), b"", 0).is_err());
        assert!(validate_downloaded_media_header(mp4, b"\x00\x00\x00\x18ftypisom", 2048).is_ok());
        // Tệp văn bản/JSON thông thường vẫn được tải hợp lệ
        let json_doc = Path::new("/tmp/config.json");
        assert!(validate_media_content_type(json_doc, "application/json").is_ok());
        assert!(validate_downloaded_media_header(json_doc, b"{\"ok\":true}", 11).is_ok());
    }
}

fn is_strict_media_ext(ext: &str) -> bool {
    matches!(
        ext,
        "mp4" | "mov" | "m4v" | "webm" | "mkv" | "avi" | "jpg" | "jpeg" | "png" | "webp" | "gif"
            | "m4a" | "mp3" | "aac" | "ogg"
    )
}

fn is_video_ext(ext: &str) -> bool {
    matches!(ext, "mp4" | "mov" | "m4v" | "webm" | "mkv" | "avi")
}

/// Kiểm tra header `Content-Type` khi tải media để tránh lưu trang lỗi HTML/JSON (HTTP 200) thành tệp `.mp4`/ảnh hỏng (#37).
fn validate_media_content_type(dest_path: &Path, content_type: &str) -> Result<(), String> {
    let ext = dest_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !is_strict_media_ext(&ext) {
        return Ok(());
    }
    let ct = content_type.trim();
    if ct.starts_with("text/html")
        || ct.starts_with("text/plain")
        || ct.starts_with("application/json")
        || ct.starts_with("application/xml")
        || ct.starts_with("text/xml")
    {
        return Err(format!(
            "CDN trả về nội dung lỗi ({ct}) thay vì tệp media — liên kết có thể đã hết hạn"
        ));
    }
    Ok(())
}

/// Kiểm tra các byte đầu tiên sau khi tải tệp media để không ghi đè cache/file đích bằng payload HTML/JSON hoặc video rỗng (#37).
fn validate_downloaded_media_header(
    dest_path: &Path,
    head: &[u8],
    total_bytes: u64,
) -> Result<(), String> {
    let ext = dest_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !is_strict_media_ext(&ext) {
        return Ok(());
    }
    if total_bytes == 0 {
        return Err("tệp media tải về bị rỗng (0 byte)".into());
    }
    let body = head.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(head);
    let trimmed = body
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .take(24)
        .collect::<Vec<u8>>();
    let lower = String::from_utf8_lossy(&trimmed).to_ascii_lowercase();
    let looks_json_obj = lower
        .strip_prefix('{')
        .is_some_and(|rest| rest.trim_start().starts_with('"'));
    if lower.starts_with("<!doctype")
        || lower.starts_with("<html")
        || lower.starts_with("<?xml")
        || looks_json_obj
    {
        return Err("tệp tải về là phản hồi lỗi từ CDN thay vì dữ liệu media hợp lệ".into());
    }
    if is_video_ext(&ext) && total_bytes < 64 {
        return Err("tệp video tải về bị cắt cụt không hợp lệ".into());
    }
    Ok(())
}

/// Trả đuôi ảnh chuẩn (`png`, `jpg`, `webp`, `gif`, `bmp`) nếu `src` là `data:image/<mime>;base64,...`.
pub fn data_image_ext(src: &str) -> Option<&'static str> {
    let rest = src.trim().strip_prefix("data:image/")?;
    let (mime_part, _) = rest.split_once(";base64,")?;
    let subtype = mime_part
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match subtype.as_str() {
        "png" => Some("png"),
        "jpeg" | "jpg" => Some("jpg"),
        "webp" => Some("webp"),
        "gif" => Some("gif"),
        "bmp" => Some("bmp"),
        _ => None,
    }
}

/// Giải mã `data:image/<mime>;base64,<payload>` thành `(đuôi_file, bytes)` (tối đa 16 MiB).
/// Dùng cho ảnh sinh cục bộ trong RAM (mã QR chuyển khoản offline, QR đăng nhập) để sao chép clipboard,
/// tải về máy (Save As) và lưu vào My Documents mà không qua đường dẫn file OS (tránh lỗi `ENAMETOOLONG`).
pub fn decode_data_image_uri(src: &str) -> Option<(&'static str, Vec<u8>)> {
    use base64::Engine as _;
    let ext = data_image_ext(src)?;
    let (_, b64) = src.trim().split_once(";base64,")?;
    let b64_clean = b64.trim();
    if b64_clean.is_empty() || b64_clean.len() > 24 * 1024 * 1024 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64_clean)
        .ok()?;
    if bytes.is_empty() || bytes.len() > 16 * 1024 * 1024 {
        return None;
    }
    Some((ext, bytes))
}
