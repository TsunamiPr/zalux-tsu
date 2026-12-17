//! Kho lưu trữ SQLCipher cục bộ: lược đồ bảng, chỉ mục FTS5 tiếng Việt và truy vấn tin nhắn.

pub mod wallpaper;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::chat::{
    decode_action_text, deleted_ids_from_content, recalled_ids_from_content, should_decode_text,
};

/// Bản ghi 1 tệp/media đã lưu trong kho nội bộ của tài khoản (`accounts/<uid>/files/...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFileRow {
    pub file_key: String,
    pub thread_id: String,
    pub msg_id: String,
    pub kind: String,
    pub file_name: String,
    pub local_path: String,
    pub size_bytes: u64,
    pub downloaded_at: i64,
    pub last_accessed_at: i64,
}

/// Thống kê lịch sử tương tác theo từng hội thoại (phục vụ Quản lý bạn bè & Quản lý nhóm).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadInteractionStat {
    pub thread_id: String,
    pub total_msgs: i64,
    pub my_msgs: i64,
    pub other_msgs: i64,
    pub last_ts: i64,
    pub first_ts: i64,
    pub last_my_ts: i64,
}

pub(crate) struct ThreadDeleteCutoff {
    row_id: i64,
    preview_ts: i64,
}

#[derive(Clone)]
pub struct Db {
    pub conn: Arc<Mutex<rusqlite::Connection>>,
    /// Kết nối chỉ đọc (WAL MVCC) dành riêng cho đường đọc UI trực tiếp (history/conversations).
    read_conn: Arc<Mutex<Option<rusqlite::Connection>>>,
    /// Kết nối chỉ đọc WAL tách biệt (4 MiB cache) cho tác vụ nền (storage_summary,
    /// unresolved_sender_ids, backfill_cached_sender_names) để không bao giờ chặn UI đọc hội thoại.
    bg_read_conn: Arc<Mutex<Option<rusqlite::Connection>>>,
    /// Kết nối WAL chỉ đọc dành riêng cho tìm kiếm (cô lập hoàn toàn khỏi `read_conn`
    /// để tìm kiếm không bao giờ chặn lịch sử chat, thông báo hay tin ẩn).
    search_conn: Arc<Mutex<Option<rusqlite::Connection>>>,
    /// Tập tay cầm `sqlite3_interrupt` (lock-free, Send+Sync) của mọi kết nối đang mở
    /// để ngắt tức thì các truy vấn dài khi đăng xuất, đổi tài khoản hoặc xoá DB.
    interrupt_handles: Arc<Mutex<Vec<rusqlite::InterruptHandle>>>,
    /// Bộ đếm thế hệ tìm kiếm: truy vấn cũ đang chờ lock sẽ tự huỷ tức thì khi có từ khoá mới.
    search_gen: Arc<std::sync::atomic::AtomicU64>,
    /// Đường dẫn DB hiện đang mở (`None` khi đang dùng DB trống trong RAM).
    current_path: Arc<Mutex<Option<PathBuf>>>,
    /// UID tài khoản sở hữu phiên DB đang mở (`None` khi `Db::open` chung hoặc `switch_to_empty`).
    owner_uid: Arc<Mutex<Option<String>>>,
    /// Thế hệ kết nối DB (tăng đơn điệu mỗi lần `switch_account` / `switch_to_empty`).
    db_gen: Arc<std::sync::atomic::AtomicU64>,
    /// Tombstone các `msg_id`/`cli_msg_id` đã bị xoá (lưu bền trong bảng `deleted_tombstones`)
    /// để `get-last-msgs` và `transfer-sync-v2` không bao giờ hồi sinh tin đã xoá.
    deleted_ids: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Cache RAM các tin đang ở Thùng rác (`trashed=1`) hoặc Ẩn (`hidden=1`) để
    /// `is_message_trashed_or_hidden` tra cứu O(1) không chạm SQLite trong vòng lặp `get-last-msgs`.
    trashed_or_hidden_ids: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Cờ FTS5 v2 `messages_fts(text, thread_id)` đã nạp đủ lịch sử (`fts5_ready_v2 == '1'`).
    fts_ready: Arc<std::sync::atomic::AtomicBool>,
    /// Cờ các partial index (hidden/trashed/recalled/reactions/mentions) đã sẵn sàng (`partial_idx_v1 == '1'`).
    partial_idx_ready: Arc<std::sync::atomic::AtomicBool>,
    /// Chống chạy chồng 2 luồng backfill FTS5 + partial index song song.
    fts_backfilling: Arc<std::sync::atomic::AtomicBool>,
    /// Tạm dừng vòng lặp `db-fts5-backfill` ngay lập tức khi bắt đầu bulk sync mới.
    fts_backfill_paused: Arc<std::sync::atomic::AtomicBool>,
}

fn load_trashed_or_hidden_from_conn(
    conn: &rusqlite::Connection,
) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT thread_id, COALESCE(msg_id, ''), COALESCE(cli_msg_id, ''), COALESCE(ts, 0)
         FROM messages WHERE hidden = 1
         UNION ALL
         SELECT thread_id, COALESCE(msg_id, ''), COALESCE(cli_msg_id, ''), COALESCE(ts, 0)
         FROM messages WHERE trashed = 1",
    ) else {
        return set;
    };
    if let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    }) {
        for (tid, mid, cid, ts) in rows.flatten() {
            if !mid.trim().is_empty() && mid != "0" {
                set.insert(mid);
            }
            if !cid.trim().is_empty() && cid != "0" {
                set.insert(cid);
            }
            if !tid.trim().is_empty() && ts > 0 {
                set.insert(format!("ts:{}:{ts}", tid.trim()));
            }
        }
    }
    set
}

fn load_fts_ready_from_conn(conn: &rusqlite::Connection) -> bool {
    conn.query_row(
        "SELECT value FROM settings WHERE key = 'fts5_ready_v2'",
        [],
        |r| r.get::<_, String>(0),
    )
    .map(|v| v == "1")
    .unwrap_or(false)
}

fn load_partial_idx_ready_from_conn(conn: &rusqlite::Connection) -> bool {
    conn.query_row(
        "SELECT value FROM settings WHERE key = 'partial_idx_v1'",
        [],
        |r| r.get::<_, String>(0),
    )
    .map(|v| v == "1")
    .unwrap_or(false)
}

const PARTIAL_INDEX_DDLS: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS idx_messages_hidden_ts ON messages(ts DESC) WHERE hidden = 1",
    "CREATE INDEX IF NOT EXISTS idx_messages_trashed_ts ON messages(ts DESC) WHERE trashed = 1",
    "CREATE INDEX IF NOT EXISTS idx_messages_recalled_ts ON messages(ts DESC) WHERE msg_type IN ('chat.undo', 'recall')",
    "CREATE INDEX IF NOT EXISTS idx_messages_reactions_ts ON messages(ts DESC) WHERE reactions IS NOT NULL AND length(reactions) > 2",
    "CREATE INDEX IF NOT EXISTS idx_messages_at_mention_ts ON messages(ts DESC) WHERE instr(text, '@') > 0",
    "CREATE INDEX IF NOT EXISTS idx_messages_delete_notices ON messages(thread_id) WHERE msg_type = 'chat.delete'",
];

const FTS5_DROP_MAIN_TRIGGERS_DDL: &str = "
    DROP TRIGGER IF EXISTS messages_ai;
    DROP TRIGGER IF EXISTS messages_ad;
    DROP TRIGGER IF EXISTS messages_au;
";

const FTS5_DROP_BG_TRIGGERS_DDL: &str = "
    DROP TRIGGER IF EXISTS messages_fts_bg_ad;
    DROP TRIGGER IF EXISTS messages_fts_bg_au;
";

const FTS5_CREATE_MAIN_TRIGGERS_DDL: &str = "
    CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
        INSERT INTO messages_fts(rowid, text, thread_id) VALUES (new.id, new.text, new.thread_id);
    END;
    CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
        INSERT INTO messages_fts(messages_fts, rowid, text, thread_id) VALUES('delete', old.id, old.text, old.thread_id);
    END;
    CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE OF text, thread_id ON messages BEGIN
        INSERT INTO messages_fts(messages_fts, rowid, text, thread_id) VALUES('delete', old.id, old.text, old.thread_id);
        INSERT INTO messages_fts(rowid, text, thread_id) VALUES (new.id, new.text, new.thread_id);
    END;
";

const FTS5_CREATE_BG_TRIGGERS_DDL: &str = "
    CREATE TRIGGER IF NOT EXISTS messages_fts_bg_ad AFTER DELETE ON messages
    WHEN old.id <= COALESCE((SELECT CAST(value AS INTEGER) FROM settings WHERE key = 'fts5_cursor_id'), 0)
    BEGIN
        INSERT INTO messages_fts(messages_fts, rowid, text, thread_id)
        VALUES('delete', old.id, old.text, old.thread_id);
    END;
    CREATE TRIGGER IF NOT EXISTS messages_fts_bg_au AFTER UPDATE OF text, thread_id ON messages
    WHEN old.id <= COALESCE((SELECT CAST(value AS INTEGER) FROM settings WHERE key = 'fts5_cursor_id'), 0)
    BEGIN
        INSERT INTO messages_fts(messages_fts, rowid, text, thread_id)
        VALUES('delete', old.id, old.text, old.thread_id);
        INSERT INTO messages_fts(rowid, text, thread_id)
        VALUES(new.id, new.text, new.thread_id);
    END;
";

#[inline]
fn is_combining_diacritic(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036f}' | '\u{1ab0}'..='\u{1aff}' | '\u{1dc0}'..='\u{1dff}'
    )
}

/// Gấp dấu tiếng Việt (cả NFC dựng sẵn lẫn dấu tổ hợp NFD) + hạ chữ thường dùng để so khớp
/// cụm từ không dấu chính xác (vd: `"chi 2"` khớp `"chị 2"`, `"Chị 2 ơi"` nhưng không khớp `"chính ... 2026"`).
fn fold_vi_diacritics(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars().flat_map(|c| c.to_lowercase()) {
        if is_combining_diacritic(ch) {
            continue;
        }
        let mapped = match ch {
            'à' | 'á' | 'ạ' | 'ả' | 'ã' | 'â' | 'ầ' | 'ấ' | 'ậ' | 'ẩ' | 'ẫ' | 'ă' | 'ằ' | 'ắ'
            | 'ặ' | 'ẳ' | 'ẵ' => 'a',
            'è' | 'é' | 'ẹ' | 'ẻ' | 'ẽ' | 'ê' | 'ề' | 'ế' | 'ệ' | 'ể' | 'ễ' => 'e',
            'ì' | 'í' | 'ị' | 'ỉ' | 'ĩ' => 'i',
            'ò' | 'ó' | 'ọ' | 'ỏ' | 'õ' | 'ô' | 'ồ' | 'ố' | 'ộ' | 'ổ' | 'ỗ' | 'ơ' | 'ờ' | 'ớ'
            | 'ợ' | 'ở' | 'ỡ' => 'o',
            'ù' | 'ú' | 'ụ' | 'ủ' | 'ũ' | 'ư' | 'ừ' | 'ứ' | 'ự' | 'ử' | 'ữ' => 'u',
            'ỳ' | 'ý' | 'ỵ' | 'ỷ' | 'ỹ' => 'y',
            'đ' => 'd',
            other => other,
        };
        out.push(mapped);
    }
    out
}

/// Xây dựng biểu thức FTS5 an toàn từ từ khoá người dùng:
/// - 1 từ (vd `"báo"`): `"báo"*` (tìm tiền tố).
/// - Nhiều từ (vd `"chị 2"`, `"báo cáo"`): truy vấn **cụm từ liền kề** `"chị 2"*` trong FTS5
///   để không trả về các tin rời rạc kiểu `"chính ... 2026"`, sau đó hậu kiểm chính xác
///   dấu tiếng Việt (nếu người dùng có gõ dấu) hoặc không dấu (nếu gõ không dấu).
fn build_fts5_query(query: &str) -> Option<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in query.chars() {
        if ch.is_alphanumeric() || (!cur.is_empty() && is_combining_diacritic(ch)) {
            cur.push(ch);
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        return None;
    }
    let phrase: String = tokens
        .into_iter()
        .take(8)
        .map(|t| t.replace('"', "\"\""))
        .collect::<Vec<_>>()
        .join(" ");
    Some(format!("\"{phrase}\"*"))
}

const MAX_DELETED_TOMBSTONES: usize = 10_000;

fn next_tombstone_clock_us() -> i64 {
    static LAST_US: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    let now_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0);
    let mut prev = LAST_US.load(std::sync::atomic::Ordering::Relaxed);
    loop {
        let next = now_us.max(prev + 1);
        match LAST_US.compare_exchange_weak(
            prev,
            next,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(cur) => prev = cur,
        }
    }
}

fn load_deleted_ids_from_conn(conn: &rusqlite::Connection) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT tomb_key FROM deleted_tombstones ORDER BY deleted_at DESC LIMIT ?1",
    ) {
        if let Ok(rows) = stmt.query_map(rusqlite::params![MAX_DELETED_TOMBSTONES as i64], |r| {
            r.get::<_, String>(0)
        }) {
            for k in rows.flatten() {
                if !k.trim().is_empty() && k != "0" {
                    set.insert(k);
                }
            }
        }
    }
    if let Ok(raw) = conn.query_row(
        "SELECT value FROM settings WHERE key = 'deleted_msg_ids'",
        [],
        |r| r.get::<_, String>(0),
    ) {
        if let Ok(legacy) = serde_json::from_str::<Vec<String>>(&raw) {
            for s in legacy {
                if !s.trim().is_empty() && s != "0" && set.len() < MAX_DELETED_TOMBSTONES {
                    set.insert(s);
                }
            }
        }
    }
    set
}

fn record_deleted_tombstones_in_conn(conn: &rusqlite::Connection, keys: &[String]) -> bool {
    if keys.is_empty() {
        return false;
    }
    let mut wrote = false;
    if let Ok(mut ins) = conn.prepare_cached(
        "INSERT INTO deleted_tombstones (tomb_key, deleted_at)
         VALUES (?1, ?2)
         ON CONFLICT(tomb_key) DO UPDATE SET deleted_at = excluded.deleted_at",
    ) {
        for k in keys {
            let trimmed = k.trim();
            if trimmed.is_empty() || trimmed == "0" {
                continue;
            }
            let stamp = next_tombstone_clock_us();
            if ins.execute(rusqlite::params![trimmed, stamp]).is_ok() {
                wrote = true;
            }
        }
    }
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM deleted_tombstones", [], |r| r.get(0))
        .unwrap_or(0);
    if total > MAX_DELETED_TOMBSTONES as i64 {
        let _ = conn.execute(
            "DELETE FROM deleted_tombstones
             WHERE tomb_key NOT IN (
                 SELECT tomb_key FROM deleted_tombstones
                 ORDER BY deleted_at DESC
                 LIMIT ?1
             )",
            rusqlite::params![MAX_DELETED_TOMBSTONES as i64],
        );
        return true;
    }
    let _ = wrote;
    false
}

/// Thư mục dữ liệu riêng cho từng tài khoản: `<data_dir>/accounts/<uid>`.
/// Trả `None` nếu `uid` rỗng hoặc chứa ký tự không an toàn cho đường dẫn.
pub fn account_dir(data_dir: &Path, uid: &str) -> Option<PathBuf> {
    let uid = uid.trim();
    if uid.is_empty()
        || uid.len() > 64
        || !uid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(data_dir.join("accounts").join(uid))
}

fn read_account_uid_from_db(path: &Path, uid_hint: Option<&str>) -> Option<String> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .ok()?;
    if !is_plaintext_sqlite_file(path) {
        let key_hex = uid_hint.and_then(crate::vault::current_db_key_hex)?;
        apply_sqlcipher_key(&conn, &key_hex).ok()?;
    }
    let _ = conn.busy_timeout(std::time::Duration::from_millis(5000));
    conn.query_row(
        "SELECT value FROM settings WHERE key='account_uid'",
        [],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

fn move_sqlite_bundle(src: &Path, dst: &Path) {
    let _ = std::fs::rename(src, dst);
    for suffix in ["-wal", "-shm", "-journal"] {
        let s = PathBuf::from(format!("{}{suffix}", src.display()));
        if s.exists() {
            let d = PathBuf::from(format!("{}{suffix}", dst.display()));
            let _ = std::fs::rename(&s, &d);
        }
    }
}

/// Chuẩn bị đường dẫn DB riêng `<data_dir>/accounts/<uid>/zalo-lite.db`.
/// Nếu có `zalo-lite.db` legacy ở root:
/// - Cùng `account_uid == uid` → di dời nguyên vẹn vào thư mục tài khoản.
/// - Không có `account_uid` hoặc khác `uid` (có nguy cơ trộn lẫn lịch sử tài khoản cũ)
///   → backup sang `zalo-lite.legacy.db.bak` để tài khoản mới bắt đầu sạch 100%.
fn prepare_account_db_path(data_dir: &Path, uid: &str) -> Result<PathBuf, String> {
    let acct_dir = account_dir(data_dir, uid)
        .ok_or_else(|| format!("uid tài khoản không hợp lệ: {uid}"))?;
    std::fs::create_dir_all(&acct_dir)
        .map_err(|e| format!("tạo thư mục tài khoản {}: {e}", acct_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(md) = std::fs::metadata(&acct_dir) {
            let mut p = md.permissions();
            p.set_mode(0o700);
            let _ = std::fs::set_permissions(&acct_dir, p);
        }
    }
    let target = acct_dir.join("zalo-lite.db");
    let legacy = data_dir.join("zalo-lite.db");
    if !target.exists() && legacy.exists() {
        let legacy_uid = read_account_uid_from_db(&legacy, Some(uid));
        if legacy_uid.as_deref() == Some(uid) {
            move_sqlite_bundle(&legacy, &target);
            eprintln!("[db] di dời DB tài khoản sang {}", target.display());
        } else {
            let mut bak = data_dir.join("zalo-lite.legacy.db.bak");
            if bak.exists() {
                bak = data_dir.join(format!("zalo-lite.legacy-{}.db.bak", now_seconds()));
            }
            move_sqlite_bundle(&legacy, &bak);
            eprintln!(
                "[db] backup DB legacy (chưa tách/khác tài khoản) sang {} -> tạo DB sạch cho uid hiện tại",
                bak.display()
            );
        }
    }
    Ok(target)
}

fn is_plaintext_sqlite_file(path: &Path) -> bool {
    use std::io::Read as _;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut hdr = [0u8; 16];
    f.read_exact(&mut hdr).is_ok() && &hdr == b"SQLite format 3\0"
}

fn remove_sqlite_sidecars(path: &Path) {
    for suffix in ["-wal", "-shm", "-journal"] {
        let s = PathBuf::from(format!("{}{suffix}", path.display()));
        if s.exists() {
            let _ = std::fs::remove_file(&s);
        }
    }
}

fn apply_sqlcipher_key(conn: &rusqlite::Connection, key_hex: &str) -> Result<(), String> {
    let k = key_hex.trim();
    if k.len() != 64 || !k.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("khoá SQLCipher không hợp lệ (cần đúng 64 ký tự hex)".to_string());
    }
    conn.execute_batch(&format!("PRAGMA key = \"x'{k}'\";"))
        .map_err(|e| format!("áp khoá SQLCipher: {e}"))
}

/// Di trú an toàn, nguyên tử từ SQLite thường -> SQLCipher AES-256 (`sqlcipher_export`).
/// Chỉ thay file gốc sau khi kiểm tra `PRAGMA quick_check = ok` trên bản mã hoá tạm.
fn migrate_plaintext_to_sqlcipher(path: &Path, key_hex: &str) -> Result<(), String> {
    let k = key_hex.trim();
    if k.len() != 64 || !k.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("khoá SQLCipher không hợp lệ".to_string());
    }
    let tmp_path = PathBuf::from(format!("{}.enc.tmp", path.display()));
    let _ = std::fs::remove_file(&tmp_path);
    remove_sqlite_sidecars(&tmp_path);
    if let Some(parent) = tmp_path.parent() {
        crate::vault::set_dir_mode_0700(parent);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|e| format!("tạo tệp DB mã hoá tạm 0600 {}: {e}", tmp_path.display()))?;
    }

    let escaped_tmp = tmp_path.to_string_lossy().replace('\'', "''");
    {
        let plain = rusqlite::Connection::open(path)
            .map_err(|e| format!("mở DB thường để mã hoá {}: {e}", path.display()))?;
        let _ = plain.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA wal_checkpoint(TRUNCATE);");
        let attach_sql = format!(
            "ATTACH DATABASE '{escaped_tmp}' AS encrypted KEY \"x'{k}'\";"
        );
        plain
            .execute_batch(&attach_sql)
            .map_err(|e| format!("attach DB mã hoá tạm: {e}"))?;
        let export_res = plain.query_row("SELECT sqlcipher_export('encrypted');", [], |_| Ok(()));
        let _ = plain.execute_batch("DETACH DATABASE encrypted;");
        if let Err(e) = export_res {
            let _ = std::fs::remove_file(&tmp_path);
            remove_sqlite_sidecars(&tmp_path);
            return Err(format!("sqlcipher_export thất bại: {e}"));
        }
    }

    // Xác minh toàn vẹn bản mã hoá tạm trước khi thay thế file gốc.
    {
        let check_conn = rusqlite::Connection::open(&tmp_path)
            .map_err(|e| format!("mở lại DB mã hoá tạm: {e}"))?;
        apply_sqlcipher_key(&check_conn, k)?;
        let qc: String = check_conn
            .query_row("PRAGMA quick_check;", [], |r| r.get(0))
            .map_err(|e| format!("quick_check DB mã hoá: {e}"))?;
        if !qc.eq_ignore_ascii_case("ok") {
            let _ = std::fs::remove_file(&tmp_path);
            remove_sqlite_sidecars(&tmp_path);
            return Err(format!("quick_check DB mã hoá không đạt: {qc}"));
        }
    }
    crate::vault::set_file_mode_0600(&tmp_path);
    remove_sqlite_sidecars(&tmp_path);

    let bak_path = PathBuf::from(format!("{}.plain.bak", path.display()));
    let _ = std::fs::remove_file(&bak_path);
    remove_sqlite_sidecars(path);
    std::fs::rename(path, &bak_path)
        .map_err(|e| format!("tạo backup trước khi đổi sang DB mã hoá: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::rename(&bak_path, path);
        return Err(format!("đổi tên DB mã hoá sang vị trí chính: {e}"));
    }
    let _ = std::fs::remove_file(&bak_path);
    crate::vault::set_file_mode_0600(path);
    eprintln!(
        "[db] đã di trú & mã hoá SQLCipher AES-256 thành công: {}",
        path.display()
    );
    Ok(())
}

fn open_connection_at(
    path: &Path,
    db_key_hex: Option<&str>,
) -> Result<rusqlite::Connection, String> {
    open_connection_at_with_timeout(path, db_key_hex, 5000)
}

fn open_connection_at_with_timeout(
    path: &Path,
    db_key_hex: Option<&str>,
    busy_ms: u64,
) -> Result<rusqlite::Connection, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("tạo thư mục dữ liệu {}: {e}", parent.display()))?;
    }

    let existed_nonempty = std::fs::metadata(path).map(|m| m.len() >= 16).unwrap_or(false);
    let was_plaintext = existed_nonempty && is_plaintext_sqlite_file(path);

    if let Some(key_hex) = db_key_hex {
        if was_plaintext {
            migrate_plaintext_to_sqlcipher(path, key_hex).map_err(|e| {
                format!(
                    "di trú sang SQLCipher thất bại cho {} (từ chối hạ cấp về plaintext): {e}",
                    path.display()
                )
            })?;
        }
    } else if existed_nonempty && !was_plaintext {
        return Err(
            "CSDL đã được mã hoá SQLCipher nhưng OS Keyring chưa sẵn sàng — hãy bật gnome-keyring/KWallet rồi thử lại."
                .to_string(),
        );
    }

    let mut conn = rusqlite::Connection::open(path)
        .map_err(|e| format!("mở {}: {e}", path.display()))?;
    if let Some(key_hex) = db_key_hex {
        apply_sqlcipher_key(&conn, key_hex)?;
        let _ = conn.busy_timeout(std::time::Duration::from_millis(busy_ms));
        // Kiểm tra mở khoá được DB SAU KHI đã đặt `busy_timeout`; CHỈ dời DB cũ sang `.locked-*.bak`
        // khi mã lỗi thực sự là `ErrorCode::NotADatabase` (`SQLITE_NOTADB` — sai khoá giải mã).
        // Với `SQLITE_BUSY` / `SQLITE_LOCKED` / lỗi IO, trả `Err` ngay, tuyệt đối không rename/xoá DB!
        if existed_nonempty {
            match conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0)) {
                Ok(_) => {}
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.code == rusqlite::ErrorCode::NotADatabase =>
                {
                    drop(conn);
                    let locked_bak = PathBuf::from(format!(
                        "{}.locked-{}.bak",
                        path.display(),
                        now_seconds()
                    ));
                    move_sqlite_bundle(path, &locked_bak);
                    eprintln!(
                        "[db] không mở khoá được DB mã hoá cũ (SQLITE_NOTADB — có thể Keyring đã bị đặt lại); \
                         đã cất bản cũ sang {} và khởi tạo DB mới",
                        locked_bak.display()
                    );
                    conn = rusqlite::Connection::open(path)
                        .map_err(|e| format!("tạo lại DB mã hoá {}: {e}", path.display()))?;
                    apply_sqlcipher_key(&conn, key_hex)?;
                    let _ = conn.busy_timeout(std::time::Duration::from_millis(busy_ms));
                }
                Err(e) => {
                    return Err(format!("không thể truy cập DB mã hoá {}: {e}", path.display()));
                }
            }
        }
    } else {
        let _ = conn.busy_timeout(std::time::Duration::from_millis(busy_ms));
        if existed_nonempty {
            if let Err(e) =
                conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
            {
                return Err(format!("không thể truy cập DB {}: {e}", path.display()));
            }
        }
    }

    // Tối ưu tốc độ đọc/ghi đồng thời + giữ page B-tree đã giải mã SQLCipher nóng trong RAM (24 MiB):
    let _ = conn.execute_batch(&format!(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA wal_autocheckpoint = 1000;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -24000;
         PRAGMA mmap_size = 0;
         PRAGMA busy_timeout = {busy_ms};"
    ));
    conn.set_prepared_statement_cache_capacity(64);
    crate::vault::set_file_mode_0600(path);
    init_schema(&conn)?;
    Ok(conn)
}

fn open_read_connection_at(
    path: &Path,
    db_key_hex: Option<&str>,
    cache_kib: i32,
) -> Option<rusqlite::Connection> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    if let Some(key_hex) = db_key_hex {
        if apply_sqlcipher_key(&conn, key_hex).is_err() {
            return None;
        }
    }
    let _ = conn.busy_timeout(std::time::Duration::from_millis(5000));
    let _ = conn.execute_batch(&format!(
        "PRAGMA query_only = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -{cache_kib};
         PRAGMA mmap_size = 0;
         PRAGMA busy_timeout = 5000;"
    ));
    conn.set_prepared_statement_cache_capacity(64);
    // Đảm bảo kết nối đọc giải mã được bảng trước khi trả về.
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
        .ok()?;
    Some(conn)
}

fn init_schema(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                thread_id TEXT NOT NULL,
                direction TEXT NOT NULL,
                sender TEXT,
                text TEXT NOT NULL,
                ts INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS user_names (
                uid TEXT PRIMARY KEY,
                name TEXT NOT NULL
            );
            -- Registry hội thoại đã đồng bộ (sync-v2 / preload / cache). Không
            -- chứa secret; `last_text` chỉ là preview ngắn hiển thị sidebar.
            CREATE TABLE IF NOT EXISTS conversations (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL DEFAULT '',
                avatar TEXT NOT NULL DEFAULT '',
                conv_type TEXT NOT NULL DEFAULT 'unknown',
                hidden INTEGER NOT NULL DEFAULT 0,
                muted INTEGER NOT NULL DEFAULT 0,
                pinned INTEGER NOT NULL DEFAULT 0,
                unread INTEGER NOT NULL DEFAULT 0,
                last_ts INTEGER NOT NULL DEFAULT 0,
                last_msg_id TEXT NOT NULL DEFAULT '',
                last_cli_msg_id TEXT NOT NULL DEFAULT '',
                last_text TEXT NOT NULL DEFAULT '',
                last_msg_type TEXT NOT NULL DEFAULT '',
                updated_at INTEGER NOT NULL DEFAULT 0
            );
            -- Watermark trạng thái Đã nhận / Đã xem của từng người nhận theo hội thoại
            -- (đối chiếu theo mốc globalMsgId cao nhất của từng thành viên).
            CREATE TABLE IF NOT EXISTS conv_msg_status (
                thread_id TEXT NOT NULL,
                uid TEXT NOT NULL,
                seen_msg_id INTEGER NOT NULL DEFAULT 0,
                deliver_msg_id INTEGER NOT NULL DEFAULT 0,
                updated_ts INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (thread_id, uid)
            );
            -- Bảng Todo cục bộ (fallback minh bạch khi tài khoản đã chuyển sang task.chat.zalo.me và board-wpa trả -69).
            CREATE TABLE IF NOT EXISTS local_todos (
                id TEXT PRIMARY KEY,
                content TEXT NOT NULL,
                done INTEGER NOT NULL DEFAULT 0,
                thread_id TEXT NOT NULL DEFAULT '',
                due_ms INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL DEFAULT 0
            );
            -- Watermark đồng bộ tăng dần (diff sync) theo partition_key của từng hội thoại.
            CREATE TABLE IF NOT EXISTS sync_watermarks (
                partition_key TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL DEFAULT '',
                synced_min_ts INTEGER NOT NULL DEFAULT 0,
                synced_max_ts INTEGER NOT NULL DEFAULT 0,
                full_synced INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT 0
            );
            -- Sổ cái các sự kiện reaction (chống đếm trùng action_id qua restart & giữ lại
            -- cả các reaction đến trước khi tin nhắn tương ứng được đồng bộ vào `messages`).
            CREATE TABLE IF NOT EXISTS reaction_actions (
                action_id TEXT PRIMARY KEY,
                msg_id TEXT NOT NULL DEFAULT '',
                cli_msg_id TEXT NOT NULL DEFAULT '',
                icon TEXT NOT NULL DEFAULT '',
                uid TEXT NOT NULL DEFAULT '',
                removed INTEGER NOT NULL DEFAULT 0,
                ts INTEGER NOT NULL DEFAULT 0
            );
            -- Chỉ mục tệp/media đã lưu cục bộ theo từng tài khoản (`accounts/<uid>/files/...`)
            -- để chống đụng tên, tái sử dụng khi đổi token CDN và quản lý dung lượng từng hội thoại.
            CREATE TABLE IF NOT EXISTS local_files (
                file_key TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL DEFAULT '',
                msg_id TEXT NOT NULL DEFAULT '',
                kind TEXT NOT NULL DEFAULT 'file',
                file_name TEXT NOT NULL DEFAULT '',
                local_path TEXT NOT NULL DEFAULT '',
                size_bytes INTEGER NOT NULL DEFAULT 0,
                downloaded_at INTEGER NOT NULL DEFAULT 0,
                last_accessed_at INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_lf_thread ON local_files(thread_id);
            CREATE INDEX IF NOT EXISTS idx_lf_kind ON local_files(kind);
            -- Bảng tombstone tin nhắn đã xoá cắt tỉa theo thời gian xoá `deleted_at DESC`
            -- (thay thế mảng JSON `settings['deleted_msg_ids']` từng sắp xếp sai theo `.len()`).
            CREATE TABLE IF NOT EXISTS deleted_tombstones (
                tomb_key TEXT PRIMARY KEY,
                deleted_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_deleted_tombstones_at ON deleted_tombstones(deleted_at DESC);",
        )
        .map_err(|e| e.to_string())?;
        // Di trú 1 lần mảng `settings['deleted_msg_ids']` cũ sang bảng `deleted_tombstones`.
        if let Ok(raw_legacy_del) = conn.query_row(
            "SELECT value FROM settings WHERE key = 'deleted_msg_ids'",
            [],
            |r| r.get::<_, String>(0),
        ) {
            if let Ok(legacy_list) = serde_json::from_str::<Vec<String>>(&raw_legacy_del) {
                let _ = record_deleted_tombstones_in_conn(conn, &legacy_list);
            }
            let _ = conn.execute("DELETE FROM settings WHERE key = 'deleted_msg_ids'", []);
        }
        // Nâng cấp tự động bảng `reaction_actions` cũ (chỉ có 1 cột `action_id`):
        // tạo lại đủ 7 cột + làm sạch `messages.reactions` cũ bị đếm kép để tổng hợp lại chính xác từ luồng sự kiện 610/611.
        let ra_has_msg_id: bool = conn
            .prepare("PRAGMA table_info(reaction_actions)")
            .and_then(|mut s| {
                let cols: Vec<String> = s
                    .query_map([], |r| r.get::<_, String>(1))?
                    .filter_map(Result::ok)
                    .collect();
                Ok(cols.iter().any(|c| c == "msg_id"))
            })
            .unwrap_or(true);
        if !ra_has_msg_id {
            let _ = conn.execute_batch(
                "DROP TABLE IF EXISTS reaction_actions;
                 CREATE TABLE reaction_actions (
                     action_id TEXT PRIMARY KEY,
                     msg_id TEXT NOT NULL DEFAULT '',
                     cli_msg_id TEXT NOT NULL DEFAULT '',
                     icon TEXT NOT NULL DEFAULT '',
                     uid TEXT NOT NULL DEFAULT '',
                     removed INTEGER NOT NULL DEFAULT 0,
                     ts INTEGER NOT NULL DEFAULT 0
                 );
                 UPDATE messages SET reactions = NULL;",
            );
        }
        let _ = conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_ra_msg ON reaction_actions(msg_id);
             CREATE INDEX IF NOT EXISTS idx_ra_cli ON reaction_actions(cli_msg_id);",
        );
        // Dọn dẹp bản ghi trùng lịch sử do bản cũ lưu cả `actionId` (`18...` từ WS 612)
        // lẫn `msgId` (`85...` từ queue 610/611) cho cùng 1 lượt thả cảm xúc, rồi tính lại `messages.reactions`.
        {
            let affected: Vec<(String, String)> = conn
                .prepare(
                    "SELECT DISTINCT a.msg_id, a.cli_msg_id FROM reaction_actions a
                     WHERE a.action_id LIKE '18%'
                       AND EXISTS (
                           SELECT 1 FROM reaction_actions b
                           WHERE b.msg_id = a.msg_id
                             AND b.uid = a.uid
                             AND b.icon = a.icon
                             AND b.removed = a.removed
                             AND b.action_id NOT LIKE '18%'
                       )",
                )
                .and_then(|mut s| {
                    Ok(s.query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?
                    .filter_map(Result::ok)
                    .collect())
                })
                .unwrap_or_default();
            if !affected.is_empty() {
                let _ = conn.execute(
                    "DELETE FROM reaction_actions
                     WHERE action_id LIKE '18%'
                       AND EXISTS (
                           SELECT 1 FROM reaction_actions b
                           WHERE b.msg_id = reaction_actions.msg_id
                             AND b.uid = reaction_actions.uid
                             AND b.icon = reaction_actions.icon
                             AND b.removed = reaction_actions.removed
                             AND b.action_id NOT LIKE '18%'
                       )",
                    [],
                );
                for (mid, cid) in affected {
                    if let Some(map) = Db::recompute_reactions_from_ledger(conn, &mid, &cid) {
                        let json = serde_json::to_string(&map).unwrap_or_else(|_| "{}".into());
                        let _ = update_message_reactions_by_ids(conn, &mid, &cid, &json);
                    }
                }
            }
        }
        // Cột thêm sau (bản cũ chưa có): lỗi "duplicate column" thì bỏ qua.
        let _ = conn.execute("ALTER TABLE messages ADD COLUMN msg_id TEXT", []);
        let _ = conn.execute("ALTER TABLE messages ADD COLUMN cli_msg_id TEXT", []);
        let _ = conn.execute("ALTER TABLE messages ADD COLUMN starred INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE messages ADD COLUMN msg_type TEXT", []);
        let _ = conn.execute("ALTER TABLE messages ADD COLUMN content TEXT", []);
        let _ = conn.execute("ALTER TABLE messages ADD COLUMN reactions TEXT", []);
        let _ = conn.execute("ALTER TABLE messages ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE messages ADD COLUMN trashed INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute(
            "ALTER TABLE messages ADD COLUMN sender_uid TEXT NOT NULL DEFAULT ''",
            [],
        );
        // Mốc "đã đọc" của hội thoại (read watermark) — nguồn tính số chưa đọc.
        // last_seen_ts = ts tin cuối người dùng đã xem; tin `them` có ts lớn hơn
        // mốc này (hoặc lớn hơn mốc server từ `clearUnreads`) là tin chưa đọc.
        let _ = conn.execute(
            "ALTER TABLE conversations ADD COLUMN last_seen_ts INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE conversations ADD COLUMN last_seen_msg_id TEXT NOT NULL DEFAULT ''",
            [],
        );
        // Sĩ số nhóm biết từ `getlg/v3`/`getmg-v2` — hiển thị "N thành viên"
        // ngay cả khi chưa mở panel thông tin (0 = chưa biết).
        let _ = conn.execute(
            "ALTER TABLE conversations ADD COLUMN member_count INTEGER NOT NULL DEFAULT 0",
            [],
        );
        // Mật mã ẩn hội thoại (cục bộ, 4 chữ số): salt + hash MD5 tách riêng để
        // không lưu plaintext; rỗng = chưa đặt (hội thoại ẩn không hiện ở search).
        let _ = conn.execute(
            "ALTER TABLE conversations ADD COLUMN pin_salt TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE conversations ADD COLUMN pin_hash TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE conversations ADD COLUMN member_avatars TEXT NOT NULL DEFAULT ''",
            [],
        );
        // Dọn các index thừa/chồng chéo:
        // - `idx_messages_thread`: trùng 100% tiền tố với `idx_messages_thread_ts_id`.
        // - `idx_messages_thread_msgid` (~50MB) & `idx_messages_thread_climid` (~57MB): trùng vai trò với
        //   `idx_messages_msgid_only` / `idx_messages_climid_only` (msg_id & cli_msg_id duy nhất toàn cục).
        let _ = conn.execute("DROP INDEX IF EXISTS idx_messages_thread", []);
        let _ = conn.execute("DROP INDEX IF EXISTS idx_messages_thread_msgid", []);
        let _ = conn.execute("DROP INDEX IF EXISTS idx_messages_thread_climid", []);
        // Index gọn, kiểm chứng `EXPLAIN QUERY PLAN`: dùng `WHERE col IS NOT NULL` (không thêm `!= ''`
        // hay `!= 'webchat'` để bộ chứng minh partial index của SQLite luôn chọn cho mọi `msg_type = '...'`!).
        let partial_idx_v2 = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'partial_idx_v2'",
                [],
                |r| r.get::<_, String>(0),
            )
            .map(|v| v == "1")
            .unwrap_or(false);
        if !partial_idx_v2 {
            let _ = conn.execute("DROP INDEX IF EXISTS idx_messages_thread_type_ts", []);
        }
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_msgid_only ON messages(msg_id) WHERE msg_id IS NOT NULL",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_climid_only ON messages(cli_msg_id) WHERE cli_msg_id IS NOT NULL",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_thread_type_ts ON messages(thread_id, msg_type, ts DESC) WHERE msg_type IS NOT NULL",
            [],
        );
        if !partial_idx_v2 {
            let _ = conn.execute(
                "INSERT INTO settings (key, value) VALUES ('partial_idx_v2', '1')
                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                [],
            );
        }
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_thread_ts_id ON messages(thread_id, ts DESC, id DESC)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_sender ON messages(sender)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_sender_uid ON messages(sender_uid)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_ts ON messages(ts DESC)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_me_active_thread ON messages(thread_id) WHERE direction = 'me' AND COALESCE(trashed, 0) = 0",
            [],
        );
        // Backfill 1 lần `sender_uid` từ cột `sender` cho các dòng còn giữ UID số hoặc globalId 32 ký tự.
        let sender_uid_done = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'sender_uid_v1'",
                [],
                |r| r.get::<_, String>(0),
            )
            .map(|v| v == "1")
            .unwrap_or(false);
        if !sender_uid_done {
            let _ = conn.execute(
                "UPDATE messages
                 SET sender_uid = trim(sender)
                 WHERE sender_uid = ''
                   AND sender IS NOT NULL
                   AND trim(sender) != ''
                   AND trim(sender) != '0'
                   AND (
                       (length(trim(sender)) >= 4 AND trim(sender) NOT GLOB '*[^0-9]*')
                       OR (length(trim(sender)) = 32 AND trim(sender) NOT GLOB '*[^0-9A-Za-z]*')
                   )",
                [],
            );
            let _ = conn.execute(
                "INSERT INTO settings (key, value) VALUES ('sender_uid_v1', '1')
                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                [],
            );
        }
        // Chỉ chạy 5 bước dọn dẹp toàn bảng 1 lần cho DB lớn (> 2.000 tin) để khởi động tức thì (< 20ms).
        // DB nhỏ / test luôn chạy đầy đủ để bảo đảm tương thích test migration.
        let msg_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap_or(0);
        let maint_done: bool = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'db_maint_done_v1'",
                [],
                |r| r.get::<_, String>(0),
            )
            .map(|v| v == "1")
            .unwrap_or(false);
        if msg_count == 0 {
            // DB mới khởi tạo đã có sẵn lược đồ + partial index v2 và nén `propertyExt` ngay khi ghi:
            // đánh dấu sẵn `db_maint_done_v1` & `db_opt_v2` để không kích hoạt quét toàn bảng/VACUUM thừa
            // ở lần mở lại ứng dụng sau khi đồng bộ hàng trăm nghìn tin nhắn.
            let _ = conn.execute(
                "INSERT INTO settings (key, value) VALUES ('db_maint_done_v1', '1')
                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                [],
            );
            let _ = conn.execute(
                "INSERT INTO settings (key, value) VALUES ('db_opt_v2', '1')
                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                [],
            );
        } else if msg_count <= 2000 || !maint_done {
            cleanup_duplicate_messages(conn);
            cleanup_recalled_notices(conn);
            cleanup_delete_notices(conn);
            prune_empty_synced_conversations_in_conn(conn);
            repair_synced_message_labels_in_conn(conn);
            if msg_count > 2000 {
                let _ = conn.execute(
                    "INSERT INTO settings (key, value) VALUES ('db_maint_done_v1', '1')
                     ON CONFLICT(key) DO UPDATE SET value = '1'",
                    [],
                );
            }
        }
        // Chỉ mục tìm kiếm toàn văn FTS5 v2 (external-content gồm cả `text` lẫn `thread_id`,
        // hỗ trợ giao cắt thẳng `thread_id` + tiếng Việt có dấu & không dấu trong < 2ms).
        let fts_v2_schema = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'fts5_schema_v2'",
                [],
                |r| r.get::<_, String>(0),
            )
            .map(|v| v == "1")
            .unwrap_or(false);
        if !fts_v2_schema {
            let _ = conn.execute_batch(
                "DROP TRIGGER IF EXISTS messages_ai;
                 DROP TRIGGER IF EXISTS messages_ad;
                 DROP TRIGGER IF EXISTS messages_au;
                 DROP TRIGGER IF EXISTS messages_fts_bg_ad;
                 DROP TRIGGER IF EXISTS messages_fts_bg_au;
                 DROP TABLE IF EXISTS messages_fts;
                 DELETE FROM settings WHERE key IN ('fts5_ready_v1', 'fts5_ready_v2', 'fts5_cursor_id');",
            );
        }
        let _ = conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                text,
                thread_id,
                content='messages',
                content_rowid='id',
                tokenize='unicode61 remove_diacritics 2'
            );",
        );
        if !fts_v2_schema {
            let _ = conn.execute(
                "INSERT INTO settings (key, value) VALUES ('fts5_schema_v2', '1')
                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                [],
            );
        }
        // Chống tuyệt đối lỗi `SQLITE_CORRUPT_VTAB` do chèn trùng `rowid` vào external-content FTS5:
        // - Khi `fts5_ready_v2 == '1'` (hoặc DB nhỏ <= 5.000 tin rebuild ngay): bật bộ trigger chính `messages_ai/ad/au`.
        // - Khi `fts5_ready_v2 != '1'` (DB lớn > 5.000 tin đang chờ/resume `backfill_fts5_background`):
        //   GỠ BỎ `messages_ai/ad/au` để 0% trigger chạy chồng lên vùng `id > fts5_cursor_id`; chỉ giữ
        //   trigger bảo vệ vùng đã quét `id <= fts5_cursor_id`, và tạo lại `messages_ai/ad/au` nguyên tử ở bước chốt cuối!
        if msg_count <= 5000 {
            if !load_partial_idx_ready_from_conn(conn) {
                for ddl in PARTIAL_INDEX_DDLS {
                    let _ = conn.execute(ddl, []);
                }
                let _ = conn.execute(
                    "INSERT INTO settings (key, value) VALUES ('partial_idx_v1', '1')
                     ON CONFLICT(key) DO UPDATE SET value = '1'",
                    [],
                );
            }
            let _ = conn.execute_batch(FTS5_DROP_BG_TRIGGERS_DDL);
            if !load_fts_ready_from_conn(conn)
                && conn
                    .execute("INSERT INTO messages_fts(messages_fts) VALUES('rebuild')", [])
                    .is_ok()
            {
                let _ = conn.execute(
                    "INSERT INTO settings (key, value) VALUES ('fts5_ready_v2', '1')
                     ON CONFLICT(key) DO UPDATE SET value = '1'",
                    [],
                );
                let _ = conn.execute(
                    "INSERT INTO settings (key, value) VALUES ('fts5_cursor_id', '0')
                     ON CONFLICT(key) DO UPDATE SET value = '0'",
                    [],
                );
            }
            let _ = conn.execute_batch(FTS5_CREATE_MAIN_TRIGGERS_DDL);
        } else if load_fts_ready_from_conn(conn) {
            let _ = conn.execute_batch(FTS5_DROP_BG_TRIGGERS_DDL);
            let _ = conn.execute_batch(FTS5_CREATE_MAIN_TRIGGERS_DDL);
        } else {
            let _ = conn.execute_batch(FTS5_DROP_MAIN_TRIGGERS_DDL);
            let cur: i64 = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = 'fts5_cursor_id'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            if cur <= 0 {
                let _ = conn.execute(
                    "INSERT INTO messages_fts(messages_fts) VALUES('delete-all')",
                    [],
                );
                let _ = conn.execute(
                    "INSERT INTO settings (key, value) VALUES ('fts5_cursor_id', '0')
                     ON CONFLICT(key) DO UPDATE SET value = '0'",
                    [],
                );
            }
            let _ = conn.execute_batch(FTS5_CREATE_BG_TRIGGERS_DDL);
        }

        // Đảm bảo bảng thống kê phân phối chỉ mục `sqlite_stat1` luôn sẵn sàng để Query Planner
        // chọn `idx_messages_msgid_only` / `idx_messages_climid_only` (O(log N)) thay vì quét theo `thread_id`.
        let analyzed_done = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'analyzed_v1'",
                [],
                |r| r.get::<_, String>(0),
            )
            .map(|v| v == "1")
            .unwrap_or(false);
        let stat1_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_stat1", [], |r| r.get(0))
            .unwrap_or(0);
        if msg_count > 0 && (!analyzed_done || stat1_rows == 0) {
            let _ = conn.execute_batch("PRAGMA analysis_limit = 1000; ANALYZE;");
            let _ = conn.execute(
                "INSERT INTO settings (key, value) VALUES ('analyzed_v1', '1')
                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                [],
            );
        }
    Ok(())
}

/// Bản ghi tin nhắn chuẩn hoá sẵn để lưu hàng loạt trong 1 transaction SQLite (`save_sync_partition_batch`).
#[derive(Clone, Debug, Default)]
pub struct SyncMsgRow {
    pub direction: String,
    pub sender: String,
    pub sender_uid: String,
    pub text: String,
    pub ts: i64,
    pub msg_id: Option<String>,
    pub cli_msg_id: Option<String>,
    pub msg_type: String,
    pub content: String,
    pub recall_ids: Vec<String>,
    pub delete_ids: Vec<String>,
}

/// Hỗ trợ truyền chiều tin nhắn dạng chuỗi (`"me"`, `"them"`) hoặc `bool` (`from_me`).
pub trait AsMsgDirection {
    fn as_msg_direction(&self) -> &str;
}

impl AsMsgDirection for str {
    #[inline]
    fn as_msg_direction(&self) -> &str {
        self
    }
}

impl AsMsgDirection for &str {
    #[inline]
    fn as_msg_direction(&self) -> &str {
        self
    }
}

impl AsMsgDirection for String {
    #[inline]
    fn as_msg_direction(&self) -> &str {
        self.as_str()
    }
}

impl AsMsgDirection for &String {
    #[inline]
    fn as_msg_direction(&self) -> &str {
        self.as_str()
    }
}

impl AsMsgDirection for bool {
    #[inline]
    fn as_msg_direction(&self) -> &str {
        if *self { "me" } else { "them" }
    }
}

/// Cập nhật preview & metadata hội thoại đi kèm partition đồng bộ (chạy trong cùng transaction).
#[derive(Clone, Debug)]
pub struct SyncConvUpdate {
    pub conv_type: String,
    pub name: String,
    pub hint_oa: bool,
    pub last_label: String,
    pub last_msg_type: String,
    pub last_ts: i64,
    pub last_msg_id: String,
    pub last_cli_msg_id: String,
}

/// Loại bỏ trường `propertyExt` chỉ chứa telemetry mặc định của Zalo (`shouldParseLinkOrContact`,
/// `sSrcType`, thống kê `emoji`…) vốn không hề dùng ở UI và chiếm ~57MB trên 600K+ tin chữ.
/// GIỮ NGUYÊN 100% nếu `propertyExt` chứa `mentions` hoặc `decorInfo` (kiểu chữ/nhắc tên).
pub fn compact_message_content(content: &str) -> String {
    if content.is_empty() || !content.contains("propertyExt") {
        return content.to_string();
    }
    let Ok(mut val) = serde_json::from_str::<Value>(content) else {
        return content.to_string();
    };
    let Some(obj) = val.as_object_mut() else {
        return content.to_string();
    };
    let keep_prop = obj
        .get("propertyExt")
        .map(|p| {
            let s = p.to_string();
            s.contains("mentions") || s.contains("decorInfo")
        })
        .unwrap_or(false);
    if !keep_prop {
        obj.remove("propertyExt");
    } else {
        return content.to_string();
    }
    if obj.is_empty() {
        String::new()
    } else {
        val.to_string()
    }
}

/// Kiểm tra ID tin nhắn (`msg_id` / `cli_msg_id`) có hợp lệ để dedupe hay không.
fn valid_msg_id(id: Option<&str>) -> Option<&str> {
    id.map(str::trim).filter(|s| !s.is_empty() && *s != "0")
}

/// Các nhãn media/placeholder chung chung — nhiều ảnh/file/sticker khác nhau có thể
/// gửi trong cùng 1 giây/ms nên KHÔNG dedupe thuần theo `(ts, direction, text)`.
fn is_generic_media_label(text: &str) -> bool {
    matches!(
        text.trim(),
        "" | "[Ảnh]"
            | "[Tệp]"
            | "[Sticker]"
            | "[Video]"
            | "[Tin nhắn]"
            | "[Tin nhắn thoại]"
            | "[GIF]"
            | "[Danh thiếp]"
            | "[Liên kết]"
            | "[Vị trí]"
            | "[Hình vẽ]"
            | "[Cuộc gọi]"
    )
}

fn content_dedupe_prefix(content: &str) -> String {
    content.trim().chars().take(96).collect()
}

fn looks_like_raw_uid_or_gid(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t == "0" {
        return false;
    }
    (t.len() >= 4 && t.bytes().all(|b| b.is_ascii_digit()))
        || crate::chat::looks_like_global_id(t)
        || (t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn infer_sender_uid(direction: &str, sender: &str, explicit_uid: &str, content: &str) -> String {
    let exp = explicit_uid.trim();
    if !exp.is_empty() && exp != "0" {
        return exp.to_string();
    }
    if looks_like_raw_uid_or_gid(sender) {
        return sender.trim().to_string();
    }
    if direction != "me"
        && !content.is_empty()
        && (content.contains("uidFrom") || content.contains("senderUid"))
    {
        if let Ok(v) = serde_json::from_str::<Value>(content) {
            for key in ["senderUid", "uidFrom"] {
                if let Some(val) = v.get(key) {
                    let s = match val {
                        Value::String(st) => st.trim().to_string(),
                        Value::Number(n) => n.to_string(),
                        _ => String::new(),
                    };
                    if !s.is_empty() && s != "0" {
                        return s;
                    }
                }
            }
        }
    }
    String::new()
}

/// Tạo payload JSON bảo toàn nội dung gốc (`orig_text`, `orig_type`, `orig_content`) cho tính năng Anti-Recall.
fn build_recalled_content(orig_type: &str, orig_text: &str, orig_content: &str) -> String {
    if orig_type == "chat.undo" || orig_type == "recall" {
        if orig_content.contains("\"orig_text\"")
            || orig_content.contains("\"orig_content\"")
            || orig_content.contains("\"orig_type\"")
        {
            return orig_content.to_string();
        }
        if !orig_text.trim().is_empty() && orig_text.trim() != "Tin nhắn đã được thu hồi" {
            return serde_json::json!({
                "recalled": true,
                "orig_text": orig_text,
                "orig_type": orig_type,
                "orig_content": orig_content,
            })
            .to_string();
        }
        return if orig_content.trim().is_empty() {
            "{\"recalled\":true}".to_string()
        } else {
            orig_content.to_string()
        };
    }
    serde_json::json!({
        "recalled": true,
        "orig_text": orig_text,
        "orig_type": orig_type,
        "orig_content": orig_content,
    })
    .to_string()
}

/// Định vị `messages.id` qua truy vấn đơn cột `msg_id = ?1` và `cli_msg_id = ?1`
/// để SQLite luôn dùng `idx_messages_msgid_only` / `idx_messages_climid_only` trong `O(log N)` (0% `SCAN messages`).
fn find_message_rowids_by_ids(conn: &rusqlite::Connection, mid: &str, cid: &str) -> Vec<i64> {
    let mut out = Vec::new();
    let mut keys: Vec<&str> = Vec::with_capacity(2);
    let m = mid.trim();
    if !m.is_empty() && m != "0" {
        keys.push(m);
    }
    let c = cid.trim();
    if !c.is_empty() && c != "0" && !keys.contains(&c) {
        keys.push(c);
    }
    if keys.is_empty() {
        return out;
    }
    if let Ok(mut st_m) = conn.prepare_cached("SELECT id FROM messages WHERE msg_id = ?1") {
        for &k in &keys {
            if let Ok(rows) = st_m.query_map(rusqlite::params![k], |r| r.get::<_, i64>(0)) {
                for id in rows.flatten() {
                    if !out.contains(&id) {
                        out.push(id);
                    }
                }
            }
        }
    }
    if let Ok(mut st_c) = conn.prepare_cached("SELECT id FROM messages WHERE cli_msg_id = ?1") {
        for &k in &keys {
            if let Ok(rows) = st_c.query_map(rusqlite::params![k], |r| r.get::<_, i64>(0)) {
                for id in rows.flatten() {
                    if !out.contains(&id) {
                        out.push(id);
                    }
                }
            }
        }
    }
    out
}

fn update_message_reactions_by_ids(
    conn: &rusqlite::Connection,
    mid: &str,
    cid: &str,
    json: &str,
) -> bool {
    let ids = find_message_rowids_by_ids(conn, mid, cid);
    if ids.is_empty() {
        return true;
    }
    let Ok(mut st) = conn.prepare_cached("UPDATE messages SET reactions = ?1 WHERE id = ?2") else {
        return false;
    };
    let mut ok = true;
    for id in ids {
        if st.execute(rusqlite::params![json, id]).is_err() {
            ok = false;
        }
    }
    ok
}

fn content_mentions_uid(content: &str, uid: &str) -> bool {
    if content.is_empty() || (!content.contains("uid") && !content.contains("mentions")) {
        return false;
    }
    let target = uid.trim();
    let check_arr = |arr: &[Value]| -> bool {
        for item in arr {
            let item_uid = match item.get("uid") {
                Some(Value::String(s)) => s.trim().to_string(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            if item_uid == "-1" || (!target.is_empty() && item_uid == target) {
                return true;
            }
        }
        false
    };
    if let Ok(v) = serde_json::from_str::<Value>(content) {
        if let Some(arr) = v.get("mentions").and_then(Value::as_array) {
            if check_arr(arr) {
                return true;
            }
        }
        if let Some(pm) = v.pointer("/propertyExt/mentions") {
            match pm {
                Value::Array(arr) if check_arr(arr) => return true,
                Value::String(s) => {
                    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(s) {
                        if check_arr(&arr) {
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if content.contains("\"uid\":\"-1\"")
        || content.contains("\"uid\": \"-1\"")
        || content.contains("\"uid\":-1")
        || content.contains("\"uid\": -1")
        || content.contains("\\\"uid\\\":\\\"-1\\\"")
    {
        return true;
    }
    if !target.is_empty() {
        return content.contains(&format!("\"uid\":\"{target}\""))
            || content.contains(&format!("\"uid\": \"{target}\""))
            || content.contains(&format!("\"uid\":{target}"))
            || content.contains(&format!("\"uid\": {target}"))
            || content.contains(&format!("\\\"uid\\\":\\\"{target}\\\""));
    }
    false
}

impl Db {
    /// UID tài khoản sở hữu phiên DB hiện tại (`None` khi chưa gắn tài khoản hoặc đã `switch_to_empty`).
    pub fn current_owner_uid(&self) -> Option<String> {
        self.owner_uid
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .filter(|s| !s.trim().is_empty())
    }

    /// Thế hệ kết nối DB hiện hành (tăng đơn điệu mỗi lần chuyển tài khoản / đăng xuất).
    pub fn current_db_gen(&self) -> u64 {
        self.db_gen.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Kiểm tra nhanh DB hiện tại có còn thuộc về `expected_uid` hay không (chốt chặn `[CRIT-02]`).
    pub fn matches_owner(&self, expected_uid: &str) -> bool {
        !expected_uid.trim().is_empty()
            && self.current_owner_uid().as_deref() == Some(expected_uid.trim())
    }

    /// Chạy `PRAGMA optimize;` best-effort trên kết nối writer để cập nhật thống kê Query Planner.
    pub fn run_pragma_optimize(&self) {
        if let Ok(conn) = self.lock() {
            let _ = conn.execute_batch("PRAGMA optimize;");
        }
    }

    /// Tạm gỡ trigger FTS5 sống (`messages_ai/ad/au`) khi bắt đầu đồng bộ hàng loạt nhiều tin
    /// (đặc biệt trên DB mới xoá sạch `msg_count <= 5.000` vốn có trigger bật sẵn), giữ lại
    /// `fts5_cursor_id = MAX(id)` + trigger bảo vệ vùng cũ rồi để `resume_fts5_after_bulk_sync`
    /// backfill nền nhẹ sau khi sync hoàn tất.
    pub fn pause_fts5_for_bulk_sync(&self) {
        use std::sync::atomic::Ordering;
        // Luôn báo dừng luồng `db-fts5-backfill` đang chạy nền (kể cả khi `fts_ready` đã là `false`)
        // để tránh tranh chấp khoá writer SQLite và ghim 100% CPU khi đồng bộ lại sau sự cố.
        self.fts_backfill_paused.store(true, Ordering::Release);
        if !self.fts_ready.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut conn) = self.lock() else {
            return;
        };
        if !load_fts_ready_from_conn(&conn) {
            self.fts_ready.store(false, Ordering::Release);
            return;
        }
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
            return;
        };
        let max_id: i64 = tx
            .query_row("SELECT COALESCE(MAX(id), 0) FROM messages", [], |r| r.get(0))
            .unwrap_or(0);
        if tx.execute_batch(FTS5_DROP_MAIN_TRIGGERS_DDL).is_err() {
            return;
        }
        if tx
            .execute(
                "INSERT INTO settings (key, value) VALUES ('fts5_cursor_id', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![max_id.to_string()],
            )
            .is_err()
        {
            return;
        }
        if tx
            .execute(
                "INSERT INTO settings (key, value) VALUES ('fts5_ready_v2', '0')
                 ON CONFLICT(key) DO UPDATE SET value = '0'",
                [],
            )
            .is_err()
        {
            return;
        }
        let _ = tx.execute_batch(FTS5_CREATE_BG_TRIGGERS_DDL);
        if tx.commit().is_ok() {
            self.fts_ready.store(false, Ordering::Release);
        }
    }

    /// Chạy `ANALYZE` (lấy mẫu tối đa 1.000 dòng/index trong < 30ms) + `PRAGMA optimize`
    /// rồi khôi phục FTS5 nền sau khi đồng bộ kết thúc.
    pub fn resume_fts5_after_bulk_sync(&self) {
        self.fts_backfill_paused
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if let Ok(conn) = self.lock() {
            let _ = conn.execute_batch("PRAGMA analysis_limit = 1000; ANALYZE; PRAGMA optimize;");
            let _ = conn.execute(
                "INSERT INTO settings (key, value) VALUES ('analyzed_v1', '1')
                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                [],
            );
        }
        self.backfill_fts5_background();
    }

    /// Tìm `(msg_type, text, content)` của một tin nhắn theo `msg_id` hoặc `cli_msg_id`
    /// trong đúng hội thoại (dùng index O(log N) `idx_messages_msgid_only` / `idx_messages_climid_only`).
    pub fn find_message_raw_by_id(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
    ) -> Option<(String, String, String)> {
        let tid = thread_id.trim();
        let mid = msg_id.trim();
        let cid = cli_msg_id.trim();
        if tid.is_empty() || (mid.is_empty() && cid.is_empty()) {
            return None;
        }
        self.with_read(|conn| {
            if !mid.is_empty() && mid != "0" {
                if let Ok(row) = conn.query_row(
                    "SELECT COALESCE(msg_type,''), COALESCE(text,''), COALESCE(content,'')
                     FROM messages
                     WHERE msg_id = ?1 AND msg_id IS NOT NULL AND +thread_id = ?2
                     LIMIT 1",
                    rusqlite::params![mid, tid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                ) {
                    return Some(row);
                }
            }
            if !cid.is_empty() && cid != "0" {
                if let Ok(row) = conn.query_row(
                    "SELECT COALESCE(msg_type,''), COALESCE(text,''), COALESCE(content,'')
                     FROM messages
                     WHERE cli_msg_id = ?1 AND cli_msg_id IS NOT NULL AND +thread_id = ?2
                     LIMIT 1",
                    rusqlite::params![cid, tid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                ) {
                    return Some(row);
                }
            }
            None
        })
        .ok()
        .flatten()
    }

    /// Lưu trọn một partition tin nhắn đồng bộ (lên tới 2.000 tin) trong **1 transaction duy nhất**
    /// với `HashSet` tra trùng trong RAM + prepared `INSERT`, tránh 2.000 `fsync()` rời rạc.
    pub fn save_sync_partition_batch(
        &self,
        thread_id: &str,
        rows: &[SyncMsgRow],
        conv: Option<&SyncConvUpdate>,
    ) -> u64 {
        self.save_sync_partition_batch_cancellable(thread_id, rows, conv, None)
    }

    /// Lưu 1 partition đồng bộ theo các sub-chunk 500 dòng, hỗ trợ ngắt tức thì qua `cancel` (`< 3ms`).
    pub fn save_sync_partition_batch_cancellable(
        &self,
        thread_id: &str,
        rows: &[SyncMsgRow],
        conv: Option<&SyncConvUpdate>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> u64 {
        let is_cancelled = || {
            cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
        };
        let tid = thread_id.trim();
        if tid.is_empty() || tid == "0" || rows.is_empty() || is_cancelled() {
            return 0;
        }

        // Thu thập toàn cục tập `delete_ids` và `recalled_ids` trên cả partition trước khi chèn
        // để xử lý đúng bất kể thứ tự thời gian (tăng dần hay giảm dần) trong batch đồng bộ.
        let mut batch_delete_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut recalled_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut present_target_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();

        for r in rows {
            let is_del_row = r.msg_type == "chat.delete" || !r.delete_ids.is_empty();
            if is_del_row {
                for did in &r.delete_ids {
                    let d = did.trim();
                    if !d.is_empty() && d != "0" {
                        batch_delete_ids.insert(d.to_string());
                    }
                }
                if r.msg_type == "chat.delete" && !r.content.is_empty() {
                    for did in deleted_ids_from_content(&r.content) {
                        let d = did.trim();
                        if !d.is_empty() && d != "0" {
                            batch_delete_ids.insert(d.to_string());
                        }
                    }
                }
                continue;
            }
            let content_recalls = if r.msg_type == "chat.undo" || r.msg_type == "recall" {
                recalled_ids_from_content(&r.content)
            } else {
                Vec::new()
            };
            let is_recall_notice = !r.recall_ids.is_empty() || !content_recalls.is_empty();
            if is_recall_notice {
                for rid in r.recall_ids.iter().chain(content_recalls.iter()) {
                    let clean = rid.trim();
                    if !clean.is_empty() && clean != "0" {
                        recalled_ids.insert(clean.to_string());
                    }
                }
            } else {
                if let Some(mid) = valid_msg_id(r.msg_id.as_deref()) {
                    present_target_ids.insert(mid.to_string());
                }
                if let Some(cid) = valid_msg_id(r.cli_msg_id.as_deref()) {
                    present_target_ids.insert(cid.to_string());
                }
            }
        }

        if !batch_delete_ids.is_empty() {
            let del_list: Vec<String> = batch_delete_ids.iter().cloned().collect();
            let _ = self.delete_messages_by_ids(&del_list);
        }
        let mut recalled_existing_keys: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        if !recalled_ids.is_empty() {
            let rec_list: Vec<String> = recalled_ids.iter().cloned().collect();
            if let Ok(mut conn) = self.lock() {
                if let Ok(tx) =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                {
                    for rid in &rec_list {
                        if recall_messages_in_conn(&tx, std::slice::from_ref(rid)) > 0 {
                            recalled_existing_keys.insert(rid.clone());
                        }
                    }
                    let _ = tx.commit();
                }
            }
        }

        let deleted_snapshot: std::collections::HashSet<String> = self
            .deleted_ids
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();

        // Chia nhỏ 500 dòng/transaction để mỗi lần giữ Mutex DB chỉ tốn ~1–3ms,
        // giúp UI đọc hội thoại/tin nhắn mượt mà ngay cả khi sync hàng trăm nghìn tin ở nền.
        const SUB_CHUNK: usize = 500;
        let total_chunks = rows.len().div_ceil(SUB_CHUNK);
        let mut total_inserted: u64 = 0;
        let mut seen_msg_ids: std::collections::HashSet<String> =
            std::collections::HashSet::with_capacity(rows.len());
        let mut seen_cli_ids: std::collections::HashSet<String> =
            std::collections::HashSet::with_capacity(rows.len());
        let mut thread_had_prior_rows: Option<bool> = None;

        for (chunk_idx, chunk) in rows.chunks(SUB_CHUNK).enumerate() {
            if is_cancelled() {
                break;
            }
            let is_last = chunk_idx + 1 == total_chunks;
            let Ok(mut conn) = self.lock() else {
                break;
            };
            let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            else {
                break;
            };
            let check_db_existing = *thread_had_prior_rows.get_or_insert_with(|| {
                tx.query_row(
                    "SELECT 1 FROM messages WHERE thread_id = ?1 LIMIT 1",
                    rusqlite::params![tid],
                    |_| Ok(true),
                )
                .unwrap_or(false)
            });

            let mut min_ts = i64::MAX;
            let mut max_ts = i64::MIN;
            if check_db_existing {
                for r in chunk {
                    if r.msg_type == "chat.delete" || !r.delete_ids.is_empty() {
                        continue;
                    }
                    if r.ts < min_ts {
                        min_ts = r.ts;
                    }
                    if r.ts > max_ts {
                        max_ts = r.ts;
                    }
                }
            }
            let mut seen_exact: std::collections::HashSet<(i64, String, String)> =
                std::collections::HashSet::new();
            let mut seen_media_exact: std::collections::HashSet<(i64, String, String)> =
                std::collections::HashSet::new();
            if check_db_existing && min_ts <= max_ts {
                if let Ok(mut st) = tx.prepare_cached(
                    "SELECT ts, direction, COALESCE(text,''), COALESCE(msg_type,''), COALESCE(content,'')
                     FROM messages WHERE thread_id = ?1 AND ts >= ?2 AND ts <= ?3",
                ) {
                    if let Ok(iter) = st.query_map(rusqlite::params![tid, min_ts, max_ts], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                        ))
                    }) {
                        for (ts, dir, text, mtype, content) in iter.flatten() {
                            if !is_generic_media_label(&text) {
                                seen_exact.insert((ts, dir, text));
                            } else {
                                let pfx = content_dedupe_prefix(&content);
                                if !pfx.is_empty() {
                                    seen_media_exact.insert((ts, mtype, pfx));
                                }
                            }
                        }
                    }
                }
            }

            let mut inserted: u64 = 0;
            {
                let Ok(mut ins) = tx.prepare_cached(
                    "INSERT INTO messages (thread_id, direction, sender, sender_uid, text, ts, msg_id, cli_msg_id, msg_type, content)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                ) else {
                    break;
                };
                // Ép SQLite LUÔN dùng `idx_messages_msgid_only` / `idx_messages_climid_only` (O(log N))
                // kể cả khi DB vừa xoá sạch và `sqlite_stat1` đang trống:
                // - `col IS NOT NULL` khớp điều kiện partial index với tham số bind `?1`.
                // - `+thread_id = ?2` (unary `+`) chặn Query Planner chọn nhầm `idx_messages_thread_ts_id`
                //   vốn gây quét O(M) toàn bộ hội thoại lớn trên mỗi tin nhắn (O(N²) khi sync).
                let mut chk_mid = tx
                    .prepare_cached(
                        "SELECT id, COALESCE(msg_type,''), COALESCE(content,'')
                         FROM messages WHERE msg_id = ?1 AND msg_id IS NOT NULL AND +thread_id = ?2 LIMIT 1",
                    )
                    .ok();
                let mut chk_cid = tx
                    .prepare_cached(
                        "SELECT id, COALESCE(msg_type,''), COALESCE(content,'')
                         FROM messages WHERE cli_msg_id = ?1 AND cli_msg_id IS NOT NULL AND +thread_id = ?2 LIMIT 1",
                    )
                    .ok();
                let mut backfill_existing = tx
                    .prepare_cached(
                        "UPDATE messages SET
                             msg_id = COALESCE(NULLIF(NULLIF(msg_id, ''), '0'), ?1),
                             cli_msg_id = COALESCE(NULLIF(NULLIF(cli_msg_id, ''), '0'), ?2),
                             sender_uid = COALESCE(NULLIF(sender_uid, ''), ?3),
                             content = CASE WHEN ?4 != '' THEN ?4 ELSE content END
                         WHERE id = ?5",
                    )
                    .ok();

                for r in chunk {
                    // 1) Tuyệt đối không chèn dòng thông báo `chat.delete` hoặc tin nằm trong tombstone xoá!
                    if r.msg_type == "chat.delete" || !r.delete_ids.is_empty() {
                        continue;
                    }
                    let clean_mid = valid_msg_id(r.msg_id.as_deref());
                    let clean_cid = valid_msg_id(r.cli_msg_id.as_deref());
                    let is_tombstoned = !deleted_snapshot.is_empty()
                        && (clean_mid.is_some_and(|m| deleted_snapshot.contains(m))
                            || clean_cid.is_some_and(|c| deleted_snapshot.contains(c))
                            || (r.ts > 0 && deleted_snapshot.contains(&format!("ts:{tid}:{}", r.ts))));
                    if clean_mid.is_some_and(|m| batch_delete_ids.contains(m))
                        || clean_cid.is_some_and(|c| batch_delete_ids.contains(c))
                        || is_tombstoned
                    {
                        continue;
                    }

                    // 2) Nếu là dòng notice thu hồi độc lập (`recall_ids` / `chat.undo`), bỏ qua nếu
                    //    đã áp dụng thu hồi lên tin gốc trong DB hoặc tin gốc nằm trong cùng batch!
                    let extra_recalls = if r.msg_type == "chat.undo" || r.msg_type == "recall" {
                        recalled_ids_from_content(&r.content)
                    } else {
                        Vec::new()
                    };
                    if !r.recall_ids.is_empty() || !extra_recalls.is_empty() {
                        let matched_target = r
                            .recall_ids
                            .iter()
                            .chain(extra_recalls.iter())
                            .map(|s| s.trim())
                            .any(|rid| {
                                !rid.is_empty()
                                    && (recalled_existing_keys.contains(rid)
                                        || present_target_ids.contains(rid))
                            });
                        if matched_target {
                            continue;
                        }
                    }

                    let eff_sender_uid =
                        infer_sender_uid(&r.direction, &r.sender, &r.sender_uid, &r.content);
                    let compacted_content = compact_message_content(&r.content);
                    let is_incoming_recall = r.msg_type == "chat.undo" || r.msg_type == "recall";

                    if let Some(mid) = clean_mid {
                        if seen_msg_ids.contains(mid) {
                            continue;
                        }
                        let found_db = if check_db_existing {
                            chk_mid.as_mut().and_then(|s| {
                                s.query_row(rusqlite::params![mid, tid], |row| {
                                    Ok((
                                        row.get::<_, i64>(0)?,
                                        row.get::<_, String>(1)?,
                                        row.get::<_, String>(2)?,
                                    ))
                                })
                                .ok()
                            })
                        } else {
                            None
                        };
                        if let Some((row_id, old_mtype, old_content)) = found_db {
                            let backfill_recalled = if (old_mtype == "chat.undo"
                                || old_mtype == "recall")
                                && !is_incoming_recall
                                && !old_content.contains("\"orig_text\"")
                            {
                                build_recalled_content(&r.msg_type, &r.text, &compacted_content)
                            } else {
                                String::new()
                            };
                            if let Some(ref mut bf) = backfill_existing {
                                let _ = bf.execute(rusqlite::params![
                                    clean_mid,
                                    clean_cid,
                                    eff_sender_uid,
                                    backfill_recalled,
                                    row_id,
                                ]);
                            }
                            seen_msg_ids.insert(mid.to_string());
                            continue;
                        }
                    }
                    // Dedupe theo `cli_msg_id` NGAY CẢ KHI `r.msg_id.is_some()` VÀ bù `msg_id` + `sender_uid`
                    // còn thiếu cho bản ghi cục bộ (`[MED-02]`).
                    if let Some(cid) = clean_cid {
                        if seen_cli_ids.contains(cid) {
                            continue;
                        }
                        let found_db = if check_db_existing {
                            chk_cid.as_mut().and_then(|s| {
                                s.query_row(rusqlite::params![cid, tid], |row| {
                                    Ok((
                                        row.get::<_, i64>(0)?,
                                        row.get::<_, String>(1)?,
                                        row.get::<_, String>(2)?,
                                    ))
                                })
                                .ok()
                            })
                        } else {
                            None
                        };
                        if let Some((row_id, old_mtype, old_content)) = found_db {
                            let backfill_recalled = if (old_mtype == "chat.undo"
                                || old_mtype == "recall")
                                && !is_incoming_recall
                                && !old_content.contains("\"orig_text\"")
                            {
                                build_recalled_content(&r.msg_type, &r.text, &compacted_content)
                            } else {
                                String::new()
                            };
                            if let Some(ref mut bf) = backfill_existing {
                                let _ = bf.execute(rusqlite::params![
                                    clean_mid,
                                    clean_cid,
                                    eff_sender_uid,
                                    backfill_recalled,
                                    row_id,
                                ]);
                            }
                            seen_cli_ids.insert(cid.to_string());
                            if let Some(mid) = clean_mid {
                                seen_msg_ids.insert(mid.to_string());
                            }
                            continue;
                        }
                    }

                    // Nếu tin này nằm trong tập bị thu hồi của cùng batch đồng bộ, chuyển ngay sang
                    // trạng thái `chat.undo` nhưng VẪN lưu `orig_text`/`orig_content` cho kho Anti-Recall!
                    let targeted_by_recall = clean_mid.is_some_and(|m| recalled_ids.contains(m))
                        || clean_cid.is_some_and(|c| recalled_ids.contains(c));
                    let (eff_text, eff_mtype, eff_content) = if targeted_by_recall {
                        (
                            "Tin nhắn đã được thu hồi",
                            "chat.undo",
                            build_recalled_content(&r.msg_type, &r.text, &compacted_content),
                        )
                    } else if is_incoming_recall {
                        (
                            "Tin nhắn đã được thu hồi",
                            "chat.undo",
                            build_recalled_content(&r.msg_type, &r.text, &compacted_content),
                        )
                    } else {
                        (r.text.as_str(), r.msg_type.as_str(), compacted_content)
                    };

                    let generic_label = is_generic_media_label(eff_text);
                    let media_pfx = if generic_label {
                        content_dedupe_prefix(&eff_content)
                    } else {
                        String::new()
                    };
                    if !generic_label {
                        if seen_exact.contains(&(r.ts, r.direction.clone(), eff_text.to_string())) {
                            continue;
                        }
                    } else if !media_pfx.is_empty()
                        && seen_media_exact.contains(&(
                            r.ts,
                            eff_mtype.to_string(),
                            media_pfx.clone(),
                        ))
                    {
                        continue;
                    }
                    if ins
                        .execute(rusqlite::params![
                            tid,
                            r.direction,
                            r.sender,
                            eff_sender_uid,
                            eff_text,
                            r.ts,
                            clean_mid,
                            clean_cid,
                            eff_mtype,
                            eff_content,
                        ])
                        .is_ok()
                    {
                        inserted += 1;
                        if let Some(mid) = clean_mid {
                            seen_msg_ids.insert(mid.to_string());
                        }
                        if let Some(cid) = clean_cid {
                            seen_cli_ids.insert(cid.to_string());
                        }
                        if !generic_label {
                            seen_exact.insert((r.ts, r.direction.clone(), eff_text.to_string()));
                        } else if !media_pfx.is_empty() {
                            seen_media_exact.insert((r.ts, eff_mtype.to_string(), media_pfx));
                        }
                    }
                }
            }

            // 2) Cập nhật `user_names` + `conversations` ở sub-chunk cuối trong cùng transaction.
            if is_last {
                if let Some(c) = conv {
                    let now = now_seconds();
                    if !c.name.trim().is_empty() {
                        let _ = tx.execute(
                            "INSERT INTO user_names (uid, name) VALUES (?1, ?2)
                             ON CONFLICT(uid) DO UPDATE SET name = excluded.name",
                            rusqlite::params![tid, c.name.trim()],
                        );
                    }
                    let ctype = if c.conv_type.trim().is_empty() {
                        "unknown"
                    } else {
                        c.conv_type.trim()
                    };
                    let _ = tx.execute(
                        "INSERT INTO conversations (id, name, avatar, conv_type, updated_at)
                         VALUES (?1, ?2, '', ?3, ?4)
                         ON CONFLICT(id) DO UPDATE SET
                            name = CASE WHEN trim(excluded.name) = '' THEN conversations.name ELSE excluded.name END,
                            conv_type = CASE
                                WHEN excluded.conv_type = 'unknown' THEN conversations.conv_type
                                WHEN excluded.conv_type = 'cloud' AND conversations.conv_type IN ('unknown', 'user') THEN 'cloud'
                                WHEN excluded.conv_type = 'oa' AND conversations.conv_type IN ('unknown', 'user') THEN 'oa'
                                WHEN excluded.conv_type = 'group' AND conversations.conv_type IN ('unknown', 'user') THEN 'group'
                                WHEN conversations.conv_type = 'unknown' OR excluded.conv_type = conversations.conv_type THEN excluded.conv_type
                                ELSE conversations.conv_type END,
                            updated_at = excluded.updated_at",
                        rusqlite::params![tid, c.name.trim(), ctype, now],
                    );
                    if c.hint_oa {
                        let _ = tx.execute(
                            "UPDATE conversations SET conv_type = 'oa' WHERE id = ?1 AND conv_type = 'unknown'",
                            rusqlite::params![tid],
                        );
                    }
                    if c.last_ts > 0 {
                        let _ = tx.execute(
                            "UPDATE conversations SET
                                last_text = CASE WHEN ?2 >= last_ts AND trim(?3) != '' THEN ?3 ELSE last_text END,
                                last_msg_type = CASE WHEN ?2 >= last_ts AND trim(?4) != '' THEN ?4 ELSE last_msg_type END,
                                last_ts = CASE WHEN ?2 >= last_ts THEN ?2 ELSE last_ts END,
                                last_msg_id = CASE WHEN ?2 >= last_ts AND trim(?5) != '' THEN ?5 ELSE last_msg_id END,
                                last_cli_msg_id = CASE WHEN ?2 >= last_ts AND trim(?6) != '' THEN ?6 ELSE last_cli_msg_id END,
                                updated_at = ?7
                             WHERE id = ?1",
                            rusqlite::params![
                                tid,
                                c.last_ts,
                                c.last_label.trim(),
                                c.last_msg_type.trim(),
                                c.last_msg_id.trim(),
                                c.last_cli_msg_id.trim(),
                                now,
                            ],
                        );
                    }
                }
            }

            if tx.commit().is_ok() {
                total_inserted += inserted;
            }
            drop(conn);
            if !is_last {
                // Nhường ngắn 2ms giữa các sub-chunk 500 dòng để luồng đọc UI không bị nghẽn khi sync nền.
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
        total_inserted
    }

    /// Đọc toàn bộ watermark đồng bộ tăng dần: `partition_key -> (synced_min_ts, synced_max_ts, full_synced)`.
    pub fn get_sync_watermarks(&self) -> std::collections::HashMap<String, (i64, i64, bool)> {
        self.with_read(|conn| {
            let mut out = std::collections::HashMap::new();
            let Ok(mut st) = conn.prepare_cached(
                "SELECT partition_key, synced_min_ts, synced_max_ts, full_synced FROM sync_watermarks",
            ) else {
                return out;
            };
            if let Ok(rows) = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)? != 0,
                ))
            }) {
                for (k, min_ts, max_ts, full) in rows.flatten() {
                    if !k.trim().is_empty() {
                        out.insert(k, (min_ts, max_ts, full));
                    }
                }
            }
            out
        })
        .unwrap_or_default()
    }

    /// Cập nhật watermark đồng bộ cho nhiều hội thoại trong 1 transaction duy nhất
    /// (tránh 28+ commit autocommit rời rạc khi chốt chunk đồng bộ).
    pub fn upsert_sync_watermarks_batch(&self, items: &[(String, String, i64, i64, bool)]) {
        if items.is_empty() {
            return;
        }
        let Ok(mut conn) = self.lock() else {
            return;
        };
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
            return;
        };
        let now = now_seconds();
        if let Ok(mut stmt) = tx.prepare_cached(
            "INSERT INTO sync_watermarks (partition_key, thread_id, synced_min_ts, synced_max_ts, full_synced, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(partition_key) DO UPDATE SET
                thread_id = CASE WHEN trim(excluded.thread_id) != '' THEN excluded.thread_id ELSE sync_watermarks.thread_id END,
                synced_min_ts = CASE
                    WHEN excluded.synced_min_ts > 0 AND (sync_watermarks.synced_min_ts = 0 OR excluded.synced_min_ts < sync_watermarks.synced_min_ts)
                    THEN excluded.synced_min_ts
                    ELSE sync_watermarks.synced_min_ts END,
                synced_max_ts = CASE
                    WHEN excluded.synced_max_ts > sync_watermarks.synced_max_ts
                    THEN excluded.synced_max_ts
                    ELSE sync_watermarks.synced_max_ts END,
                full_synced = CASE WHEN excluded.full_synced = 1 THEN 1 ELSE sync_watermarks.full_synced END,
                updated_at = excluded.updated_at",
        ) {
            for (partition_key, thread_id, min_ts, max_ts, mark_full) in items {
                let key = partition_key.trim();
                if key.is_empty() {
                    continue;
                }
                let full_i: i64 = if *mark_full { 1 } else { 0 };
                let _ = stmt.execute(rusqlite::params![
                    key,
                    thread_id.trim(),
                    (*min_ts).max(0),
                    (*max_ts).max(0),
                    full_i,
                    now,
                ]);
            }
        }
        let _ = tx.commit();
    }

    /// Cập nhật watermark đồng bộ cho 1 hội thoại (giữ min nhỏ nhất, max lớn nhất, chỉ nâng `full_synced`).
    pub fn upsert_sync_watermark(
        &self,
        partition_key: &str,
        thread_id: &str,
        min_ts: i64,
        max_ts: i64,
        mark_full: bool,
    ) {
        let key = partition_key.trim();
        if key.is_empty() {
            return;
        }
        self.upsert_sync_watermarks_batch(&[(
            key.to_string(),
            thread_id.trim().to_string(),
            min_ts,
            max_ts,
            mark_full,
        )]);
    }

    /// Xoá toàn bộ watermark để chạy đồng bộ lại từ đầu (full resync).
    pub fn clear_sync_watermarks(&self) {
        if let Ok(conn) = self.lock() {
            let _ = conn.execute("DELETE FROM sync_watermarks", []);
        }
    }

    pub fn open(data_dir: &Path) -> Result<Self, String> {
        Self::open_with_key(data_dir, None)
    }

    /// Mở DB tại `<data_dir>/zalo-lite.db` với khoá SQLCipher tuỳ chọn (64 ký tự hex).
    pub fn open_with_key(data_dir: &Path, db_key_hex: Option<&str>) -> Result<Self, String> {
        let path = data_dir.join("zalo-lite.db");
        let conn = open_connection_at(&path, db_key_hex)?;
        let deleted = load_deleted_ids_from_conn(&conn);
        let trashed_hidden = load_trashed_or_hidden_from_conn(&conn);
        let fts_ready = load_fts_ready_from_conn(&conn);
        let partial_idx_ready = load_partial_idx_ready_from_conn(&conn);
        let rc = open_read_connection_at(&path, db_key_hex, 12000);
        let bg_rc = open_read_connection_at(&path, db_key_hex, 4000);
        let sc = open_read_connection_at(&path, db_key_hex, 8000);
        let handles = collect_interrupt_handles(&conn, rc.as_ref(), bg_rc.as_ref(), sc.as_ref());
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            read_conn: Arc::new(Mutex::new(rc)),
            bg_read_conn: Arc::new(Mutex::new(bg_rc)),
            search_conn: Arc::new(Mutex::new(sc)),
            interrupt_handles: Arc::new(Mutex::new(handles)),
            search_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            current_path: Arc::new(Mutex::new(Some(path))),
            owner_uid: Arc::new(Mutex::new(None)),
            db_gen: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            deleted_ids: Arc::new(Mutex::new(deleted)),
            trashed_or_hidden_ids: Arc::new(Mutex::new(trashed_hidden)),
            fts_ready: Arc::new(std::sync::atomic::AtomicBool::new(fts_ready)),
            partial_idx_ready: Arc::new(std::sync::atomic::AtomicBool::new(partial_idx_ready)),
            fts_backfilling: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fts_backfill_paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    /// Mở DB tách riêng cho tài khoản `uid` tại `<data_dir>/accounts/<uid>/zalo-lite.db`
    /// (tự mã hoá SQLCipher AES-256 khi OS Keyring khả dụng).
    pub fn open_for_account(data_dir: &Path, uid: &str) -> Result<Self, String> {
        let clean_uid = uid.trim();
        let path = prepare_account_db_path(data_dir, clean_uid)?;
        let db_key = crate::vault::current_db_key_hex(clean_uid);
        if db_key.is_none() && !crate::vault::allow_unencrypted_storage() {
            // Không có OS Keyring và chưa cho phép lưu plaintext: nếu đã có DB mã hoá trên đĩa thì
            // báo lỗi rõ ràng; nếu chưa có DB thì giữ toàn bộ phiên trong RAM (`open_in_memory`).
            let existed_nonempty =
                std::fs::metadata(&path).map(|m| m.len() >= 16).unwrap_or(false);
            if existed_nonempty && !is_plaintext_sqlite_file(&path) {
                return Err(
                    "CSDL đã được mã hoá SQLCipher nhưng OS Keyring chưa sẵn sàng — hãy bật OS Keyring rồi thử lại."
                        .to_string(),
                );
            }
            let conn = rusqlite::Connection::open_in_memory()
                .map_err(|e| format!("tạo DB trong RAM: {e}"))?;
            conn.set_prepared_statement_cache_capacity(64);
            init_schema(&conn)?;
            let _ = conn.execute(
                "INSERT INTO settings (key, value) VALUES ('account_uid', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![clean_uid],
            );
            let handles = collect_interrupt_handles(&conn, None, None, None);
            return Ok(Self {
                conn: Arc::new(Mutex::new(conn)),
                read_conn: Arc::new(Mutex::new(None)),
                bg_read_conn: Arc::new(Mutex::new(None)),
                search_conn: Arc::new(Mutex::new(None)),
                interrupt_handles: Arc::new(Mutex::new(handles)),
                search_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                current_path: Arc::new(Mutex::new(None)),
                owner_uid: Arc::new(Mutex::new(Some(clean_uid.to_string()))),
                db_gen: Arc::new(std::sync::atomic::AtomicU64::new(1)),
                deleted_ids: Arc::new(Mutex::new(std::collections::HashSet::new())),
                trashed_or_hidden_ids: Arc::new(Mutex::new(std::collections::HashSet::new())),
                fts_ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                partial_idx_ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                fts_backfilling: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                fts_backfill_paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            });
        }
        let conn = open_connection_at(&path, db_key.as_deref())?;
        let _ = conn.execute(
            "INSERT INTO settings (key, value) VALUES ('account_uid', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![clean_uid],
        );
        let deleted = load_deleted_ids_from_conn(&conn);
        let trashed_hidden = load_trashed_or_hidden_from_conn(&conn);
        let fts_ready = load_fts_ready_from_conn(&conn);
        let partial_idx_ready = load_partial_idx_ready_from_conn(&conn);
        let rc = open_read_connection_at(&path, db_key.as_deref(), 12000);
        let bg_rc = open_read_connection_at(&path, db_key.as_deref(), 4000);
        let sc = open_read_connection_at(&path, db_key.as_deref(), 8000);
        let handles = collect_interrupt_handles(&conn, rc.as_ref(), bg_rc.as_ref(), sc.as_ref());
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            read_conn: Arc::new(Mutex::new(rc)),
            bg_read_conn: Arc::new(Mutex::new(bg_rc)),
            search_conn: Arc::new(Mutex::new(sc)),
            interrupt_handles: Arc::new(Mutex::new(handles)),
            search_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            current_path: Arc::new(Mutex::new(Some(path))),
            owner_uid: Arc::new(Mutex::new(Some(clean_uid.to_string()))),
            db_gen: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            deleted_ids: Arc::new(Mutex::new(deleted)),
            trashed_or_hidden_ids: Arc::new(Mutex::new(trashed_hidden)),
            fts_ready: Arc::new(std::sync::atomic::AtomicBool::new(fts_ready)),
            partial_idx_ready: Arc::new(std::sync::atomic::AtomicBool::new(partial_idx_ready)),
            fts_backfilling: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fts_backfill_paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    /// Gọi `sqlite3_interrupt()` không khoá lên toàn bộ kết nối SQLite đang mở để ngắt ngay
    /// mọi truy vấn/ANALYZE/FTS5 dài khi người dùng đăng xuất, đổi tài khoản hoặc xoá DB.
    pub fn interrupt_all(&self) {
        if let Ok(handles) = self.interrupt_handles.lock() {
            for h in handles.iter() {
                h.interrupt();
            }
        }
    }

    /// Chuyển kết nối SQLite đang giữ sang DB riêng của tài khoản `uid` (nguyên tử).
    /// Bỏ qua ngay nếu đường dẫn đích trùng với DB đang mở; đóng kết nối cũ trước khi
    /// di dời/mở DB mới để tránh đỉnh 4 kết nối song song hoặc rename file đang mở.
    pub fn switch_account(&self, data_dir: &Path, uid: &str) -> Result<(), String> {
        let clean_uid = uid.trim();
        let acct_dir = account_dir(data_dir, clean_uid)
            .ok_or_else(|| format!("uid tài khoản không hợp lệ: {uid}"))?;
        let target = acct_dir.join("zalo-lite.db");

        // Kiểm tra nhanh trùng path trước khi ngắt truy vấn.
        if let Ok(pg) = self.current_path.lock() {
            if pg.as_deref() == Some(target.as_path()) && target.exists() {
                if let Ok(mut og) = self.owner_uid.lock() {
                    if og.as_deref() != Some(clean_uid) {
                        *og = Some(clean_uid.to_string());
                        self.db_gen
                            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }
                }
                return Ok(());
            }
        }

        self.db_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.search_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.interrupt_all();

        let mut guard = self.lock()?;
        let mut rg = self
            .read_conn
            .lock()
            .map_err(|e| format!("db read lock: {e}"))?;
        let mut bg = self
            .bg_read_conn
            .lock()
            .map_err(|e| format!("db bg read lock: {e}"))?;
        let mut sg = self
            .search_conn
            .lock()
            .map_err(|e| format!("db search lock: {e}"))?;
        let mut pg = self
            .current_path
            .lock()
            .map_err(|e| format!("db path lock: {e}"))?;

        if pg.as_deref() == Some(target.as_path()) && target.exists() {
            if let Ok(mut og) = self.owner_uid.lock() {
                if og.as_deref() != Some(clean_uid) {
                    *og = Some(clean_uid.to_string());
                }
            }
            return Ok(());
        }

        // Đóng toàn bộ handle SQLite cũ trước khi di dời bundle legacy / mở DB mới.
        *rg = None;
        *bg = None;
        *sg = None;
        let tmp_mem = rusqlite::Connection::open_in_memory()
            .map_err(|e| format!("tạo DB tạm: {e}"))?;
        tmp_mem.set_prepared_statement_cache_capacity(64);
        let old_conn = std::mem::replace(&mut *guard, tmp_mem);
        drop(old_conn);
        *pg = None;
        if let Ok(mut og) = self.owner_uid.lock() {
            *og = None;
        }
        if let Ok(mut ih) = self.interrupt_handles.lock() {
            *ih = vec![guard.get_interrupt_handle()];
        }

        let path = match prepare_account_db_path(data_dir, clean_uid) {
            Ok(p) => p,
            Err(e) => {
                let _ = init_schema(&guard);
                return Err(e);
            }
        };
        let db_key = crate::vault::current_db_key_hex(clean_uid);
        if db_key.is_none() && !crate::vault::allow_unencrypted_storage() {
            let existed_nonempty =
                std::fs::metadata(&path).map(|m| m.len() >= 16).unwrap_or(false);
            if existed_nonempty && !is_plaintext_sqlite_file(&path) {
                let _ = init_schema(&guard);
                return Err(
                    "CSDL đã được mã hoá SQLCipher nhưng OS Keyring chưa sẵn sàng — hãy bật OS Keyring rồi thử lại."
                        .to_string(),
                );
            }
            let _ = init_schema(&guard);
            let _ = guard.execute(
                "INSERT INTO settings (key, value) VALUES ('account_uid', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![clean_uid],
            );
            if let Ok(mut og) = self.owner_uid.lock() {
                *og = Some(clean_uid.to_string());
            }
            if let Ok(mut dg) = self.deleted_ids.lock() {
                dg.clear();
            }
            if let Ok(mut tg) = self.trashed_or_hidden_ids.lock() {
                tg.clear();
            }
            self.fts_ready
                .store(true, std::sync::atomic::Ordering::Release);
            self.partial_idx_ready
                .store(true, std::sync::atomic::Ordering::Release);
            return Ok(());
        }
        let new_conn = match open_connection_at(&path, db_key.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                let _ = init_schema(&guard);
                return Err(e);
            }
        };
        let _ = new_conn.execute(
            "INSERT INTO settings (key, value) VALUES ('account_uid', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![clean_uid],
        );
        let deleted = load_deleted_ids_from_conn(&new_conn);
        let trashed_hidden = load_trashed_or_hidden_from_conn(&new_conn);
        let fts_ready = load_fts_ready_from_conn(&new_conn);
        let partial_idx_ready = load_partial_idx_ready_from_conn(&new_conn);
        let new_rc = open_read_connection_at(&path, db_key.as_deref(), 12000);
        let new_bg = open_read_connection_at(&path, db_key.as_deref(), 4000);
        let new_sc = open_read_connection_at(&path, db_key.as_deref(), 8000);
        let new_handles =
            collect_interrupt_handles(&new_conn, new_rc.as_ref(), new_bg.as_ref(), new_sc.as_ref());
        *guard = new_conn;
        *rg = new_rc;
        *bg = new_bg;
        *sg = new_sc;
        *pg = Some(path);
        if let Ok(mut ih) = self.interrupt_handles.lock() {
            *ih = new_handles;
        }
        if let Ok(mut og) = self.owner_uid.lock() {
            *og = Some(clean_uid.to_string());
        }
        if let Ok(mut dg) = self.deleted_ids.lock() {
            *dg = deleted;
        }
        if let Ok(mut tg) = self.trashed_or_hidden_ids.lock() {
            *tg = trashed_hidden;
        }
        self.fts_ready
            .store(fts_ready, std::sync::atomic::Ordering::Release);
        self.partial_idx_ready
            .store(partial_idx_ready, std::sync::atomic::Ordering::Release);
        drop(guard);
        drop(rg);
        drop(bg);
        drop(sg);
        drop(pg);
        if !fts_ready || !partial_idx_ready {
            self.backfill_fts5_background();
        }
        Ok(())
    }

    /// Chuyển sang DB trống trong RAM khi đăng xuất — gọi `interrupt_all()` trước để
    /// ngắt mọi truy vấn dài trong vài ms và đóng sạch 100% file handle trên Windows NTFS.
    pub fn switch_to_empty(&self) -> Result<(), String> {
        self.db_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.search_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.interrupt_all();

        let new_conn = rusqlite::Connection::open_in_memory()
            .map_err(|e| format!("tạo DB trống: {e}"))?;
        new_conn.set_prepared_statement_cache_capacity(64);
        init_schema(&new_conn)?;
        let new_handle = new_conn.get_interrupt_handle();
        if let Ok(mut rg) = self.read_conn.lock() {
            *rg = None;
        }
        if let Ok(mut bg) = self.bg_read_conn.lock() {
            *bg = None;
        }
        if let Ok(mut sg) = self.search_conn.lock() {
            *sg = None;
        }
        {
            let mut guard = self.lock()?;
            let old = std::mem::replace(&mut *guard, new_conn);
            drop(old);
        }
        if let Ok(mut ih) = self.interrupt_handles.lock() {
            *ih = vec![new_handle];
        }
        if let Ok(mut pg) = self.current_path.lock() {
            *pg = None;
        }
        if let Ok(mut og) = self.owner_uid.lock() {
            *og = None;
        }
        if let Ok(mut dg) = self.deleted_ids.lock() {
            dg.clear();
        }
        if let Ok(mut tg) = self.trashed_or_hidden_ids.lock() {
            tg.clear();
        }
        self.fts_ready
            .store(true, std::sync::atomic::Ordering::Release);
        self.partial_idx_ready
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// Thực thi nguyên tử đúng 1 bước nạp FTS5 v2 (`batch_size` dòng) bên trong `Immediate` transaction:
    /// - Khi `cur == 0`: gỡ `messages_ai/ad/au`, chạy `'delete-all'`, bật trigger bảo vệ `id <= fts5_cursor_id`.
    /// - Khi chạm mốc cuối: quét hết mọi dòng còn lại `id > cur`, gỡ trigger nền, tạo lại `messages_ai/ad/au`,
    ///   đặt `fts5_ready_v2 = '1'` & `fts5_cursor_id = '0'` rồi `COMMIT` nguyên tử (0% overlap, 0% `SQLITE_CORRUPT_VTAB`).
    fn run_fts5_backfill_step(&self, batch_size: i64) -> Result<bool, String> {
        use std::sync::atomic::Ordering;
        let mut conn = self.lock()?;
        if load_fts_ready_from_conn(&conn) {
            self.fts_ready.store(true, Ordering::Release);
            return Ok(true);
        }
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let max_id: i64 = tx
            .query_row("SELECT COALESCE(MAX(id), 0) FROM messages", [], |r| r.get(0))
            .unwrap_or(0);
        let cur: i64 = tx
            .query_row(
                "SELECT value FROM settings WHERE key = 'fts5_cursor_id'",
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        if cur <= 0 {
            let _ = tx.execute_batch(FTS5_DROP_MAIN_TRIGGERS_DDL);
            tx.execute("INSERT INTO messages_fts(messages_fts) VALUES('delete-all')", [])
                .map_err(|e| e.to_string())?;
            let _ = tx.execute_batch(FTS5_CREATE_BG_TRIGGERS_DDL);
        } else {
            let _ = tx.execute_batch(FTS5_DROP_MAIN_TRIGGERS_DDL);
            let _ = tx.execute_batch(FTS5_CREATE_BG_TRIGGERS_DDL);
        }
        let step = batch_size.max(1);
        let next = (cur.max(0) + step).min(max_id);
        if next > cur.max(0) {
            tx.execute(
                "INSERT INTO messages_fts(rowid, text, thread_id)
                 SELECT id, text, thread_id FROM messages
                 WHERE id > ?1 AND id <= ?2",
                rusqlite::params![cur.max(0), next],
            )
            .map_err(|e| e.to_string())?;
        }
        if next >= max_id {
            // Quét bù bất kỳ dòng nào có `id > next` và khôi phục trigger chính trong cùng transaction.
            tx.execute(
                "INSERT INTO messages_fts(rowid, text, thread_id)
                 SELECT id, text, thread_id FROM messages
                 WHERE id > ?1",
                rusqlite::params![next],
            )
            .map_err(|e| e.to_string())?;
            tx.execute_batch(FTS5_DROP_BG_TRIGGERS_DDL)
                .map_err(|e| e.to_string())?;
            tx.execute_batch(FTS5_CREATE_MAIN_TRIGGERS_DDL)
                .map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO settings (key, value) VALUES ('fts5_ready_v2', '1')
                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                [],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO settings (key, value) VALUES ('fts5_cursor_id', '0')
                 ON CONFLICT(key) DO UPDATE SET value = '0'",
                [],
            )
            .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            self.fts_ready.store(true, Ordering::Release);
            Ok(true)
        } else {
            tx.execute(
                "INSERT INTO settings (key, value) VALUES ('fts5_cursor_id', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![next.to_string()],
            )
            .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            Ok(false)
        }
    }

    /// Nạp ngầm các partial index (hidden/trashed/recalled/reactions/mentions) và
    /// chỉ mục FTS5 v2 `(text, thread_id)` theo từng lô 12.000 dòng cho DB lớn (> 5.000 tin)
    /// với khoảng nghỉ 15ms giữa các lô để không bao giờ gây khựng UI hay chặn ghi tin mới.
    pub fn backfill_fts5_background(&self) {
        use std::sync::atomic::Ordering;
        if self.fts_ready.load(Ordering::Acquire) && self.partial_idx_ready.load(Ordering::Acquire)
        {
            return;
        }
        if self.fts_backfill_paused.load(Ordering::SeqCst) {
            return;
        }
        if self.fts_backfilling.swap(true, Ordering::SeqCst) {
            return;
        }
        let db = self.clone();
        if std::thread::Builder::new()
            .name("db-fts5-backfill".to_string())
            .spawn(move || {
                let start_path = db.current_path.lock().ok().and_then(|g| g.clone());
                let start_gen = db.current_db_gen();

                // Pha 1: tạo các partial index siêu nhỏ (< 100 KB) để mở tin ẩn/thu hồi/thông báo < 2ms.
                if !db.partial_idx_ready.load(Ordering::Acquire) {
                    let t_idx = std::time::Instant::now();
                    let mut all_ok = true;
                    for ddl in PARTIAL_INDEX_DDLS {
                        let cur_path = db.current_path.lock().ok().and_then(|g| g.clone());
                        let same_db = cur_path == start_path && db.current_db_gen() == start_gen;
                        if !same_db || db.fts_backfill_paused.load(Ordering::SeqCst) {
                            db.fts_backfilling.store(false, Ordering::SeqCst);
                            if same_db && !db.fts_backfill_paused.load(Ordering::SeqCst) {
                                db.backfill_fts5_background();
                            }
                            return;
                        }
                        if let Ok(conn) = db.lock() {
                            if conn.execute(ddl, []).is_err() {
                                all_ok = false;
                            }
                        } else {
                            all_ok = false;
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    }
                    if all_ok {
                        if let Ok(conn) = db.lock() {
                            let _ = conn.execute(
                                "INSERT INTO settings (key, value) VALUES ('partial_idx_v1', '1')
                                 ON CONFLICT(key) DO UPDATE SET value = '1'",
                                [],
                            );
                            db.partial_idx_ready.store(true, Ordering::Release);
                            eprintln!(
                                "[db] Partial indexes sẵn sàng ({}ms)",
                                t_idx.elapsed().as_millis()
                            );
                        }
                    }
                }

                // Pha 2: nạp FTS5 v2 `(text, thread_id)` theo lô nhỏ 1.200 dòng (resumable, nghỉ thích ứng
                // tối thiểu 80ms hoặc bằng thời gian chạy lô để không bao giờ ghim 100% đơn nhân / nghẽn chat,
                // đồng thời checkpoint WAL định kỳ mỗi 8 lô để tệp `-wal` không phình lớn).
                if db.fts_ready.load(Ordering::Acquire) {
                    db.fts_backfilling.store(false, Ordering::SeqCst);
                    return;
                }
                let t0 = std::time::Instant::now();
                const BATCH: i64 = 1_200;
                let mut steps: u32 = 0;
                loop {
                    let cur_path = db.current_path.lock().ok().and_then(|g| g.clone());
                    let same_db = cur_path == start_path && db.current_db_gen() == start_gen;
                    if !same_db || db.fts_backfill_paused.load(Ordering::SeqCst) {
                        db.fts_backfilling.store(false, Ordering::SeqCst);
                        if same_db && !db.fts_backfill_paused.load(Ordering::SeqCst) {
                            db.backfill_fts5_background();
                        }
                        return;
                    }
                    let t_step = std::time::Instant::now();
                    match db.run_fts5_backfill_step(BATCH) {
                        Ok(true) => {
                            if let Ok(conn) = db.lock() {
                                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                            }
                            eprintln!(
                                "[db] FTS5 v2 index sẵn sàng ({}ms)",
                                t0.elapsed().as_millis()
                            );
                            break;
                        }
                        Ok(false) => {
                            steps = steps.saturating_add(1);
                            if steps % 8 == 0 {
                                if let Ok(conn) = db.conn.try_lock() {
                                    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                                }
                            }
                            let pause = std::time::Duration::from_millis(80)
                                .max(t_step.elapsed())
                                .min(std::time::Duration::from_millis(400));
                            std::thread::sleep(pause);
                        }
                        Err(_) => break,
                    }
                }
                db.fts_backfilling.store(false, Ordering::SeqCst);
            })
            .is_err()
        {
            self.fts_backfilling.store(false, Ordering::SeqCst);
        }
    }

    /// Giải phóng bộ nhớ cache/tạm SQLite trên các kết nối đang rảnh (dùng `try_lock`, 0ms chờ khoá),
    /// đồng thời trả trang trống C-heap (`libsqlite3`) về kernel qua `malloc_trim(0)` trên Linux GNU.
    pub fn shrink_memory(&self) {
        if let Ok(conn) = self.conn.try_lock() {
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
        if let Ok(rg) = self.read_conn.try_lock() {
            if let Some(rc) = rg.as_ref() {
                let _ = rc.execute_batch("PRAGMA shrink_memory;");
            }
        }
        if let Ok(bg) = self.bg_read_conn.try_lock() {
            if let Some(bc) = bg.as_ref() {
                let _ = bc.execute_batch("PRAGMA shrink_memory;");
            }
        }
        if let Ok(sg) = self.search_conn.try_lock() {
            if let Some(sc) = sg.as_ref() {
                let _ = sc.execute_batch("PRAGMA shrink_memory;");
            }
        }
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        unsafe {
            extern "C" {
                fn malloc_trim(pad: usize) -> std::ffi::c_int;
            }
            let _ = malloc_trim(0);
        }
    }

    /// Thực thi truy vấn chỉ đọc UI trên kết nối WAL read-only riêng (`read_conn`).
    /// Fallback về writer connection cho DB trong RAM (`switch_to_empty`).
    pub fn with_read<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> T) -> Result<T, String> {
        if let Ok(rg) = self.read_conn.lock() {
            if let Some(rc) = rg.as_ref() {
                return Ok(f(rc));
            }
        }
        let guard = self.lock()?;
        Ok(f(&guard))
    }

    /// Thực thi truy vấn chỉ đọc nền (`storage_summary`, `unresolved_sender_ids`, `list_local_files`,
    /// `backfill_cached_sender_names`) trên kết nối WAL `bg_read_conn` tách biệt hoàn toàn với UI `read_conn`.
    pub fn with_bg_read<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> T) -> Result<T, String> {
        if let Ok(bg) = self.bg_read_conn.lock() {
            if let Some(bc) = bg.as_ref() {
                return Ok(f(bc));
            }
        }
        self.with_read(f)
    }

    /// Thực thi truy vấn tìm kiếm trên kết nối WAL tách biệt hoàn toàn với `read_conn`.
    fn with_search<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> T) -> Result<T, String> {
        if let Ok(sg) = self.search_conn.lock() {
            if let Some(sc) = sg.as_ref() {
                return Ok(f(sc));
            }
        }
        self.with_read(f)
    }

    /// Tổng số tin nhắn hiện lưu trong DB tài khoản.
    pub fn message_count(&self) -> i64 {
        self.with_read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0))
                .unwrap_or(0)
        })
        .unwrap_or(0)
    }

    fn lock(&self) -> Result<MutexGuard<'_, rusqlite::Connection>, String> {
        self.conn
            .lock()
            .map_err(|e| format!("khoá SQLite bị lỗi: {e}"))
    }

    /// Lưu tin vào SQLite local, bỏ qua bản trùng (cùng thread + chiều + text trong 15s).
    /// Trả `true` nếu đã chèn mới. `msg_id` = globalMsgId, `cli_msg_id` = client id
/// Gộp `old` và `new` content JSON: luôn bảo toàn `quote` nếu 1 trong 2 bên có,
/// đồng thời ưu tiên chuỗi giàu thông tin hơn để WS echo không làm mất khung Reply.
fn merge_message_content(old: &str, new: &str) -> String {
    let old_t = old.trim();
    let new_t = new.trim();
    if new_t.is_empty() {
        return old.to_string();
    }
    if old_t.is_empty() {
        return new.to_string();
    }
    let old_v = serde_json::from_str::<Value>(old_t).ok();
    let new_v = serde_json::from_str::<Value>(new_t).ok();
    match (old_v, new_v) {
        (Some(Value::Object(mut o)), Some(Value::Object(mut n))) => {
            for keep_key in ["quote", "mentions"] {
                if !n.contains_key(keep_key) {
                    if let Some(v) = o.remove(keep_key) {
                        n.insert(keep_key.into(), v);
                    }
                }
            }
            if n.len() >= o.len() || new_t.len() >= old_t.len() {
                Value::Object(n).to_string()
            } else {
                for keep_key in ["quote", "mentions"] {
                    if !o.contains_key(keep_key) {
                        if let Some(v) = n.remove(keep_key) {
                            o.insert(keep_key.into(), v);
                        }
                    }
                }
                Value::Object(o).to_string()
            }
        }
        (Some(Value::Object(o)), None) if o.contains_key("quote") || o.contains_key("mentions") => {
            old.to_string()
        }
        (None, Some(Value::Object(n))) if n.contains_key("quote") || n.contains_key("mentions") => {
            new.to_string()
        }
        _ => {
            if new_t.len() > old_t.len() {
                new.to_string()
            } else {
                old.to_string()
            }
        }
    }
}

/// Trích xuất `callId` từ nội dung JSON của log cuộc gọi (`chat.recommended`),
/// hỗ trợ cả `callId` ở tầng gốc lẫn bên trong `params` (string JSON hoặc object).
fn extract_call_id(content: &str) -> Option<String> {
    let v = serde_json::from_str::<Value>(content.trim()).ok()?;
    let pick = |obj: &Value| -> Option<String> {
        let raw = obj.get("callId").or_else(|| obj.get("call_id"))?;
        let s = match raw {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        if s.is_empty() || s == "0" { None } else { Some(s) }
    };
    if let Some(id) = pick(&v) {
        return Some(id);
    }
    match v.get("params") {
        Some(p @ Value::Object(_)) => pick(p),
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok().and_then(|p| pick(&p)),
        _ => None,
    }
}

fn extract_call_duration(content: &str) -> u64 {
    let Ok(v) = serde_json::from_str::<Value>(content.trim()) else {
        return 0;
    };
    let read_dur = |obj: &Value| -> u64 {
        obj.get("duration")
            .and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(0)
    };
    let top = read_dur(&v);
    if top > 0 {
        return top;
    }
    match v.get("params") {
        Some(p @ Value::Object(_)) => read_dur(p),
        Some(Value::String(s)) => serde_json::from_str::<Value>(s)
            .ok()
            .map(|p| read_dur(&p))
            .unwrap_or(0),
        _ => 0,
    }
}

/// Gộp log cuộc gọi cục bộ và bản đồng bộ từ server có cùng `callId`:
/// ưu tiên dữ liệu chuẩn từ server nhưng bảo toàn `duration > 0` đã đo cục bộ
/// nếu bản `recommened.groupcall` từ server không gửi kèm `duration`.
fn merge_call_content(old: &str, new: &str) -> String {
    let old_dur = Self::extract_call_duration(old);
    let new_dur = Self::extract_call_duration(new);
    if old_dur == 0 || new_dur > 0 {
        return if new.trim().is_empty() {
            old.to_string()
        } else {
            new.to_string()
        };
    }
    let Ok(mut v) = serde_json::from_str::<Value>(new.trim()) else {
        return new.to_string();
    };
    match v.get_mut("params") {
        Some(Value::Object(map)) => {
            map.insert("duration".into(), Value::from(old_dur));
            return v.to_string();
        }
        Some(Value::String(s)) => {
            if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(s) {
                map.insert("duration".into(), Value::from(old_dur));
                *s = Value::Object(map).to_string();
                return v.to_string();
            }
        }
        _ => {}
    }
    new.to_string()
}

    /// Lưu một tin nhắn vào SQLite; trả `true` nếu thực sự chèn mới (hoặc nâng cấp sender từ rỗng/UID sang tên).
    /// `cli_msg_id` là `clientId` lúc gửi (dùng làm khoá tham chiếu cho thả cảm xúc, thu hồi và xoá tin).
    #[allow(clippy::too_many_arguments)]
    pub fn cache_message(
        &self,
        thread_id: &str,
        direction: &str,
        sender: &str,
        text: &str,
        ts: i64,
        msg_id: Option<&str>,
        cli_msg_id: Option<&str>,
        msg_type: &str,
        content: &str,
    ) -> bool {
        self.cache_message_with_uid(
            thread_id, direction, sender, "", text, ts, msg_id, cli_msg_id, msg_type, content,
        )
    }

    /// Lưu một tin nhắn kèm `sender_uid` độc lập với tên hiển thị `sender` (`[HIGH-05]`).
    /// Hỗ trợ truyền tham số thứ 2 là `&str` (`"me"`/`"them"`) hoặc `bool` (`from_me`).
    /// Tự suy diễn `sender_uid` nếu truyền `""` từ `sender` (UID số / `globalId` 32 ký tự) hoặc JSON `content`.
    #[allow(clippy::too_many_arguments)]
    pub fn cache_message_with_uid(
        &self,
        thread_id: &str,
        direction: impl AsMsgDirection,
        sender: &str,
        sender_uid: &str,
        text: &str,
        ts: i64,
        msg_id: Option<&str>,
        cli_msg_id: Option<&str>,
        msg_type: &str,
        content: &str,
    ) -> bool {
        self.cache_message_inner(
            thread_id,
            direction.as_msg_direction(),
            sender,
            sender_uid,
            text,
            ts,
            msg_id,
            cli_msg_id,
            msg_type,
            content,
        )
    }

    /// Ghi đè giờ của tin đã lưu bằng giờ máy chủ. Tin tự gửi được lưu tạm theo đồng hồ máy
    /// này, lệch với giờ mà người nhận thấy. CHỈ gọi với `ts` đến từ máy chủ (WS / lịch sử).
    /// Trả `true` nếu có tin được sửa.
    pub fn adopt_server_ts(&self, thread_id: &str, msg_id: Option<&str>, ts: i64) -> bool {
        let Some(mid) = valid_msg_id(msg_id) else {
            return false;
        };
        // Chỉ nhận mốc mili-giây hợp lý, tránh ghi đè bằng 0 hoặc giá trị tính theo giây.
        if ts < 1_000_000_000_000 {
            return false;
        }
        let Ok(conn) = self.lock() else {
            return false;
        };
        let changed = conn
            .execute(
                "UPDATE messages SET ts = ?1 WHERE thread_id = ?2 AND msg_id = ?3 AND ts <> ?1",
                rusqlite::params![ts, thread_id, mid],
            )
            .unwrap_or(0);
        let _ = conn.execute(
            "UPDATE conversations SET last_ts = ?1 WHERE id = ?2 AND last_msg_id = ?3 AND last_ts <> ?1",
            rusqlite::params![ts, thread_id, mid],
        );
        changed > 0
    }

    #[allow(clippy::too_many_arguments)]
    fn cache_message_inner(
        &self,
        thread_id: &str,
        direction: &str,
        sender: &str,
        sender_uid: &str,
        text: &str,
        ts: i64,
        msg_id: Option<&str>,
        cli_msg_id: Option<&str>,
        msg_type: &str,
        content: &str,
    ) -> bool {
        let content_owned = compact_message_content(content);
        let content = content_owned.as_str();
        let clean_mid = valid_msg_id(msg_id);
        let clean_cid = valid_msg_id(cli_msg_id);
        // Không bao giờ hồi sinh tin đã nằm trong tombstone xoá (`deleted_tombstones`).
        if self.is_message_deleted(thread_id, clean_mid, clean_cid, ts) {
            return false;
        }
        let eff_sender_uid = infer_sender_uid(direction, sender, sender_uid, content);
        let incoming_is_recall = msg_type == "chat.undo" || msg_type == "recall";

        let Ok(conn) = self.lock() else {
            return false;
        };

        let maybe_upgrade_sender =
            |conn: &rusqlite::Connection, row_id: i64, new_sender: &str, new_uid: &str| -> bool {
                if !new_uid.is_empty() {
                    if let Ok(mut st) = conn.prepare_cached(
                        "UPDATE messages SET sender_uid = COALESCE(NULLIF(sender_uid, ''), ?1) WHERE id = ?2",
                    ) {
                        let _ = st.execute(rusqlite::params![new_uid, row_id]);
                    }
                }
                let new_s = new_sender.trim();
                if new_s.is_empty() {
                    return false;
                }
                let old_sender: String = conn
                    .prepare_cached("SELECT COALESCE(sender,'') FROM messages WHERE id = ?1")
                    .and_then(|mut st| st.query_row(rusqlite::params![row_id], |r| r.get(0)))
                    .unwrap_or_default();
                let old_s = old_sender.trim();
                let is_raw = |s: &str| {
                    !s.is_empty()
                        && ((s.len() >= 6 && s.bytes().all(|b| b.is_ascii_digit()))
                            || crate::chat::looks_like_global_id(s))
                };
                let upgrade = old_s.is_empty() || (is_raw(old_s) && !is_raw(new_s));
                if upgrade {
                    if is_raw(old_s) {
                        if let Ok(mut st_uid) = conn.prepare_cached(
                            "UPDATE messages SET sender_uid = COALESCE(NULLIF(sender_uid, ''), ?1) WHERE id = ?2",
                        ) {
                            let _ = st_uid.execute(rusqlite::params![old_s, row_id]);
                        }
                    }
                    if let Ok(mut st) =
                        conn.prepare_cached("UPDATE messages SET sender = ?1 WHERE id = ?2")
                    {
                        let _ = st.execute(rusqlite::params![new_s, row_id]);
                    }
                }
                upgrade
            };

        let update_matched_row = |conn: &rusqlite::Connection,
                                  row_id: i64,
                                  old_text: &str,
                                  old_content: &str,
                                  old_mtype: &str|
         -> bool {
            let old_is_recalled = old_mtype == "chat.undo" || old_mtype == "recall";
            if old_is_recalled {
                // [CRIT-06]: Dòng đã ở trạng thái thu hồi (`chat.undo`/`recall`) là bất biến —
                // TUYỆT ĐỐI không cho tin gốc đến trễ (> 31B) ghi đè lại văn bản nhạy cảm!
                // Nếu chưa có `orig_text`, chỉ cất nội dung trễ vào kho Anti-Recall bên trong `content`.
                let updated_content = if !incoming_is_recall
                    && !old_content.contains("\"orig_text\"")
                    && (!text.trim().is_empty() || !content.trim().is_empty())
                {
                    build_recalled_content(msg_type, text, content)
                } else if old_content.trim().is_empty() {
                    "{\"recalled\":true}".to_string()
                } else {
                    old_content.to_string()
                };
                if let Ok(mut st) = conn.prepare_cached(
                    "UPDATE messages SET
                        msg_id = COALESCE(NULLIF(NULLIF(msg_id,''),'0'), ?1),
                        cli_msg_id = COALESCE(NULLIF(NULLIF(cli_msg_id,''),'0'), ?2),
                        sender_uid = COALESCE(NULLIF(sender_uid,''), ?3),
                        text = 'Tin nhắn đã được thu hồi',
                        msg_type = 'chat.undo',
                        content = ?4,
                        reactions = NULL
                     WHERE id = ?5",
                ) {
                    let _ = st.execute(rusqlite::params![
                        clean_mid,
                        clean_cid,
                        eff_sender_uid,
                        updated_content,
                        row_id,
                    ]);
                }
                return maybe_upgrade_sender(conn, row_id, sender, &eff_sender_uid);
            }

            if incoming_is_recall {
                let preserved = build_recalled_content(old_mtype, old_text, old_content);
                if let Ok(mut st) = conn.prepare_cached(
                    "UPDATE messages SET
                        msg_id = COALESCE(NULLIF(NULLIF(msg_id,''),'0'), ?1),
                        cli_msg_id = COALESCE(NULLIF(NULLIF(cli_msg_id,''),'0'), ?2),
                        sender_uid = COALESCE(NULLIF(sender_uid,''), ?3),
                        text = 'Tin nhắn đã được thu hồi',
                        msg_type = 'chat.undo',
                        content = ?4,
                        reactions = NULL
                     WHERE id = ?5",
                ) {
                    let _ = st.execute(rusqlite::params![
                        clean_mid,
                        clean_cid,
                        eff_sender_uid,
                        preserved,
                        row_id,
                    ]);
                }
                return maybe_upgrade_sender(conn, row_id, sender, &eff_sender_uid);
            }

            let better_text = text != "[Tin nhắn]"
                && text != "[Tệp]"
                && (old_text == "[Tin nhắn]"
                    || old_text == "[Tệp]"
                    || text.len() > old_text.len());
            let merged_content = Self::merge_message_content(old_content, content);
            if let Ok(mut st) = conn.prepare_cached(
                "UPDATE messages SET
                    msg_id = COALESCE(NULLIF(NULLIF(msg_id,''),'0'), ?1),
                    cli_msg_id = COALESCE(NULLIF(NULLIF(cli_msg_id,''),'0'), ?2),
                    sender_uid = COALESCE(NULLIF(sender_uid,''), ?3),
                    text = CASE WHEN ?4 THEN ?5 ELSE text END,
                    msg_type = CASE WHEN COALESCE(msg_type,'') = '' THEN ?6 ELSE msg_type END,
                    content = ?7
                 WHERE id = ?8",
            ) {
                let _ = st.execute(rusqlite::params![
                    clean_mid,
                    clean_cid,
                    eff_sender_uid,
                    better_text,
                    text,
                    msg_type,
                    merged_content,
                    row_id,
                ]);
            }
            maybe_upgrade_sender(conn, row_id, sender, &eff_sender_uid)
        };

        // 1) Ưu tiên dedupe theo globalMsgId (`idx_messages_msgid_only`).
        if let Some(mid) = clean_mid {
            let found: Option<(i64, String, String, String)> = conn
                .prepare_cached(
                    "SELECT id, COALESCE(text,''), COALESCE(content,''), COALESCE(msg_type,'')
                     FROM messages WHERE msg_id=?1 AND thread_id=?2 LIMIT 1",
                )
                .and_then(|mut st| {
                    st.query_row(rusqlite::params![mid, thread_id], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                })
                .ok();
            if let Some((row_id, old_text, old_content, old_mtype)) = found {
                return update_matched_row(&conn, row_id, &old_text, &old_content, &old_mtype);
            }
        }
        // 2) Dedupe theo `(cli_msg_id, thread_id)` khi `cli_msg_id` hợp lệ (`idx_messages_climid_only`).
        if let Some(cid) = clean_cid {
            let found: Option<(i64, String, String, String)> = conn
                .prepare_cached(
                    "SELECT id, COALESCE(text,''), COALESCE(content,''), COALESCE(msg_type,'')
                     FROM messages WHERE cli_msg_id=?1 AND thread_id=?2 LIMIT 1",
                )
                .and_then(|mut st| {
                    st.query_row(rusqlite::params![cid, thread_id], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                })
                .ok();
            if let Some((row_id, old_text, old_content, old_mtype)) = found {
                return update_matched_row(&conn, row_id, &old_text, &old_content, &old_mtype);
            }
        }
        // Khi bản ghi mới đã có `msg_id` (từ sync/server/WS) và bước tra
        // theo `msg_id` ở trên không thấy, chỉ được gộp mờ theo 15s với bản ghi
        // cục bộ chưa có `msg_id` (optimistic/preload cũ). Nếu cả hai đều có
        // `msg_id` khác nhau (vd: gửi nhiều ảnh/file/sticker trong 15s), KHÔNG
        // được coi là trùng kẻo mất tin lặng lẽ.
        let low_c = content.to_ascii_lowercase();
        let is_call_log = low_c.contains("recommened.calltime")
            || low_c.contains("recommened.groupcall")
            || low_c.contains("recommened.misscall")
            || low_c.contains("recommened.calling")
            || low_c.contains("recommened.receivecall");
        if is_call_log {
            if let Some(call_id) = Self::extract_call_id(content) {
                let pat = format!("%{call_id}%");
                let existing_call: Option<(i64, String, String)> = conn
                    .prepare_cached(
                        "SELECT id, COALESCE(text,''), COALESCE(content,'') FROM messages
                         WHERE thread_id=?1 AND msg_type='chat.recommended' AND content LIKE ?2
                         ORDER BY id DESC LIMIT 10",
                    )
                    .ok()
                    .and_then(|mut stmt| {
                        let rows = stmt
                            .query_map(rusqlite::params![thread_id, pat], |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                ))
                            })
                            .ok()?;
                        for row in rows.flatten() {
                            if Self::extract_call_id(&row.2).as_deref() == Some(call_id.as_str()) {
                                return Some(row);
                            }
                        }
                        None
                    });
                if let Some((row_id, old_text, old_content)) = existing_call {
                    let merged = Self::merge_call_content(&old_content, content);
                    let better_text = !text.is_empty()
                        && text != "[Tin nhắn]"
                        && text != "[Cuộc gọi]"
                        && text != "sendGroupCallMessage"
                        && text != "sendBubbleMessage"
                        && (old_text.is_empty()
                            || old_text == "[Tin nhắn]"
                            || old_text == "[Cuộc gọi]"
                            || old_text == "sendGroupCallMessage");
                    if let Ok(mut st) = conn.prepare_cached(
                        "UPDATE messages SET
                            msg_id = COALESCE(NULLIF(NULLIF(msg_id,''),'0'), ?1),
                            cli_msg_id = COALESCE(NULLIF(NULLIF(cli_msg_id,''),'0'), ?2),
                            sender_uid = COALESCE(NULLIF(sender_uid,''), ?3),
                            text = CASE WHEN ?4 THEN ?5 ELSE text END,
                            content = ?6
                         WHERE id = ?7",
                    ) {
                        let _ = st.execute(rusqlite::params![
                            clean_mid,
                            clean_cid,
                            eff_sender_uid,
                            better_text,
                            text,
                            merged,
                            row_id,
                        ]);
                    }
                    return false;
                }
            }
        }
        let exists: Option<(i64, String, String, String)> = if is_call_log && clean_mid.is_some() {
            None
        } else if clean_mid.is_some() {
            let optimistic = conn
                .prepare_cached(
                    "SELECT id, COALESCE(text,''), COALESCE(content,''), COALESCE(msg_type,'')
                     FROM messages
                     WHERE thread_id=?1 AND direction=?2 AND text=?3
                       AND (msg_id IS NULL OR msg_id = '' OR msg_id = '0')
                       AND ABS(ts - ?4) < 15000
                     LIMIT 1",
                )
                .and_then(|mut st| {
                    st.query_row(rusqlite::params![thread_id, direction, text, ts], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                })
                .ok();
            if optimistic.is_some() {
                optimistic
            } else if !is_generic_media_label(text) {
                conn.prepare_cached(
                    "SELECT id, COALESCE(text,''), COALESCE(content,''), COALESCE(msg_type,'')
                     FROM messages
                     WHERE thread_id=?1 AND direction=?2 AND ts=?3
                       AND COALESCE(msg_type,'')=?4 AND text=?5
                     LIMIT 1",
                )
                .and_then(|mut st| {
                    st.query_row(
                        rusqlite::params![thread_id, direction, ts, msg_type, text],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                })
                .ok()
            } else {
                let pfx = content_dedupe_prefix(content);
                if pfx.is_empty() {
                    None
                } else {
                    conn.prepare_cached(
                        "SELECT id, COALESCE(text,''), COALESCE(content,''), COALESCE(msg_type,'')
                         FROM messages
                         WHERE thread_id=?1 AND direction=?2 AND ts=?3
                           AND COALESCE(msg_type,'')=?4 AND text=?5
                           AND substr(trim(COALESCE(content,'')), 1, 96) = ?6
                         LIMIT 1",
                    )
                    .and_then(|mut st| {
                        st.query_row(
                            rusqlite::params![thread_id, direction, ts, msg_type, text, pfx],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                    })
                    .ok()
                }
            }
        } else {
            conn.prepare_cached(
                "SELECT id, COALESCE(text,''), COALESCE(content,''), COALESCE(msg_type,'')
                 FROM messages
                 WHERE thread_id=?1 AND direction=?2 AND text=?3 AND ABS(ts - ?4) < 15000
                 LIMIT 1",
            )
            .and_then(|mut st| {
                st.query_row(rusqlite::params![thread_id, direction, text, ts], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
            })
            .ok()
        };
        if let Some((row_id, old_text, old_content, old_mtype)) = exists {
            let old_is_recalled = old_mtype == "chat.undo" || old_mtype == "recall";
            if old_is_recalled {
                return update_matched_row(&conn, row_id, &old_text, &old_content, &old_mtype);
            }
            let merged_content = Self::merge_message_content(&old_content, content);
            if let Ok(mut st) = conn.prepare_cached(
                "UPDATE messages SET
                    msg_id = COALESCE(NULLIF(NULLIF(msg_id,''),'0'), ?1),
                    cli_msg_id = COALESCE(NULLIF(NULLIF(cli_msg_id,''),'0'), ?2),
                    sender_uid = COALESCE(NULLIF(sender_uid,''), ?3),
                    msg_type = CASE WHEN COALESCE(msg_type,'') = '' THEN ?4 ELSE msg_type END,
                    content = ?5
                 WHERE id = ?6",
            ) {
                let _ = st.execute(rusqlite::params![
                    clean_mid,
                    clean_cid,
                    eff_sender_uid,
                    msg_type,
                    merged_content,
                    row_id,
                ]);
            }
            return maybe_upgrade_sender(&conn, row_id, sender, &eff_sender_uid);
        }
        conn.prepare_cached(
            "INSERT INTO messages (thread_id, direction, sender, sender_uid, text, ts, msg_id, cli_msg_id, msg_type, content)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        )
        .and_then(|mut st| {
            st.execute(rusqlite::params![
                thread_id,
                direction,
                sender,
                eff_sender_uid,
                text,
                ts,
                clean_mid,
                clean_cid,
                msg_type,
                content,
            ])
        })
        .is_ok()
    }

    /// Giới hạn mặc định gửi lên `GET /api/preloadconvers/get-last-msgs`:
    /// tối đa 60 hội thoại mới nhất và <= 2600 byte JSON thô để sau AES+Base64
    /// query string luôn < 4 KB (tránh lỗi HTTP 414 URI Too Long của Nginx Zalo).
    pub const LOCAL_MSG_MAP_MAX_THREADS: usize = 60;
    pub const LOCAL_MSG_MAP_MAX_BYTES: usize = 2600;

    /// Mốc tin cuối đã có cho tối đa 60 hội thoại gần nhất (`{"threadId":"msgId"}`).
    pub fn local_msg_map(&self) -> String {
        self.local_latest_ts_and_msg_map(
            Self::LOCAL_MSG_MAP_MAX_THREADS,
            Self::LOCAL_MSG_MAP_MAX_BYTES,
        )
        .0
    }

    /// Trả đồng thời:
    /// 1) Chuỗi JSON `{"threadId":"msgId"}` đã giới hạn theo `max_threads` hội thoại
    ///    hoạt động gần nhất (và ngân sách byte `max_json_bytes`) để tránh HTTP 414.
    /// 2) Bảng `thread_id -> latest_ts` cục bộ cho toàn bộ hội thoại trong DB để
    ///    đối chiếu phát hiện hội thoại vừa có tin mới trên server cần đồng bộ nền.
    pub fn local_latest_ts_and_msg_map(
        &self,
        max_threads: usize,
        max_json_bytes: usize,
    ) -> (String, std::collections::HashMap<String, i64>) {
        self.with_read(|conn| {
            let mut tids: Vec<String> = Vec::new();
            if let Ok(mut st) = conn.prepare_cached("SELECT DISTINCT thread_id FROM messages") {
                if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
                    tids = rows.flatten().collect();
                }
            }
            let mut local_ts = std::collections::HashMap::with_capacity(tids.len());
            let mut candidates: Vec<(i64, String, String)> = Vec::with_capacity(tids.len());
            if let Ok(mut st_last) = conn.prepare_cached(
                "SELECT ts, msg_id FROM messages WHERE thread_id = ?1 ORDER BY ts DESC, id DESC LIMIT 1",
            ) {
                for tid in tids {
                    if let Ok((ts, mid_opt)) = st_last.query_row(rusqlite::params![&tid], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
                    }) {
                        if ts > 0 {
                            local_ts.insert(tid.clone(), ts);
                        }
                        if let Some(mid) = mid_opt {
                            if !mid.trim().is_empty() {
                                candidates.push((ts, tid, mid));
                            }
                        }
                    }
                }
            }
            // Ưu tiên hội thoại mới nhất (ts giảm dần), tie-break theo tid để kết quả ổn định.
            candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let cap = max_threads.min(candidates.len());
            let mut map = serde_json::Map::with_capacity(cap);
            // Ước lượng độ dài JSON (`{` + `"k":"v",` + `}`) để giữ chặt trong ngân sách byte.
            let mut est_bytes: usize = 2;
            for (_, tid, mid) in candidates.into_iter().take(cap) {
                let entry_bytes = tid.len() + mid.len() + 6;
                if !map.is_empty() && est_bytes + entry_bytes > max_json_bytes {
                    break;
                }
                est_bytes += entry_bytes;
                map.insert(tid, Value::String(mid));
            }
            let json = serde_json::to_string(&map).unwrap_or_else(|_| "{}".into());
            (json, local_ts)
        })
        .unwrap_or_else(|_| ("{}".into(), std::collections::HashMap::new()))
    }

    /// Tin mới nhất còn hiển thị của thread để làm preview khi server không trả
    /// text (get-last-msgs thiếu) — trả (msg_type, text, ts).
    /// Bỏ qua notice `chat.delete` và các tin đã bị xoá; giải mã text hệ thống.
    /// Lịch sử bình chọn của một nhóm: quét `content` chứa poll từ tin mới về cũ.
    /// Trả `(ts, content_json)` thô — UI tự parse bằng `parse_poll_value`.
    pub fn polls_for_thread(&self, thread_id: &str, limit: usize) -> Vec<(i64, String)> {
        self.with_read(|conn| {
            let Ok(mut stmt) = conn.prepare_cached(
                "SELECT ts, COALESCE(content,'') FROM messages
                 WHERE thread_id = ?1
                   AND (COALESCE(msg_type,'') LIKE '%poll%' OR COALESCE(content,'') LIKE '%poll_id%' OR COALESCE(content,'') LIKE '%pollDetail%')
                 ORDER BY ts DESC LIMIT ?2",
            ) else {
                return Vec::new();
            };
            let Ok(rows) = stmt.query_map(
                rusqlite::params![thread_id, limit as i64],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            ) else {
                return Vec::new();
            };
            rows.filter_map(|r| r.ok())
                .filter(|(_, c)| !c.trim().is_empty())
                .collect()
        })
        .unwrap_or_default()
    }

    pub fn latest_preview(&self, thread_id: &str) -> Option<(String, String, i64)> {
        self.latest_preview_with_who(thread_id)
            .map(|(mt, text, ts, _, _)| (mt, text, ts))
    }

    /// Trả tin hiệu lực mới nhất kèm `(msg_type, text, ts, direction, sender)` —
    /// bỏ qua `chat.delete`, tin đã xoá, tin bị ẩn (`hidden=1`) và tin trong thùng rác (`trashed=1`).
    pub fn latest_preview_with_who(
        &self,
        thread_id: &str,
    ) -> Option<(String, String, i64, String, String)> {
        let ram_deleted = self
            .deleted_ids
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        self.with_read(|conn| {
            let db_del = deleted_msg_ids_from_conn(conn, thread_id);
            latest_preview_from_conn_with_deleted(conn, thread_id, &ram_deleted, Some(&db_del))
        })
        .ok()
        .flatten()
    }

    /// Nạp preview mới nhất theo lô cho nhiều hội thoại trong ĐÚNG 1 lần khóa kết nối đọc WAL,
    /// gom toàn bộ `chat.delete` trong 1 truy vấn partial index duy nhất thay vì lặp `N_threads` lần (`[CRIT-04]`).
    pub fn latest_previews_batch(
        &self,
        thread_ids: &[String],
    ) -> std::collections::HashMap<String, (String, String, i64, String, String)> {
        if thread_ids.is_empty() {
            return std::collections::HashMap::new();
        }
        let ram_deleted = self
            .deleted_ids
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        self.with_read(|conn| {
            let db_deleted_by_tid = all_deleted_msg_ids_by_thread(conn);
            let mut out = std::collections::HashMap::with_capacity(thread_ids.len());
            for tid in thread_ids {
                if let Some(p) = latest_preview_from_conn_with_deleted(
                    conn,
                    tid,
                    &ram_deleted,
                    db_deleted_by_tid.get(tid),
                ) {
                    out.insert(tid.clone(), p);
                }
            }
            out
        })
        .unwrap_or_default()
    }

    /// Id các tin bị xoá theo notice `chat.delete` trong thread.
    pub fn deleted_msg_ids(&self, thread_id: &str) -> std::collections::HashSet<String> {
        self.with_read(|conn| deleted_msg_ids_from_conn(conn, thread_id))
            .unwrap_or_default()
    }

    /// Kiểm tra nhanh (O(1) trong RAM) xem tin nhắn đã nằm trong tombstone xoá chưa
    /// (khớp theo `msg_id`, `cli_msg_id`, hoặc cặp `ts:{thread_id}:{ts}`).
    pub fn is_message_deleted(
        &self,
        thread_id: &str,
        msg_id: Option<&str>,
        cli_msg_id: Option<&str>,
        ts: i64,
    ) -> bool {
        let Ok(dg) = self.deleted_ids.lock() else {
            return false;
        };
        if dg.is_empty() {
            return false;
        }
        if let Some(m) = valid_msg_id(msg_id) {
            if dg.contains(m) {
                return true;
            }
        }
        if let Some(c) = valid_msg_id(cli_msg_id) {
            if dg.contains(c) {
                return true;
            }
        }
        if ts > 0 && !thread_id.trim().is_empty() {
            let ts_key = format!("ts:{}:{ts}", thread_id.trim());
            if dg.contains(&ts_key) {
                return true;
            }
        }
        false
    }

    /// Kiểm tra O(1) trên RAM xem tin có đang bị chuyển vào thùng rác hoặc ẩn cục bộ không
    /// (tránh `get-last-msgs` chạy SQL lặp hoặc đưa lại lên preview sidebar).
    pub fn is_message_trashed_or_hidden(
        &self,
        thread_id: &str,
        msg_id: Option<&str>,
        cli_msg_id: Option<&str>,
        ts: i64,
    ) -> bool {
        let Ok(tg) = self.trashed_or_hidden_ids.lock() else {
            return false;
        };
        if tg.is_empty() {
            return false;
        }
        if let Some(m) = valid_msg_id(msg_id) {
            if tg.contains(m) {
                return true;
            }
        }
        if let Some(c) = valid_msg_id(cli_msg_id) {
            if tg.contains(c) {
                return true;
            }
        }
        if ts > 0 && !thread_id.trim().is_empty() {
            let ts_key = format!("ts:{}:{ts}", thread_id.trim());
            if tg.contains(&ts_key) {
                return true;
            }
        }
        false
    }

    /// Tra nhanh `conv_type` (`"group"`, `"user"`, `"oa"`, `"cloud"`) từ bảng `conversations` theo khoá chính.
    pub fn conversation_type(&self, id: &str) -> Option<String> {
        let tid = id.trim();
        if tid.is_empty() || tid == "0" {
            return None;
        }
        self.with_read(|conn| {
            conn.prepare_cached("SELECT conv_type FROM conversations WHERE id = ?1 LIMIT 1")
                .and_then(|mut st| st.query_row(rusqlite::params![tid], |r| r.get::<_, String>(0)))
                .ok()
        })
        .ok()
        .flatten()
    }

    /// Xoá các tin theo `msg_id` hoặc `cli_msg_id` trong 1 transaction `Immediate`,
    /// lưu tombstone bền vào `deleted_tombstones` (gồm cả `ts:{tid}:{ts}`) cắt tỉa theo `deleted_at DESC`
    /// để `get-last-msgs` / `sync-v2` không hồi sinh tin đã xoá, và cập nhật lại preview `conversations`.
    pub fn delete_messages_by_ids(&self, ids: &[String]) -> usize {
        self.delete_messages_by_ids_with_threads(ids).0
    }

    /// Giống `delete_messages_by_ids` nhưng trả thêm danh sách `thread_id` thực sự bị ảnh hưởng
    /// để tầng realtime/UI cập nhật tức thì mà không cần đoán lại `thread_id`.
    pub fn delete_messages_by_ids_with_threads(&self, ids: &[String]) -> (usize, Vec<String>) {
        if ids.is_empty() {
            return (0, Vec::new());
        }
        let Ok(mut conn) = self.lock() else {
            return (0, Vec::new());
        };
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        else {
            return (0, Vec::new());
        };
        let mut touched_threads = std::collections::HashSet::new();
        let mut tombstones: Vec<String> = Vec::new();
        let mut removed = 0usize;
        {
            let mut st_meta = tx
                .prepare_cached(
                    "SELECT thread_id, COALESCE(msg_id, ''), COALESCE(cli_msg_id, ''), COALESCE(ts, 0), COALESCE(trashed, 0)
                     FROM messages WHERE id = ?1",
                )
                .ok();
            let mut st_del = tx
                .prepare_cached("DELETE FROM messages WHERE id = ?1")
                .ok();

            for id in ids {
                let id = id.trim();
                if id.is_empty() || id == "0" {
                    continue;
                }
                let matched_rowids = find_message_rowids_by_ids(&tx, id, id);
                let mut any_preserved_trash = false;
                for row_id in matched_rowids {
                    let mut is_trashed = false;
                    if let Some(ref mut sm) = st_meta {
                        if let Ok((tid, mid, cid, ts, trashed_flag)) =
                            sm.query_row(rusqlite::params![row_id], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                    r.get::<_, i64>(3)?,
                                    r.get::<_, i64>(4)?,
                                ))
                            })
                        {
                            is_trashed = trashed_flag != 0;
                            touched_threads.insert(tid.clone());
                            if !is_trashed {
                                if !tid.trim().is_empty() && ts > 0 {
                                    tombstones.push(format!("ts:{}:{ts}", tid.trim()));
                                }
                                if !mid.trim().is_empty() && mid != "0" {
                                    tombstones.push(mid);
                                }
                                if !cid.trim().is_empty() && cid != "0" {
                                    tombstones.push(cid);
                                }
                            }
                        }
                    }
                    if is_trashed {
                        // Bản ghi đang nằm trong Thùng rác cục bộ (`trashed = 1`): giữ nguyên
                        // để không bị echo `chat.delete` từ server Zalo xoá cứng mất bản sao.
                        any_preserved_trash = true;
                        continue;
                    }
                    if let Some(ref mut sd) = st_del {
                        if let Ok(n) = sd.execute(rusqlite::params![row_id]) {
                            removed += n;
                        }
                    }
                }
                if !any_preserved_trash {
                    tombstones.push(id.to_string());
                }
            }
        }
        let pruned = if tombstones.is_empty() {
            false
        } else {
            record_deleted_tombstones_in_conn(&tx, &tombstones)
        };
        for tid in &touched_threads {
            refresh_conversation_last_in_conn(&tx, tid);
        }
        if tx.commit().is_err() {
            return (0, Vec::new());
        }
        if !tombstones.is_empty() {
            if let Ok(mut dg) = self.deleted_ids.lock() {
                if pruned || dg.len() + tombstones.len() > MAX_DELETED_TOMBSTONES {
                    *dg = load_deleted_ids_from_conn(&conn);
                } else {
                    for tk in tombstones {
                        let clean = tk.trim();
                        if !clean.is_empty() && clean != "0" {
                            dg.insert(clean.to_string());
                        }
                    }
                }
            }
        }
        let mut touched_vec: Vec<String> = touched_threads
            .into_iter()
            .filter(|t| !t.trim().is_empty() && t != "0")
            .collect();
        touched_vec.sort();
        (removed, touched_vec)
    }

    /// Đồng bộ lại `conversations.last_*` từ tin mới nhất còn lại trong bảng `messages`.
    pub fn refresh_conversation_last(&self, thread_id: &str) {
        let tid = thread_id.trim();
        if tid.is_empty() || tid == "0" {
            return;
        }
        if let Ok(conn) = self.lock() {
            refresh_conversation_last_in_conn(&conn, tid);
        }
    }

    /// Đánh dấu thu hồi (`chat.undo`) cho các tin gốc theo `msg_id` hoặc `cli_msg_id`,
    /// đồng thời cập nhật lại preview hội thoại nếu tin vừa thu hồi là tin mới nhất.
    pub fn recall_messages_by_ids(&self, ids: &[String]) -> usize {
        if ids.is_empty() {
            return 0;
        }
        let Ok(mut conn) = self.lock() else {
            return 0;
        };
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        else {
            return 0;
        };
        let updated = recall_messages_in_conn(&tx, ids);
        let _ = tx.commit();
        updated
    }

    /// Ghi nhớ tên hiển thị của uid (bỏ qua uid/name rỗng). Ghi đè tên cũ
    /// bằng tên mới để kết quả tìm bạn bè/history cập nhật dần.
    pub fn remember_user(&self, uid: &str, name: &str) {
        let uid = uid.trim();
        let name = name.trim();
        if uid.is_empty() || name.is_empty() {
            return;
        }
        if let Ok(conn) = self.lock() {
            let _ = conn.execute(
                "INSERT INTO user_names (uid, name) VALUES (?1, ?2)
                 ON CONFLICT(uid) DO UPDATE SET name = excluded.name",
                rusqlite::params![uid, name],
            );
        }
    }

    /// Ghi lô hàng trăm `(uid, name)` trong đúng 1 transaction SQLite (dùng cho phase `conversation` sync).
    pub fn remember_users_batch(&self, pairs: &[(String, String)]) {
        if pairs.is_empty() {
            return;
        }
        let Ok(mut conn) = self.lock() else {
            return;
        };
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
            return;
        };
        if let Ok(mut stmt) = tx.prepare_cached(
            "INSERT INTO user_names (uid, name) VALUES (?1, ?2)
             ON CONFLICT(uid) DO UPDATE SET name = excluded.name",
        ) {
            for (uid, name) in pairs {
                let u = uid.trim();
                let n = name.trim();
                if u.is_empty() || n.is_empty() {
                    continue;
                }
                let _ = stmt.execute(rusqlite::params![u, n]);
            }
        }
        let _ = tx.commit();
    }

    /// Toàn bộ uid → tên đã biết (dùng cho `history.reaction_users`).
    pub fn user_names(&self) -> std::collections::HashMap<String, String> {
        self.with_read(user_names_from_conn).unwrap_or_default()
    }

    pub fn history(
        &self,
        thread_id: &str,
        before_ts: Option<i64>,
        after_ts: Option<i64>,
        limit: u32,
    ) -> Result<Vec<Value>, String> {
        let before = before_ts.unwrap_or(i64::MAX);
        let ram_deleted = self
            .deleted_ids
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();

        struct RawHistoryRow {
            row_id: i64,
            direction: String,
            text: String,
            raw_sender: String,
            ts: i64,
            msg_type: String,
            content: String,
            msg_id: String,
            cli_msg_id: String,
            starred: bool,
            reactions_raw: Option<String>,
            hidden: bool,
            db_sender_uid: String,
        }

        let (out, repaired_reactions) = self.with_read(
            |conn| -> Result<(Vec<Value>, Vec<(i64, String)>), String> {
                let mut deleted = deleted_msg_ids_from_conn(conn, thread_id);
                for k in &ram_deleted {
                    deleted.insert(k.clone());
                }
                let mut name_cache: std::collections::HashMap<String, String> =
                    std::collections::HashMap::new();
                let (max_seen_id, max_deliver_id): (i64, i64) = conn
                    .query_row(
                        "SELECT COALESCE(MAX(seen_msg_id), 0), COALESCE(MAX(deliver_msg_id), 0)
                         FROM conv_msg_status WHERE thread_id = ?1",
                        rusqlite::params![thread_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap_or((0, 0));
                let (sql, order_desc) = match after_ts {
                    Some(_) => (
                        "SELECT id, direction, text, sender, ts, msg_type, content, msg_id, cli_msg_id, starred, reactions, COALESCE(hidden,0), COALESCE(sender_uid,'') FROM messages
                         WHERE thread_id = ?1 AND ts > ?2 AND COALESCE(trashed,0) = 0 ORDER BY ts ASC, id ASC LIMIT ?3",
                        false,
                    ),
                    None => (
                        "SELECT id, direction, text, sender, ts, msg_type, content, msg_id, cli_msg_id, starred, reactions, COALESCE(hidden,0), COALESCE(sender_uid,'') FROM messages
                         WHERE thread_id = ?1 AND ts < ?2 AND COALESCE(trashed,0) = 0 ORDER BY ts DESC, id DESC LIMIT ?3",
                        true,
                    ),
                };
                // DB cũ hiếm khi thiếu cột `sender_uid`/`hidden`/`reactions`: fallback tuần tự an toàn.
                let mut has_sender_uid = true;
                let mut has_hidden = true;
                let mut has_reactions = true;
                let mut stmt = match conn.prepare_cached(sql) {
                    Ok(st) => st,
                    Err(_) => {
                        has_sender_uid = false;
                        let sql1 = sql.replace(", COALESCE(sender_uid,'')", "");
                        match conn.prepare_cached(&sql1) {
                            Ok(st) => st,
                            Err(_) => {
                                has_hidden = false;
                                let sql2 = sql1
                                    .replace(", COALESCE(hidden,0)", "")
                                    .replace(" AND COALESCE(trashed,0) = 0", "");
                                match conn.prepare_cached(&sql2) {
                                    Ok(st) => st,
                                    Err(_) => {
                                        has_reactions = false;
                                        let fallback =
                                            sql2.replace(", starred, reactions", ", starred");
                                        conn.prepare_cached(&fallback)
                                            .map_err(|e| e.to_string())?
                                    }
                                }
                            }
                        }
                    }
                };
                let map_raw_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<RawHistoryRow> {
                    Ok(RawHistoryRow {
                        row_id: r.get::<_, i64>(0)?,
                        direction: r.get::<_, String>(1)?,
                        text: r.get::<_, String>(2)?,
                        raw_sender: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        ts: r.get::<_, i64>(4)?,
                        msg_type: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                        content: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                        msg_id: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                        cli_msg_id: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                        starred: r.get::<_, Option<i64>>(9)?.unwrap_or(0) == 1,
                        reactions_raw: if has_reactions {
                            r.get::<_, Option<String>>(10)?
                        } else {
                            None
                        },
                        hidden: if has_reactions && has_hidden {
                            r.get::<_, Option<i64>>(11)?.unwrap_or(0) == 1
                        } else {
                            false
                        },
                        db_sender_uid: if has_reactions && has_hidden && has_sender_uid {
                            r.get::<_, Option<String>>(12)?.unwrap_or_default()
                        } else {
                            String::new()
                        },
                    })
                };

                let mut raw_rows: Vec<RawHistoryRow> = stmt
                    .query_map(
                        rusqlite::params![thread_id, after_ts.unwrap_or(before), limit as i64],
                        map_raw_row,
                    )
                    .map_err(|e| e.to_string())?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
                drop(stmt);

                // [MED-04]: Khi phân trang ngược (`before_ts` / `after_ts.is_none()`) chạm đúng trần `limit`,
                // nạp nốt tối đa 20 dòng anh em có cùng `ts = min_ts AND id < min_id` để các ảnh trong cùng
                // 1 album gửi cùng millisecond không bao giờ bị chẻ đôi hay rơi mất qua biên `ts < oldest.ts`!
                if order_desc
                    && has_reactions
                    && has_hidden
                    && has_sender_uid
                    && limit > 0
                    && raw_rows.len() == limit as usize
                {
                    if let Some(oldest) = raw_rows.last() {
                        let min_ts = oldest.ts;
                        let min_id = oldest.row_id;
                        if let Ok(mut sib_stmt) = conn.prepare_cached(
                            "SELECT id, direction, text, sender, ts, msg_type, content, msg_id, cli_msg_id, starred, reactions, COALESCE(hidden,0), COALESCE(sender_uid,'')
                             FROM messages
                             WHERE thread_id = ?1 AND ts = ?2 AND id < ?3 AND COALESCE(trashed,0) = 0
                             ORDER BY id DESC LIMIT 20",
                        ) {
                            if let Ok(sibs) = sib_stmt.query_map(
                                rusqlite::params![thread_id, min_ts, min_id],
                                map_raw_row,
                            ) {
                                raw_rows.extend(sibs.flatten());
                            }
                        }
                    }
                }

                let mut out = Vec::with_capacity(raw_rows.len());
                let mut repairs: Vec<(i64, String)> = Vec::new();
                for raw in raw_rows {
                    if raw.msg_type == "chat.delete" {
                        continue;
                    }
                    if is_deleted(&deleted, &raw.msg_id, &raw.cli_msg_id) {
                        continue;
                    }
                    let ts_key = format!("ts:{}:{ts}", thread_id.trim(), ts = raw.ts);
                    if raw.ts > 0 && ram_deleted.contains(&ts_key) {
                        continue;
                    }
                    let sender_uid = if !raw.db_sender_uid.trim().is_empty() {
                        raw.db_sender_uid.trim().to_string()
                    } else if (!raw.raw_sender.is_empty()
                        && raw.raw_sender.chars().all(|c| c.is_ascii_digit()))
                        || crate::chat::looks_like_global_id(&raw.raw_sender)
                    {
                        raw.raw_sender.clone()
                    } else {
                        String::new()
                    };
                    let mut final_text = raw.text;
                    if should_decode_text(&raw.msg_type, &raw.content, &final_text) {
                        if let Some(decoded) =
                            decode_action_text(&raw.msg_type, &raw.content, &final_text)
                        {
                            if !decoded.trim().is_empty() {
                                final_text = decoded;
                            }
                        }
                    }
                    let mut reactions_val = raw
                        .reactions_raw
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .unwrap_or_else(|| serde_json::json!({}));

                    // [CRIT-04]: KHÔNG GỌI `UPDATE` trên `read_conn` (`query_only = ON`)!
                    // Gom `(row_id, json_str)` để ghi hàng loạt trên `self.lock()` ngay sau khi nhả `read_conn`.
                    let cur_rx_total: usize = reactions_val
                        .as_object()
                        .map(|m| {
                            m.values()
                                .filter_map(|v| v.as_array())
                                .map(|a| a.len())
                                .sum()
                        })
                        .unwrap_or(0);
                    if raw.msg_type != "chat.undo"
                        && raw.msg_type != "recall"
                        && (!raw.msg_id.is_empty() || !raw.cli_msg_id.is_empty())
                    {
                        if let Some(rebuilt) =
                            Self::recompute_reactions_from_ledger(conn, &raw.msg_id, &raw.cli_msg_id)
                        {
                            let ledger_total: usize = rebuilt.values().map(|v| v.len()).sum();
                            if ledger_total > 0 && (cur_rx_total == 0 || ledger_total > cur_rx_total)
                            {
                                let json_str = serde_json::to_string(&rebuilt)
                                    .unwrap_or_else(|_| "{}".into());
                                if let Ok(v) = serde_json::from_str::<Value>(&json_str) {
                                    reactions_val = v;
                                }
                                repairs.push((raw.row_id, json_str));
                            }
                        }
                    }

                    let mut reaction_users = serde_json::Map::new();
                    if let Some(map) = reactions_val.as_object() {
                        for uids in map.values() {
                            let Some(arr) = uids.as_array() else { continue };
                            for uid in arr {
                                let Some(uid) = uid.as_str() else { continue };
                                if uid.is_empty() || reaction_users.contains_key(uid) {
                                    continue;
                                }
                                let uname = name_cache
                                    .entry(uid.to_string())
                                    .or_insert_with(|| {
                                        conn.prepare_cached(
                                            "SELECT name FROM user_names WHERE uid = ?1 LIMIT 1",
                                        )
                                        .ok()
                                        .and_then(|mut s| {
                                            s.query_row(rusqlite::params![uid], |r| {
                                                r.get::<_, String>(0)
                                            })
                                            .ok()
                                        })
                                        .unwrap_or_default()
                                    })
                                    .clone();
                                reaction_users.insert(uid.to_string(), Value::String(uname));
                            }
                        }
                    }
                    let mut row = serde_json::json!({
                        "from": raw.direction,
                        "text": final_text,
                        "sender": raw.raw_sender,
                        "senderUid": sender_uid,
                        "ts": raw.ts,
                        "msg_type": raw.msg_type,
                        "content": raw.content,
                        "msgId": raw.msg_id,
                        "cliMsgId": raw.cli_msg_id,
                        "starred": raw.starred,
                        "reactions": reactions_val,
                        "hidden": raw.hidden,
                        "reaction_users": Value::Object(reaction_users),
                    });
                    if row.get("from").and_then(Value::as_str) == Some("me") {
                        if let Ok(mid_num) = raw.msg_id.parse::<i64>() {
                            if mid_num > 0 {
                                let is_seen = max_seen_id > 0 && mid_num <= max_seen_id;
                                let is_deliv =
                                    is_seen || (max_deliver_id > 0 && mid_num <= max_deliver_id);
                                row["seen"] = Value::Bool(is_seen);
                                row["delivered"] = Value::Bool(is_deliv);
                            }
                        }
                    }
                    out.push(row);
                }
                if order_desc {
                    out.reverse();
                }
                Ok((out, repairs))
            },
        )??;

        if !repaired_reactions.is_empty() {
            // Dùng `try_lock()` không chờ: đường đọc `history()` tuyệt đối không bị treo theo khoá ghi
            // khi sync/FTS5 đang bận (dữ liệu trả ra trong `out` đã có sẵn `reactions_val` chính xác).
            if let Ok(mut wconn) = self.conn.try_lock() {
                if let Ok(tx) =
                    wconn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                {
                    if let Ok(mut upd) =
                        tx.prepare_cached("UPDATE messages SET reactions = ?1 WHERE id = ?2")
                    {
                        for (row_id, json_str) in repaired_reactions {
                            let _ = upd.execute(rusqlite::params![json_str, row_id]);
                        }
                    }
                    let _ = tx.commit();
                }
            }
        }

        Ok(out)
    }

    /// Đọc trực tiếp cửa sổ ngữ cảnh quanh mốc `target_ts` (`before` tin cũ hơn/bằng + `after` tin mới hơn)
    /// dùng thẳng index `(thread_id, ts)` trên `read_conn` (< 2ms kể cả khi tin cách hiện tại hàng năm).
    /// Trả về `(messages_asc, has_older, has_newer)`.
    pub fn history_around(
        &self,
        thread_id: &str,
        target_ts: i64,
        before: usize,
        after: usize,
    ) -> Result<(Vec<Value>, bool, bool), String> {
        let before_n = before.clamp(1, 200);
        let after_n = after.clamp(0, 200);
        let mut older = self.history(
            thread_id,
            Some(target_ts.saturating_add(1)),
            None,
            (before_n + 1) as u32,
        )?;
        let has_older = older.len() > before_n;
        if has_older {
            let excess = older.len() - before_n;
            older.drain(..excess);
        }
        let mut newer = if after_n > 0 {
            self.history(thread_id, None, Some(target_ts), (after_n + 1) as u32)?
        } else {
            Vec::new()
        };
        let has_newer = newer.len() > after_n;
        if has_newer {
            newer.truncate(after_n);
        }
        older.extend(newer);
        Ok((older, has_older, has_newer))
    }

    /// Tìm kiếm tin nhắn cục bộ trong SQLite (trong 1 hội thoại hoặc trên
    /// toàn bộ DB): dùng **FTS5 v2** (`messages_fts(text, thread_id)`, `< 5ms` kể cả với
    /// từ khoá 1 ký tự trên 800K+ tin) với `WITH fts_ids AS MATERIALIZED (... ORDER BY rowid DESC LIMIT N)`
    /// trên kết nối `search_conn` tách biệt hoàn toàn khỏi `read_conn`.
    pub fn search_messages(
        &self,
        thread_id: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Value>, String> {
        let q_raw = query.trim();
        let q = q_raw.to_lowercase();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let cap = limit.min(200);
        let tid = thread_id.map(str::trim).filter(|s| !s.is_empty());
        let my_gen = self
            .search_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            .wrapping_add(1);
        let use_fts = self.fts_ready.load(std::sync::atomic::Ordering::Relaxed);
        let fts_terms = if use_fts {
            build_fts5_query(q_raw)
        } else {
            None
        };
        let fts_expr = fts_terms.map(|terms| {
            if let Some(t) = tid {
                let esc = t.replace('"', "\"\"");
                format!("thread_id:\"{esc}\" AND text:({terms})")
            } else {
                format!("text:({terms})")
            }
        });

        self.with_search(|conn| -> Result<Vec<Value>, String> {
            // Nếu người dùng đã gõ ký tự mới hơn trong lúc chờ lock -> huỷ ngay truy vấn cũ!
            if self.search_gen.load(std::sync::atomic::Ordering::Acquire) != my_gen {
                return Ok(Vec::new());
            }
            let names = user_names_from_conn(conn);
            let mut deleted_cache: std::collections::HashMap<
                String,
                std::collections::HashSet<String>,
            > = std::collections::HashMap::new();
            let mut out = Vec::new();
            let mut seen_keys = std::collections::HashSet::<(String, i64, String)>::new();

            let mut push_row = |out: &mut Vec<Value>,
                                rtid: String,
                                direction: String,
                                sender: String,
                                text: String,
                                ts: i64,
                                msg_type: String,
                                msg_id: String,
                                cli_msg_id: String| {
                let key = (rtid.clone(), ts, msg_id.clone());
                if !seen_keys.insert(key) {
                    return;
                }
                let deleted = deleted_cache
                    .entry(rtid.clone())
                    .or_insert_with(|| deleted_msg_ids_from_conn(conn, &rtid));
                if is_deleted(deleted, &msg_id, &cli_msg_id) {
                    return;
                }
                let resolved_sender = if sender.is_empty() {
                    String::new()
                } else {
                    names.get(&sender).cloned().unwrap_or(sender)
                };
                out.push(serde_json::json!({
                    "thread_id": rtid,
                    "from": direction,
                    "sender": resolved_sender,
                    "text": text,
                    "ts": ts,
                    "msg_type": msg_type,
                    "msgId": msg_id,
                    "cliMsgId": cli_msg_id,
                }));
            };

            let read_tuple = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(
                String,
                String,
                String,
                String,
                i64,
                String,
                String,
                String,
            )> {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                    r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                ))
            };

            let has_punct = q
                .chars()
                .any(|c| !c.is_alphanumeric() && !c.is_whitespace() && !is_combining_diacritic(c));
            let q_folded = fold_vi_diacritics(&q);
            let query_has_diacritics = q
                .chars()
                .filter(|c| !is_combining_diacritic(*c))
                .collect::<String>()
                != q_folded
                || q.chars().any(is_combining_diacritic);
            let matches_query = |text: &str| -> bool {
                if query_has_diacritics {
                    text.to_lowercase().contains(&q)
                        || (q.chars().any(is_combining_diacritic)
                            && fold_vi_diacritics(text).contains(&q_folded))
                } else {
                    fold_vi_diacritics(text).contains(&q_folded)
                }
            };

            // 1) Đường nhanh FTS5 v2: `MATERIALIZED` chặn cứng FTS5 tối đa `fts_limit` rowid mới nhất
            //    (`ORDER BY rowid DESC LIMIT ?2`) -> luôn < 5ms kể cả với từ khoá 1 ký tự như "a".
            if let Some(ref expr) = fts_expr {
                let fts_limit = ((cap * 5).max(250)).min(500) as i64;
                let fts_sql = if tid.is_some() {
                    "WITH fts_ids AS MATERIALIZED (
                         SELECT rowid AS mid FROM messages_fts
                         WHERE messages_fts MATCH ?1
                         ORDER BY rowid DESC
                         LIMIT ?2
                     )
                     SELECT m.thread_id, m.direction, m.sender, m.text, m.ts, m.msg_type, m.msg_id, m.cli_msg_id
                     FROM fts_ids f
                     JOIN messages m ON m.id = f.mid
                     WHERE m.thread_id = ?3
                       AND COALESCE(m.msg_type, '') != 'chat.delete'
                       AND COALESCE(m.hidden, 0) = 0
                       AND COALESCE(m.trashed, 0) = 0"
                } else {
                    "WITH fts_ids AS MATERIALIZED (
                         SELECT rowid AS mid FROM messages_fts
                         WHERE messages_fts MATCH ?1
                         ORDER BY rowid DESC
                         LIMIT ?2
                     )
                     SELECT m.thread_id, m.direction, m.sender, m.text, m.ts, m.msg_type, m.msg_id, m.cli_msg_id
                     FROM fts_ids f
                     JOIN messages m ON m.id = f.mid
                     LEFT JOIN conversations c ON c.id = m.thread_id
                     WHERE COALESCE(m.msg_type, '') != 'chat.delete'
                       AND COALESCE(m.hidden, 0) = 0
                       AND COALESCE(m.trashed, 0) = 0
                       AND COALESCE(c.hidden, 0) = 0"
                };
                let mut fts_executed = false;
                if let Ok(mut stmt) = conn.prepare_cached(fts_sql) {
                    let rows_res = if let Some(t) = tid {
                        stmt.query_map(rusqlite::params![expr, fts_limit, t], read_tuple)
                    } else {
                        stmt.query_map(rusqlite::params![expr, fts_limit], read_tuple)
                    };
                    if let Ok(rows) = rows_res {
                        fts_executed = true;
                        for row in rows.flatten() {
                            if !matches_query(&row.3) {
                                continue;
                            }
                            push_row(&mut out, row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7);
                        }
                    }
                }
                if fts_executed {
                    out.sort_by(|a, b| {
                        let ta = a.get("ts").and_then(|v| v.as_i64()).unwrap_or(0);
                        let tb = b.get("ts").and_then(|v| v.as_i64()).unwrap_or(0);
                        tb.cmp(&ta)
                    });
                    out.truncate(cap);
                    // Khi FTS5 v2 đã thực thi thành công cho từ khoá chữ/số bình thường,
                    // trả kết quả ngay (< 5ms), tuyệt đối không rơi xuống quét bảng full scan.
                    if !out.is_empty() || !has_punct {
                        return Ok(out);
                    }
                }
            }

            // 2) Fallback có trần cứng (chỉ dùng trong vài giây đang backfill lần đầu, hoặc truy vấn ký tự đặc biệt):
            let (sql, scan_limit): (&str, i64) = if tid.is_some() {
                (
                    "SELECT thread_id, direction, sender, text, ts, msg_type, msg_id, cli_msg_id
                     FROM messages
                     WHERE thread_id = ?1
                       AND COALESCE(msg_type, '') != 'chat.delete'
                       AND COALESCE(hidden, 0) = 0
                       AND COALESCE(trashed, 0) = 0
                       AND length(COALESCE(text, '')) > 0
                     ORDER BY ts DESC LIMIT ?2",
                    3_000,
                )
            } else {
                (
                    "SELECT m.thread_id, m.direction, m.sender, m.text, m.ts, m.msg_type, m.msg_id, m.cli_msg_id
                     FROM messages m
                     LEFT JOIN conversations c ON c.id = m.thread_id
                     WHERE COALESCE(m.msg_type, '') != 'chat.delete'
                       AND COALESCE(m.hidden, 0) = 0
                       AND COALESCE(m.trashed, 0) = 0
                       AND COALESCE(c.hidden, 0) = 0
                       AND length(COALESCE(m.text, '')) > 0
                     ORDER BY m.ts DESC LIMIT ?1",
                    3_000,
                )
            };
            let mut stmt = conn.prepare_cached(sql).map_err(|e| e.to_string())?;
            let mut rows = if let Some(t) = tid {
                stmt.query(rusqlite::params![t, scan_limit])
                    .map_err(|e| e.to_string())?
            } else {
                stmt.query(rusqlite::params![scan_limit])
                    .map_err(|e| e.to_string())?
            };
            while let Some(r) = rows.next().map_err(|e| e.to_string())? {
                if self.search_gen.load(std::sync::atomic::Ordering::Acquire) != my_gen {
                    return Ok(Vec::new());
                }
                let text = r.get::<_, Option<String>>(3).unwrap_or(None).unwrap_or_default();
                if !matches_query(&text) {
                    continue;
                }
                if let Ok(tup) = read_tuple(r) {
                    push_row(&mut out, tup.0, tup.1, tup.2, tup.3, tup.4, tup.5, tup.6, tup.7);
                    if out.len() >= cap {
                        break;
                    }
                }
            }
            Ok(out)
        })?
    }

    /// Lọc nhanh tin nhắn trên toàn bộ hội thoại theo tiêu chí:
    /// - `"mentions"`: dùng partial index `idx_messages_at_mention_ts` (`instr(text, '@') > 0`).
    /// - `"reactions"`: dùng partial index `idx_messages_reactions_ts` (`reactions IS NOT NULL AND length(reactions) > 2`).
    pub fn filter_messages_global(
        &self,
        mode: &str,
        own_uid: &str,
        own_name: &str,
        limit: usize,
    ) -> Result<Vec<Value>, String> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.with_read(|conn| -> Result<Vec<Value>, String> {
        let names = user_names_from_conn(conn);
        let mut deleted_cache: std::collections::HashMap<String, std::collections::HashSet<String>> =
            std::collections::HashMap::new();
        let cap = limit.min(120);
        let mut out = Vec::new();
        let uid = own_uid.trim();
        let uname_low = own_name.trim().to_lowercase();

        let sql = match mode {
            "reactions" => {
                "SELECT m.thread_id, m.direction, m.sender, m.text, m.ts, m.msg_type, m.msg_id, m.cli_msg_id, COALESCE(m.content, ''), COALESCE(m.reactions, '')
                 FROM messages m
                 LEFT JOIN conversations c ON c.id = m.thread_id
                 WHERE m.reactions IS NOT NULL
                   AND length(m.reactions) > 2
                   AND COALESCE(m.msg_type, '') != 'chat.delete'
                   AND COALESCE(m.trashed, 0) = 0
                   AND COALESCE(m.hidden, 0) = 0
                   AND COALESCE(c.hidden, 0) = 0
                 ORDER BY m.ts DESC LIMIT 500"
            }
            "mentions" => {
                "SELECT m.thread_id, m.direction, m.sender, m.text, m.ts, m.msg_type, m.msg_id, m.cli_msg_id, COALESCE(m.content, ''), COALESCE(m.reactions, '')
                 FROM messages m
                 LEFT JOIN conversations c ON c.id = m.thread_id
                 WHERE instr(m.text, '@') > 0
                   AND COALESCE(m.msg_type, '') != 'chat.delete'
                   AND COALESCE(m.trashed, 0) = 0
                   AND COALESCE(m.hidden, 0) = 0
                   AND COALESCE(c.hidden, 0) = 0
                 ORDER BY m.ts DESC LIMIT 800"
            }
            _ => return Ok(Vec::new()),
        };

        let mut stmt = conn.prepare_cached(sql).map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;

        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            let rtid = r.get::<_, String>(0).unwrap_or_default();
            let direction = r.get::<_, Option<String>>(1).unwrap_or(None).unwrap_or_default();
            let sender = r.get::<_, Option<String>>(2).unwrap_or(None).unwrap_or_default();
            let text = r.get::<_, Option<String>>(3).unwrap_or(None).unwrap_or_default();
            let ts = r.get::<_, Option<i64>>(4).unwrap_or(None).unwrap_or(0);
            let msg_type = r.get::<_, Option<String>>(5).unwrap_or(None).unwrap_or_default();
            let msg_id = r.get::<_, Option<String>>(6).unwrap_or(None).unwrap_or_default();
            let cli_msg_id = r.get::<_, Option<String>>(7).unwrap_or(None).unwrap_or_default();
            let content = r.get::<_, Option<String>>(8).unwrap_or(None).unwrap_or_default();
            let reactions = r.get::<_, Option<String>>(9).unwrap_or(None).unwrap_or_default();
            let matched = match mode {
                "reactions" => serde_json::from_str::<Value>(&reactions)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .is_some_and(|m| m.values().any(|arr| arr.as_array().is_some_and(|a| !a.is_empty()))),
                "mentions" => {
                    let tl = text.to_lowercase();
                    let tf = fold_vi_diacritics(&tl);
                    let by_text = tl.contains("@all")
                        || tf.contains("@tat ca")
                        || (!uname_low.is_empty() && tl.contains(&format!("@{uname_low}")));
                    let by_content = content_mentions_uid(&content, uid);
                    by_text || by_content
                }
                _ => false,
            };
            if !matched {
                continue;
            }
            let deleted = deleted_cache
                .entry(rtid.clone())
                .or_insert_with(|| deleted_msg_ids_from_conn(conn, &rtid));
            if is_deleted(deleted, &msg_id, &cli_msg_id) {
                continue;
            }
            let resolved_sender = if sender.is_empty() {
                String::new()
            } else {
                names.get(&sender).cloned().unwrap_or(sender)
            };
            let react_val = serde_json::from_str::<Value>(&reactions).unwrap_or_else(|_| Value::Null);
            out.push(serde_json::json!({
                "thread_id": rtid,
                "from": direction,
                "sender": resolved_sender,
                "text": text,
                "ts": ts,
                "msg_type": msg_type,
                "msgId": msg_id,
                "cliMsgId": cli_msg_id,
                "reactions": react_val,
            }));
            if out.len() >= cap {
                break;
            }
        }
        Ok(out)
        })?
    }

    /// Kiểm tra tin nhắn mục tiêu (`msg_id`/`cli_msg_id`) có phải do chính mình gửi (`direction = 'me'`) không.
    /// Tách riêng truy vấn đơn cột `msg_id = ?1` và `cli_msg_id = ?1` trên `read_conn` (`O(log N)`, 0% `SCAN messages`).
    pub fn is_self_message(&self, msg_id: &str, cli_msg_id: &str) -> bool {
        let mid = msg_id.trim();
        let cid = cli_msg_id.trim();
        if (mid.is_empty() || mid == "0") && (cid.is_empty() || cid == "0") {
            return false;
        }
        self.with_read(|conn| {
            let mut keys: Vec<&str> = Vec::with_capacity(2);
            if !mid.is_empty() && mid != "0" {
                keys.push(mid);
            }
            if !cid.is_empty() && cid != "0" && !keys.contains(&cid) {
                keys.push(cid);
            }
            for sql in [
                "SELECT direction FROM messages WHERE msg_id = ?1 LIMIT 1",
                "SELECT direction FROM messages WHERE cli_msg_id = ?1 LIMIT 1",
            ] {
                if let Ok(mut st) = conn.prepare_cached(sql) {
                    for &k in &keys {
                        if let Ok(dir) = st.query_row(rusqlite::params![k], |r| r.get::<_, String>(0))
                        {
                            return dir == "me";
                        }
                    }
                }
            }
            false
        })
        .unwrap_or(false)
    }

    pub fn apply_reaction(&self, msg_id: &str, icon: &str, uid: &str, remove: bool) -> bool {
        self.apply_reaction_ids(msg_id, msg_id, icon, uid, remove)
    }

    /// Cập nhật reaction theo cặp `(msg_id, cli_msg_id)` không đếm kép khi 1 tin khớp cả 2 ID.
    pub fn apply_reaction_ids(
        &self,
        msg_id: &str,
        cli_msg_id: &str,
        icon: &str,
        uid: &str,
        remove: bool,
    ) -> bool {
        self.apply_reaction_ids_action(msg_id, cli_msg_id, "", icon, uid, remove)
    }

    /// Đọc toàn bộ sự kiện `reaction_actions` khớp `mid` hoặc `cid` bằng 2 truy vấn chỉ mục đơn cột
    /// (`idx_ra_msg` & `idx_ra_cli` — `O(log N)`, 0% `SCAN reaction_actions`).
    fn fetch_reaction_actions_for_ids(
        conn: &rusqlite::Connection,
        mid: &str,
        cid: &str,
    ) -> Vec<(i64, String, String, String, i64, i64)> {
        let mut keys: Vec<&str> = Vec::with_capacity(2);
        let m = mid.trim();
        if !m.is_empty() && m != "0" {
            keys.push(m);
        }
        let c = cid.trim();
        if !c.is_empty() && c != "0" && !keys.contains(&c) {
            keys.push(c);
        }
        if keys.is_empty() {
            return Vec::new();
        }
        let mut seen_rowids = std::collections::HashSet::new();
        let mut out = Vec::new();
        for sql in [
            "SELECT rowid, action_id, icon, uid, removed, ts FROM reaction_actions WHERE msg_id = ?1",
            "SELECT rowid, action_id, icon, uid, removed, ts FROM reaction_actions WHERE cli_msg_id = ?1",
        ] {
            if let Ok(mut st) = conn.prepare_cached(sql) {
                for &k in &keys {
                    if let Ok(rows) = st.query_map(rusqlite::params![k], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, i64>(5)?,
                        ))
                    }) {
                        for item in rows.flatten() {
                            if seen_rowids.insert(item.0) {
                                out.push(item);
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// Dựng lại map `{icon: [uid, ...]}` chuẩn xác từ sổ cái `reaction_actions` theo thứ tự
    /// `action_id` tăng dần — loại bỏ hoàn toàn đếm kép & giữ được reaction đến trước tin nhắn.
    fn recompute_reactions_from_ledger(
        conn: &rusqlite::Connection,
        mid: &str,
        cid: &str,
    ) -> Option<std::collections::BTreeMap<String, Vec<String>>> {
        let mut entries = Self::fetch_reaction_actions_for_ids(conn, mid, cid);
        if entries.is_empty() {
            return None;
        }
        let cast_sqlite_int = |s: &str| -> i64 {
            let t = s.trim_start();
            let end = t
                .char_indices()
                .take_while(|&(i, ch)| {
                    ch.is_ascii_digit() || (i == 0 && (ch == '-' || ch == '+'))
                })
                .map(|(i, ch)| i + ch.len_utf8())
                .last()
                .unwrap_or(0);
            t[..end].parse::<i64>().unwrap_or(0)
        };
        entries.sort_by(|a, b| {
            cast_sqlite_int(&a.1)
                .cmp(&cast_sqlite_int(&b.1))
                .then_with(|| a.1.cmp(&b.1))
        });
        let mut map: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for (_, _, ricon, ruid, rrem, _) in entries {
            let norm = ricon.trim();
            if rrem != 0 || norm.is_empty() {
                for uids in map.values_mut() {
                    uids.retain(|u| u != &ruid);
                }
                map.retain(|_, uids| !uids.is_empty());
            } else {
                map.entry(norm.to_string()).or_default().push(ruid);
            }
        }
        Some(map)
    }

    /// Ghép lại toàn bộ cảm xúc từ sổ cái `reaction_actions` sang bảng `messages` sau khi đồng bộ
    /// lịch sử hoàn tất (xử lý trường hợp queue `610/611` về trước khi `transfer-sync-v2` ghi xong
    /// tin nhắn, nên `messages.reactions` đang trống hoặc thiếu lượt đếm).
    pub fn backfill_reactions_from_ledger(&self) -> usize {
        let targets: Vec<(String, String)> = self
            .with_read(|conn| {
                let mut out = Vec::new();
                if let Ok(mut st) = conn.prepare_cached(
                    "SELECT DISTINCT COALESCE(msg_id,''), COALESCE(cli_msg_id,'')
                     FROM reaction_actions",
                ) {
                    if let Ok(rows) = st.query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    }) {
                        for pair in rows.flatten() {
                            if !pair.0.is_empty() || !pair.1.is_empty() {
                                out.push(pair);
                            }
                        }
                    }
                }
                out
            })
            .unwrap_or_default();
        if targets.is_empty() {
            return 0;
        }
        let mut updated: usize = 0;
        for chunk in targets.chunks(250) {
            let Ok(mut conn) = self.lock() else {
                break;
            };
            let Ok(tx) =
                conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            else {
                break;
            };
            for (mid, cid) in chunk {
                let Some(map) = Self::recompute_reactions_from_ledger(&tx, mid, cid) else {
                    continue;
                };
                if map.is_empty() {
                    continue;
                }
                let row_ids = find_message_rowids_by_ids(&tx, mid, cid);
                if row_ids.is_empty() {
                    continue;
                }
                let ledger_total: usize = map.values().map(|v| v.len()).sum();
                let json = serde_json::to_string(&map).unwrap_or_else(|_| "{}".into());
                for row_id in row_ids {
                    let existing: Option<(String, Option<String>)> = tx
                        .prepare_cached(
                            "SELECT COALESCE(msg_type,''), reactions FROM messages WHERE id = ?1",
                        )
                        .ok()
                        .and_then(|mut s| {
                            s.query_row(rusqlite::params![row_id], |r| {
                                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                            })
                            .ok()
                        });
                    let Some((mtype, cur_raw)) = existing else {
                        continue;
                    };
                    if mtype == "chat.undo" || mtype == "recall" {
                        continue;
                    }
                    let cur_total: usize = cur_raw
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .and_then(|v| v.as_object().cloned())
                        .map(|m| {
                            m.values()
                                .filter_map(|v| v.as_array())
                                .map(|a| a.len())
                                .sum()
                        })
                        .unwrap_or(0);
                    if cur_total == 0 || ledger_total > cur_total {
                        if let Ok(mut upd) =
                            tx.prepare_cached("UPDATE messages SET reactions = ?1 WHERE id = ?2")
                        {
                            if upd.execute(rusqlite::params![json, row_id]).is_ok() {
                                updated += 1;
                            }
                        }
                    }
                }
            }
            let _ = tx.commit();
        }
        updated
    }

    /// Cập nhật reaction có chống trùng `action_id` bền vững trên SQLite:
    /// - Khi có `action_id`: ghi vào sổ cái `reaction_actions` (kể cả khi tin nhắn chưa sync về DB)
    ///   và dựng lại `messages.reactions` trực tiếp từ sổ cái → không bao giờ đếm kép hay mất cảm xúc.
    /// - Khi không có `action_id` (lạc quan cục bộ / test): cộng dồn hoặc gỡ trực tiếp trên `messages`.
    pub fn apply_reaction_ids_action(
        &self,
        msg_id: &str,
        cli_msg_id: &str,
        action_id: &str,
        icon: &str,
        uid: &str,
        remove: bool,
    ) -> bool {
        let mid = msg_id.trim();
        let cid = cli_msg_id.trim();
        let aid = action_id.trim();
        if ((mid.is_empty() || mid == "0") && (cid.is_empty() || cid == "0")) || uid.is_empty() {
            return false;
        }
        let Ok(conn) = self.lock() else { return false };
        let norm_icon = icon.trim();
        let is_rem = remove || norm_icon.is_empty();
        if !aid.is_empty() {
            let norm_store_icon = if is_rem { "" } else { norm_icon };
            let rem_flag = if is_rem { 1i64 } else { 0i64 };
            let now_sec = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);

            let exists: bool = conn
                .prepare_cached("SELECT 1 FROM reaction_actions WHERE action_id = ?1 LIMIT 1")
                .and_then(|mut st| st.query_row(rusqlite::params![aid], |_| Ok(true)))
                .unwrap_or(false);
            if exists {
                return false;
            }

            let existing_entries = Self::fetch_reaction_actions_for_ids(&conn, mid, cid);
            let is_provisional_action_id = aid.starts_with("18");
            if is_provisional_action_id {
                let recently_canonical = existing_entries.iter().any(
                    |(_, act_id, ricon, ruid, rrem, rts)| {
                        ruid == uid
                            && ricon == norm_store_icon
                            && *rrem == rem_flag
                            && !act_id.starts_with("18")
                            && (*rts - now_sec).abs() <= 120
                    },
                );
                if recently_canonical {
                    return false;
                }
            } else {
                let provisional_rowid = existing_entries
                    .iter()
                    .filter(|(_, act_id, ricon, ruid, rrem, _)| {
                        ruid == uid
                            && ricon == norm_store_icon
                            && *rrem == rem_flag
                            && act_id.starts_with("18")
                    })
                    .min_by_key(|(rowid, _, _, _, _, rts)| (*rts, *rowid))
                    .map(|(rowid, ..)| *rowid);
                let replaced = if let Some(prow) = provisional_rowid {
                    conn.prepare_cached("DELETE FROM reaction_actions WHERE rowid = ?1")
                        .and_then(|mut st| st.execute(rusqlite::params![prow]))
                        .unwrap_or(0)
                } else {
                    0
                };
                if let Ok(mut st) = conn.prepare_cached(
                    "INSERT OR IGNORE INTO reaction_actions
                     (action_id, msg_id, cli_msg_id, icon, uid, removed, ts)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                ) {
                    let _ = st.execute(rusqlite::params![
                        aid,
                        mid,
                        cid,
                        norm_store_icon,
                        uid,
                        rem_flag,
                        now_sec,
                    ]);
                }
                if let Some(map) = Self::recompute_reactions_from_ledger(&conn, mid, cid) {
                    let json = serde_json::to_string(&map).unwrap_or_else(|_| "{}".into());
                    let _ = update_message_reactions_by_ids(&conn, mid, cid, &json);
                }
                return replaced == 0;
            }

            let inserted = conn
                .prepare_cached(
                    "INSERT OR IGNORE INTO reaction_actions
                     (action_id, msg_id, cli_msg_id, icon, uid, removed, ts)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .and_then(|mut st| {
                    st.execute(rusqlite::params![
                        aid,
                        mid,
                        cid,
                        norm_store_icon,
                        uid,
                        rem_flag,
                        now_sec,
                    ])
                })
                .unwrap_or(0);
            if inserted == 0 {
                return false;
            }
            if let Some(map) = Self::recompute_reactions_from_ledger(&conn, mid, cid) {
                let json = serde_json::to_string(&map).unwrap_or_else(|_| "{}".into());
                let _ = update_message_reactions_by_ids(&conn, mid, cid, &json);
            }
            return true;
        }

        let target_ids = find_message_rowids_by_ids(&conn, mid, cid);
        let current: Option<String> = target_ids.first().and_then(|&row_id| {
            conn.prepare_cached("SELECT reactions FROM messages WHERE id = ?1")
                .and_then(|mut st| st.query_row(rusqlite::params![row_id], |r| r.get(0)))
                .ok()
                .flatten()
        });
        let mut map: std::collections::BTreeMap<String, Vec<String>> = current
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if is_rem {
            for uids in map.values_mut() {
                uids.retain(|u| u != uid);
            }
            map.retain(|_, uids| !uids.is_empty());
        } else {
            map.entry(norm_icon.to_string())
                .or_default()
                .push(uid.to_string());
        }
        let json = serde_json::to_string(&map).unwrap_or_else(|_| "{}".into());
        update_message_reactions_by_ids(&conn, mid, cid, &json)
    }

    /// Ghi nhanh bản ghi tin nhắn vừa gửi vào cơ sở dữ liệu cục bộ.
    pub fn insert_sent(&self, thread_id: &str, text: &str, ts: i64) -> bool {
        let Ok(conn) = self.lock() else {
            return false;
        };
        conn.execute(
            "INSERT INTO messages (thread_id, direction, sender, text, ts)
             VALUES (?1,'me',NULL,?2,?3)",
            rusqlite::params![thread_id, text, ts],
        )
        .is_ok()
    }

    /// Điền msgId (server) + cliMsgId (clientId lúc gửi) cho tin vừa gửi —
    /// reaction/undo/delete dùng đúng cặp id này.
    pub fn update_sent_ids(
        &self,
        thread_id: &str,
        text: &str,
        ts: i64,
        msg_id: Option<&str>,
        cli_msg_id: Option<&str>,
    ) -> bool {
        let Ok(conn) = self.lock() else {
            return false;
        };
        conn.execute(
            "UPDATE messages SET msg_id = COALESCE(msg_id, ?1), cli_msg_id = COALESCE(cli_msg_id, ?2)
             WHERE thread_id = ?3 AND direction = 'me' AND text = ?4 AND ABS(ts - ?5) < 15000
             AND (msg_id IS NULL OR cli_msg_id IS NULL)",
            rusqlite::params![msg_id, cli_msg_id, thread_id, text, ts],
        )
        .is_ok()
    }

    /// Đánh dấu / bỏ đánh dấu tin (star) — LOCAL-ONLY, không chạm mạng.
    /// Trạng thái đánh dấu sao được lưu thuần cục bộ trong SQLite (`starred = 1`),
    /// không phát sinh truy vấn mạng và không đồng bộ sang thiết bị khác.
    /// Hoạt động tức thì cả khi ngoại tuyến.
    /// Trả `Some(true/false)` = trạng thái mới, `None` = không tìm thấy tin.
    pub fn toggle_starred(&self, thread_id: &str, ts: i64, text: &str) -> Option<bool> {
        let Ok(conn) = self.lock() else {
            return None;
        };
        // Khớp bản ghi gần nhất theo (thread, text, ts): ts insert local có thể
        // lệch vài ms so với ts server/clientId, nên chọn dòng gần nhất.
        let row: Option<(i64, i64)> = conn
            .query_row(
                "SELECT id, starred FROM messages WHERE thread_id = ?1 AND text = ?2
                 ORDER BY ABS(ts - ?3), id DESC LIMIT 1",
                rusqlite::params![thread_id, text, ts],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let (id, cur) = row?;
        let next = if cur == 1 { 0 } else { 1 };
        conn.execute("UPDATE messages SET starred = ?1 WHERE id = ?2", rusqlite::params![next, id])
            .ok()?;
        Some(next == 1)
    }

    /// Đọc/ghi key-value vào bảng `settings` (dùng cho registry nhóm, ...).
    pub fn setting(&self, key: &str) -> Option<String> {
        self.with_read(|conn| {
            conn.prepare_cached("SELECT value FROM settings WHERE key = ?1")
                .and_then(|mut st| st.query_row(rusqlite::params![key], |r| r.get(0)))
                .ok()
        })
        .ok()
        .flatten()
    }

    pub fn set_setting(&self, key: &str, value: &str) {
        if let Ok(conn) = self.lock() {
            let _ = conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![key, value],
            );
        }
    }

    /// Danh sách id nhóm đã biết — id nhóm Zalo cũng có thể toàn chữ số nên
    /// không thể đoán bằng hình dạng id (xem `AppCore::is_group`).
    pub fn group_ids(&self) -> std::collections::HashSet<String> {
        self.setting("group_ids")
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    pub fn save_group_ids(&self, ids: &[String]) {
        if let Ok(s) = serde_json::to_string(ids) {
            self.set_setting("group_ids", &s);
        }
    }

    /// Gộp thêm id nhóm (additive, không mất registry cũ): `getlg/v3` là
    /// phản hồi incremental nên mỗi lượt chỉ trả một phần; id nhóm còn từ
    /// `isGroup` của preload, `conv_type=2` của sync-v2 và msgKey `group/`
    /// của WS. Id rỗng/"0" bỏ qua; trùng tự khử.
    pub fn merge_group_ids(&self, ids: &[String]) {
        let mut merged: Vec<String> = self
            .group_ids()
            .into_iter()
            .collect::<Vec<_>>();
        let mut changed = false;
        for id in ids {
            let id = id.trim();
            if id.is_empty() || id == "0" || merged.iter().any(|x| x == id) {
                continue;
            }
            merged.push(id.to_string());
            changed = true;
        }
        if changed {
            merged.sort();
            self.save_group_ids(&merged);
        }
    }

    /// Dọn các `globalId` 32 ký tự chữ HOA+số từng lỡ lọt vào `group_ids` hoặc
    /// `conversations` ở bản sync cũ:
    /// - gỡ khỏi `settings['group_ids']`;
    /// - xoá dòng `conversations` rỗng (0 tin nhắn trong bảng `messages`) mang globalId;
    /// - hạ `conv_type='group'` về `'unknown'` cho dòng globalId không có `member_count`.
    pub fn prune_stale_global_id_groups(&self) {
        let is_gid = |s: &str| {
            s.len() == 32
                && s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && s.chars().any(|c| c.is_ascii_uppercase())
        };
        let cur = self.group_ids();
        let cleaned: Vec<String> = cur.iter().filter(|id| !is_gid(id)).cloned().collect();
        if cleaned.len() != cur.len() {
            let mut sorted = cleaned;
            sorted.sort();
            self.save_group_ids(&sorted);
        }
        let Ok(mut conn) = self.lock() else { return };
        let convs: Vec<(String, String, i64)> = conn
            .prepare("SELECT id, conv_type, member_count FROM conversations")
            .ok()
            .and_then(|mut st| {
                st.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    ))
                })
                .ok()
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        else {
            return;
        };
        for (id, ctype, mcount) in convs {
            if !is_gid(&id) {
                continue;
            }
            let msg_cnt: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE thread_id = ?1",
                    rusqlite::params![&id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if msg_cnt == 0 {
                let _ = tx.execute(
                    "DELETE FROM conversations WHERE id = ?1",
                    rusqlite::params![&id],
                );
            } else if ctype == "group" && mcount <= 0 {
                let _ = tx.execute(
                    "UPDATE conversations SET conv_type = 'unknown' WHERE id = ?1",
                    rusqlite::params![&id],
                );
            }
        }
        let _ = tx.commit();
    }

    /// Tìm tên người gửi (`sender` không phải uid/globalId thô) gần nhất trong
    /// lịch sử tin nhắn của một thread — dùng cứu tên cho người lạ / OA chưa có
    /// trong danh bạ.
    pub fn latest_sender_name(&self, thread_id: &str) -> Option<String> {
        self.with_read(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT sender FROM messages
                     WHERE thread_id = ?1 AND direction = 'them'
                       AND length(trim(COALESCE(sender, ''))) > 0
                     ORDER BY ts DESC LIMIT 20",
                )
                .ok()?;
            let rows = stmt
                .query_map(rusqlite::params![thread_id], |r| r.get::<_, String>(0))
                .ok()?;
            for s in rows.flatten() {
                let t = s.trim();
                if t.is_empty() || t == thread_id || t.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                if t.len() == 32 && t.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                {
                    continue;
                }
                return Some(t.to_string());
            }
            None
        })
        .ok()
        .flatten()
    }

    // -----------------------------------------------------------------------
    // Registry hội thoại (`conversations`) — nguồn vật chất hoá đầy đủ cho
    // `threads()`: bạn 1-1, nhóm, OA, Cloud của tôi, người lạ, thread ẩn,
    // thread chỉ có từ sync-v2 mà server `get-last-msgs` không trả.
    // -----------------------------------------------------------------------

    /// Ghi nhớ danh tính hội thoại (id/tên/avatar/loại). Chỉ cập nhật các
    /// trường không rỗng; `conv_type` chỉ nâng cấp khi đang `unknown` hoặc
    /// khi giá trị mới trùng (không hạ cấp loại đã biết).
    pub fn remember_conversation(&self, id: &str, name: &str, avatar: &str, conv_type: &str) {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return;
        }
        let conv_type = conv_type.trim();
        let conv_type = if conv_type.is_empty() { "unknown" } else { conv_type };
        let avatar_clean = {
            let a = avatar.trim();
            if a.ends_with("/default") { "" } else { a }
        };
        let Ok(conn) = self.lock() else { return };
        let now = now_seconds();
        let _ = conn.execute(
            "INSERT INTO conversations (id, name, avatar, conv_type, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                name = CASE WHEN trim(excluded.name) = '' THEN conversations.name ELSE excluded.name END,
                avatar = CASE WHEN trim(excluded.avatar) = '' THEN conversations.avatar ELSE excluded.avatar END,
                conv_type = CASE
                    WHEN excluded.conv_type = 'unknown' THEN conversations.conv_type
                    WHEN excluded.conv_type = 'cloud' AND conversations.conv_type IN ('unknown', 'user') THEN 'cloud'
                    WHEN excluded.conv_type = 'oa' AND conversations.conv_type IN ('unknown', 'user') THEN 'oa'
                    WHEN excluded.conv_type = 'group' AND conversations.conv_type IN ('unknown', 'user') THEN 'group'
                    WHEN conversations.conv_type = 'unknown' OR excluded.conv_type = conversations.conv_type THEN excluded.conv_type
                    ELSE conversations.conv_type END,
                updated_at = excluded.updated_at",
            rusqlite::params![id, name.trim(), avatar_clean, conv_type, now],
        );
    }

    /// Chỉ cập nhật tên/avatar/loại `'user'` nếu hội thoại ĐÃ tồn tại trong bảng `conversations`
    /// (không chèn hàng trăm bạn bè chưa từng nhắn tin với `last_ts = 0` vào registry).
    pub fn update_existing_user_conversation(&self, id: &str, name: &str, avatar: &str) {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return;
        }
        let avatar_clean = {
            let a = avatar.trim();
            if a.ends_with("/default") { "" } else { a }
        };
        let Ok(conn) = self.lock() else { return };
        let now = now_seconds();
        let _ = conn.execute(
            "UPDATE conversations SET
                name = CASE WHEN trim(?2) = '' THEN name ELSE ?2 END,
                avatar = CASE WHEN trim(?3) = '' THEN avatar ELSE ?3 END,
                conv_type = CASE WHEN conv_type IN ('unknown', 'oa') THEN 'user' ELSE conv_type END,
                updated_at = ?4
             WHERE id = ?1 AND conv_type NOT IN ('group', 'cloud')",
            rusqlite::params![id, name.trim(), avatar_clean, now],
        );
    }

    /// Đồng bộ cờ `pinned` trong DB với danh sách ghim chính thức từ server (`pinconvers/list`),
    /// xoá cờ `pinned=1` cũ nếu hội thoại đã bị bỏ ghim trên thiết bị khác.
    pub fn sync_pinned_flags(&self, pinned_ids: &[String]) {
        let Ok(mut conn) = self.lock() else { return };
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        else {
            return;
        };
        let _ = tx.execute("UPDATE conversations SET pinned = 0 WHERE pinned != 0", []);
        if let Ok(mut stmt) =
            tx.prepare_cached("UPDATE conversations SET pinned = 1 WHERE id = ?1 OR id = ?2")
        {
            for raw in pinned_ids {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let stripped = trimmed
                    .strip_prefix('u')
                    .or_else(|| trimmed.strip_prefix('g'))
                    .filter(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
                    .unwrap_or(trimmed);
                let _ = stmt.execute(rusqlite::params![trimmed, stripped]);
            }
        }
        let _ = tx.commit();
    }

    /// Xác nhận hội thoại cá nhân thật từ `/api/social/friend/getfriends` (`type == 0`, không phải OA):
    /// tự sửa lại `conv_type = 'user'` nếu trước đó bị gắn nhầm `'oa'` do bạn bè gửi/chuyển tiếp thẻ webcontent/OA.
    pub fn confirm_user_conversation(&self, id: &str, name: &str, avatar: &str) {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return;
        }
        let avatar_clean = {
            let a = avatar.trim();
            if a.ends_with("/default") { "" } else { a }
        };
        let Ok(conn) = self.lock() else { return };
        let now = now_seconds();
        let _ = conn.execute(
            "INSERT INTO conversations (id, name, avatar, conv_type, updated_at)
             VALUES (?1, ?2, ?3, 'user', ?4)
             ON CONFLICT(id) DO UPDATE SET
                name = CASE WHEN conversations.conv_type IN ('group', 'cloud') OR trim(excluded.name) = '' THEN conversations.name ELSE excluded.name END,
                avatar = CASE WHEN conversations.conv_type IN ('group', 'cloud') OR trim(excluded.avatar) = '' THEN conversations.avatar ELSE excluded.avatar END,
                conv_type = CASE
                    WHEN conversations.conv_type IN ('unknown', 'oa') THEN 'user'
                    ELSE conversations.conv_type END,
                updated_at = excluded.updated_at",
            rusqlite::params![id, name.trim(), avatar_clean, now],
        );
    }

    /// Chỉ nâng cấp sang `'oa'` khi hội thoại chưa xác định (`unknown`), không bao giờ ghi đè
    /// bạn bè cá nhân (`user`) chỉ vì họ gửi/chuyển tiếp 1 thẻ `chat.webcontent` hay `zinstant`.
    pub fn hint_oa_if_unknown(&self, id: &str) {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return;
        }
        let Ok(conn) = self.lock() else { return };
        let now = now_seconds();
        let _ = conn.execute(
            "INSERT INTO conversations (id, name, avatar, conv_type, updated_at)
             VALUES (?1, '', '', 'oa', ?2)
             ON CONFLICT(id) DO UPDATE SET
                conv_type = CASE WHEN conversations.conv_type = 'unknown' THEN 'oa' ELSE conversations.conv_type END,
                updated_at = excluded.updated_at",
            rusqlite::params![id, now],
        );
    }

    /// Nâng cấp các hội thoại không nằm trong danh bạ bạn bè (`friend_ids`) có chứa
    /// dấu hiệu đặc trưng OA (`chat.list.action`, `l.a.header.only`, `zinstantdata_id`,
    /// `zinst-stc.zadn.vn`, `oaId`, `oa.zalo.me`) từ `user`/`unknown` sang `oa`
    /// để không bị phân loại nhầm vào mục "Tin nhắn từ người lạ".
    pub fn upgrade_oa_conversations_from_messages(
        &self,
        friend_ids: &std::collections::HashSet<String>,
    ) -> usize {
        let Ok(mut conn) = self.lock() else {
            return 0;
        };
        let mut candidates: Vec<String> = Vec::new();
        if let Ok(mut st) = conn.prepare(
            "SELECT c.id FROM conversations c
             WHERE c.conv_type IN ('unknown', 'user')
               AND (
                   c.last_msg_type = 'chat.list.action'
                   OR EXISTS (
                       SELECT 1 FROM messages m
                       WHERE m.thread_id = c.id
                         AND m.content NOT LIKE '%zinstant.bankcard%'
                         AND (
                             m.msg_type = 'chat.list.action'
                             OR m.content LIKE '%l.a.header.only%'
                             OR m.content LIKE '%zinstantdata_id%'
                             OR m.content LIKE '%zinst-stc.zadn.vn%'
                             OR m.content LIKE '%\"oaId\"%'
                             OR m.content LIKE '%oa.zalo.me%'
                             OR m.content LIKE '%\"bizId\"%'
                             OR m.content LIKE '%broadcastId%'
                         )
                   )
               )",
        ) {
            if let Ok(iter) = st.query_map([], |r| r.get::<_, String>(0)) {
                for id in iter.flatten() {
                    if !id.is_empty() && !friend_ids.contains(&id) {
                        candidates.push(id);
                    }
                }
            }
        }
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        else {
            return 0;
        };
        // Sửa ngược các tài khoản cá nhân trước đó bị gắn nhầm 'oa' chỉ vì từng gửi thẻ ngân hàng.
        let _ = tx.execute(
            "UPDATE conversations SET conv_type = 'user'
             WHERE conv_type = 'oa'
               AND last_msg_type != 'chat.list.action'
               AND EXISTS (
                   SELECT 1 FROM messages m
                   WHERE m.thread_id = conversations.id AND m.content LIKE '%zinstant.bankcard%'
               )
               AND NOT EXISTS (
                   SELECT 1 FROM messages m
                   WHERE m.thread_id = conversations.id
                     AND m.content NOT LIKE '%zinstant.bankcard%'
                     AND (
                         m.msg_type = 'chat.list.action'
                         OR m.content LIKE '%l.a.header.only%'
                         OR m.content LIKE '%\"oaId\"%'
                         OR m.content LIKE '%oa.zalo.me%'
                         OR m.content LIKE '%zinstantdata_id%'
                     )
               )",
            [],
        );
        let mut updated = 0usize;
        if !candidates.is_empty() {
            if let Ok(mut st_upd) = tx.prepare_cached(
                "UPDATE conversations SET conv_type = 'oa' WHERE id = ?1 AND conv_type IN ('unknown', 'user')",
            ) {
                for id in candidates {
                    if let Ok(n) = st_upd.execute(rusqlite::params![id]) {
                        updated += n;
                    }
                }
            }
        }
        let _ = tx.commit();
        updated
    }

    /// Ghi nhớ danh tính NHÓM: registry hội thoại (loại buộc `group`) + sĩ số.
    /// Tên/avatar rỗng không xoá dữ liệu cũ; `total <= 0` không hạ sĩ số.
    pub fn remember_group(&self, id: &str, name: &str, avatar: &str, total: i64) {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return;
        }
        self.remember_conversation(id, name, avatar, "group");
        if total > 0 {
            if let Ok(conn) = self.lock() {
                let _ = conn.execute(
                    "UPDATE conversations SET member_count = MAX(member_count, ?2) WHERE id = ?1",
                    rusqlite::params![id, total],
                );
            }
        }
    }

    /// Cập nhật chính xác sĩ số thành viên nhóm (cho phép giảm khi xoá/rời thành viên).
    pub fn set_group_member_count(&self, id: &str, total: i64) {
        let id = id.trim();
        if id.is_empty() || id == "0" || total <= 0 {
            return;
        }
        if let Ok(conn) = self.lock() {
            let _ = conn.execute(
                "UPDATE conversations SET member_count = ?2 WHERE id = ?1",
                rusqlite::params![id, total],
            );
        }
    }

    /// Lưu tối đa 4 URL avatar thành viên (JSON array) cho nhóm trong `conversations.member_avatars`.
    /// Bỏ qua chuỗi rỗng, `/default` và trùng lặp; danh sách rỗng không ghi đè dữ liệu cũ.
    pub fn set_group_avatars(&self, id: &str, avatars: &[String]) {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return;
        }
        let mut cleaned: Vec<String> = Vec::new();
        for raw in avatars {
            let u = raw.trim();
            if u.is_empty() || u.ends_with("/default") {
                continue;
            }
            if !cleaned.iter().any(|x| x == u) {
                cleaned.push(u.to_string());
                if cleaned.len() >= 4 {
                    break;
                }
            }
        }
        if cleaned.is_empty() {
            return;
        }
        let Ok(encoded) = serde_json::to_string(&cleaned) else {
            return;
        };
        if let Ok(conn) = self.lock() {
            let _ = conn.execute(
                "UPDATE conversations SET member_avatars = ?2 WHERE id = ?1",
                rusqlite::params![id, encoded],
            );
        }
    }

    /// Dọn các hàng `conversations` rỗng (chưa có preview/tin nhắn, không ghim, không ẩn, không phải Cloud)
    /// phát sinh từ sync cũ. Trả số hàng đã xoá.
    pub fn prune_empty_synced_conversations(&self) -> usize {
        let Ok(conn) = self.lock() else {
            return 0;
        };
        prune_empty_synced_conversations_in_conn(&conn)
    }

    /// Cập nhật tin cuối của hội thoại trong registry. Chỉ nhận tin mới hơn
    /// (`ts >= last_ts`) để batch sync lệch thứ tự không ghi đè preview mới.
    /// `text` rỗng + ts cũ → chỉ nâng `conv_type`/mốc nếu có.
    pub fn update_conversation_last(
        &self,
        id: &str,
        conv_type: &str,
        text: &str,
        msg_type: &str,
        ts: i64,
        msg_id: &str,
        cli_msg_id: &str,
    ) {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return;
        }
        let ctype = {
            let t = conv_type.trim();
            if t.is_empty() {
                "unknown"
            } else {
                t
            }
        };
        let Ok(conn) = self.lock() else { return };
        let now = now_seconds();
        let _ = conn.execute(
            "INSERT INTO conversations (id, conv_type, last_text, last_msg_type, last_ts, last_msg_id, last_cli_msg_id, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
                last_text = CASE WHEN excluded.last_ts >= conversations.last_ts AND trim(excluded.last_text) != ''
                                 THEN excluded.last_text ELSE conversations.last_text END,
                last_msg_type = CASE WHEN excluded.last_ts >= conversations.last_ts
                                 THEN excluded.last_msg_type ELSE conversations.last_msg_type END,
                last_ts = CASE WHEN excluded.last_ts >= conversations.last_ts THEN excluded.last_ts ELSE conversations.last_ts END,
                last_msg_id = CASE WHEN excluded.last_ts >= conversations.last_ts AND trim(excluded.last_msg_id) != ''
                                 THEN excluded.last_msg_id ELSE conversations.last_msg_id END,
                last_cli_msg_id = CASE WHEN excluded.last_ts >= conversations.last_ts AND trim(excluded.last_cli_msg_id) != ''
                                 THEN excluded.last_cli_msg_id ELSE conversations.last_cli_msg_id END,
                conv_type = CASE
                    WHEN excluded.conv_type = 'unknown' THEN conversations.conv_type
                    WHEN excluded.conv_type = 'oa' AND conversations.conv_type = 'user' THEN 'oa'
                    WHEN conversations.conv_type = 'unknown' OR excluded.conv_type = conversations.conv_type THEN excluded.conv_type
                    ELSE conversations.conv_type END,
                updated_at = excluded.updated_at",
            rusqlite::params![id, ctype, text.trim(), msg_type.trim(), ts, msg_id.trim(), cli_msg_id.trim(), now],
        );
    }

    /// Lấy metadata người gửi của tin mới nhất (chưa bị xoá) trong hội thoại:
    /// `(mine, resolved_sender_name)` để sidebar hiển thị tiền tố `"Bạn: "` / `"{Tên}: "`.
    pub fn latest_sender_meta(&self, thread_id: &str) -> Option<(bool, String)> {
        let ram_deleted = self
            .deleted_ids
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        self.with_read(|conn| {
            let names = user_names_from_conn(conn);
            let db_del = deleted_msg_ids_from_conn(conn, thread_id);
            latest_sender_meta_from_conn_with_deleted(
                conn,
                thread_id,
                &names,
                &ram_deleted,
                Some(&db_del),
            )
        })
        .ok()
        .flatten()
    }

    /// Nạp metadata người gửi tin cuối theo lô cho nhiều hội thoại trong ĐÚNG 1 lần khóa kết nối đọc WAL,
    /// gom toàn bộ `chat.delete` trong 1 truy vấn partial index duy nhất thay vì lặp `N_threads` lần (`[CRIT-04]`).
    pub fn latest_sender_meta_batch(
        &self,
        thread_ids: &[String],
        names: &std::collections::HashMap<String, String>,
    ) -> std::collections::HashMap<String, (bool, String)> {
        if thread_ids.is_empty() {
            return std::collections::HashMap::new();
        }
        let ram_deleted = self
            .deleted_ids
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        self.with_read(|conn| {
            let db_deleted_by_tid = all_deleted_msg_ids_by_thread(conn);
            let mut out = std::collections::HashMap::with_capacity(thread_ids.len());
            for tid in thread_ids {
                if let Some(meta) = latest_sender_meta_from_conn_with_deleted(
                    conn,
                    tid,
                    names,
                    &ram_deleted,
                    db_deleted_by_tid.get(tid),
                ) {
                    out.insert(tid.clone(), meta);
                }
            }
            out
        })
        .unwrap_or_default()
    }

    /// Tập `thread_id` đã từng có ít nhất 1 tin nhắn do chính mình gửi (`direction = 'me'`, chưa vào thùng rác).
    /// Dùng để đưa hội thoại với người lạ ra khỏi mục "Tin nhắn từ người lạ" ngay khi mình đã nhắn tin/trả lời.
    pub fn threads_with_my_messages(&self) -> std::collections::HashSet<String> {
        self.with_read(|conn| {
            let mut out = std::collections::HashSet::new();
            let Ok(mut stmt) = conn.prepare(
                "SELECT DISTINCT thread_id FROM messages WHERE direction = 'me' AND COALESCE(trashed, 0) = 0",
            ) else {
                return out;
            };
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for tid in rows.flatten() {
                    if !tid.is_empty() {
                        out.insert(tid);
                    }
                }
            }
            out
        })
        .unwrap_or_default()
    }

    /// Gộp cả preview lẫn sender_meta tin cuối theo lô trong ĐÚNG 1 lượt truy vấn SQLite
    /// (1 lần `all_deleted_msg_ids_by_thread` + 1 câu `LIMIT 25` mỗi hội thoại thay vì 2 lượt).
    pub fn latest_preview_and_sender_batch(
        &self,
        thread_ids: &[String],
        names: &std::collections::HashMap<String, String>,
    ) -> (
        std::collections::HashMap<String, (String, String, i64, String, String)>,
        std::collections::HashMap<String, (bool, String)>,
    ) {
        if thread_ids.is_empty() {
            return (
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
            );
        }
        let ram_deleted = self
            .deleted_ids
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        self.with_read(|conn| {
            let db_deleted_by_tid = all_deleted_msg_ids_by_thread(conn);
            let mut previews = std::collections::HashMap::with_capacity(thread_ids.len());
            let mut senders = std::collections::HashMap::with_capacity(thread_ids.len());
            for tid in thread_ids {
                if let Some((preview, meta)) = latest_preview_and_sender_from_conn_with_deleted(
                    conn,
                    tid,
                    names,
                    &ram_deleted,
                    db_deleted_by_tid.get(tid),
                ) {
                    previews.insert(tid.clone(), preview);
                    senders.insert(tid.clone(), meta);
                }
            }
            (previews, senders)
        })
        .unwrap_or_default()
    }

    /// Tìm các `messages.sender` / `messages.sender_uid` chưa có tên thật (globalId 32 ký tự hoặc uid số thuần)
    /// để giải mã tên thành viên nhóm ngoài danh bạ (chạy trên `bg_read_conn` tách biệt với UI).
    pub fn unresolved_sender_ids(&self, thread_id: Option<&str>, limit: usize) -> Vec<String> {
        self.with_bg_read(|conn| {
            let names = user_names_from_conn(conn);
            let mut out = Vec::new();
            let mut push_if_unresolved = |s: String| -> bool {
                let t = s.trim();
                if t.is_empty() || t == "0" || names.contains_key(t) {
                    return false;
                }
                let is_gid = crate::chat::looks_like_global_id(t);
                let is_uid = t.len() >= 6 && t.bytes().all(|b| b.is_ascii_digit());
                if (is_gid || is_uid) && !out.iter().any(|x| x == t) {
                    out.push(t.to_string());
                }
                out.len() >= limit
            };
            if let Some(tid) = thread_id.filter(|s| !s.trim().is_empty()) {
                if let Ok(mut st) = conn.prepare_cached(
                    "SELECT DISTINCT cand FROM (
                         SELECT CASE WHEN sender IS NOT NULL AND sender != '' THEN sender ELSE sender_uid END AS cand
                         FROM messages
                         WHERE thread_id = ?1 AND direction = 'them'
                           AND ((sender IS NOT NULL AND sender != '') OR sender_uid != '')
                         ORDER BY ts DESC, id DESC LIMIT 300
                     )",
                ) {
                    if let Ok(iter) =
                        st.query_map(rusqlite::params![tid.trim()], |r| r.get::<_, String>(0))
                    {
                        for s in iter.flatten() {
                            if push_if_unresolved(s) {
                                break;
                            }
                        }
                    }
                }
            } else if let Ok(mut st) = conn.prepare_cached(
                "SELECT DISTINCT cand FROM (
                     SELECT CASE WHEN sender IS NOT NULL AND sender != '' THEN sender ELSE sender_uid END AS cand
                     FROM messages
                     WHERE direction = 'them'
                       AND ((sender IS NOT NULL AND sender != '') OR sender_uid != '')
                     ORDER BY ts DESC, id DESC LIMIT 4000
                 )",
            ) {
                if let Ok(iter) = st.query_map([], |r| r.get::<_, String>(0)) {
                    for s in iter.flatten() {
                        if push_if_unresolved(s) {
                            break;
                        }
                    }
                }
            }
            out
        })
        .unwrap_or_default()
    }

    /// Cập nhật tên thật cho các `globalId` / `uid` người gửi trong cả `user_names` và `messages.sender`
    /// trong 1 transaction duy nhất, đồng thời BẢO TOÀN `messages.sender_uid` nguyên vẹn (`[HIGH-05]`).
    pub fn resolve_sender_names(&self, mapping: &[(String, String)]) -> usize {
        if mapping.is_empty() {
            return 0;
        }
        let Ok(mut conn) = self.lock() else {
            return 0;
        };
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
            return 0;
        };
        let mut updated = 0usize;
        {
            let Ok(mut ins_u) = tx.prepare_cached(
                "INSERT INTO user_names (uid, name) VALUES (?1, ?2)
                 ON CONFLICT(uid) DO UPDATE SET name = excluded.name",
            ) else {
                return 0;
            };
            let Ok(mut upd_by_sender) = tx.prepare_cached(
                "UPDATE messages
                 SET sender_uid = CASE WHEN sender_uid = '' THEN ?1 ELSE sender_uid END,
                     sender = ?2
                 WHERE sender = ?1",
            ) else {
                return 0;
            };
            let Ok(mut upd_by_uid) = tx.prepare_cached(
                "UPDATE messages
                 SET sender = ?2
                 WHERE sender_uid = ?1 AND (sender IS NULL OR sender = '' OR sender = ?1)",
            ) else {
                return 0;
            };
            for (raw_id, real_name) in mapping {
                let k = raw_id.trim();
                let n = real_name.trim();
                if k.is_empty() || n.is_empty() || k == n {
                    continue;
                }
                let _ = ins_u.execute(rusqlite::params![k, n]);
                let mut touched_this_key = false;
                if let Ok(cnt) = upd_by_sender.execute(rusqlite::params![k, n]) {
                    if cnt > 0 {
                        touched_this_key = true;
                    }
                }
                if let Ok(cnt2) = upd_by_uid.execute(rusqlite::params![k, n]) {
                    if cnt2 > 0 {
                        touched_this_key = true;
                    }
                }
                if touched_this_key {
                    updated += 1;
                }
            }
        }
        let _ = tx.commit();
        updated
    }

    /// Điền ngay tên thật cho mọi `messages.sender` đang là `globalId` 32 ký tự hoặc `uid` số
    /// nếu `user_names` đã có sẵn ánh xạ. Kiểm tra trước trên `read_conn` qua `idx_messages_sender` /
    /// `idx_messages_sender_uid` để KHÔNG BAO GIỜ quét full 740k dòng dưới khóa ghi khi không có gì cần đổi (`[HIGH-01]`).
    pub fn backfill_cached_sender_names(&self) -> usize {
        let pending: Vec<(String, String)> = self
            .with_bg_read(|conn| {
                let Ok(mut st) = conn.prepare_cached(
                    "SELECT u.uid, u.name
                     FROM user_names u
                     WHERE trim(u.name) != '' AND u.name != u.uid
                       AND (length(u.uid) = 32 OR (length(u.uid) >= 6 AND u.uid NOT GLOB '*[^0-9]*'))
                       AND (
                           EXISTS (
                               SELECT 1 FROM messages m
                               WHERE m.sender = u.uid AND m.direction = 'them'
                               LIMIT 1
                           )
                           OR EXISTS (
                               SELECT 1 FROM messages m
                               WHERE m.sender_uid = u.uid
                                 AND (m.sender IS NULL OR m.sender = '')
                                 AND m.direction = 'them'
                               LIMIT 1
                           )
                       )",
                ) else {
                    return Vec::new();
                };
                st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .ok()
                    .map(|rows| rows.flatten().collect())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        if pending.is_empty() {
            return 0;
        }
        let Ok(mut conn) = self.lock() else {
            return 0;
        };
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        else {
            return 0;
        };
        let mut total_rows = 0usize;
        {
            if let Ok(mut st_s) = tx.prepare_cached(
                "UPDATE messages
                 SET sender_uid = CASE WHEN sender_uid = '' THEN ?1 ELSE sender_uid END,
                     sender = ?2
                 WHERE sender = ?1 AND direction = 'them'",
            ) {
                for (uid, name) in &pending {
                    total_rows += st_s.execute(rusqlite::params![uid, name]).unwrap_or(0);
                }
            }
            if let Ok(mut st_u) = tx.prepare_cached(
                "UPDATE messages
                 SET sender = ?2
                 WHERE sender_uid = ?1 AND (sender IS NULL OR sender = '') AND direction = 'them'",
            ) {
                for (uid, name) in &pending {
                    total_rows += st_u.execute(rusqlite::params![uid, name]).unwrap_or(0);
                }
            }
        }
        let _ = tx.commit();
        total_rows
    }

    /// Tự động sửa các nhãn `text` cũ bị gán sai từ bản sync trước:
    /// - `chat.video.msg` / `chat.video` mang `[Tin nhắn]` -> `[Video]`
    /// - `chat.doodle` mang `[Tin nhắn]` -> `[Hình vẽ]`
    /// - `chat.recommended` dạng `recommened.link` mang `[Cuộc gọi]` -> `[Liên kết]`
    /// - `chat.recommended` dạng `recommened.user` mang `[Cuộc gọi]` -> `[Danh thiếp]`
    pub fn repair_synced_message_labels(&self) -> usize {
        let Ok(conn) = self.lock() else {
            return 0;
        };
        repair_synced_message_labels_in_conn(&conn)
    }

    /// Chụp mốc AUTOINCREMENT trước khi gọi API để giữ cả tin đến sau có cùng timestamp.
    pub(crate) fn thread_delete_cutoff(&self, tid: &str) -> Result<ThreadDeleteCutoff, String> {
        self.with_read(|conn| {
            conn.query_row(
                "SELECT COALESCE((SELECT MAX(id) FROM messages), 0),
                        COALESCE((SELECT last_ts FROM conversations WHERE id = ?1), 0)",
                [tid],
                |r| {
                    Ok(ThreadDeleteCutoff {
                        row_id: r.get(0)?,
                        preview_ts: r.get(1)?,
                    })
                },
            )
            .map_err(|e| e.to_string())
        })?
    }

    /// Chỉ xoá phần lịch sử có trước yêu cầu `deleteconver` đã thành công.
    pub(crate) fn delete_thread_local(
        &self,
        tid: &str,
        cutoff: ThreadDeleteCutoff,
        db_gen: u64,
    ) -> Result<(), String> {
        let mut conn = self.lock()?;
        if self.current_db_gen() != db_gen {
            return Err("phiên đã thay đổi".into());
        }
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM messages WHERE thread_id = ?1 AND id <= ?2",
            rusqlite::params![tid, cutoff.row_id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM conversations WHERE id = ?1 AND last_ts <= ?2
             AND NOT EXISTS (SELECT 1 FROM messages WHERE thread_id = ?1)",
            rusqlite::params![tid, cutoff.preview_ts],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// Cờ trạng thái hội thoại (ẩn/tắt thông báo/ghim/số chưa đọc). `None`
    /// = giữ nguyên giá trị đã lưu.
    pub fn set_conversation_flags(
        &self,
        id: &str,
        hidden: Option<bool>,
        muted: Option<bool>,
        pinned: Option<bool>,
        unread: Option<i64>,
    ) {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return;
        }
        let Ok(mut conn) = self.lock() else { return };
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        else {
            return;
        };
        let now = now_seconds();
        // Ensure row exists first (flags có thể đến trước khi biết danh tính).
        let _ = tx.execute(
            "INSERT INTO conversations (id, updated_at) VALUES (?1, ?2)
             ON CONFLICT(id) DO NOTHING",
            rusqlite::params![id, now],
        );
        let _ = tx.execute(
            "UPDATE conversations SET
                hidden = COALESCE(?2, hidden),
                muted = COALESCE(?3, muted),
                pinned = COALESCE(?4, pinned),
                unread = COALESCE(?5, unread),
                updated_at = ?6
             WHERE id = ?1",
            rusqlite::params![
                id,
                hidden.map(|v| v as i64),
                muted.map(|v| v as i64),
                pinned.map(|v| v as i64),
                unread,
                now
            ],
        );
        if let Some(m) = muted {
            // Đồng bộ danh sách `server_muted_ids` trong settings khi người dùng tự đổi mute cục bộ.
            let mut set: Vec<String> = tx
                .query_row(
                    "SELECT value FROM settings WHERE key = 'server_muted_ids'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .ok()
                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                .unwrap_or_default();
            if m {
                if !set.iter().any(|x| x == id) {
                    set.push(id.to_string());
                }
            } else {
                set.retain(|x| x != id);
            }
            if let Ok(json_str) = serde_json::to_string(&set) {
                let _ = tx.execute(
                    "INSERT INTO settings (key, value) VALUES ('server_muted_ids', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    rusqlite::params![json_str],
                );
            }
        }
        let _ = tx.commit();
    }

    /// Đồng bộ trạng thái tắt thông báo (`muted`) từ Zalo server (`/api/social/profile/getmute`)
    /// trong 1 transaction duy nhất:
    /// - Đặt `muted = 0` cho các hội thoại không còn trong `muted_ids`.
    /// - Chỉ `UPDATE conversations SET muted = 1` cho dòng ĐÃ TỒN TẠI (tuyệt đối KHÔNG tạo hàng ma rỗng).
    /// - Lưu `muted_ids` vào `settings["server_muted_ids"]` để `threads()` overlay chính xác ngay cả
    ///   với nhóm/bạn bè chưa nằm trong bảng `conversations`.
    pub fn sync_muted_flags(&self, muted_ids: &[String]) {
        let mut clean: Vec<String> = Vec::with_capacity(muted_ids.len());
        let mut seen = std::collections::HashSet::new();
        for raw in muted_ids {
            let id = raw.trim();
            if !id.is_empty() && id != "0" && seen.insert(id.to_string()) {
                clean.push(id.to_string());
            }
        }
        let Ok(mut conn) = self.lock() else { return };
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
            return;
        };
        let _ = tx.execute("UPDATE conversations SET muted = 0 WHERE muted != 0", []);
        if !clean.is_empty() {
            if let Ok(mut stmt) =
                tx.prepare("UPDATE conversations SET muted = 1 WHERE id = ?1")
            {
                for id in &clean {
                    let _ = stmt.execute(rusqlite::params![id]);
                }
            }
        }
        if let Ok(json_str) = serde_json::to_string(&clean) {
            let _ = tx.execute(
                "INSERT INTO settings (key, value) VALUES ('server_muted_ids', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![json_str],
            );
        }
        let _ = tx.commit();
    }

    /// Tập các thread ID đang bị tắt thông báo theo `settings["server_muted_ids"]`.
    pub fn server_muted_ids(&self) -> std::collections::HashSet<String> {
        let Some(raw) = self.setting("server_muted_ids") else {
            return std::collections::HashSet::new();
        };
        serde_json::from_str::<Vec<String>>(&raw)
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != "0")
            .collect()
    }

    /// Tên hiển thị đã lưu trong `conversations.name` cho `thread_id`,
    /// bỏ qua chuỗi rỗng hoặc ID thô (uid số thuần / globalId 32 ký tự).
    pub fn conversation_name(&self, thread_id: &str) -> Option<String> {
        let tid = thread_id.trim();
        if tid.is_empty() || tid == "0" {
            return None;
        }
        self.with_read(|conn| {
            let raw: String = conn
                .prepare_cached("SELECT COALESCE(name, '') FROM conversations WHERE id = ?1 LIMIT 1")
                .and_then(|mut st| st.query_row(rusqlite::params![tid], |r| r.get(0)))
                .ok()?;
            let name = raw.trim();
            if name.is_empty()
                || name == tid
                || (name.len() >= 6 && name.bytes().all(|b| b.is_ascii_digit()))
                || crate::chat::looks_like_global_id(name)
            {
                return None;
            }
            Some(name.to_string())
        })
        .ok()
        .flatten()
    }

    /// Đặt/xoá mật mã ẩn hội thoại (cục bộ). `pin = Some("1234")` → lưu
    /// salt CSPRNG 16B + Argon2id; `None`/rỗng → xoá (hội thoại ẩn mất khỏi search).
    pub fn set_conversation_pin(&self, id: &str, pin: Option<&str>) {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return;
        }
        let pin = pin.map(str::trim).filter(|p| !p.is_empty());
        let Ok(conn) = self.lock() else { return };
        let now = now_seconds();
        let _ = conn.execute(
            "INSERT INTO conversations (id, updated_at) VALUES (?1, ?2)
             ON CONFLICT(id) DO NOTHING",
            rusqlite::params![id, now],
        );
        let (salt, hash) = match pin {
            Some(p) => match crate::vault::hash_pin_argon2id(p) {
                Ok(pair) => pair,
                Err(_) => return,
            },
            None => (String::new(), String::new()),
        };
        let _ = conn.execute(
            "UPDATE conversations SET pin_salt = ?2, pin_hash = ?3, updated_at = ?4 WHERE id = ?1",
            rusqlite::params![id, salt, hash, now],
        );
    }

    /// `(salt, hash)` của mật mã hội thoại — None khi chưa đặt (đọc qua `read_conn`).
    pub fn conversation_pin(&self, id: &str) -> Option<(String, String)> {
        self.verify_conversation_pin_status(id).ok().flatten()
    }

    /// Tra cứu fail-closed trạng thái mật mã PIN của hội thoại (`[CRIT-05]`):
    /// - `Err(...)` nếu lỗi khoá hoặc lỗi truy vấn SQLite (caller PHẢI từ chối mở khoá!).
    /// - `Ok(Some((salt, hash)))` nếu hội thoại có đặt mã PIN.
    /// - `Ok(None)` nếu dòng không tồn tại hoặc không đặt mã PIN.
    pub fn verify_conversation_pin_status(
        &self,
        id: &str,
    ) -> Result<Option<(String, String)>, String> {
        let id = id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        self.with_read(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT COALESCE(pin_salt, ''), COALESCE(pin_hash, '') FROM conversations WHERE id = ?1",
                )
                .map_err(|e| format!("prepare conversation_pin: {e}"))?;
            match stmt.query_row(rusqlite::params![id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                Ok((salt, hash)) => {
                    if !salt.trim().is_empty() && !hash.trim().is_empty() {
                        Ok(Some((salt, hash)))
                    } else {
                        Ok(None)
                    }
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(format!("query conversation_pin: {e}")),
            }
        })?
    }

    /// Kiểm tra fail-closed xem hội thoại có đang bị ẩn (`COALESCE(hidden, 0) != 0`) hay không (`[CRIT-05]`).
    pub fn is_conversation_hidden(&self, id: &str) -> Result<bool, String> {
        let id = id.trim();
        if id.is_empty() {
            return Ok(false);
        }
        self.with_read(|conn| {
            let mut stmt = conn
                .prepare_cached("SELECT COALESCE(hidden, 0) != 0 FROM conversations WHERE id = ?1")
                .map_err(|e| format!("prepare is_conversation_hidden: {e}"))?;
            match stmt.query_row(rusqlite::params![id], |r| r.get::<_, bool>(0)) {
                Ok(hidden) => Ok(hidden),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
                Err(e) => Err(format!("query is_conversation_hidden: {e}")),
            }
        })?
    }

    /// Danh sách id hội thoại đã đặt mật mã (đưa vào `Thread.pin_protected`).
    pub fn conversation_pin_ids(&self) -> Vec<String> {
        self.with_read(|conn| {
            let Ok(mut stmt) =
                conn.prepare_cached("SELECT id FROM conversations WHERE pin_hash != ''")
            else {
                return Vec::new();
            };
            stmt.query_map([], |r| r.get::<_, String>(0))
                .map(|rows| rows.filter_map(Result::ok).collect())
                .unwrap_or_default()
        })
        .unwrap_or_default()
    }

    /// Mở hội thoại = người dùng đã xem mọi tin hiện có ở máy này: đặt
    /// `unread = 0` và đẩy mốc đọc (`last_seen_ts`/`last_seen_msg_id`) tới tin
    /// cuối đã biết. Gọi khi mở/focus thread hoặc khi `mark_seen` thành công.
    pub fn mark_thread_read(&self, id: &str) {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return;
        }
        let Ok(conn) = self.lock() else { return };
        let now = now_seconds();
        let now_ms = now * 1000;
        // Dòng có thể chưa tồn tại (mở thread chưa từng sync/preload).
        let _ = conn.execute(
            "INSERT INTO conversations (id, updated_at) VALUES (?1, ?2)
             ON CONFLICT(id) DO NOTHING",
            rusqlite::params![id, now],
        );
        // Nếu thread chưa có `last_ts` (vd. nhóm mới đồng bộ), vẫn gắn `last_seen_ts = now_ms`
        // để `locally_read` không bị kẹt false vĩnh viễn.
        let _ = conn.execute(
            "UPDATE conversations SET
                unread = 0,
                last_seen_ts = MAX(COALESCE(last_seen_ts, 0), CASE WHEN last_ts > 0 THEN last_ts ELSE ?3 END),
                last_seen_msg_id = CASE WHEN trim(last_msg_id) != ''
                                        THEN last_msg_id ELSE last_seen_msg_id END,
                updated_at = ?2
             WHERE id = ?1",
            rusqlite::params![id, now, now_ms],
        );
    }

    /// Đánh dấu hội thoại đã đọc khi tin nhắn của chính mình (`mine == true`) đến qua WS,
    /// NHƯNG chỉ xoá `unread` khi `msg_ts >= last_ts` (tức là tin mới nhất của hội thoại).
    /// Nếu là tin cũ bị replay lại từ hàng đợi WS `cmd 510/511` (`msg_ts < last_ts`), chỉ
    /// tịnh tiến `last_seen_ts` tới `msg_ts` mà không xoá badge chưa đọc của tin mới hơn.
    pub fn mark_thread_read_if_latest(&self, id: &str, msg_ts: i64) -> bool {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return false;
        }
        let Ok(conn) = self.lock() else { return false };
        let now = now_seconds();
        let now_ms = now * 1000;
        let existing_last_ts: Option<i64> = conn
            .prepare_cached("SELECT COALESCE(last_ts, 0) FROM conversations WHERE id = ?1")
            .and_then(|mut st| st.query_row(rusqlite::params![id], |r| r.get::<_, i64>(0)))
            .ok();
        if let Some(last_ts) = existing_last_ts {
            if msg_ts > 0 && last_ts > msg_ts {
                let _ = conn.execute(
                    "UPDATE conversations SET
                        last_seen_ts = MAX(COALESCE(last_seen_ts, 0), ?2),
                        updated_at = ?3
                     WHERE id = ?1",
                    rusqlite::params![id, msg_ts, now],
                );
                return false;
            }
        }
        let _ = conn.execute(
            "INSERT INTO conversations (id, updated_at) VALUES (?1, ?2)
             ON CONFLICT(id) DO NOTHING",
            rusqlite::params![id, now],
        );
        let eff_ts = if msg_ts > 0 { msg_ts } else { now_ms };
        let _ = conn.execute(
            "UPDATE conversations SET
                unread = 0,
                last_seen_ts = MAX(COALESCE(last_seen_ts, 0), CASE WHEN last_ts > 0 THEN last_ts ELSE ?3 END),
                last_seen_msg_id = CASE WHEN trim(last_msg_id) != ''
                                        THEN last_msg_id ELSE last_seen_msg_id END,
                updated_at = ?2
             WHERE id = ?1",
            rusqlite::params![id, now, eff_ts],
        );
        true
    }

    /// Áp dụng mốc đã đọc từ server (`clearUnreads[]` trong WS `cmd 504/524` hoặc `510/511`).
    /// Trả `true` khi mốc đọc bao phủ tới tin mới nhất hiện có (đã xoá `unread = 0` và UI
    /// nên phát `clear_unread`); trả `false` khi mốc `last_msg_id` cũ hơn tin mới nhất trong
    /// hội thoại (không xoá badge chưa đọc của các tin đến sau mốc đó).
    pub fn apply_read_watermark(&self, id: &str, last_msg_id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            return false;
        }
        let wm_id = last_msg_id.trim();
        let wm_num = wm_id.parse::<i64>().ok().filter(|&n| n > 0).unwrap_or(0);
        let Ok(conn) = self.lock() else { return false };
        let now = now_seconds();
        let now_ms = now * 1000;

        let wm_ts: Option<i64> = if !wm_id.is_empty() && wm_id != "0" {
            conn.prepare_cached(
                "SELECT ts FROM messages WHERE msg_id = ?1 AND thread_id = ?2 LIMIT 1",
            )
            .and_then(|mut st| st.query_row(rusqlite::params![wm_id, id], |r| r.get::<_, i64>(0)))
            .ok()
        } else {
            None
        };

        let existing: Option<(i64, String)> = conn
            .prepare_cached(
                "SELECT COALESCE(last_ts, 0), COALESCE(last_msg_id, '')
                 FROM conversations WHERE id = ?1",
            )
            .and_then(|mut st| {
                st.query_row(rusqlite::params![id], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })
            })
            .ok();

        if let Some((last_ts, last_mid_db)) = existing {
            let last_num = last_mid_db
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|&n| n > 0)
                .unwrap_or(0);
            let stale_by_id = wm_num > 0 && last_num > 0 && wm_num < last_num;
            let stale_by_ts = wm_ts.is_some_and(|t| last_ts > 0 && t < last_ts);
            if stale_by_id || stale_by_ts {
                if let Some(t) = wm_ts.filter(|&t| t > 0) {
                    let _ = conn.execute(
                        "UPDATE conversations SET
                            last_seen_ts = MAX(COALESCE(last_seen_ts, 0), ?2),
                            updated_at = ?3
                         WHERE id = ?1",
                        rusqlite::params![id, t, now],
                    );
                }
                return false;
            }
        } else {
            let _ = conn.execute(
                "INSERT INTO conversations (id, updated_at) VALUES (?1, ?2)
                 ON CONFLICT(id) DO NOTHING",
                rusqlite::params![id, now],
            );
        }

        let fallback_ts = wm_ts.filter(|&t| t > 0).unwrap_or(now_ms);
        let _ = conn.execute(
            "UPDATE conversations SET
                unread = 0,
                last_seen_ts = MAX(COALESCE(last_seen_ts, 0), CASE WHEN last_ts > 0 THEN last_ts ELSE ?3 END),
                last_seen_msg_id = CASE
                    WHEN trim(?4) != '' AND trim(?4) != '0' THEN ?4
                    WHEN trim(last_msg_id) != '' THEN last_msg_id
                    ELSE last_seen_msg_id
                END,
                updated_at = ?2
             WHERE id = ?1",
            rusqlite::params![id, now, fallback_ts, wm_id],
        );
        true
    }

    /// Thông tin tin nhắn gần nhất để đóng gói `msgInfos` gửi `/api/message|group/seenv2`
    /// & `deliveredv2` chuẩn Zalo: `(msg_id, cli_msg_id, sender, msg_type, ts)`.
    /// Tra ngược `uid` số từ tên hiển thị trong `user_names` (hỗ trợ `mark_seen` nhóm khi
    /// cột `messages.sender` đã được giải mã sang tên người thay vì uid số).
    pub fn find_uid_by_name(&self, display_name: &str) -> Option<String> {
        let trimmed = display_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.with_read(|conn| {
            conn.prepare_cached(
                "SELECT uid FROM user_names
                 WHERE name = ?1 AND length(uid) >= 5 AND uid NOT GLOB '*[^0-9]*'
                 LIMIT 1",
            )
            .and_then(|mut st| st.query_row(rusqlite::params![trimmed], |r| r.get::<_, String>(0)))
            .ok()
        })
        .ok()
        .flatten()
    }

    /// Ưu tiên tin `them` mới nhất có `msg_id`, fallback tin mới nhất bất kỳ có `msg_id`,
    /// rồi fallback `conversations.last_msg_id` (ưu tiên `sender_uid` nếu đã có).
    pub fn latest_seen_info(&self, thread_id: &str) -> Option<(String, String, String, String, i64)> {
        self.with_read(|conn| {
            let row = conn
                .prepare_cached(
                    "SELECT COALESCE(msg_id,''), COALESCE(cli_msg_id,''),
                            CASE WHEN COALESCE(sender_uid,'') != '' THEN sender_uid ELSE COALESCE(sender,'') END,
                            COALESCE(msg_type,'webchat'), ts
                     FROM messages
                     WHERE thread_id = ?1 AND direction = 'them' AND trim(COALESCE(msg_id,'')) != ''
                     ORDER BY ts DESC, id DESC LIMIT 1",
                )
                .and_then(|mut st| {
                    st.query_row(rusqlite::params![thread_id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    })
                })
                .ok();
            if row.is_some() {
                return row;
            }
            let any_row = conn
                .prepare_cached(
                    "SELECT COALESCE(msg_id,''), COALESCE(cli_msg_id,''),
                            CASE WHEN COALESCE(sender_uid,'') != '' THEN sender_uid ELSE COALESCE(sender,'') END,
                            COALESCE(msg_type,'webchat'), ts
                     FROM messages
                     WHERE thread_id = ?1 AND trim(COALESCE(msg_id,'')) != ''
                     ORDER BY ts DESC, id DESC LIMIT 1",
                )
                .and_then(|mut st| {
                    st.query_row(rusqlite::params![thread_id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    })
                })
                .ok();
            if any_row.is_some() {
                return any_row;
            }
            conn.prepare_cached(
                "SELECT COALESCE(last_msg_id,''), COALESCE(last_cli_msg_id,''), '', COALESCE(last_msg_type,'webchat'), last_ts
                 FROM conversations
                 WHERE id = ?1 AND trim(COALESCE(last_msg_id,'')) != ''",
            )
            .and_then(|mut st| {
                st.query_row(rusqlite::params![thread_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
            })
            .ok()
        })
        .ok()
        .flatten()
    }

    /// Tin mới đến khi thread không mở: tăng bộ đếm chưa đọc cục bộ — chỉ khi
    /// tin nằm sau mốc đọc (`ts > last_seen_ts`), nên batch sync lịch sử cũ
    /// không làm phình số đếm. Trả `true` nếu đã tăng.
    pub fn bump_unread(&self, id: &str, ts: i64) -> bool {
        let id = id.trim();
        if id.is_empty() || id == "0" || ts <= 0 {
            return false;
        }
        let Ok(conn) = self.lock() else { return false };
        let now = now_seconds();
        let _ = conn.execute(
            "INSERT INTO conversations (id, updated_at) VALUES (?1, ?2)
             ON CONFLICT(id) DO NOTHING",
            rusqlite::params![id, now],
        );
        conn.execute(
            "UPDATE conversations SET unread = unread + 1, updated_at = ?3
             WHERE id = ?1 AND ?2 > COALESCE(last_seen_ts, 0)",
            rusqlite::params![id, ts, now],
        )
        .map(|n| n > 0)
        .unwrap_or(false)
    }

    /// ts của một tin theo `msg_id` (globalMsgId) trong thread — để quy đổi
    /// mốc đọc server (`clearUnreads[].lastMsgId`) sang mốc thời gian so với
    /// cache local.
    pub fn msg_ts_by_id(&self, thread_id: &str, msg_id: &str) -> Option<i64> {
        if thread_id.is_empty() || msg_id.is_empty() {
            return None;
        }
        self.with_read(|conn| {
            conn.prepare_cached("SELECT ts FROM messages WHERE msg_id=?1 AND thread_id=?2 LIMIT 1")
                .and_then(|mut st| {
                    st.query_row(rusqlite::params![msg_id, thread_id], |r| r.get::<_, i64>(0))
                })
                .ok()
        })
        .ok()
        .flatten()
    }

    /// Số tin chưa đọc của thread tính từ cache local: tin `them` (không phải
    /// notice xoá) có `ts > since_ts`. Giới hạn 500 tin gần nhất để truy vấn
    /// có chặn trên.
    pub fn count_unread_after(&self, thread_id: &str, since_ts: i64) -> i64 {
        if thread_id.is_empty() {
            return 0;
        }
        let ram_deleted = self
            .deleted_ids
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        self.with_read(|conn| {
            let mut deleted = deleted_msg_ids_from_conn(conn, thread_id);
            for k in ram_deleted {
                deleted.insert(k);
            }
            let Ok(mut stmt) = conn.prepare_cached(
                "SELECT msg_type, msg_id, cli_msg_id FROM messages
                 WHERE thread_id=?1 AND direction='them' AND ts > ?2
                 ORDER BY ts DESC LIMIT 500",
            ) else {
                return 0;
            };
            let Ok(rows) = stmt.query_map(rusqlite::params![thread_id, since_ts], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                ))
            }) else {
                return 0;
            };
            rows.flatten()
                .filter(|(mt, mid, cid)| !is_deletion_notice(mt) && !is_deleted(&deleted, mid, cid))
                .count() as i64
        })
        .unwrap_or(0)
    }

    /// Toàn bộ registry hội thoại đã lưu (đọc trên `read_conn`).
    pub fn conversations(&self) -> Vec<ConversationRow> {
        self.with_read(|conn| {
            let Ok(mut stmt) = conn.prepare_cached(
                "SELECT id, name, avatar, conv_type, hidden, muted, pinned, unread,
                        last_ts, last_msg_id, last_cli_msg_id, last_text, last_msg_type, updated_at,
                        COALESCE(last_seen_ts, 0), COALESCE(last_seen_msg_id, ''),
                        COALESCE(member_count, 0), COALESCE(member_avatars, '')
                 FROM conversations ORDER BY last_ts DESC, id ASC",
            ) else {
                return Vec::new();
            };
            let Ok(rows) = stmt.query_map([], |r| {
                let member_avatars_raw: String = r.get(17)?;
                let member_avatars: Vec<String> =
                    serde_json::from_str::<Vec<String>>(&member_avatars_raw)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty() && !s.ends_with("/default"))
                        .take(4)
                        .collect();
                Ok(ConversationRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    avatar: r.get(2)?,
                    conv_type: r.get(3)?,
                    hidden: r.get::<_, i64>(4)? != 0,
                    muted: r.get::<_, i64>(5)? != 0,
                    pinned: r.get::<_, i64>(6)? != 0,
                    unread: r.get(7)?,
                    last_ts: r.get(8)?,
                    last_msg_id: r.get(9)?,
                    last_cli_msg_id: r.get(10)?,
                    last_text: r.get(11)?,
                    last_msg_type: r.get(12)?,
                    updated_at: r.get(13)?,
                    last_seen_ts: r.get(14)?,
                    last_seen_msg_id: r.get(15)?,
                    member_count: r.get(16)?,
                    member_avatars,
                })
            }) else {
                return Vec::new();
            };
            rows.flatten().collect()
        })
        .unwrap_or_default()
    }

    /// Di trú tin đã lưu dưới `globalId` sang `uid` số (thread UI/DB dùng uid),
    /// đồng thời đổi `sender_uid` + tên người gửi, gán lại tin của chính mình, gộp đủ
    /// `conv_type`/`pinned`/`muted`/`last_msg_id` và cập nhật `local_files` & `conv_msg_status` (`[HIGH-05]`, `[MED-04]`).
    pub fn migrate_global_ids(&self, pairs: &[(String, String, String)], me_global: &str) {
        let Ok(mut conn) = self.lock() else { return };
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
            return;
        };
        let mut moved_msgs = 0usize;
        {
            let mut upd_tid = tx
                .prepare_cached("UPDATE messages SET thread_id=?1 WHERE thread_id=?2")
                .ok();
            let mut upd_sender_uid = tx
                .prepare_cached(
                    "UPDATE messages SET sender_uid=?1
                     WHERE sender_uid=?2 OR (sender_uid='' AND sender=?2)",
                )
                .ok();
            let mut upd_sender = tx
                .prepare_cached(
                    "UPDATE messages SET sender=?1 WHERE sender=?2 AND direction='them'",
                )
                .ok();
            let mut upd_lf_tid = tx
                .prepare_cached("UPDATE local_files SET thread_id=?1 WHERE thread_id=?2")
                .ok();
            let mut merge_msg_status = tx
                .prepare_cached(
                    "INSERT INTO conv_msg_status (thread_id, uid, seen_msg_id, deliver_msg_id, updated_ts)
                     SELECT ?1, uid, seen_msg_id, deliver_msg_id, updated_ts
                     FROM conv_msg_status WHERE thread_id = ?2
                     ON CONFLICT(thread_id, uid) DO UPDATE SET
                         seen_msg_id = MAX(conv_msg_status.seen_msg_id, excluded.seen_msg_id),
                         deliver_msg_id = MAX(conv_msg_status.deliver_msg_id, excluded.deliver_msg_id),
                         updated_ts = MAX(conv_msg_status.updated_ts, excluded.updated_ts)",
                )
                .ok();
            let mut del_msg_status = tx
                .prepare_cached("DELETE FROM conv_msg_status WHERE thread_id = ?1")
                .ok();
            let mut chk_conv = tx
                .prepare_cached("SELECT 1 FROM conversations WHERE id=?1 LIMIT 1")
                .ok();
            let mut upd_conv_id = tx
                .prepare_cached("UPDATE conversations SET id=?1 WHERE id=?2")
                .ok();
            let mut merge_conv = tx
                .prepare_cached(
                    "UPDATE conversations SET
                        name = CASE WHEN trim(name)='' THEN
                            COALESCE((SELECT name FROM conversations g WHERE g.id=?2), name)
                            ELSE name END,
                        avatar = CASE WHEN trim(avatar)='' THEN
                            COALESCE((SELECT avatar FROM conversations g WHERE g.id=?2), avatar)
                            ELSE avatar END,
                        conv_type = CASE WHEN conv_type='unknown' OR trim(conv_type)='' THEN
                            COALESCE((SELECT conv_type FROM conversations g WHERE g.id=?2), conv_type)
                            ELSE conv_type END,
                        last_text = CASE WHEN
                            COALESCE((SELECT last_ts FROM conversations g WHERE g.id=?2), 0) >= last_ts
                            AND trim(COALESCE((SELECT last_text FROM conversations g WHERE g.id=?2), '')) != '' THEN
                            COALESCE((SELECT last_text FROM conversations g WHERE g.id=?2), last_text)
                            ELSE last_text END,
                        last_msg_type = CASE WHEN
                            COALESCE((SELECT last_ts FROM conversations g WHERE g.id=?2), 0) >= last_ts
                            AND trim(COALESCE((SELECT last_msg_type FROM conversations g WHERE g.id=?2), '')) != '' THEN
                            COALESCE((SELECT last_msg_type FROM conversations g WHERE g.id=?2), last_msg_type)
                            ELSE last_msg_type END,
                        last_msg_id = CASE WHEN
                            (COALESCE((SELECT last_ts FROM conversations g WHERE g.id=?2), 0) >= last_ts
                             AND trim(COALESCE((SELECT last_msg_id FROM conversations g WHERE g.id=?2), '')) != '')
                            OR trim(last_msg_id) = '' THEN
                            COALESCE(NULLIF(trim((SELECT last_msg_id FROM conversations g WHERE g.id=?2)), ''), last_msg_id)
                            ELSE last_msg_id END,
                        last_cli_msg_id = CASE WHEN
                            (COALESCE((SELECT last_ts FROM conversations g WHERE g.id=?2), 0) >= last_ts
                             AND trim(COALESCE((SELECT last_cli_msg_id FROM conversations g WHERE g.id=?2), '')) != '')
                            OR trim(last_cli_msg_id) = '' THEN
                            COALESCE(NULLIF(trim((SELECT last_cli_msg_id FROM conversations g WHERE g.id=?2)), ''), last_cli_msg_id)
                            ELSE last_cli_msg_id END,
                        last_ts = MAX(last_ts,
                            COALESCE((SELECT last_ts FROM conversations g WHERE g.id=?2), 0)),
                        hidden = MAX(hidden,
                            COALESCE((SELECT hidden FROM conversations g WHERE g.id=?2), 0)),
                        pinned = MAX(pinned,
                            COALESCE((SELECT pinned FROM conversations g WHERE g.id=?2), 0)),
                        muted = MAX(muted,
                            COALESCE((SELECT muted FROM conversations g WHERE g.id=?2), 0))
                     WHERE id = ?1",
                )
                .ok();
            let mut del_conv = tx
                .prepare_cached("DELETE FROM conversations WHERE id=?1")
                .ok();

            for (gid, uid, name) in pairs {
                let gid = gid.trim();
                let uid = uid.trim();
                if gid.is_empty() {
                    continue;
                }
                if !uid.is_empty() {
                    if let Some(ref mut st) = upd_tid {
                        if let Ok(n) = st.execute(rusqlite::params![uid, gid]) {
                            moved_msgs += n;
                        }
                    }
                    if let Some(ref mut st) = upd_sender_uid {
                        let _ = st.execute(rusqlite::params![uid, gid]);
                    }
                }
                if !name.trim().is_empty() {
                    if let Some(ref mut st) = upd_sender {
                        let _ = st.execute(rusqlite::params![name.trim(), gid]);
                    }
                } else if !uid.is_empty() {
                    if let Some(ref mut st) = upd_sender {
                        let _ = st.execute(rusqlite::params![uid, gid]);
                    }
                }
                // Di trú bảng phụ thuộc `thread_id` và registry `conversations`.
                if !uid.is_empty() && uid != gid {
                    if let Some(ref mut st) = upd_lf_tid {
                        let _ = st.execute(rusqlite::params![uid, gid]);
                    }
                    if let Some(ref mut st) = merge_msg_status {
                        let _ = st.execute(rusqlite::params![uid, gid]);
                    }
                    if let Some(ref mut st) = del_msg_status {
                        let _ = st.execute(rusqlite::params![gid]);
                    }
                    let has_gid = chk_conv
                        .as_mut()
                        .and_then(|s| s.query_row(rusqlite::params![gid], |_| Ok(())).ok())
                        .is_some();
                    if has_gid {
                        let has_uid = chk_conv
                            .as_mut()
                            .and_then(|s| s.query_row(rusqlite::params![uid], |_| Ok(())).ok())
                            .is_some();
                        if !has_uid {
                            if let Some(ref mut st) = upd_conv_id {
                                let _ = st.execute(rusqlite::params![uid, gid]);
                            }
                        } else {
                            if let Some(ref mut st) = merge_conv {
                                let _ = st.execute(rusqlite::params![uid, gid]);
                            }
                            if let Some(ref mut st) = del_conv {
                                let _ = st.execute(rusqlite::params![gid]);
                            }
                        }
                    }
                }
            }
        }
        if !me_global.is_empty() {
            let me_uid_mapped = pairs
                .iter()
                .find(|(gid, _, _)| gid.trim() == me_global.trim())
                .map(|(_, uid, _)| uid.trim())
                .filter(|u| !u.is_empty())
                .unwrap_or("");
            let _ = tx.execute(
                "UPDATE messages SET direction='me', sender='', sender_uid=?2
                 WHERE sender=?1 OR sender_uid=?1",
                rusqlite::params![me_global, me_uid_mapped],
            );
            let _ = tx.execute(
                "UPDATE conversations SET conv_type='cloud' WHERE id=?1",
                rusqlite::params![me_global],
            );
            if !me_uid_mapped.is_empty() {
                let _ = tx.execute(
                    "UPDATE conversations SET conv_type='cloud' WHERE id=?1",
                    rusqlite::params![me_uid_mapped],
                );
            }
        }
        let _ = tx.commit();
        if moved_msgs > 0 {
            cleanup_duplicate_messages(&conn);
        }
    }

    /// Xoá toàn bộ tin nhắn, giữ đăng nhập/settings. Registry hội thoại giữ
    /// danh tính + cờ (ẩn/ghim/tắt tiếng) nhưng xoá preview vì tin đã bay.
    pub fn wipe_messages(&self) -> Result<(), String> {
        let conn = self.lock()?;
        conn.execute("DELETE FROM messages", [])
            .map_err(|e| e.to_string())?;
        let _ = conn.execute("INSERT INTO messages_fts(messages_fts) VALUES('delete-all')", []);
        let _ = conn.execute("DELETE FROM sqlite_sequence WHERE name='messages'", []);
        let _ = conn.execute(
            "UPDATE conversations SET last_text='', last_msg_type='', last_msg_id='',
                last_cli_msg_id='', last_ts=0, unread=0",
            [],
        );
        let _ = conn.execute("VACUUM", []);
        if let Ok(mut tg) = self.trashed_or_hidden_ids.lock() {
            tg.clear();
        }
        Ok(())
    }

    /// Xoá sạch toàn bộ dữ liệu theo tài khoản (logout-wipe `[HIGH-08]`):
    /// bao gồm `messages`, `messages_fts`, `settings`, `conversations`, `conv_msg_status`,
    /// `user_names`, `local_todos`, `sync_watermarks`, `reaction_actions`, `local_files`,
    /// `deleted_tombstones` và hai tập cache RAM `deleted_ids` / `trashed_or_hidden_ids`.
    pub fn wipe_all(&self) -> Result<(), String> {
        let conn = self.lock()?;
        conn.execute("DELETE FROM messages", [])
            .map_err(|e| e.to_string())?;
        let _ = conn.execute("INSERT INTO messages_fts(messages_fts) VALUES('delete-all')", []);
        conn.execute("DELETE FROM settings", [])
            .map_err(|e| e.to_string())?;
        let wallpaper_result = self.wipe_wallpapers();
        let _ = conn.execute("DELETE FROM conversations", []);
        let _ = conn.execute("DELETE FROM conv_msg_status", []);
        let _ = conn.execute("DELETE FROM user_names", []);
        let _ = conn.execute("DELETE FROM local_todos", []);
        let _ = conn.execute("DELETE FROM sync_watermarks", []);
        let _ = conn.execute("DELETE FROM reaction_actions", []);
        let _ = conn.execute("DELETE FROM local_files", []);
        let _ = conn.execute("DELETE FROM deleted_tombstones", []);
        let _ = conn.execute("DELETE FROM sqlite_sequence WHERE name='messages'", []);
        let _ = conn.execute("VACUUM", []);
        if let Ok(mut dg) = self.deleted_ids.lock() {
            dg.clear();
        }
        if let Ok(mut tg) = self.trashed_or_hidden_ids.lock() {
            tg.clear();
        }
        wallpaper_result
    }

    /// Gộp đơn điệu watermark `seen_msg_id` / `deliver_msg_id` của 1 người nhận trong hội thoại.
    pub fn upsert_msg_status(
        &self,
        thread_id: &str,
        uid: &str,
        seen_msg_id: i64,
        deliver_msg_id: i64,
        updated_ts: i64,
    ) {
        let tid = thread_id.trim();
        let uid = uid.trim();
        if tid.is_empty() || uid.is_empty() || uid == "0" || (seen_msg_id <= 0 && deliver_msg_id <= 0) {
            return;
        }
        let deliver_eff = deliver_msg_id.max(seen_msg_id);
        let Ok(conn) = self.lock() else {
            return;
        };
        let _ = conn.execute(
            "INSERT INTO conv_msg_status (thread_id, uid, seen_msg_id, deliver_msg_id, updated_ts)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(thread_id, uid) DO UPDATE SET
               seen_msg_id = MAX(seen_msg_id, excluded.seen_msg_id),
               deliver_msg_id = MAX(deliver_msg_id, excluded.deliver_msg_id),
               updated_ts = CASE
                 WHEN excluded.seen_msg_id > seen_msg_id OR excluded.deliver_msg_id > deliver_msg_id
                 THEN MAX(updated_ts, excluded.updated_ts)
                 ELSE updated_ts
               END",
            rusqlite::params![tid, uid, seen_msg_id.max(0), deliver_eff.max(0), updated_ts.max(0)],
        );
    }

    /// Danh sách watermark `(uid, seen_msg_id, deliver_msg_id, updated_ts)` đã lưu của hội thoại.
    pub fn list_msg_status(&self, thread_id: &str) -> Vec<(String, i64, i64, i64)> {
        self.with_read(|conn| {
            let Ok(mut stmt) = conn.prepare_cached(
                "SELECT uid, seen_msg_id, deliver_msg_id, updated_ts
                 FROM conv_msg_status WHERE thread_id = ?1
                 ORDER BY seen_msg_id DESC, deliver_msg_id DESC",
            ) else {
                return Vec::new();
            };
            let Ok(rows) = stmt.query_map(rusqlite::params![thread_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            }) else {
                return Vec::new();
            };
            rows.flatten().collect()
        })
        .unwrap_or_default()
    }

    /// Tra cứu `(name, avatar)` đã cache cục bộ cho 1 UID từ `conversations` + `user_names`.
    pub fn lookup_user_meta(&self, uid: &str) -> (String, String) {
        self.with_read(|conn| {
            let (mut name, avatar): (String, String) = conn
                .prepare_cached(
                    "SELECT COALESCE(name,''), COALESCE(avatar,'') FROM conversations WHERE id = ?1",
                )
                .and_then(|mut st| st.query_row(rusqlite::params![uid], |r| Ok((r.get(0)?, r.get(1)?))))
                .unwrap_or_default();
            if name.trim().is_empty() {
                if let Ok(n) = conn
                    .prepare_cached("SELECT name FROM user_names WHERE uid = ?1")
                    .and_then(|mut st| st.query_row(rusqlite::params![uid], |r| r.get::<_, String>(0)))
                {
                    if !n.trim().is_empty() {
                        name = n;
                    }
                }
            }
            (name, avatar)
        })
        .unwrap_or_default()
    }

    // -----------------------------------------------------------------------
    // Todo cục bộ (fallback khi board-wpa trả -69 trên tài khoản task.chat.zalo.me)
    // -----------------------------------------------------------------------

    pub fn todo_list_local(&self) -> Vec<Value> {
        self.with_read(|conn| {
            let Ok(mut stmt) = conn.prepare_cached(
                "SELECT id, content, done, thread_id, due_ms, created_at
                 FROM local_todos ORDER BY done ASC, created_at DESC LIMIT 100",
            ) else {
                return Vec::new();
            };
            let Ok(rows) = stmt.query_map([], |r| {
                let done = r.get::<_, i64>(2)? != 0;
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "content": r.get::<_, String>(1)?,
                    "status": if done { 2 } else { 0 },
                    "done": done,
                    "threadId": r.get::<_, String>(3)?,
                    "dueDate": r.get::<_, i64>(4)?,
                    "createdTime": r.get::<_, i64>(5)?,
                    "local": true,
                }))
            }) else {
                return Vec::new();
            };
            rows.flatten().collect()
        })
        .unwrap_or_default()
    }

    /// Quét các thẻ nhắc hẹn thật trong `messages` (`chat.ecard` có `action.open.reminder`)
    /// trên 3.000 tin mới nhất qua `read_conn` + `idx_messages_ts` (< 8ms, lọc bỏ hội thoại ẩn PIN).
    pub fn todo_list_from_chat_reminders(&self) -> Vec<Value> {
        let raw_rows: Vec<(String, String, String, i64)> = self
            .with_read(|conn| {
                let Ok(mut stmt) = conn.prepare_cached(
                    "SELECT m.thread_id, m.text, m.content, m.ts
                     FROM (
                         SELECT thread_id, text, content, ts, msg_type, hidden, trashed
                         FROM messages
                         ORDER BY ts DESC
                         LIMIT 3000
                     ) m
                     LEFT JOIN conversations c ON c.id = m.thread_id
                     WHERE COALESCE(m.hidden, 0) = 0
                       AND COALESCE(m.trashed, 0) = 0
                       AND COALESCE(c.hidden, 0) = 0
                       AND ((m.msg_type = 'chat.ecard' AND m.content LIKE '%action.open.reminder%')
                         OR (m.msg_type = 'webchat' AND m.content LIKE '%create_reminder%'))
                     LIMIT 50",
                ) else {
                    return Vec::new();
                };
                let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                }) else {
                    return Vec::new();
                };
                rows.flatten().collect()
            })
            .unwrap_or_default();
        let mut seen = std::collections::HashSet::<String>::new();
        let mut out = Vec::new();
        for (tid, text, content, ts) in raw_rows {
            let root = serde_json::from_str::<Value>(&content).unwrap_or(Value::Null);
            let mut title = root
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let mut due_ms = 0i64;
            let mut rem_id = String::new();
            if let Some(params_raw) = root.get("params") {
                let p_val = match params_raw {
                    Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
                    other => other.clone(),
                };
                if let Some(acts) = p_val.get("actions").and_then(Value::as_array) {
                    for a in acts {
                        if let Some(d_str) = a.get("data").and_then(Value::as_str) {
                            if let Ok(d_obj) = serde_json::from_str::<Value>(d_str) {
                                let inner = match d_obj.get("data") {
                                    Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
                                    Some(v) => v.clone(),
                                    None => d_obj,
                                };
                                if let Some(rid) = inner.get("reminderId").and_then(|x| {
                                    x.as_str().map(str::to_string).or_else(|| x.as_i64().map(|n| n.to_string()))
                                }) {
                                    if !rid.is_empty() {
                                        rem_id = rid;
                                    }
                                }
                                if let Some(st) = inner.get("startTime").and_then(Value::as_i64) {
                                    due_ms = st;
                                }
                                if title.is_empty() {
                                    if let Some(t) = inner.pointer("/params/title").and_then(Value::as_str) {
                                        title = t.trim().to_string();
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if title.is_empty() {
                title = text.trim().to_string();
            }
            if title.is_empty() {
                continue;
            }
            let id = if !rem_id.is_empty() {
                format!("rem-{rem_id}")
            } else {
                format!("rem-{ts}")
            };
            if !seen.insert(id.clone()) {
                continue;
            }
            out.push(serde_json::json!({
                "id": id,
                "content": title,
                "status": 0,
                "done": false,
                "threadId": tid,
                "dueDate": due_ms,
                "createdTime": ts,
                "kind": "reminder",
                "local": true,
            }));
        }
        out
    }

    pub fn todo_insert_local(&self, content: &str, due_ms: i64, thread_id: &str) -> Result<Value, String> {
        let conn = self.lock()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let id = format!("local-{now}");
        conn.execute(
            "INSERT INTO local_todos (id, content, done, thread_id, due_ms, created_at)
             VALUES (?1, ?2, 0, ?3, ?4, ?5)",
            rusqlite::params![id, content.trim(), thread_id, due_ms, now],
        )
        .map_err(|e| e.to_string())?;
        Ok(serde_json::json!({
            "id": id,
            "content": content.trim(),
            "status": 0,
            "done": false,
            "threadId": thread_id,
            "dueDate": due_ms,
            "createdTime": now,
            "local": true,
        }))
    }

    pub fn todo_toggle_local(&self, id: &str, done: bool) -> Result<(), String> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE local_todos SET done = ?1 WHERE id = ?2",
            rusqlite::params![if done { 1 } else { 0 }, id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn todo_delete_local(&self, id: &str) -> Result<(), String> {
        let conn = self.lock()?;
        conn.execute("DELETE FROM local_todos WHERE id = ?1", rusqlite::params![id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Tổng hợp các sự kiện thực tế từ lịch sử tin nhắn cục bộ để nạp vào màn Thông báo:
    /// - Nhắc hẹn (`chat.ecard` reminder / `create_reminder` / `local_todos`)
    /// - Cuộc gọi nhỡ & cuộc gọi gần đây (`chat.recommended` `recommened.calltime`)
    /// - Bình chọn nhóm (`group.poll`)
    /// - Kết bạn mới (`templateId=16321` / `new_friend`)
    /// - Tin nhắc tên (`@All` hoặc `@<my_name>`)
    pub fn recent_activity_events(&self, my_name: &str, limit: usize) -> Vec<Value> {
        let mut out: Vec<Value> = Vec::new();
        let mut seen = std::collections::HashSet::<String>::new();
        let owner_uid_opt = self.current_owner_uid();
        let hidden_tids: std::collections::HashSet<String> = self
            .with_read(|conn| {
                conn.prepare_cached("SELECT id FROM conversations WHERE COALESCE(hidden, 0) != 0")
                    .ok()
                    .and_then(|mut st| {
                        st.query_map([], |r| r.get::<_, String>(0))
                            .ok()
                            .map(|rows| rows.flatten().collect())
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();

        // 1) Nhắc hẹn cục bộ & nhắc hẹn từ chat (ẩn tuyệt đối hội thoại khoá PIN `[CRIT-05]`).
        for rem in self
            .todo_list_local()
            .into_iter()
            .chain(self.todo_list_from_chat_reminders())
        {
            let tid = rem
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !tid.is_empty() && hidden_tids.contains(&tid) {
                continue;
            }
            let id = rem.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let title = rem
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if id.is_empty() || title.is_empty() || !seen.insert(format!("rem:{id}")) {
                continue;
            }
            let due = rem.get("dueDate").and_then(Value::as_i64).unwrap_or(0);
            let ts = rem
                .get("createdTime")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(due);
            let done = rem.get("done").and_then(Value::as_bool).unwrap_or(false);
            out.push(serde_json::json!({
                "id": id,
                "kind": "reminder",
                "thread_id": tid,
                "msg_id": "",
                "cli_id": "",
                "sender": "",
                "title": title,
                "body": if due > 0 { "Nhắc hẹn" } else { "Ghi chú nhắc việc" },
                "ts": ts,
                "due_ts": due,
                "missed": false,
                "done": done,
            }));
        }

        // 2) Quét nhanh trên `read_conn` (lọc `COALESCE(c.hidden, 0) = 0` và khớp cả `mentions[].uid` `[MED-05]`):
        let _ = self.with_read(|conn| {
            let my_uid = owner_uid_opt.clone().unwrap_or_else(|| {
                conn.prepare_cached("SELECT value FROM settings WHERE key = 'account_uid'")
                    .and_then(|mut st| st.query_row([], |r| r.get::<_, String>(0)))
                    .unwrap_or_default()
            });
            let me_low = my_name.trim().to_lowercase();
            let me_folded = fold_vi_diacritics(&me_low);
            if let Ok(mut stmt) = conn.prepare_cached(
                "SELECT m.thread_id, COALESCE(m.msg_id, ''), COALESCE(m.cli_msg_id, ''),
                        COALESCE(m.sender, ''), COALESCE(m.text, ''), m.ts, m.direction,
                        COALESCE(m.content, '')
                 FROM messages m
                 LEFT JOIN conversations c ON c.id = m.thread_id
                 WHERE instr(m.text, '@') > 0
                   AND COALESCE(m.trashed, 0) = 0
                   AND COALESCE(m.hidden, 0) = 0
                   AND COALESCE(c.hidden, 0) = 0
                 ORDER BY m.ts DESC
                 LIMIT 300",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    let dir: String = r.get::<_, String>(6).unwrap_or_default();
                    let is_self = matches!(dir.as_str(), "me" | "out" | "self");
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        is_self,
                        r.get::<_, String>(7)?,
                    ))
                }) {
                    for (tid, mid, cid, sender, text, ts, is_self, content) in rows.flatten() {
                        if is_self {
                            continue;
                        }
                        let low = text.to_lowercase();
                        let folded = fold_vi_diacritics(&low);
                        let mentioned = low.contains("@all")
                            || folded.contains("@tat ca")
                            || content_mentions_uid(&content, &my_uid)
                            || (!me_low.is_empty()
                                && (low.contains(&format!("@{me_low}"))
                                    || folded.contains(&format!("@{me_folded}"))));
                        if mentioned {
                            let key = format!("mention:{tid}:{ts}");
                            if !seen.insert(key.clone()) {
                                continue;
                            }
                            out.push(serde_json::json!({
                                "id": key,
                                "kind": "activity",
                                "thread_id": tid,
                                "msg_id": mid,
                                "cli_id": cid,
                                "sender": sender,
                                "title": "Đã nhắc đến bạn",
                                "body": text.trim().chars().take(120).collect::<String>(),
                                "ts": ts,
                                "due_ts": 0,
                                "missed": false,
                                "done": false,
                            }));
                        }
                    }
                }
            }

            if let Ok(mut stmt) = conn.prepare_cached(
                "SELECT m.thread_id, COALESCE(m.msg_id, ''), COALESCE(m.cli_msg_id, ''),
                        COALESCE(m.sender, ''), COALESCE(m.text, ''), COALESCE(m.msg_type, ''),
                        COALESCE(m.content, ''), m.ts, m.direction
                 FROM (
                     SELECT thread_id, msg_id, cli_msg_id, sender, text, msg_type, content, ts, direction, trashed, hidden
                     FROM messages
                     ORDER BY ts DESC
                     LIMIT 2500
                 ) m
                 LEFT JOIN conversations c ON c.id = m.thread_id
                 WHERE COALESCE(m.trashed, 0) = 0
                   AND COALESCE(m.hidden, 0) = 0
                   AND COALESCE(c.hidden, 0) = 0
                   AND m.msg_type IN ('chat.recommended', 'group.poll', 'chat.webcontent')",
            ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                let dir: String = r.get::<_, String>(8).unwrap_or_default();
                let is_self = matches!(dir.as_str(), "me" | "out" | "self");
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)?,
                    is_self,
                ))
            }) {
                for (tid, mid, cid, sender, text, mtype, content, ts, is_self) in rows.flatten() {
                    let low_c = content.to_ascii_lowercase();
                    let is_call_rec = mtype == "chat.recommended"
                        && (low_c.contains("recommened.calltime")
                            || low_c.contains("recommened.groupcall")
                            || low_c.contains("recommened.misscall")
                            || low_c.contains("recommened.calling")
                            || low_c.contains("recommened.receivecall"));
                    if is_call_rec {
                        let root = serde_json::from_str::<Value>(&content).unwrap_or(Value::Null);
                        let p = match root.get("params") {
                            Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
                            Some(v) => v.clone(),
                            None => Value::Null,
                        };
                        let dur = p
                            .get("duration")
                            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                            .unwrap_or(0);
                        let ctype = p
                            .get("callType")
                            .or_else(|| p.get("calltype"))
                            .or_else(|| p.get("type"))
                            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                            .unwrap_or(0);
                        let is_group_call = low_c.contains("recommened.groupcall") || low_c.contains("group");
                        let is_video = matches!(ctype, 1 | 2 | 3 | 4 | 6) || low_c.contains("video");
                        let missed = low_c.contains("recommened.misscall")
                            || (dur <= 0 && !is_self && !is_group_call);
                        // Chỉ đẩy cuộc gọi NHỠ vào trung tâm Thông báo — các cuộc gọi đã nghe/tự gọi
                        // đã có lịch sử trong khung chat, tránh làm phình số lượng thông báo sau mỗi lần gọi.
                        if !missed {
                            continue;
                        }
                        let key = format!("call:{tid}:{ts}");
                        if !seen.insert(key.clone()) {
                            continue;
                        }
                        let title = if missed {
                            if is_video { "Cuộc gọi video nhỡ" } else { "Cuộc gọi thoại nhỡ" }
                        } else if is_group_call {
                            if is_video { "Cuộc gọi video nhóm" } else { "Cuộc gọi nhóm" }
                        } else if is_video {
                            "Cuộc gọi video"
                        } else {
                            "Cuộc gọi thoại"
                        };
                        let body = if dur > 0 {
                            let m = dur / 60;
                            let s = dur % 60;
                            if m > 0 { format!("Thời lượng {m}p {s:02}s") } else { format!("Thời lượng {s}s") }
                        } else if is_self {
                            "Đã huỷ / Không trả lời".to_string()
                        } else {
                            "Nhấn để mở hội thoại".to_string()
                        };
                        out.push(serde_json::json!({
                            "id": key,
                            "kind": "call",
                            "thread_id": tid,
                            "msg_id": mid,
                            "cli_id": cid,
                            "sender": sender,
                            "title": title,
                            "body": body,
                            "ts": ts,
                            "due_ts": 0,
                            "missed": missed,
                            "done": false,
                        }));
                    } else if mtype == "group.poll" {
                        let root = serde_json::from_str::<Value>(&content).unwrap_or(Value::Null);
                        let q = root
                            .get("question")
                            .or_else(|| root.pointer("/data/question"))
                            .and_then(Value::as_str)
                            .unwrap_or(text.trim())
                            .trim()
                            .to_string();
                        let pid = root
                            .get("poll_id")
                            .or_else(|| root.get("pollId"))
                            .and_then(|x| x.as_i64().map(|n| n.to_string()).or_else(|| x.as_str().map(str::to_string)))
                            .unwrap_or_else(|| ts.to_string());
                        let key = format!("poll:{tid}:{pid}");
                        if q.is_empty() || !seen.insert(key.clone()) {
                            continue;
                        }
                        out.push(serde_json::json!({
                            "id": key,
                            "kind": "activity",
                            "thread_id": tid,
                            "msg_id": mid,
                            "cli_id": cid,
                            "sender": sender,
                            "title": "Bình chọn nhóm",
                            "body": q,
                            "ts": ts,
                            "due_ts": 0,
                            "missed": false,
                            "done": false,
                        }));
                    } else if mtype == "chat.webcontent"
                        && (content.contains("templateId=16321")
                            || (content.contains("friend_uid")
                                && !crate::rich::text_looks_birthday(&text)
                                && !crate::rich::text_looks_birthday(&content)))
                    {
                        let key = format!("nf:{tid}:{ts}");
                        if !seen.insert(key.clone()) {
                            continue;
                        }
                        let body = if text.trim().is_empty() {
                            "Hai bạn đã trở thành bạn bè".to_string()
                        } else {
                            text.trim().to_string()
                        };
                        out.push(serde_json::json!({
                            "id": key,
                            "kind": "friend",
                            "thread_id": tid,
                            "msg_id": mid,
                            "cli_id": cid,
                            "sender": sender,
                            "title": "Kết bạn mới",
                            "body": body,
                            "ts": ts,
                            "due_ts": 0,
                            "missed": false,
                            "done": false,
                        }));
                    }
                }
            }
        }
        });

        out.sort_by(|a, b| {
            let ta = a.get("ts").and_then(Value::as_i64).unwrap_or(0);
            let tb = b.get("ts").and_then(Value::as_i64).unwrap_or(0);
            tb.cmp(&ta)
        });
        out.truncate(limit);
        out
    }

    // -----------------------------------------------------------------------
    // Ẩn tin nhắn & Thùng rác cục bộ (hỗ trợ "Mở mắt xem tin đã ẩn")
    // -----------------------------------------------------------------------

    pub fn set_message_hidden(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
        ts: i64,
        hidden: bool,
    ) -> Result<usize, String> {
        let conn = self.lock()?;
        let flag = if hidden { 1 } else { 0 };
        let mut updated = 0usize;
        if valid_msg_id(Some(msg_id)).is_some() || valid_msg_id(Some(cli_msg_id)).is_some() {
            let row_ids = find_message_rowids_by_ids(&conn, msg_id, cli_msg_id);
            for rid in row_ids {
                updated += conn
                    .execute(
                        "UPDATE messages SET hidden = ?1 WHERE id = ?2 AND thread_id = ?3",
                        rusqlite::params![flag, rid, thread_id],
                    )
                    .map_err(|e| e.to_string())?;
            }
        }
        if updated == 0 && ts > 0 {
            updated = conn
                .execute(
                    "UPDATE messages SET hidden = ?1 WHERE thread_id = ?2 AND ts = ?3",
                    rusqlite::params![flag, thread_id, ts],
                )
                .map_err(|e| e.to_string())?;
        }
        if updated > 0 {
            refresh_conversation_last_in_conn(&conn, thread_id);
            if let Ok(mut tg) = self.trashed_or_hidden_ids.lock() {
                *tg = load_trashed_or_hidden_from_conn(&conn);
            }
        }
        Ok(updated)
    }

    pub fn set_message_trashed(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
        ts: i64,
        trashed: bool,
    ) -> Result<usize, String> {
        let conn = self.lock()?;
        let flag = if trashed { 1 } else { 0 };
        let mut updated = 0usize;
        if valid_msg_id(Some(msg_id)).is_some() || valid_msg_id(Some(cli_msg_id)).is_some() {
            let row_ids = find_message_rowids_by_ids(&conn, msg_id, cli_msg_id);
            for rid in row_ids {
                updated += conn
                    .execute(
                        "UPDATE messages SET trashed = ?1 WHERE id = ?2 AND thread_id = ?3",
                        rusqlite::params![flag, rid, thread_id],
                    )
                    .map_err(|e| e.to_string())?;
            }
        }
        if updated == 0 && ts > 0 {
            updated = conn
                .execute(
                    "UPDATE messages SET trashed = ?1 WHERE thread_id = ?2 AND ts = ?3",
                    rusqlite::params![flag, thread_id, ts],
                )
                .map_err(|e| e.to_string())?;
        }
        if updated > 0 {
            refresh_conversation_last_in_conn(&conn, thread_id);
            if let Ok(mut tg) = self.trashed_or_hidden_ids.lock() {
                *tg = load_trashed_or_hidden_from_conn(&conn);
            }
        }
        Ok(updated)
    }

    /// Xoá vĩnh viễn một tin nhắn đang nằm trong Thùng rác (`trashed = 1`), ghi tombstone để đồng bộ
    /// server không khôi phục ngược lại bản ghi đã xoá hẳn.
    pub fn permanently_delete_trashed_message(
        &self,
        thread_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
        ts: i64,
    ) -> Result<usize, String> {
        let has_valid_id = |s: &str| {
            let t = s.trim();
            !t.is_empty() && t != "0"
        };
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut target_rows: Vec<(i64, String, String, String, i64)> = Vec::new();
        {
            if has_valid_id(msg_id) || has_valid_id(cli_msg_id) {
                let row_ids = find_message_rowids_by_ids(&tx, msg_id, cli_msg_id);
                let mut st = tx
                    .prepare_cached(
                        "SELECT id, thread_id, COALESCE(msg_id,''), COALESCE(cli_msg_id,''), COALESCE(ts,0)
                         FROM messages WHERE id = ?1 AND thread_id = ?2 AND COALESCE(trashed, 0) = 1",
                    )
                    .map_err(|e| e.to_string())?;
                for rid in row_ids {
                    if let Ok(row) = st.query_row(rusqlite::params![rid, thread_id], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    }) {
                        target_rows.push(row);
                    }
                }
            }
            if target_rows.is_empty() && ts > 0 {
                let mut st = tx
                    .prepare_cached(
                        "SELECT id, thread_id, COALESCE(msg_id,''), COALESCE(cli_msg_id,''), COALESCE(ts,0)
                         FROM messages WHERE thread_id = ?1 AND ts = ?2 AND COALESCE(trashed, 0) = 1",
                    )
                    .map_err(|e| e.to_string())?;
                let rows = st
                    .query_map(rusqlite::params![thread_id, ts], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    })
                    .map_err(|e| e.to_string())?;
                for r in rows.flatten() {
                    target_rows.push(r);
                }
            }
        }
        if target_rows.is_empty() {
            return Ok(0);
        }
        let mut tombstones: Vec<String> = Vec::new();
        let mut removed = 0usize;
        {
            let mut st_del = tx
                .prepare_cached("DELETE FROM messages WHERE id = ?1")
                .map_err(|e| e.to_string())?;
            for (rid, tid, mid, cid, rts) in &target_rows {
                let deleted = st_del
                    .execute(rusqlite::params![rid])
                    .map_err(|e| e.to_string())?;
                if deleted > 0 {
                    removed += deleted;
                    let tid_t = tid.trim();
                    let mid_t = mid.trim();
                    let cid_t = cid.trim();
                    if !tid_t.is_empty() && *rts > 0 {
                        tombstones.push(format!("ts:{tid_t}:{rts}"));
                    }
                    if !mid_t.is_empty() && mid_t != "0" {
                        tombstones.push(mid_t.to_string());
                    }
                    if !cid_t.is_empty() && cid_t != "0" {
                        tombstones.push(cid_t.to_string());
                    }
                }
            }
        }
        let pruned = if tombstones.is_empty() {
            false
        } else {
            record_deleted_tombstones_in_conn(&tx, &tombstones)
        };
        refresh_conversation_last_in_conn(&tx, thread_id);
        tx.commit().map_err(|e| e.to_string())?;

        if !tombstones.is_empty() {
            if let Ok(mut dg) = self.deleted_ids.lock() {
                if pruned || dg.len() + tombstones.len() > MAX_DELETED_TOMBSTONES {
                    *dg = load_deleted_ids_from_conn(&conn);
                } else {
                    for id in tombstones {
                        dg.insert(id);
                    }
                }
            }
        }
        if let Ok(mut tg) = self.trashed_or_hidden_ids.lock() {
            *tg = load_trashed_or_hidden_from_conn(&conn);
        }
        Ok(removed)
    }

    /// Dọn sạch toàn bộ tin nhắn đang nằm trong Thùng rác (`trashed = 1`) thuộc các hội thoại không khoá PIN
    /// (tuyệt đối giữ nguyên tin nhắn ẩn `hidden = 1` và hội thoại ẩn).
    pub fn clear_all_trashed_messages(&self) -> Result<usize, String> {
        let mut conn = self.lock()?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let target_rows: Vec<(i64, String, String, String, i64)> = {
            let mut st = tx
                .prepare_cached(
                    "SELECT m.id, m.thread_id, COALESCE(m.msg_id,''), COALESCE(m.cli_msg_id,''), COALESCE(m.ts,0)
                     FROM messages m
                     LEFT JOIN conversations c ON c.id = m.thread_id
                     WHERE COALESCE(m.trashed, 0) = 1
                       AND COALESCE(m.hidden, 0) = 0
                       AND COALESCE(c.hidden, 0) = 0",
                )
                .map_err(|e| e.to_string())?;
            let mapped = st
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            mapped.flatten().collect()
        };
        if target_rows.is_empty() {
            return Ok(0);
        }
        let mut tombstones: Vec<String> = Vec::new();
        let mut touched_threads: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut removed = 0usize;
        {
            let mut st_del = tx
                .prepare_cached("DELETE FROM messages WHERE id = ?1")
                .map_err(|e| e.to_string())?;
            for (rid, tid, mid, cid, rts) in &target_rows {
                let deleted = st_del
                    .execute(rusqlite::params![rid])
                    .map_err(|e| e.to_string())?;
                if deleted > 0 {
                    removed += deleted;
                    touched_threads.insert(tid.clone());
                    let tid_t = tid.trim();
                    let mid_t = mid.trim();
                    let cid_t = cid.trim();
                    if !tid_t.is_empty() && *rts > 0 {
                        tombstones.push(format!("ts:{tid_t}:{rts}"));
                    }
                    if !mid_t.is_empty() && mid_t != "0" {
                        tombstones.push(mid_t.to_string());
                    }
                    if !cid_t.is_empty() && cid_t != "0" {
                        tombstones.push(cid_t.to_string());
                    }
                }
            }
        }
        let pruned = if tombstones.is_empty() {
            false
        } else {
            record_deleted_tombstones_in_conn(&tx, &tombstones)
        };
        for tid in &touched_threads {
            refresh_conversation_last_in_conn(&tx, tid);
        }
        tx.commit().map_err(|e| e.to_string())?;

        if !tombstones.is_empty() {
            if let Ok(mut dg) = self.deleted_ids.lock() {
                if pruned || dg.len() + tombstones.len() > MAX_DELETED_TOMBSTONES {
                    *dg = load_deleted_ids_from_conn(&conn);
                } else {
                    for id in tombstones {
                        dg.insert(id);
                    }
                }
            }
        }
        if let Ok(mut tg) = self.trashed_or_hidden_ids.lock() {
            *tg = load_trashed_or_hidden_from_conn(&conn);
        }
        Ok(removed)
    }

    /// Liệt kê các tin nhắn đã ẩn hoặc nằm trong thùng rác trên toàn app
    /// (ẩn tuyệt đối các hội thoại đang khoá PIN `COALESCE(c.hidden, 0) = 0` `[CRIT-05]`).
    pub fn list_hidden_or_trashed_messages(&self, limit: usize) -> Vec<Value> {
        let lim = (limit.max(1)) as i64;
        self.with_read(|conn| -> Vec<Value> {
            let Ok(mut stmt) = conn.prepare_cached(
                "SELECT m.thread_id, COALESCE(c.name, m.thread_id), m.direction, COALESCE(m.sender,''),
                        m.text, m.ts, COALESCE(m.msg_id,''), COALESCE(m.cli_msg_id,''),
                        COALESCE(m.hidden,0), COALESCE(m.trashed,0),
                        COALESCE(m.msg_type,'webchat'), COALESCE(m.content,'')
                 FROM (
                     SELECT id FROM (
                         SELECT m1.id AS id FROM messages m1
                         LEFT JOIN conversations c1 ON c1.id = m1.thread_id
                         WHERE m1.hidden = 1 AND COALESCE(c1.hidden, 0) = 0
                         ORDER BY m1.ts DESC LIMIT ?1
                     )
                     UNION
                     SELECT id FROM (
                         SELECT m2.id AS id FROM messages m2
                         LEFT JOIN conversations c2 ON c2.id = m2.thread_id
                         WHERE m2.trashed = 1 AND COALESCE(c2.hidden, 0) = 0
                         ORDER BY m2.ts DESC LIMIT ?1
                     )
                 ) pick
                 JOIN messages m ON m.id = pick.id
                 LEFT JOIN conversations c ON c.id = m.thread_id
                 WHERE COALESCE(c.hidden, 0) = 0
                 ORDER BY m.ts DESC LIMIT ?1",
            ) else {
                return Vec::new();
            };
            let Ok(rows) = stmt.query_map(rusqlite::params![lim], |r| {
                let msg_type: String = r.get(10)?;
                let recalled = msg_type == "chat.undo" || msg_type == "recall";
                Ok(serde_json::json!({
                    "thread_id": r.get::<_, String>(0)?,
                    "thread_name": r.get::<_, String>(1)?,
                    "mine": r.get::<_, String>(2)? == "me",
                    "sender": r.get::<_, String>(3)?,
                    "text": r.get::<_, String>(4)?,
                    "ts": r.get::<_, i64>(5)?,
                    "msg_id": r.get::<_, String>(6)?,
                    "cli_msg_id": r.get::<_, String>(7)?,
                    "hidden": r.get::<_, i64>(8)? != 0,
                    "trashed": r.get::<_, i64>(9)? != 0,
                    "recalled": recalled,
                    "msg_type": msg_type,
                    "content": r.get::<_, String>(11)?,
                }))
            }) else {
                return Vec::new();
            };
            rows.flatten().collect()
        })
        .unwrap_or_default()
    }

    /// Phân trang lazy-load danh sách tin nhắn thu hồi đã lưu được nội dung trước khi bị gỡ
    /// (ẩn tuyệt đối các hội thoại đang khoá PIN `COALESCE(c.hidden, 0) = 0` `[CRIT-05]`).
    pub fn list_recalled_messages_page(
        &self,
        before_ts: Option<i64>,
        limit: usize,
    ) -> (Vec<Value>, usize) {
        let lim = (limit.max(1)) as i64;
        self.with_read(|conn| -> (Vec<Value>, usize) {
        const CAPTURED_RECALL_WHERE: &str = "m.msg_type IN ('chat.undo', 'recall')
                   AND COALESCE(m.trashed,0) = 0
                   AND COALESCE(m.hidden,0) = 0
                   AND COALESCE(c.hidden,0) = 0
                   AND (
                       COALESCE(m.content,'') LIKE '%\"orig_text\"%'
                       OR COALESCE(m.content,'') LIKE '%\"orig_content\"%'
                       OR COALESCE(m.content,'') LIKE '%\"orig_type\"%'
                       OR (TRIM(COALESCE(m.text,'')) != '' AND TRIM(m.text) != 'Tin nhắn đã được thu hồi')
                   )";
        let count_sql = format!(
            "SELECT COUNT(*) FROM messages m
             LEFT JOIN conversations c ON c.id = m.thread_id
             WHERE {CAPTURED_RECALL_WHERE}"
        );
        let total: usize = conn
            .query_row(&count_sql, [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize;

        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Value> {
            let msg_type: String = r.get(10)?;
            Ok(serde_json::json!({
                "thread_id": r.get::<_, String>(0)?,
                "thread_name": r.get::<_, String>(1)?,
                "mine": r.get::<_, String>(2)? == "me",
                "sender": r.get::<_, String>(3)?,
                "text": r.get::<_, String>(4)?,
                "ts": r.get::<_, i64>(5)?,
                "msg_id": r.get::<_, String>(6)?,
                "cli_msg_id": r.get::<_, String>(7)?,
                "hidden": r.get::<_, i64>(8)? != 0,
                "trashed": r.get::<_, i64>(9)? != 0,
                "recalled": true,
                "msg_type": msg_type,
                "content": r.get::<_, String>(11)?,
            }))
        };

        let items = if let Some(bts) = before_ts {
            let sql = format!(
                "SELECT m.thread_id, COALESCE(c.name, m.thread_id), m.direction, COALESCE(m.sender,''),
                        m.text, m.ts, COALESCE(m.msg_id,''), COALESCE(m.cli_msg_id,''),
                        COALESCE(m.hidden,0), COALESCE(m.trashed,0),
                        COALESCE(m.msg_type,'chat.undo'), COALESCE(m.content,'')
                 FROM messages m
                 LEFT JOIN conversations c ON c.id = m.thread_id
                 WHERE {CAPTURED_RECALL_WHERE}
                   AND m.ts < ?1
                 ORDER BY m.ts DESC LIMIT ?2"
            );
            let Ok(mut stmt) = conn.prepare_cached(&sql) else {
                return (Vec::new(), total);
            };
            let Ok(rows) = stmt.query_map(rusqlite::params![bts, lim], map_row) else {
                return (Vec::new(), total);
            };
            rows.flatten().collect()
        } else {
            let sql = format!(
                "SELECT m.thread_id, COALESCE(c.name, m.thread_id), m.direction, COALESCE(m.sender,''),
                        m.text, m.ts, COALESCE(m.msg_id,''), COALESCE(m.cli_msg_id,''),
                        COALESCE(m.hidden,0), COALESCE(m.trashed,0),
                        COALESCE(m.msg_type,'chat.undo'), COALESCE(m.content,'')
                 FROM messages m
                 LEFT JOIN conversations c ON c.id = m.thread_id
                 WHERE {CAPTURED_RECALL_WHERE}
                 ORDER BY m.ts DESC LIMIT ?1"
            );
            let Ok(mut stmt) = conn.prepare_cached(&sql) else {
                return (Vec::new(), total);
            };
            let Ok(rows) = stmt.query_map(rusqlite::params![lim], map_row) else {
                return (Vec::new(), total);
            };
            rows.flatten().collect()
        };
        (items, total)
        })
        .unwrap_or_else(|_| (Vec::new(), 0))
    }

    /// Thống kê lịch sử tương tác theo từng hội thoại (chạy trên `read_conn`).
    pub fn thread_interaction_stats(&self) -> Vec<ThreadInteractionStat> {
        self.with_read(|conn| {
            let Ok(mut stmt) = conn.prepare_cached(
                "SELECT thread_id,
                        COUNT(*) AS total_msgs,
                        SUM(CASE WHEN direction = 'me' THEN 1 ELSE 0 END) AS my_msgs,
                        MAX(ts) AS last_ts,
                        MIN(ts) AS first_ts,
                        COALESCE(MAX(CASE WHEN direction = 'me' THEN ts END), 0) AS last_my_ts
                 FROM messages
                 WHERE COALESCE(trashed, 0) = 0
                 GROUP BY thread_id",
            ) else {
                return Vec::new();
            };
            let Ok(rows) = stmt.query_map([], |r| {
                let total: i64 = r.get(1)?;
                let my: i64 = r.get(2)?;
                Ok(ThreadInteractionStat {
                    thread_id: r.get(0)?,
                    total_msgs: total,
                    my_msgs: my,
                    other_msgs: (total - my).max(0),
                    last_ts: r.get(3)?,
                    first_ts: r.get(4)?,
                    last_my_ts: r.get(5)?,
                })
            }) else {
                return Vec::new();
            };
            rows.flatten().collect()
        })
        .unwrap_or_default()
    }

    /// Ghi hoặc cập nhật chỉ mục 1 tệp/media đã lưu trong kho nội bộ của tài khoản (`local_files`).
    pub fn upsert_local_file(&self, row: &LocalFileRow) {
        let Ok(conn) = self.lock() else {
            return;
        };
        let _ = conn.execute(
            "INSERT INTO local_files (file_key, thread_id, msg_id, kind, file_name, local_path, size_bytes, downloaded_at, last_accessed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(file_key) DO UPDATE SET
                 thread_id = CASE WHEN excluded.thread_id != '' THEN excluded.thread_id ELSE local_files.thread_id END,
                 msg_id = CASE WHEN excluded.msg_id != '' THEN excluded.msg_id ELSE local_files.msg_id END,
                 kind = excluded.kind,
                 file_name = excluded.file_name,
                 local_path = excluded.local_path,
                 size_bytes = excluded.size_bytes,
                 last_accessed_at = excluded.last_accessed_at",
            rusqlite::params![
                row.file_key,
                row.thread_id,
                row.msg_id,
                row.kind,
                row.file_name,
                row.local_path,
                row.size_bytes as i64,
                row.downloaded_at,
                row.last_accessed_at,
            ],
        );
    }

    /// Tra cứu chỉ đọc (`with_read`, 0% ghi trên mỗi lượt đọc `[MED-07]`) bản ghi tệp cục bộ theo `file_key`.
    pub fn lookup_local_file(&self, file_key: &str) -> Option<LocalFileRow> {
        if file_key.trim().is_empty() {
            return None;
        }
        let row = self
            .with_read(|conn| {
                conn.prepare_cached(
                    "SELECT file_key, thread_id, msg_id, kind, file_name, local_path, size_bytes, downloaded_at, last_accessed_at
                     FROM local_files WHERE file_key = ?1",
                )
                .and_then(|mut st| {
                    st.query_row(rusqlite::params![file_key], |r| {
                        Ok(LocalFileRow {
                            file_key: r.get(0)?,
                            thread_id: r.get(1)?,
                            msg_id: r.get(2)?,
                            kind: r.get(3)?,
                            file_name: r.get(4)?,
                            local_path: r.get(5)?,
                            size_bytes: r.get::<_, i64>(6)?.max(0) as u64,
                            downloaded_at: r.get(7)?,
                            last_accessed_at: r.get(8)?,
                        })
                    })
                })
                .ok()
            })
            .ok()
            .flatten()?;
        let p = Path::new(&row.local_path);
        let exists = if row.kind == "folder" {
            p.is_dir()
        } else {
            p.is_file()
        };
        if !row.local_path.is_empty() && exists {
            Some(row)
        } else {
            None
        }
    }

    /// Xoá entry cache hỏng trong `local_files` (#84): file rác/0-byte đã được ghi
    /// chỉ mục trước đây sẽ được bỏ khỏi chỉ mục để `save_for_thread` tải lại.
    pub fn delete_local_file_entry(&self, file_key: &str) {
        if file_key.trim().is_empty() {
            return;
        }
        let Ok(conn) = self.lock() else {
            return;
        };
        let _ = conn.execute("DELETE FROM local_files WHERE file_key = ?1", [file_key]);
    }

    /// Liệt kê toàn bộ tệp cục bộ của tài khoản hiện tại (phục vụ thống kê dung lượng).
    /// Ưu tiên `try_lock` trên `bg_read_conn` để không bao giờ bị kẹt chờ tác vụ nền nặng
    /// (vd `backfill_cached_sender_names`), fallback sang `read_conn` (bảng `local_files` nhỏ, < 1ms).
    pub fn list_local_files(&self) -> Vec<LocalFileRow> {
        let query = |conn: &rusqlite::Connection| -> Vec<LocalFileRow> {
            let Ok(mut stmt) = conn.prepare_cached(
                "SELECT file_key, thread_id, msg_id, kind, file_name, local_path, size_bytes, downloaded_at, last_accessed_at
                 FROM local_files ORDER BY downloaded_at DESC",
            ) else {
                return Vec::new();
            };
            let Ok(rows) = stmt.query_map([], |r| {
                Ok(LocalFileRow {
                    file_key: r.get(0)?,
                    thread_id: r.get(1)?,
                    msg_id: r.get(2)?,
                    kind: r.get(3)?,
                    file_name: r.get(4)?,
                    local_path: r.get(5)?,
                    size_bytes: r.get::<_, i64>(6)?.max(0) as u64,
                    downloaded_at: r.get(7)?,
                    last_accessed_at: r.get(8)?,
                })
            }) else {
                return Vec::new();
            };
            rows.flatten().collect()
        };
        if let Ok(bg) = self.bg_read_conn.try_lock() {
            if let Some(bc) = bg.as_ref() {
                return query(bc);
            }
        }
        self.with_read(query).unwrap_or_default()
    }

    /// Xoá chỉ mục tệp cục bộ theo danh sách hội thoại + phạm vi (`None` = tất cả,
    /// `Some("images")` = ảnh/video, `Some("files")` = tệp), bọc trong 1 transaction `Immediate`.
    pub fn delete_local_files_for_threads(
        &self,
        thread_ids: &[String],
        kind_filter: Option<&str>,
        only_under_dir: Option<&Path>,
    ) -> Vec<(String, u64)> {
        if thread_ids.is_empty() {
            return Vec::new();
        }
        let Ok(mut conn) = self.lock() else {
            return Vec::new();
        };
        let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let query = match kind_filter {
            Some("images") => {
                "SELECT file_key, local_path, size_bytes FROM local_files WHERE thread_id = ?1 AND kind IN ('image','video')"
            }
            Some("files") => {
                "SELECT file_key, local_path, size_bytes FROM local_files WHERE thread_id = ?1 AND kind NOT IN ('image','video')"
            }
            _ => "SELECT file_key, local_path, size_bytes FROM local_files WHERE thread_id = ?1",
        };
        {
            let mut st_sel = tx.prepare_cached(query).ok();
            let mut st_del = tx
                .prepare_cached("DELETE FROM local_files WHERE file_key = ?1")
                .ok();
            for tid in thread_ids {
                let mut matched: Vec<(String, String, u64)> = Vec::new();
                if let Some(ref mut stmt) = st_sel {
                    if let Ok(rows) = stmt.query_map(rusqlite::params![tid], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?.max(0) as u64,
                        ))
                    }) {
                        matched.extend(rows.flatten());
                    }
                }
                for (fk, lp, sz) in matched {
                    if let Some(root) = only_under_dir {
                        if !Path::new(&lp).starts_with(root) {
                            continue;
                        }
                    }
                    if let Some(ref mut del) = st_del {
                        let _ = del.execute(rusqlite::params![fk]);
                    }
                    out.push((lp, sz));
                }
            }
        }
        let _ = tx.commit();
        out
    }

    /// Tự động tối ưu dung lượng DB chạy âm thầm 1 lần duy nhất cho DB cũ nâng cấp lên `db_opt_v2`:
    /// 1. Dọn các index legacy chồng chéo (không xoá/tạo lại index đã ở `partial_idx_v2`).
    /// 2. Lược bỏ telemetry `propertyExt` vô nghĩa theo lô nhỏ `5.000` dòng, nhả khoá ghi giữa từng lô
    ///    và kiểm tra `db_gen` để không bao giờ chặn UI hoặc đăng xuất.
    /// 3. Chạy `PRAGMA wal_checkpoint(PASSIVE); PRAGMA analysis_limit = 1000; PRAGMA optimize;`
    ///    (TUYỆT ĐỐI không chạy `VACUUM` độc quyền tự động lúc khởi động trên Windows NTFS).
    pub fn optimize_storage_if_needed(&self) -> Option<(u64, u64)> {
        let start_gen = self.current_db_gen();
        let (already_done, has_partial_v2, db_path_opt) = self
            .with_bg_read(|conn| {
                let done = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'db_opt_v2'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .map(|v| v == "1")
                    .unwrap_or(false);
                let pv2 = conn
                    .query_row(
                        "SELECT value FROM settings WHERE key = 'partial_idx_v2'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .map(|v| v == "1")
                    .unwrap_or(false);
                let p = conn
                    .query_row("PRAGMA database_list", [], |r| r.get::<_, String>(2))
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                (done, pv2, p)
            })
            .unwrap_or((true, true, None));
        if already_done {
            // Nếu WAL còn phình (> 16MB) → checkpoint PASSIVE không chặn luồng đọc.
            if let Some(ref bp) = db_path_opt {
                let wal_sz = std::fs::metadata(format!("{}-wal", bp.display()))
                    .map(|m| m.len())
                    .unwrap_or(0);
                if wal_sz > 16 * 1024 * 1024 {
                    if let Ok(conn) = self.conn.try_lock() {
                        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                    }
                }
            }
            return None;
        }

        let measure = |p: &Option<PathBuf>| -> u64 {
            let Some(bp) = p else {
                return 0;
            };
            let main_b = std::fs::metadata(bp).map(|m| m.len()).unwrap_or(0);
            let wal_b = std::fs::metadata(format!("{}-wal", bp.display()))
                .map(|m| m.len())
                .unwrap_or(0);
            main_b.saturating_add(wal_b)
        };
        let before_bytes = measure(&db_path_opt);

        // 1. Dọn index legacy thừa (chỉ nâng cấp partial index khi chưa có `partial_idx_v2`).
        {
            let Ok(conn) = self.lock() else {
                return None;
            };
            if self.current_db_gen() != start_gen {
                return None;
            }
            let _ = conn.execute_batch(
                "DROP INDEX IF EXISTS idx_messages_thread;
                 DROP INDEX IF EXISTS idx_messages_thread_msgid;
                 DROP INDEX IF EXISTS idx_messages_thread_climid;",
            );
            if !has_partial_v2 {
                let _ = conn.execute_batch(
                    "DROP INDEX IF EXISTS idx_messages_msgid_only;
                     DROP INDEX IF EXISTS idx_messages_climid_only;
                     DROP INDEX IF EXISTS idx_messages_thread_type_ts;
                     CREATE INDEX IF NOT EXISTS idx_messages_msgid_only ON messages(msg_id) WHERE msg_id IS NOT NULL;
                     CREATE INDEX IF NOT EXISTS idx_messages_climid_only ON messages(cli_msg_id) WHERE cli_msg_id IS NOT NULL;
                     CREATE INDEX IF NOT EXISTS idx_messages_thread_type_ts ON messages(thread_id, msg_type, ts DESC) WHERE msg_type IS NOT NULL;",
                );
            }
        }

        // 2. Dọn telemetry `propertyExt` vô nghĩa theo lô 5.000 dòng, nhả khoá ghi giữa từng lô.
        let mut last_id: i64 = 0;
        loop {
            if self.current_db_gen() != start_gen {
                return None;
            }
            let batch: Vec<(i64, String)> = self
                .with_bg_read(|conn| {
                    conn.prepare(
                        "SELECT id, content FROM messages
                         WHERE id > ?1
                           AND content LIKE '%propertyExt%'
                           AND content NOT LIKE '%mentions%'
                           AND content NOT LIKE '%decorInfo%'
                         ORDER BY id ASC LIMIT 5000",
                    )
                    .and_then(|mut s| {
                        let it = s.query_map(rusqlite::params![last_id], |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                        })?;
                        Ok(it.flatten().collect())
                    })
                    .unwrap_or_default()
                })
                .unwrap_or_default();
            if batch.is_empty() {
                break;
            }
            if let Some((lid, _)) = batch.last() {
                last_id = *lid;
            }
            let updates: Vec<(i64, String)> = batch
                .into_iter()
                .filter_map(|(id, raw)| {
                    let compact = compact_message_content(&raw);
                    (compact != raw).then_some((id, compact))
                })
                .collect();
            if !updates.is_empty() {
                let Ok(mut conn) = self.lock() else {
                    return None;
                };
                if self.current_db_gen() != start_gen {
                    return None;
                }
                if let Ok(tx) =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                {
                    if let Ok(mut upd) =
                        tx.prepare_cached("UPDATE messages SET content = ?1 WHERE id = ?2")
                    {
                        for (id, compact) in updates {
                            let _ = upd.execute(rusqlite::params![compact, id]);
                        }
                    }
                    let _ = tx.commit();
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }

        // 3. Đánh dấu đã tối ưu xong, checkpoint PASSIVE nhẹ và cập nhật thống kê lấy mẫu (< 30ms).
        if self.current_db_gen() != start_gen {
            return None;
        }
        if let Ok(conn) = self.lock() {
            let _ = conn.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES ('db_opt_v2', '1')",
                [],
            );
            let _ = conn.execute_batch(
                "PRAGMA wal_checkpoint(PASSIVE); PRAGMA analysis_limit = 1000; PRAGMA optimize;",
            );
        }

        let after_bytes = measure(&db_path_opt);
        Some((before_bytes, after_bytes))
    }

#[cfg(test)]
    fn count_messages(&self, thread_id: &str) -> i64 {
        let conn = self.lock().expect("db lock");
        conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id=?1",
            rusqlite::params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }
}

/// Một dòng registry hội thoại (`conversations`). Không chứa secret;
/// `last_text` là preview đã cắt ngắn để hiển thị sidebar.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConversationRow {
    pub id: String,
    pub name: String,
    pub avatar: String,
    /// user | group | oa | cloud | unknown
    pub conv_type: String,
    pub hidden: bool,
    pub muted: bool,
    pub pinned: bool,
    pub unread: i64,
    pub last_ts: i64,
    pub last_msg_id: String,
    pub last_cli_msg_id: String,
    pub last_text: String,
    pub last_msg_type: String,
    pub updated_at: i64,
    /// Mốc "đã đọc" cục bộ: tin `them` có ts > mốc (cục bộ hoặc server) là
    /// chưa đọc. 0 = chưa từng mở thread ở máy này.
    pub last_seen_ts: i64,
    pub last_seen_msg_id: String,
    /// Sĩ số nhóm biết từ `getlg/v3`/`getmg-v2` (0 = chưa biết).
    pub member_count: i64,
    /// Tối đa 4 URL avatar thành viên nhóm để dựng avatar ghép (khi nhóm chưa đặt avatar riêng).
    pub member_avatars: Vec<String>,
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn all_deleted_msg_ids_by_thread(
    conn: &rusqlite::Connection,
) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    let mut map: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT thread_id, content FROM messages WHERE msg_type = 'chat.delete'",
    ) else {
        return map;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    }) else {
        return map;
    };
    for (tid, content_opt) in rows.flatten() {
        if let Some(content) = content_opt {
            let ids = deleted_ids_from_content(&content);
            if !ids.is_empty() {
                let entry = map.entry(tid).or_default();
                for id in ids {
                    entry.insert(id);
                }
            }
        }
    }
    map
}

fn latest_preview_from_conn_with_deleted(
    conn: &rusqlite::Connection,
    thread_id: &str,
    ram_deleted: &std::collections::HashSet<String>,
    db_deleted: Option<&std::collections::HashSet<String>>,
) -> Option<(String, String, i64, String, String)> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT msg_type, text, ts, content, msg_id, cli_msg_id, direction, sender FROM messages
             WHERE thread_id=?1 AND COALESCE(hidden,0)=0 AND COALESCE(trashed,0)=0
             ORDER BY ts DESC, id DESC LIMIT 25",
        )
        .ok()?;
    let rows = stmt
        .query_map(rusqlite::params![thread_id], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                r.get::<_, Option<String>>(7)?.unwrap_or_default(),
            ))
        })
        .ok()?;
    for row in rows.flatten() {
        let (msg_type, mut text, ts, content, msg_id, cli_msg_id, direction, sender) = row;
        if msg_type == "chat.delete" {
            continue;
        }
        if is_deleted(ram_deleted, &msg_id, &cli_msg_id)
            || db_deleted.is_some_and(|d| is_deleted(d, &msg_id, &cli_msg_id))
        {
            continue;
        }
        if ts > 0 && !ram_deleted.is_empty() {
            let ts_key = format!("ts:{}:{ts}", thread_id.trim());
            if ram_deleted.contains(&ts_key) {
                continue;
            }
        }
        if should_decode_text(&msg_type, &content, &text) {
            if let Some(decoded) = decode_action_text(&msg_type, &content, &text) {
                if !decoded.trim().is_empty() {
                    text = decoded;
                }
            }
        }
        return Some((msg_type, text, ts, direction, sender));
    }
    None
}

fn latest_sender_meta_from_conn_with_deleted(
    conn: &rusqlite::Connection,
    thread_id: &str,
    names: &std::collections::HashMap<String, String>,
    ram_deleted: &std::collections::HashSet<String>,
    db_deleted: Option<&std::collections::HashSet<String>>,
) -> Option<(bool, String)> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT direction, sender, COALESCE(sender_uid,''), msg_type, msg_id, cli_msg_id, COALESCE(ts,0)
             FROM messages
             WHERE thread_id=?1 AND COALESCE(hidden,0)=0 AND COALESCE(trashed,0)=0
             ORDER BY ts DESC, id DESC LIMIT 30",
        )
        .ok()?;
    let rows = stmt
        .query_map(rusqlite::params![thread_id], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                r.get::<_, i64>(6)?,
            ))
        })
        .ok()?;
    for row in rows.flatten() {
        let (dir, sender, sender_uid, msg_type, msg_id, cli_msg_id, ts) = row;
        if msg_type == "chat.delete" {
            continue;
        }
        if is_deleted(ram_deleted, &msg_id, &cli_msg_id)
            || db_deleted.is_some_and(|d| is_deleted(d, &msg_id, &cli_msg_id))
        {
            continue;
        }
        if ts > 0 && !ram_deleted.is_empty() {
            let ts_key = format!("ts:{}:{ts}", thread_id.trim());
            if ram_deleted.contains(&ts_key) {
                continue;
            }
        }
        let mine = dir == "me";
        let resolved = if mine {
            String::new()
        } else {
            let s = sender.trim();
            let suid = sender_uid.trim();
            let mapped = names
                .get(s)
                .or_else(|| if !suid.is_empty() { names.get(suid) } else { None })
                .cloned()
                .unwrap_or_else(|| s.to_string());
            if crate::chat::looks_like_global_id(&mapped) {
                String::new()
            } else {
                mapped
            }
        };
        return Some((mine, resolved));
    }
    None
}

fn collect_interrupt_handles(
    conn: &rusqlite::Connection,
    rc: Option<&rusqlite::Connection>,
    bg: Option<&rusqlite::Connection>,
    sc: Option<&rusqlite::Connection>,
) -> Vec<rusqlite::InterruptHandle> {
    let mut out = Vec::with_capacity(4);
    out.push(conn.get_interrupt_handle());
    if let Some(c) = rc {
        out.push(c.get_interrupt_handle());
    }
    if let Some(c) = bg {
        out.push(c.get_interrupt_handle());
    }
    if let Some(c) = sc {
        out.push(c.get_interrupt_handle());
    }
    out
}

fn latest_preview_and_sender_from_conn_with_deleted(
    conn: &rusqlite::Connection,
    thread_id: &str,
    names: &std::collections::HashMap<String, String>,
    ram_deleted: &std::collections::HashSet<String>,
    db_deleted: Option<&std::collections::HashSet<String>>,
) -> Option<((String, String, i64, String, String), (bool, String))> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT msg_type, text, ts, content, msg_id, cli_msg_id, direction, sender, COALESCE(sender_uid,'')
             FROM messages
             WHERE thread_id=?1 AND COALESCE(hidden,0)=0 AND COALESCE(trashed,0)=0
             ORDER BY ts DESC, id DESC LIMIT 25",
        )
        .ok()?;
    let rows = stmt
        .query_map(rusqlite::params![thread_id], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                r.get::<_, Option<String>>(8)?.unwrap_or_default(),
            ))
        })
        .ok()?;
    for row in rows.flatten() {
        let (msg_type, mut text, ts, content, msg_id, cli_msg_id, direction, sender, sender_uid) =
            row;
        if msg_type == "chat.delete" {
            continue;
        }
        if is_deleted(ram_deleted, &msg_id, &cli_msg_id)
            || db_deleted.is_some_and(|d| is_deleted(d, &msg_id, &cli_msg_id))
        {
            continue;
        }
        if ts > 0 && !ram_deleted.is_empty() {
            let ts_key = format!("ts:{}:{ts}", thread_id.trim());
            if ram_deleted.contains(&ts_key) {
                continue;
            }
        }
        if should_decode_text(&msg_type, &content, &text) {
            if let Some(decoded) = decode_action_text(&msg_type, &content, &text) {
                if !decoded.trim().is_empty() {
                    text = decoded;
                }
            }
        }
        let mine = direction == "me";
        let resolved = if mine {
            String::new()
        } else {
            let s = sender.trim();
            let suid = sender_uid.trim();
            let mapped = names
                .get(s)
                .or_else(|| if !suid.is_empty() { names.get(suid) } else { None })
                .cloned()
                .unwrap_or_else(|| s.to_string());
            if crate::chat::looks_like_global_id(&mapped) {
                String::new()
            } else {
                mapped
            }
        };
        return Some(((msg_type, text, ts, direction, sender), (mine, resolved)));
    }
    None
}

fn deleted_msg_ids_from_conn(
    conn: &rusqlite::Connection,
    thread_id: &str,
) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT content FROM messages WHERE thread_id=?1 AND msg_type='chat.delete'",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map(rusqlite::params![thread_id], |r| {
        r.get::<_, Option<String>>(0)
    }) else {
        return out;
    };
    for content in rows.flatten().flatten() {
        for id in deleted_ids_from_content(&content) {
            out.insert(id);
        }
    }
    out
}

fn user_names_from_conn(conn: &rusqlite::Connection) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let Ok(mut stmt) = conn.prepare("SELECT uid, name FROM user_names") else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    }) else {
        return out;
    };
    for row in rows.flatten() {
        out.insert(row.0, row.1);
    }
    out
}

fn is_deleted(deleted: &std::collections::HashSet<String>, msg_id: &str, cli_msg_id: &str) -> bool {
    (!msg_id.is_empty() && deleted.contains(msg_id))
        || (!cli_msg_id.is_empty() && deleted.contains(cli_msg_id))
}

/// Notice hệ thống không được tính là tin chưa đọc (xoá/thu hồi).
fn is_deletion_notice(msg_type: &str) -> bool {
    matches!(msg_type, "chat.delete" | "chat.text.delete" | "chat.undo")
}

/// Dọn bản trùng theo `(thread_id, msg_id)` VÀ `(thread_id, cli_msg_id)`:
/// giữ dòng giàu thông tin nhất, gộp `reactions` / `msg_id` / `cli_msg_id` / `content` / `text`
/// rồi xoá các dòng dư. Bỏ qua ID rỗng hoặc `"0"`.
fn cleanup_duplicate_messages(conn: &rusqlite::Connection) {
    // 1) Gộp trùng theo `(thread_id, msg_id)` — loại trừ `''` và `'0'`.
    let _ = conn.execute_batch(
        "UPDATE messages SET
            reactions = COALESCE(reactions, (
                SELECT m2.reactions FROM messages m2
                WHERE m2.thread_id = messages.thread_id AND m2.msg_id = messages.msg_id
                  AND m2.reactions IS NOT NULL AND m2.reactions != '{}'
                LIMIT 1)),
            cli_msg_id = COALESCE(NULLIF(cli_msg_id, ''), (
                SELECT m2.cli_msg_id FROM messages m2
                WHERE m2.thread_id = messages.thread_id AND m2.msg_id = messages.msg_id
                  AND m2.cli_msg_id IS NOT NULL AND m2.cli_msg_id != '' AND m2.cli_msg_id != '0'
                LIMIT 1)),
            content = COALESCE((
                SELECT m2.content FROM messages m2
                WHERE m2.thread_id = messages.thread_id AND m2.msg_id = messages.msg_id
                  AND m2.content IS NOT NULL AND m2.content != ''
                ORDER BY length(m2.content) DESC
                LIMIT 1), content)
         WHERE msg_id IS NOT NULL AND msg_id != '' AND msg_id != '0'
           AND (thread_id, msg_id) IN (
               SELECT thread_id, msg_id FROM messages
               WHERE msg_id IS NOT NULL AND msg_id != '' AND msg_id != '0'
               GROUP BY thread_id, msg_id HAVING COUNT(*) > 1
           );
         DELETE FROM messages WHERE msg_id IS NOT NULL AND msg_id != '' AND msg_id != '0'
           AND id NOT IN (
               SELECT MAX(id) FROM messages
               WHERE msg_id IS NOT NULL AND msg_id != '' AND msg_id != '0'
               GROUP BY thread_id, msg_id
           );",
    );

    // 2) Gộp trùng theo `(thread_id, cli_msg_id)` — giữ dòng giàu thông tin nhất,
    // gộp `msg_id`, `reactions`, `content`, `text`, `msg_type`.
    let dup_groups: Vec<(String, String)> = {
        let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id, cli_msg_id FROM messages
             WHERE cli_msg_id IS NOT NULL AND cli_msg_id != '' AND cli_msg_id != '0'
             GROUP BY thread_id, cli_msg_id
             HAVING COUNT(*) > 1",
        ) else {
            return;
        };
        let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else {
            return;
        };
        rows.flatten().collect()
    };
    if dup_groups.is_empty() {
        return;
    }
    for (tid, cid) in dup_groups {
        let rows: Vec<(i64, String, String, String, String, Option<String>)> = {
            let Ok(mut stmt) = conn.prepare(
                "SELECT id, COALESCE(msg_id,''), COALESCE(text,''), COALESCE(msg_type,''),
                        COALESCE(content,''), reactions
                 FROM messages
                 WHERE thread_id = ?1 AND cli_msg_id = ?2
                 ORDER BY id ASC",
            ) else {
                continue;
            };
            let Ok(iter) = stmt.query_map(rusqlite::params![tid, cid], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            }) else {
                continue;
            };
            iter.flatten().collect()
        };
        if rows.len() <= 1 {
            continue;
        }
        // Chọn dòng giàu thông tin nhất làm keeper: ưu tiên có msg_id hợp lệ, text thật, content dài, id lớn.
        let keeper_idx = rows
            .iter()
            .enumerate()
            .max_by_key(|(_, (id, mid, text, _, content, _))| {
                let has_mid = if valid_msg_id(Some(mid)).is_some() { 1u8 } else { 0u8 };
                let real_text = if !is_generic_media_label(text) { 1u8 } else { 0u8 };
                (has_mid, real_text, content.len(), *id)
            })
            .map(|(i, _)| i)
            .unwrap_or(rows.len() - 1);
        let keeper_id = rows[keeper_idx].0;
        let mut best_mid = valid_msg_id(Some(&rows[keeper_idx].1)).map(str::to_string);
        let mut best_text = rows[keeper_idx].2.clone();
        let mut best_mtype = rows[keeper_idx].3.clone();
        let mut best_content = rows[keeper_idx].4.clone();
        let mut best_reactions = rows[keeper_idx]
            .5
            .clone()
            .filter(|r| !r.trim().is_empty() && r.trim() != "{}");

        for (i, (_, mid, text, mtype, content, reactions)) in rows.iter().enumerate() {
            if i == keeper_idx {
                continue;
            }
            if best_mid.is_none() {
                best_mid = valid_msg_id(Some(mid)).map(str::to_string);
            }
            if (is_generic_media_label(&best_text) && !is_generic_media_label(text))
                || (!is_generic_media_label(text) && text.len() > best_text.len())
            {
                best_text = text.clone();
            }
            if best_mtype.trim().is_empty() && !mtype.trim().is_empty() {
                best_mtype = mtype.clone();
            }
            best_content = Db::merge_message_content(&best_content, content);
            if best_reactions.is_none() {
                best_reactions = reactions
                    .clone()
                    .filter(|r| !r.trim().is_empty() && r.trim() != "{}");
            }
        }
        let _ = conn.execute(
            "UPDATE messages
             SET msg_id = COALESCE(?1, msg_id),
                 text = ?2,
                 msg_type = ?3,
                 content = ?4,
                 reactions = COALESCE(?5, reactions)
             WHERE id = ?6",
            rusqlite::params![
                best_mid,
                best_text,
                best_mtype,
                best_content,
                best_reactions,
                keeper_id
            ],
        );
        let _ = conn.execute(
            "DELETE FROM messages WHERE thread_id = ?1 AND cli_msg_id = ?2 AND id != ?3",
            rusqlite::params![tid, cid, keeper_id],
        );
    }
}

fn recall_messages_in_conn(conn: &rusqlite::Connection, ids: &[String]) -> usize {
    let mut touched_threads = std::collections::HashSet::new();
    let mut updated = 0usize;
    for id in ids {
        let id = id.trim();
        if id.is_empty() || id == "0" {
            continue;
        }
        let row_ids = find_message_rowids_by_ids(conn, id, id);
        for row_id in row_ids {
            let Ok((tid, orig_type, orig_text, orig_content)) = conn
                .prepare_cached(
                    "SELECT thread_id, COALESCE(msg_type, ''), COALESCE(text, ''), COALESCE(content, '')
                     FROM messages
                     WHERE id = ?1 AND COALESCE(msg_type, '') != 'chat.delete'",
                )
                .and_then(|mut st| {
                    st.query_row(rusqlite::params![row_id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    })
                })
            else {
                continue;
            };
            touched_threads.insert(tid);
            let preserved = build_recalled_content(&orig_type, &orig_text, &orig_content);
            if let Ok(mut st_upd) = conn.prepare_cached(
                "UPDATE messages
                 SET msg_type = 'chat.undo',
                     text = 'Tin nhắn đã được thu hồi',
                     content = ?1,
                     reactions = NULL
                 WHERE id = ?2",
            ) {
                if let Ok(n) = st_upd.execute(rusqlite::params![preserved, row_id]) {
                    updated += n;
                }
            }
        }
    }
    for tid in touched_threads {
        refresh_conversation_last_in_conn(conn, &tid);
    }
    updated
}

/// Cập nhật lại `conversations.last_text / last_msg_type / last_ts / last_msg_id / last_cli_msg_id`
/// dựa trên tin hợp lệ mới nhất còn lại trong `messages` (bỏ qua `chat.delete`, `trashed=1` VÀ `hidden=1` `[MED-01]`).
fn refresh_conversation_last_in_conn(conn: &rusqlite::Connection, tid: &str) {
    let latest: Option<(String, String, i64, String, String)> = conn
        .query_row(
            "SELECT COALESCE(text, ''), COALESCE(msg_type, ''), ts,
                    COALESCE(msg_id, ''), COALESCE(cli_msg_id, '')
             FROM messages
             WHERE thread_id = ?1
               AND COALESCE(msg_type, '') != 'chat.delete'
               AND COALESCE(trashed, 0) = 0
               AND COALESCE(hidden, 0) = 0
             ORDER BY ts DESC, id DESC LIMIT 1",
            rusqlite::params![tid],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )
        .ok();
    if let Some((text, msg_type, ts, msg_id, cli_msg_id)) = latest {
        let label: String = text.chars().take(120).collect();
        let _ = conn.execute(
            "UPDATE conversations
             SET last_text = ?1,
                 last_msg_type = ?2,
                 last_ts = ?3,
                 last_msg_id = ?4,
                 last_cli_msg_id = ?5
             WHERE id = ?6",
            rusqlite::params![label, msg_type, ts, msg_id, cli_msg_id, tid],
        );
    } else {
        let _ = conn.execute(
            "UPDATE conversations
             SET last_text = '',
                 last_msg_type = '',
                 last_msg_id = '',
                 last_cli_msg_id = ''
             WHERE id = ?1",
            rusqlite::params![tid],
        );
    }
}

/// Dọn các bản ghi notice `chat.delete` từng bị lưu vào `messages` (vd. từ `preloadconvers` cũ):
/// xoá tin đích theo `globalDelMsgId`/`clientDelMsgId`, lưu tombstone, xoá dòng notice và cập nhật lại preview.
fn cleanup_delete_notices(conn: &rusqlite::Connection) {
    let notices: Vec<(i64, String, String)> = {
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, thread_id, COALESCE(content, '') FROM messages WHERE msg_type = 'chat.delete'",
        ) else {
            return;
        };
        let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }) else {
            return;
        };
        rows.flatten().collect()
    };
    if notices.is_empty() {
        return;
    }
    let mut touched = std::collections::HashSet::new();
    let mut tombstones = Vec::new();
    for (row_id, tid, content) in notices {
        touched.insert(tid);
        for id in deleted_ids_from_content(&content) {
            for target_rowid in find_message_rowids_by_ids(conn, &id, &id) {
                if target_rowid != row_id {
                    let _ = conn.execute(
                        "DELETE FROM messages WHERE id = ?1",
                        rusqlite::params![target_rowid],
                    );
                }
            }
            tombstones.push(id);
        }
        let _ = conn.execute("DELETE FROM messages WHERE id = ?1", rusqlite::params![row_id]);
    }
    let _ = record_deleted_tombstones_in_conn(conn, &tombstones);
    for tid in touched {
        refresh_conversation_last_in_conn(conn, &tid);
    }
}

/// Dọn các hàng `conversations` rỗng (không có preview, không ghim, không ẩn, không phải Cloud
/// và chưa có tin nhắn nào trong bảng `messages`) phát sinh từ đợt sync cũ.
fn prune_empty_synced_conversations_in_conn(conn: &rusqlite::Connection) -> usize {
    conn.execute(
        "DELETE FROM conversations
         WHERE trim(last_text) = ''
           AND pinned = 0
           AND hidden = 0
           AND muted = 0
           AND conv_type != 'cloud'
           AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.thread_id = conversations.id)",
        [],
    )
    .unwrap_or(0)
}

fn repair_synced_message_labels_in_conn(conn: &rusqlite::Connection) -> usize {
    let mut n = 0usize;
    n += conn
        .execute(
            "UPDATE messages SET text = '[Video]'
             WHERE msg_type IN ('chat.video.msg', 'chat.video')
               AND (text IS NULL OR trim(text) = '' OR text = '[Tin nhắn]')",
            [],
        )
        .unwrap_or(0);
    n += conn
        .execute(
            "UPDATE messages SET text = '[Hình vẽ]'
             WHERE msg_type = 'chat.doodle'
               AND (text IS NULL OR trim(text) = '' OR text = '[Tin nhắn]')",
            [],
        )
        .unwrap_or(0);
    n += conn
        .execute(
            "UPDATE messages SET text = '[Liên kết]'
             WHERE msg_type = 'chat.recommended'
               AND text = '[Cuộc gọi]'
               AND content LIKE '%recommened.link%'",
            [],
        )
        .unwrap_or(0);
    n += conn
        .execute(
            "UPDATE messages SET text = '[Danh thiếp]'
             WHERE msg_type IN ('chat.recommended', 'chat.contact', 'chat.vcard')
               AND (text = '[Cuộc gọi]' OR (text LIKE '{%' AND (text LIKE '%qrCodeUrl%' OR text LIKE '%\"phone\"%')))
               AND (content LIKE '%recommened.user%' OR content LIKE '%recommend.user%' OR msg_type IN ('chat.contact', 'chat.vcard'))",
            [],
        )
        .unwrap_or(0);
    n += conn
        .execute(
            "UPDATE conversations SET last_text = '[Danh thiếp]'
             WHERE last_text LIKE '{%' AND last_text LIKE '%qrCodeUrl%'",
            [],
        )
        .unwrap_or(0);
    // Cập nhật lại preview `conversations.last_text` nếu tin cuối bị gán nhãn sai trước đó.
    let _ = conn.execute(
        "UPDATE conversations SET last_text = '[Video]'
         WHERE last_msg_type IN ('chat.video.msg', 'chat.video')
           AND (trim(last_text) = '' OR last_text = '[Tin nhắn]')",
        [],
    );
    let _ = conn.execute(
        "UPDATE conversations SET last_text = '[Hình vẽ]'
         WHERE last_msg_type = 'chat.doodle'
           AND (trim(last_text) = '' OR last_text = '[Tin nhắn]')",
        [],
    );
    let _ = conn.execute(
        "UPDATE conversations SET last_text = '[Sticker]'
         WHERE last_msg_type = 'chat.sticker' AND trim(last_text) = ''",
        [],
    );
    let _ = conn.execute(
        "UPDATE conversations
         SET last_text = (
             SELECT m.text FROM messages m
             WHERE m.thread_id = conversations.id
               AND m.msg_type = 'chat.recommended'
             ORDER BY m.ts DESC, m.id DESC LIMIT 1
         )
         WHERE last_msg_type = 'chat.recommended'
           AND last_text = '[Cuộc gọi]'
           AND EXISTS (
               SELECT 1 FROM messages m
               WHERE m.thread_id = conversations.id
                 AND m.msg_type = 'chat.recommended'
                 AND m.text IN ('[Liên kết]', '[Danh thiếp]')
                 AND m.ts = conversations.last_ts
           )",
        [],
    );
    n
}

/// Dọn các bản ghi notice `chat.undo` cũ từng lưu thành `[Tin nhắn]` trong SQLite:
/// áp dụng thu hồi lên tin gốc (`globalMsgId`/`cliMsgId`) rồi xoá notice thừa,
/// hoặc chuyển chính bản ghi đó thành `"Tin nhắn đã được thu hồi"` nếu tin gốc chưa có cục bộ.
fn cleanup_recalled_notices(conn: &rusqlite::Connection) {
    let notices: Vec<(i64, String, String)> = {
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, thread_id, COALESCE(content, '') FROM messages
             WHERE msg_type = 'chat.undo' AND text != 'Tin nhắn đã được thu hồi'",
        ) else {
            return;
        };
        let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }) else {
            return;
        };
        rows.flatten().collect()
    };
    let mut touched = std::collections::HashSet::new();
    for (row_id, tid, content) in notices {
        touched.insert(tid);
        let ids = recalled_ids_from_content(&content);
        if !ids.is_empty() {
            let mut matched_other = false;
            for id in &ids {
                for cand_rowid in find_message_rowids_by_ids(conn, id, id) {
                    if cand_rowid == row_id {
                        continue;
                    }
                    let Ok((orig_type, orig_text, orig_content)) = conn.query_row(
                        "SELECT COALESCE(msg_type, ''), COALESCE(text, ''), COALESCE(content, '')
                         FROM messages WHERE id = ?1",
                        rusqlite::params![cand_rowid],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
                    ) else {
                        continue;
                    };
                    if orig_type == "chat.delete" {
                        continue;
                    }
                    if orig_type == "chat.undo" || orig_type == "recall" {
                        matched_other = true;
                        continue;
                    }
                    let backup = build_recalled_content(&orig_type, &orig_text, &orig_content);
                    if let Ok(n) = conn.execute(
                        "UPDATE messages
                         SET msg_type = 'chat.undo',
                             text = 'Tin nhắn đã được thu hồi',
                             content = ?1,
                             reactions = NULL
                         WHERE id = ?2",
                        rusqlite::params![backup, cand_rowid],
                    ) {
                        if n > 0 {
                            matched_other = true;
                        }
                    }
                }
            }
            if matched_other {
                let _ = conn.execute("DELETE FROM messages WHERE id = ?1", rusqlite::params![row_id]);
                continue;
            }
        }
        let _ = conn.execute(
            "UPDATE messages
             SET text = 'Tin nhắn đã được thu hồi',
                 content = '{\"recalled\":true}',
                 reactions = NULL
             WHERE id = ?1",
            rusqlite::params![row_id],
        );
    }
    // Dọn các dòng notice `chat.undo` rỗng (`{"recalled":true}`) từng bị đồng bộ đè ngay sau
    // tin gốc đã thu hồi có lưu `orig_text` trong cùng hội thoại & cùng người gửi (trong 60s).
    let _ = conn.execute(
        "DELETE FROM messages
         WHERE msg_type = 'chat.undo'
           AND COALESCE(content, '') = '{\"recalled\":true}'
           AND EXISTS (
               SELECT 1 FROM messages orig
               WHERE orig.id != messages.id
                 AND orig.thread_id = messages.thread_id
                 AND orig.direction = messages.direction
                 AND orig.msg_type = 'chat.undo'
                 AND orig.content LIKE '%\"orig_text\"%'
                 AND messages.ts >= orig.ts
                 AND (messages.ts - orig.ts) <= 60000
           )",
        [],
    );
    for tid in touched {
        if let Ok((last_text, last_ts)) = conn.query_row(
            "SELECT text, ts FROM messages
             WHERE thread_id = ?1 AND msg_type != 'chat.delete' AND COALESCE(trashed, 0) = 0
             ORDER BY ts DESC, id DESC LIMIT 1",
            rusqlite::params![tid],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        ) {
            let _ = conn.execute(
                "UPDATE conversations SET last_text = ?1, last_ts = MAX(last_ts, ?2) WHERE id = ?3",
                rusqlite::params![last_text, last_ts, tid],
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn remember_user_and_history_reaction_users() {
        let dir = TempDir::new("reaction-user-names");
        let db = Db::open(&dir.0).expect("open db");
        db.remember_user("u1", "An");
        db.remember_user("u2", "  ");
        db.remember_user("", "Nobody");
        db.remember_user("u1", "An Mới");
        let names = db.user_names();
        assert_eq!(names.get("u1").map(String::as_str), Some("An Mới"));
        assert!(!names.contains_key("u2"));

        db.cache_message("t1", "them", "An", "hi", 1_000, Some("m1"), Some("c1"), "chat.text", "");
        db.cache_message("t1", "them", "Bình", "hello", 1_100, Some("m2"), Some("c2"), "chat.text", "");
        db.apply_reaction("m1", "❤", "u1", false);
        db.apply_reaction("m1", "❤", "u2", false);

        let rows = db.history("t1", None, None, 10).expect("history");
        assert_eq!(rows.len(), 2);
        let row = rows.iter().find(|r| r["msgId"] == "m1").expect("m1");
        assert_eq!(row["reaction_users"]["u1"], "An Mới");
        assert_eq!(row["reaction_users"]["u2"], "");
        let row2 = rows.iter().find(|r| r["msgId"] == "m2").expect("m2");
        assert_eq!(row2["reaction_users"], serde_json::json!({}));
    }

    #[test]
    fn toggle_starred_roundtrip() {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("zalo-star-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Db::open(&dir).expect("open db");
        // Chưa có tin → None.
        assert_eq!(db.toggle_starred("u1", 1, "x"), None);
        db.cache_message("u1", "them", "An", "hay", 1_000, Some("m1"), Some("c1"), "chat.text", "");
        // Bật → true, tắt → false.
        assert_eq!(db.toggle_starred("u1", 1_000, "hay"), Some(true));
        assert_eq!(db.toggle_starred("u1", 1_000, "hay"), Some(false));
        let hist = db.history("u1", Some(1_000_000), None, 10).expect("history");
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0]["starred"], serde_json::json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "zalo-app-test-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn schema_is_created_and_columns_exist() {
        let dir = TempDir::new("schema");
        let db = Db::open(&dir.0).expect("open db");
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap();
        let tables: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .flatten()
            .collect();
        assert!(tables.iter().any(|t| t == "messages"));
        assert!(tables.iter().any(|t| t == "settings"));
        assert!(tables.iter().any(|t| t == "user_names"));
        assert!(
            tables.iter().any(|t| t == "conversations"),
            "registry hội thoại phải có ngay khi mở db"
        );
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(conversations)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .flatten()
            .collect();
        for col in [
            "id",
            "name",
            "avatar",
            "conv_type",
            "hidden",
            "muted",
            "pinned",
            "unread",
            "last_ts",
            "last_msg_id",
            "last_cli_msg_id",
            "last_text",
            "last_msg_type",
            "updated_at",
            "last_seen_ts",
            "last_seen_msg_id",
        ] {
            assert!(cols.iter().any(|c| c == col), "thiếu cột {col}");
        }
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(messages)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .flatten()
            .collect();
        for col in ["msg_id", "msg_type", "content"] {
            assert!(cols.iter().any(|c| c == col), "thiếu cột {col}");
        }
    }

    #[test]
    fn conversation_registry_roundtrip_and_upgrade_rules() {
        let dir = TempDir::new("registry");
        let db = Db::open(&dir.0).expect("open db");
        assert!(db.conversations().is_empty());

        // Dòng rỗng id / id "0" bị bỏ.
        db.remember_conversation("", "X", "", "user");
        db.remember_conversation("0", "X", "", "user");
        assert!(db.conversations().is_empty());

        db.remember_conversation("u1", "An", "av.png", "user");
        // Tên/avatar rỗng không xoá dữ liệu cũ.
        db.remember_conversation("u1", "", "", "");
        // user → oa được nâng cấp; oa → user KHÔNG được hạ cấp.
        db.remember_conversation("u1", "", "", "oa");
        db.remember_conversation("u1", "", "", "user");
        let rows = db.conversations();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "An");
        assert_eq!(rows[0].avatar, "av.png");
        assert_eq!(rows[0].conv_type, "oa");
        assert!(!rows[0].hidden);

        // Cờ trạng thái: None giữ nguyên, Some ghi đè.
        db.set_conversation_flags("u1", Some(true), None, None, Some(4));
        db.set_conversation_flags("u1", None, Some(true), None, None);
        let rows = db.conversations();
        assert!(rows[0].hidden);
        assert!(rows[0].muted);
        assert!(!rows[0].pinned);
        assert_eq!(rows[0].unread, 4);
        // Flags cho id lạ tạo dòng mới (thread ẩn chưa từng sync).
        db.set_conversation_flags("hidden9", Some(true), None, None, None);
        assert_eq!(db.conversations().len(), 2);
    }

    #[test]
    fn open_thread_clears_unread_and_advances_watermark() {
        let dir = TempDir::new("read-watermark");
        let db = Db::open(&dir.0).expect("open db");
        // 3 tin của người khác sau khi thread chưa từng đọc (last_seen_ts=0).
        db.cache_message("t1", "them", "An", "một", 1_000, Some("m1"), Some("c1"), "webchat", "");
        db.cache_message("t1", "them", "An", "hai", 2_000, Some("m2"), Some("c2"), "webchat", "");
        db.cache_message("t1", "them", "An", "ba", 3_000, Some("m3"), Some("c3"), "webchat", "");
        db.update_conversation_last("t1", "user", "ba", "webchat", 3_000, "m3", "c3");
        // Tin realtime khi thread không mở: bump từng tin.
        assert!(db.bump_unread("t1", 1_000));
        assert!(db.bump_unread("t1", 2_000));
        assert!(db.bump_unread("t1", 3_000));
        let row = &db.conversations()[0];
        assert_eq!(row.unread, 3);

        // Mở thread: reset đếm + đẩy mốc đọc tới tin cuối.
        db.mark_thread_read("t1");
        let row = &db.conversations()[0];
        assert_eq!(row.unread, 0, "mở thread phải xoá unread");
        assert_eq!(row.last_seen_ts, 3_000, "mốc đọc = tin cuối đã xem");
        assert_eq!(row.last_seen_msg_id, "m3");
        // Tin cũ hơn mốc đọc (sync lịch sử arrives muộn) không được tăng đếm.
        assert!(!db.bump_unread("t1", 500), "tin trước mốc đọc không tính");
        // Tin mới đến sau khi mở → cache + bump → tính lại là 1.
        assert!(db.cache_message("t1", "them", "An", "bốn", 4_000, Some("m4"), Some("c4"), "webchat", ""));
        assert!(db.bump_unread("t1", 4_000));
        let row = &db.conversations()[0];
        assert_eq!(row.unread, 1);
        // Đếm từ cache sau mốc đọc: chỉ tin ts=4000.
        assert_eq!(db.count_unread_after("t1", 3_000), 1);
        assert_eq!(db.msg_ts_by_id("t1", "m2"), Some(2_000));
        // id lạ/rỗng không crash, không đếm.
        assert_eq!(db.count_unread_after("", 0), 0);
        assert_eq!(db.msg_ts_by_id("t1", ""), None);
    }

    #[test]
    fn unread_persists_across_app_restart() {
        let dir = TempDir::new("unread-restart");
        {
            let db = Db::open(&dir.0).expect("open db lần 1");
            for (ts, mid) in [(1_000i64, "m1"), (2_000, "m2"), (3_000, "m3")] {
                db.cache_message("t9", "them", "An", "tin", ts, Some(mid), None, "webchat", "");
                db.update_conversation_last("t9", "user", "tin", "webchat", ts, mid, "");
                db.bump_unread("t9", ts);
            }
        }
        // "Restart app": mở lại Db từ cùng thư mục dữ liệu.
        let db = Db::open(&dir.0).expect("open db lần 2");
        let row = db
            .conversations()
            .into_iter()
            .find(|r| r.id == "t9")
            .expect("registry giữ dòng");
        assert_eq!(row.unread, 3, "số chưa đọc phải sống qua restart");
        // mark_thread_read trước khi tắt → sau restart vẫn 0.
        db.mark_thread_read("t9");
        drop(db);
        let db = Db::open(&dir.0).expect("open db lần 3");
        let row = db
            .conversations()
            .into_iter()
            .find(|r| r.id == "t9")
            .expect("registry giữ dòng");
        assert_eq!(row.unread, 0, "trạng thái đã đọc cũng phải sống qua restart");
        assert_eq!(row.last_seen_ts, 3_000);
        assert_eq!(row.last_seen_msg_id, "m3");
    }

    #[test]
    fn conversation_last_message_does_not_regress() {
        let dir = TempDir::new("registry-last");
        let db = Db::open(&dir.0).expect("open db");
        db.update_conversation_last("u1", "user", "tin mới", "webchat", 5_000, "m9", "c9");
        // Batch cũ hơn (sync lệch thứ tự) không được ghi đè preview.
        db.update_conversation_last("u1", "user", "tin cũ", "webchat", 4_000, "m1", "c1");
        let rows = db.conversations();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].last_text, "tin mới");
        assert_eq!(rows[0].last_ts, 5_000);
        assert_eq!(rows[0].last_msg_id, "m9");
        // Preview rỗng không xoá text; ts mới hơn vẫn cập nhật mốc.
        db.update_conversation_last("u1", "", "", "", 6_000, "", "");
        let rows = db.conversations();
        assert_eq!(rows[0].last_text, "tin mới");
        assert_eq!(rows[0].last_ts, 6_000);
        // Cùng ts + text mới → ghi đè (bản đầy đủ hơn đến sau).
        db.update_conversation_last("u1", "user", "bản rõ hơn", "webchat", 6_000, "m10", "");
        let rows = db.conversations();
        assert_eq!(rows[0].last_text, "bản rõ hơn");
        assert_eq!(rows[0].last_msg_id, "m10");
    }

    #[test]
    fn migrate_global_ids_moves_and_merges_registry_rows() {
        let dir = TempDir::new("registry-migrate");
        let db = Db::open(&dir.0).expect("open db");
        db.remember_conversation("GID1", "Bạn cũ", "", "unknown");
        db.update_conversation_last("GID1", "user", "hello", "webchat", 7_000, "m1", "");
        // uid chưa có dòng → dời cả id lẫn dữ liệu.
        db.migrate_global_ids(&[("GID1".into(), "u1".into(), "An".into())], "MG");
        let rows = db.conversations();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "u1");
        assert_eq!(rows[0].last_text, "hello");
        assert_eq!(rows[0].conv_type, "user");

        // uid đã có dòng: gộp preview mới hơn + ẩn, xoá dòng gid.
        db.remember_conversation("GID2", "", "", "unknown");
        db.set_conversation_flags("GID2", Some(true), None, None, None);
        db.update_conversation_last("GID2", "unknown", "tin gid", "webchat", 9_000, "", "");
        db.remember_conversation("u2", "Bình", "", "user");
        db.update_conversation_last("u2", "user", "tin uid", "webchat", 8_000, "", "");
        db.migrate_global_ids(&[("GID2".into(), "u2".into(), "Bình".into())], "MG");
        let rows = db.conversations();
        assert_eq!(rows.len(), 2, "phải gộp, không nhân đôi");
        let u2 = rows.iter().find(|r| r.id == "u2").expect("u2");
        assert_eq!(u2.last_text, "tin gid", "ts lớn hơn thắng");
        assert!(u2.hidden, "flag từ dòng gid phải được giữ");
        assert!(rows.iter().all(|r| r.id != "GID2"));

        // me_global → gắn type cloud cho partition của mình.
        db.remember_conversation("MG", "", "", "unknown");
        db.migrate_global_ids(&[], "MG");
        let rows = db.conversations();
        assert_eq!(
            rows.iter().find(|r| r.id == "MG").map(|r| r.conv_type.as_str()),
            Some("cloud")
        );
    }

    #[test]
    fn wipe_messages_keeps_registry_identity_wipe_all_removes_it() {
        let dir = TempDir::new("registry-wipe");
        let db = Db::open(&dir.0).expect("open db");
        db.remember_conversation("u1", "An", "a.png", "user");
        db.set_conversation_flags("u1", Some(true), None, Some(true), Some(3));
        db.update_conversation_last("u1", "user", "hello", "webchat", 5_000, "m1", "");
        db.insert_sent("u1", "hello", 5_000);

        db.wipe_messages().expect("wipe messages");
        let rows = db.conversations();
        assert_eq!(rows.len(), 1, "danh tính + cờ phải còn sau wipe messages");
        assert!(rows[0].hidden);
        assert!(rows[0].pinned);
        assert_eq!(rows[0].last_text, "", "preview của tin đã xoá phải biến mất");
        assert_eq!(rows[0].last_ts, 0);
        assert_eq!(rows[0].unread, 0);

        db.wipe_all().expect("wipe all");
        assert!(db.conversations().is_empty(), "logout-wipe xoá registry");
    }

    #[test]
    fn cache_dedupe_and_history_shape() {
        let dir = TempDir::new("cache");
        let db = Db::open(&dir.0).expect("open db");
        assert!(db.cache_message("u1", "them", "An", "xin chào", 1_000, Some("m1"), Some("c1"), "chat.text", ""));
        // Cùng nội dung trong 15s → coi là trùng.
        assert!(!db.cache_message("u1", "them", "An", "xin chào", 2_000, Some("m1"), Some("c1"), "chat.text", ""));
        assert!(db.cache_message("u1", "me", "", "chào An", 3_000, None, None, "chat.text", ""));
        assert_eq!(db.count_messages("u1"), 2);

        let page = db.history("u1", None, None, 10).expect("history");
        assert_eq!(page.len(), 2);
        assert_eq!(page[0]["text"], "xin chào");
        assert_eq!(page[0]["from"], "them");
        assert_eq!(page[1]["from"], "me");
        assert_eq!(page[1]["sender"], "");

        let newer = db.history("u1", None, Some(1_500), 10).expect("after");
        assert_eq!(newer.len(), 1);
        assert_eq!(newer[0]["text"], "chào An");
    }

    #[test]
    fn local_msg_map_uses_latest_message_with_msg_id() {
        let dir = TempDir::new("map");
        let db = Db::open(&dir.0).expect("open db");
        assert!(db.cache_message("u1", "them", "An", "một", 1_000, Some("m1"), Some("c1"), "chat.text", ""));
        assert!(db.cache_message("u2", "them", "Bình", "hai", 2_000, Some("m2"), Some("c2"), "chat.text", ""));
        let map = db.local_msg_map();
        assert!(map.contains("\"u1\":\"m1\""), "local_msg_map thiếu u1: {map}");
        assert!(map.contains("\"u2\":\"m2\""), "local_msg_map thiếu u2: {map}");

        // Tin mới nhất không có msgId → server không có mốc để hỏi incremental.
        assert!(db.cache_message("u1", "me", "", "ba", 3_000, None, None, "chat.text", ""));
        let map = db.local_msg_map();
        assert!(!map.contains("\"u1\""), "u1 không nên có mốc khi tin cuối thiếu msgId");
        assert!(map.contains("\"u2\":\"m2\""));
    }

    #[test]
    fn group_ids_roundtrip_in_settings() {
        let dir = TempDir::new("groupids");
        let db = Db::open(&dir.0).expect("open db");
        assert!(db.group_ids().is_empty());
        // Id nhóm thật có thể toàn chữ số — phải giữ nguyên.
        let ids = vec!["2000000000000000001".to_string(), "g123".to_string()];
        db.save_group_ids(&ids);
        let got = db.group_ids();
        assert_eq!(got.len(), 2);
        assert!(got.contains("2000000000000000001"));
        assert!(got.contains("g123"));
        // Ghi đè lần sau thay vì cộng dồn.
        db.save_group_ids(&["42".to_string()]);
        assert_eq!(db.group_ids().into_iter().collect::<Vec<_>>(), vec!["42".to_string()]);
    }

    #[test]
    fn merge_group_ids_adds_without_losing_old_registry() {
        let dir = TempDir::new("mergegroupids");
        let db = Db::open(&dir.0).expect("open db");
        // getlg/v3 incremental: lượt 1 trả nhóm A.
        db.merge_group_ids(&["2000000000000000001".to_string()]);
        // Lượt 2 trả nhóm B (không có A) — A phải sống sót.
        db.merge_group_ids(&["1234567890123456789".to_string()]);
        let got = db.group_ids();
        assert_eq!(got.len(), 2, "merge additive, không mất registry cũ");
        assert!(got.contains("2000000000000000001"));
        assert!(got.contains("1234567890123456789"));
        // Trùng/rỗng/"0" tự khử, không nhân bản.
        db.merge_group_ids(&[
            "2000000000000000001".to_string(),
            String::new(),
            "0".to_string(),
        ]);
        assert_eq!(db.group_ids().len(), 2, "trùng + rỗng + 0 bị bỏ");
        // Persist thật sự: mở lại DB cùng thư mục.
        drop(db);
        let db2 = Db::open(&dir.0).expect("reopen db");
        assert_eq!(db2.group_ids().len(), 2, "registry sống qua restart");
    }

    #[test]
    fn remember_group_persists_identity_avatar_and_member_count() {
        let dir = TempDir::new("remembergroup");
        let db = Db::open(&dir.0).expect("open db");
        // Nguồn 1: getlg/v3 có đủ tên + sĩ số.
        db.remember_group("2000000000000000001", "Dự án Zalux", "https://avt/g.jpg", 5);
        // Nguồn 2: preload `isGroup` chỉ biết loại — không được xoá tên/sĩ số.
        db.remember_group("2000000000000000001", "", "", 0);
        // Nguồn 3: getmg-v2 trả sĩ số cập nhật.
        db.remember_group("2000000000000000001", "", "", 8);
        let row = db
            .conversations()
            .into_iter()
            .find(|r| r.id == "2000000000000000001")
            .expect("nhóm phải vào registry hội thoại");
        assert_eq!(row.name, "Dự án Zalux");
        assert_eq!(row.avatar, "https://avt/g.jpg");
        assert_eq!(row.member_count, 8, "sĩ số chỉ tăng, không hạ");
        assert_eq!(row.conv_type, "group");
        // Nâng cấp loại khi trước đó bị ghi nhầm `user` (resolve_conversation
        // chưa phân giải được) — id nhóm không thể trùng uid nên nâng an toàn.
        db.remember_conversation("9876543210987654321", "", "", "user");
        db.remember_group("9876543210987654321", "Nhóm mới", "", 3);
        let upgraded = db
            .conversations()
            .into_iter()
            .find(|r| r.id == "9876543210987654321")
            .expect("row");
        assert_eq!(upgraded.conv_type, "group");
        assert_eq!(upgraded.member_count, 3);
        // Id rỗng/"0" bỏ qua.
        db.remember_group("", "rác", "", 1);
        db.remember_group("0", "rác", "", 1);
        assert!(db.conversations().iter().all(|r| r.name != "rác"));
    }

    fn cache_oa(db: &Db, id: &str, ts: i64) {
        assert!(db.cache_message("oa1", "them", "OA", id, ts, Some(id), None, "webchat", ""));
        db.update_conversation_last("oa1", "oa", id, "webchat", ts, id, "");
    }

    #[test]
    fn thread_delete_keeps_arrivals_and_preview_after_reopen() {
        let dir = TempDir::new("delete-arrival");
        let db = Db::open_for_account(&dir.0, "1001").unwrap();
        cache_oa(&db, "100", 1000);
        let cutoff = db.thread_delete_cutoff("oa1").unwrap();
        cache_oa(&db, "101", 1000);
        db.delete_thread_local("oa1", cutoff, db.current_db_gen())
            .unwrap();
        drop(db);

        let db = Db::open_for_account(&dir.0, "1001").unwrap();
        let history = db.history("oa1", None, None, 10).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["msgId"], "101");
        assert_eq!(db.conversations()[0].last_msg_id, "101");
        let cutoff = db.thread_delete_cutoff("oa1").unwrap();
        db.delete_thread_local("oa1", cutoff, db.current_db_gen())
            .unwrap();
        assert!(db.history("oa1", None, None, 10).unwrap().is_empty());
        assert!(db.conversations().is_empty());
    }

    #[test]
    fn thread_delete_rolls_back_when_preview_delete_fails() {
        let dir = TempDir::new("delete-rollback");
        let db = Db::open_for_account(&dir.0, "1001").unwrap();
        cache_oa(&db, "100", 1000);
        let cutoff = db.thread_delete_cutoff("oa1").unwrap();
        db.lock()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_delete BEFORE DELETE ON conversations
             BEGIN SELECT RAISE(ABORT, 'cannot remove preview'); END;",
            )
            .unwrap();
        let err = db
            .delete_thread_local("oa1", cutoff, db.current_db_gen())
            .unwrap_err();
        assert!(err.contains("cannot remove preview"));
        assert_eq!(db.history("oa1", None, None, 10).unwrap().len(), 1);
        assert_eq!(db.conversations()[0].last_msg_id, "100");
    }

    #[test]
    fn thread_delete_rejects_account_switch() {
        let dir = TempDir::new("delete-switch");
        let db = Db::open_for_account(&dir.0, "1001").unwrap();
        cache_oa(&db, "100", 1000);
        let generation = db.current_db_gen();
        let cutoff = db.thread_delete_cutoff("oa1").unwrap();
        db.switch_account(&dir.0, "1002").unwrap();
        cache_oa(&db, "200", 1000);
        assert!(db.delete_thread_local("oa1", cutoff, generation).is_err());
        assert_eq!(db.history("oa1", None, None, 1).unwrap()[0]["msgId"], "200");
    }

    #[test]
    fn history_hides_deleted_messages_and_notice_and_decodes_actions() {
        let dir = TempDir::new("delete-decode");
        let db = Db::open(&dir.0).expect("open db");

        // Target khớp globalDelMsgId qua msg_id.
        assert!(db.cache_message(
            "u1",
            "them",
            "An",
            "tin bị xoá global",
            1_000,
            Some("9000000000001"),
            Some("c1"),
            "webchat",
            ""
        ));
        // Target chỉ khớp clientDelMsgId qua cli_msg_id (fallback).
        assert!(db.cache_message(
            "u1",
            "them",
            "An",
            "tin bị xoá client",
            17_000,
            Some("m2"),
            Some("987654321"),
            "webchat",
            ""
        ));
        assert!(db.cache_message(
            "u1",
            "them",
            "Bình",
            "giữ lại",
            34_000,
            Some("m3"),
            Some("c3"),
            "webchat",
            ""
        ));
        // Notice xoá: không được hiện như bubble.
        let del = r#"[{"actionType":0,"clientDelMsgId":987654321,"globalDelMsgId":9000000000001,"type":1,"uidFrom":1,"uidTo":2}]"#;
        assert!(db.cache_message(
            "u1",
            "them",
            "An",
            "[Tin nhắn]",
            51_000,
            Some("d1"),
            Some("dc1"),
            "chat.delete",
            del
        ));
        // Tin hệ thống ghim: text placeholder phải được giải mã.
        let pin = serde_json::json!({
            "action": "msginfo.actionlist",
            "description": "",
            "params": serde_json::json!({
                "msg": {"vi": "%1$s đã ghim tin nhắn %2$s."},
                "highLightsV2": [{"dpn": "Dô La"}, {"dpn": "gì thế ku?"}]
            }).to_string()
        })
        .to_string();
        assert!(db.cache_message(
            "u1",
            "them",
            "An",
            "[Tin nhắn]",
            68_000,
            Some("p1"),
            Some("pc1"),
            "webchat",
            &pin
        ));

        let deleted = db.deleted_msg_ids("u1");
        assert!(deleted.contains("9000000000001"));
        assert!(deleted.contains("987654321"));

        let page = db.history("u1", None, None, 20).expect("history");
        let texts: Vec<&str> = page
            .iter()
            .filter_map(|m| m.get("text").and_then(Value::as_str))
            .collect();
        assert!(!texts.contains(&"tin bị xoá global"), "target global còn: {texts:?}");
        assert!(!texts.contains(&"tin bị xoá client"), "target client còn: {texts:?}");
        assert!(!texts.contains(&"[Tin nhắn]"), "notice/placeholder còn: {texts:?}");
        assert!(texts.contains(&"giữ lại"));
        assert!(texts.contains(&"Dô La đã ghim tin nhắn gì thế ku."));
        assert!(page.iter().all(|m| m["msg_type"] != "chat.delete"));
    }

    #[test]
    fn delete_messages_by_ids_matches_global_or_client_id() {
        let dir = TempDir::new("delete-ids");
        let db = Db::open(&dir.0).expect("open db");
        assert!(db.cache_message("u1", "them", "An", "a", 1_000, Some("g1"), Some("c1"), "webchat", ""));
        assert!(db.cache_message("u1", "them", "An", "b", 17_000, Some("g2"), Some("c2"), "webchat", ""));
        assert_eq!(db.delete_messages_by_ids(&["g1".to_string()]), 1);
        assert_eq!(db.delete_messages_by_ids(&["c2".to_string()]), 1);
        assert_eq!(db.count_messages("u1"), 0);
    }

    #[test]
    fn insert_sent_is_visible_in_history() {
        let dir = TempDir::new("sent");
        let db = Db::open(&dir.0).expect("open db");
        assert!(db.insert_sent("g1", "hello", 42));
        let page = db.history("g1", None, None, 10).expect("history");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0]["from"], "me");
        assert_eq!(page[0]["text"], "hello");
    }

    #[test]
    fn cache_message_dedupes_by_msg_id_and_prefers_decoded_text() {
        let dir = TempDir::new("dedupe");
        let db = Db::open(&dir.0).expect("open db");
        assert!(db.cache_message("t", "me", "A", "[Tin nhắn]", 1000, Some("m1"), Some("c1"), "webchat", "{}"));
        assert!(!db.cache_message("t", "me", "A", "A đã ghim tin nhắn B.", 1200, Some("m1"), Some("c1"), "webchat", "{}"));
        let rows = db.history("t", None, None, 10).expect("history");
        assert_eq!(rows.len(), 1, "cùng msg_id chỉ 1 dòng");
        assert_eq!(rows[0]["text"], "A đã ghim tin nhắn B.");
    }

    #[test]
    fn open_cleans_duplicate_msg_ids_and_merges_reactions() {
        let dir = TempDir::new("dedupe2");
        {
            let db = Db::open(&dir.0).expect("open db");
            let conn = db.lock().expect("lock");
            conn.execute(
                "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id, reactions)
                 VALUES ('t','me','A','[Tệp]',1000,'m1',NULL)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id, reactions)
                 VALUES ('t','me','A','file.pdf',1001,'m1','{\"/-heart\":[\"u1\"]}')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&dir.0).expect("reopen db");
        let rows = db.history("t", None, None, 10).expect("history");
        assert_eq!(rows.len(), 1, "mở lại phải dọn bản trùng");
        assert_eq!(rows[0]["text"], "file.pdf");
        assert_eq!(rows[0]["reactions"]["/-heart"][0], "u1");
    }

    #[test]
    fn cleanup_keeps_empty_msg_id_rows_and_merges_longest_content() {
        let dir = TempDir::new("dedupe3");
        {
            let db = Db::open(&dir.0).expect("open db");
            let conn = db.lock().expect("lock");
            conn.execute(
                "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id, content)
                 VALUES ('t','me','A','một',1000,'m1','{\"a\":1}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id, content)
                 VALUES ('t','me','A','một',1001,'m1','{\"a\":1,\"b\":2}')",
                [],
            )
            .unwrap();
            // msg_id rỗng là dữ liệu cũ: không được GROUP BY/cleanup xoá.
            conn.execute(
                "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id)
                 VALUES ('t','me','A','giữ một',2000,'')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id)
                 VALUES ('t','me','A','giữ hai',2001,'')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&dir.0).expect("reopen db");
        let conn = db.lock().expect("lock");
        let dup: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE msg_id='m1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dup, 1, "bản trùng cùng msg_id phải gộp");
        let content: String = conn
            .query_row(
                "SELECT content FROM messages WHERE msg_id='m1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(content, "{\"a\":1,\"b\":2}", "phải gộp content dài hơn");
        let empty: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE msg_id=''",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(empty, 2, "msg_id rỗng không được bị cleanup xoá");
    }

    #[test]
    fn cache_message_distinct_msg_ids_within_15s_not_dropped() {
        let dir = TempDir::new("dedupe-15s");
        let db = Db::open(&dir.0).expect("open db");
        assert!(db.cache_message(
            "t1",
            "me",
            "Me",
            "[Ảnh]",
            10_000,
            Some("mid_1"),
            Some("cid_1"),
            "chat.photo",
            "{\"href\":\"a.jpg\"}",
        ));
        assert!(db.cache_message(
            "t1",
            "me",
            "Me",
            "[Ảnh]",
            11_500,
            Some("mid_2"),
            Some("cid_2"),
            "chat.photo",
            "{\"href\":\"b.jpg\"}",
        ));
        let hist = db.history("t1", None, None, 20).expect("history");
        assert_eq!(
            hist.len(),
            2,
            "2 ảnh khác msg_id gửi trong 15s không được gộp mất"
        );
    }

    #[test]
    fn search_messages_vietnamese_case_insensitive_and_respects_deleted() {
        let dir = TempDir::new("search-vi");
        let db = Db::open(&dir.0).expect("open db");
        db.cache_message("t1", "peer", "An", "Họp ĐẦU TUẦN lúc 9h", 1000, Some("m1"), None, "webchat", "");
        db.cache_message("t1", "me", "", "Đã nhận đơn hàng", 2000, Some("m2"), None, "webchat", "");
        db.cache_message("t1", "peer", "An", "Tin bị xoá có đầu tuần", 3000, Some("m3"), None, "webchat", "");
        db.cache_message(
            "t1",
            "peer",
            "An",
            "",
            3500,
            Some("del1"),
            None,
            "chat.delete",
            "[{\"globalDelMsgId\":\"m3\"}]",
        );
        db.cache_message("t2", "peer", "Bình", "Đầu tuần vui vẻ", 4000, Some("m4"), None, "webchat", "");

        let in_t1 = db.search_messages(Some("t1"), "đầu tuần", 20).expect("search t1");
        assert_eq!(in_t1.len(), 1);
        assert_eq!(in_t1[0]["msgId"], "m1");

        let global = db.search_messages(None, "ĐẦU TUẦN", 20).expect("search global");
        assert_eq!(global.len(), 2);
        assert_eq!(global[0]["msgId"], "m4");
        assert_eq!(global[1]["msgId"], "m1");
    }

    #[test]
    fn prune_stale_global_id_groups_cleans_phantom_entries() {
        let dir = TempDir::new("prune-gid-groups");
        let db = Db::open(&dir.0).expect("open db");
        let gid_empty = "PTKF91J5K60LUPR271ILABCDEF123456";
        let gid_with_msg = "VT5FKOEG1MFULKNHH1234567890ABCDE";
        let real_group = "2000000000000000001";
        db.merge_group_ids(&[
            gid_empty.to_string(),
            gid_with_msg.to_string(),
            real_group.to_string(),
        ]);
        db.remember_conversation(gid_empty, "", "", "group");
        db.remember_conversation(gid_with_msg, "", "", "group");
        db.remember_group(real_group, "Nhóm thật", "", 5);
        db.cache_message(gid_with_msg, "them", "VinaPhone", "Khuyến mãi", 1000, Some("m1"), None, "webchat", "");

        db.prune_stale_global_id_groups();

        let gids = db.group_ids();
        assert!(gids.contains(real_group));
        assert!(!gids.contains(gid_empty));
        assert!(!gids.contains(gid_with_msg));
        let convs = db.conversations();
        assert!(!convs.iter().any(|c| c.id == gid_empty), "globalId rỗng phải bị xoá");
        let kept = convs.iter().find(|c| c.id == gid_with_msg).expect("giữ hội thoại có tin");
        assert_eq!(kept.conv_type, "unknown", "không được giữ cờ group trên globalId");
        assert_eq!(db.latest_sender_name(gid_with_msg).as_deref(), Some("VinaPhone"));
    }

    #[test]
    fn conv_msg_status_monotonic_and_hydrates_history_ticks() {
        let dir = TempDir::new("msg-status-wm");
        let db = Db::open(&dir.0).expect("open db");
        db.cache_message("t1", "me", "", "m1", 1000, Some("100"), Some("c1"), "webchat", "");
        db.cache_message("t1", "me", "", "m2", 2000, Some("200"), Some("c2"), "webchat", "");
        db.cache_message("t1", "me", "", "m3", 3000, Some("300"), Some("c3"), "webchat", "");

        db.upsert_msg_status("t1", "u1", 150, 250, 5000);
        // Không được giảm watermark khi nhận mốc nhỏ hơn.
        db.upsert_msg_status("t1", "u1", 50, 100, 6000);
        let rows = db.list_msg_status("t1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, 150);
        assert_eq!(rows[0].2, 250);

        let hist = db.history("t1", None, None, 10).expect("history");
        assert_eq!(hist.len(), 3);
        assert_eq!(hist[0]["seen"], true);
        assert_eq!(hist[0]["delivered"], true);
        assert_eq!(hist[1]["seen"], false);
        assert_eq!(hist[1]["delivered"], true);
        assert_eq!(hist[2]["seen"], false);
        assert_eq!(hist[2]["delivered"], false);
    }

    #[test]
    fn hidden_trashed_messages_and_local_todos_persist_cleanly() {
        let dir = TempDir::new("hidden-trash-todo");
        let db = Db::open(&dir.0).expect("open db");
        db.cache_message("t1", "them", "An", "Tin bí mật", 1000, Some("m1"), Some("c1"), "webchat", "");
        db.cache_message("t1", "them", "An", "Tin rác", 2000, Some("m2"), Some("c2"), "webchat", "");

        assert_eq!(db.set_message_hidden("t1", "m1", "c1", 1000, true).unwrap(), 1);
        assert_eq!(db.set_message_trashed("t1", "m2", "c2", 2000, true).unwrap(), 1);

        let hist = db.history("t1", None, None, 10).unwrap();
        assert_eq!(hist.len(), 1, "tin trong thùng rác không hiện trong history mặc định");
        assert_eq!(hist[0]["msgId"], "m1");
        assert_eq!(hist[0]["hidden"], true);

        let hidden_list = db.list_hidden_or_trashed_messages(20);
        assert_eq!(hidden_list.len(), 2);

        let todo = db.todo_insert_local("Kiểm tra bản build", 0, "t1").unwrap();
        let tid = todo["id"].as_str().unwrap().to_string();
        assert!(tid.starts_with("local-"));
        assert_eq!(db.todo_list_local().len(), 1);
        db.todo_toggle_local(&tid, true).unwrap();
        assert_eq!(db.todo_list_local()[0]["status"], 2);
        db.todo_delete_local(&tid).unwrap();
        assert!(db.todo_list_local().is_empty());
    }

    #[test]
    fn permanent_delete_and_clear_trash_preserve_hidden_messages() {
        let dir = TempDir::new("perm-delete-trash");
        let db = Db::open(&dir.0).expect("open db");
        db.cache_message("t1", "them", "An", "Tin ẩn", 1000, Some("m1"), Some("c1"), "webchat", "");
        db.cache_message("t1", "them", "An", "Tin rác 1", 2000, Some("m2"), Some("c2"), "webchat", "");
        db.cache_message("t1", "them", "An", "Tin rác 2", 3000, Some("m3"), Some("c3"), "webchat", "");
        db.cache_message("t1", "them", "An", "Tin bình thường", 4000, Some("m4"), Some("c4"), "webchat", "");

        assert_eq!(db.set_message_hidden("t1", "m1", "c1", 1000, true).unwrap(), 1);
        assert_eq!(db.set_message_trashed("t1", "m2", "c2", 2000, true).unwrap(), 1);
        assert_eq!(db.set_message_trashed("t1", "m3", "c3", 3000, true).unwrap(), 1);

        // Xoá hẳn 1 tin trong thùng rác
        assert_eq!(db.permanently_delete_trashed_message("t1", "m2", "c2", 2000).unwrap(), 1);
        assert!(db.is_message_deleted("t1", Some("m2"), Some("c2"), 2000));
        // Không xoá tin đang chỉ ẩn (hidden = 1, trashed = 0)
        assert_eq!(db.permanently_delete_trashed_message("t1", "m1", "c1", 1000).unwrap(), 0);
        assert!(!db.is_message_deleted("t1", Some("m1"), Some("c1"), 1000));

        // Dọn sạch thùng rác: chỉ xoá m3 (trashed = 1), giữ nguyên m1 (hidden) và m4 (bình thường)
        assert_eq!(db.clear_all_trashed_messages().unwrap(), 1);
        assert!(db.is_message_deleted("t1", Some("m3"), Some("c3"), 3000));
        assert!(!db.is_message_deleted("t1", Some("m1"), Some("c1"), 1000));
        assert!(!db.is_message_deleted("t1", Some("m4"), Some("c4"), 4000));

        let remaining = db.list_hidden_or_trashed_messages(20);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["msg_id"], "m1");
    }

    #[test]
    fn recall_messages_by_ids_and_cleanup_recalled_notices() {
        let dir = TempDir::new("recall-undo");
        let db = Db::open(&dir.0).expect("open db");
        db.cache_message("t1", "them", "An", "Tin gốc cần thu hồi", 1000, Some("777001"), Some("c777"), "webchat", "");
        // Giả lập dòng notice `chat.undo` cũ còn tồn đọng trong DB trước khi cleanup.
        db.cache_message(
            "t1",
            "them",
            "An",
            "[Tin nhắn]",
            2000,
            Some("777002"),
            Some("c778"),
            "chat.undo",
            r#"{"content":{"globalMsgId":777001,"cliMsgId":0,"deleteMsg":0}}"#,
        );
        // Mở lại DB để kích hoạt `cleanup_recalled_notices`.
        drop(db);
        let db = Db::open(&dir.0).expect("reopen db");
        let hist = db.history("t1", None, None, 10).unwrap();
        assert_eq!(hist.len(), 1, "dòng notice chat.undo phải bị dọn sạch");
        assert_eq!(hist[0]["msgId"], "777001");
        assert_eq!(hist[0]["msg_type"], "chat.undo");
        assert_eq!(hist[0]["text"], "Tin nhắn đã được thu hồi");

        // Kiểm tra trực tiếp `recall_messages_by_ids` trên 1 tin khác.
        db.cache_message("t1", "me", "", "Tin thứ hai", 3000, Some("888001"), Some("c888"), "webchat", "");
        assert_eq!(db.recall_messages_by_ids(&["888001".to_string()]), 1);
        let hist2 = db.history("t1", None, None, 10).unwrap();
        let m2 = hist2.iter().find(|r| r["msgId"] == "888001").unwrap();
        assert_eq!(m2["msg_type"], "chat.undo");
        assert_eq!(m2["text"], "Tin nhắn đã được thu hồi");
    }

    #[test]
    fn filter_messages_global_finds_mentions_and_reactions() {
        let dir = TempDir::new("filter-global");
        let db = Db::open(&dir.0).expect("open db");
        db.cache_message("g1", "peer", "An", "Chào @Tuấn vào họp nhé", 1000, Some("m1"), None, "webchat", "");
        db.cache_message("g2", "peer", "Bình", "Thông báo @All gấp", 2000, Some("m2"), None, "webchat", "");
        db.cache_message("t1", "peer", "Chi", "Tin thường có tim", 3000, Some("m3"), None, "webchat", "");
        assert!(db.apply_reaction("m3", "❤️", "u1", false));

        let mentions = db.filter_messages_global("mentions", "999", "Tuấn", 20).expect("mentions");
        assert_eq!(mentions.len(), 2);
        assert_eq!(mentions[0]["msgId"], "m2");
        assert_eq!(mentions[1]["msgId"], "m1");

        let reacts = db.filter_messages_global("reactions", "999", "Tuấn", 20).expect("reactions");
        assert_eq!(reacts.len(), 1);
        assert_eq!(reacts[0]["msgId"], "m3");
    }

    #[test]
    fn recent_activity_events_khong_deadlock_va_gom_du_su_kien() {
        let dir = TempDir::new("recent-activity");
        let db = Db::open(&dir.0).expect("open db");
        let _ = db.todo_insert_local("Họp sprint chiều nay", 1_765_000_000_000, "g1");
        db.cache_message(
            "u2",
            "them",
            "An",
            "",
            1_765_000_001_000,
            Some("c1"),
            None,
            "chat.recommended",
            r#"{"action":"recommened.calltime","params":"{\"duration\":0,\"callType\":1}"}"#,
        );
        db.cache_message(
            "g1",
            "them",
            "Bình",
            "Chào @Dô La nhé",
            1_765_000_002_000,
            Some("m2"),
            None,
            "webchat",
            "",
        );
        let events = db.recent_activity_events("Dô La", 20);
        assert!(events.iter().any(|e| e["kind"] == "reminder"), "thiếu nhắc hẹn");
        assert!(events.iter().any(|e| e["kind"] == "call" && e["missed"] == true), "thiếu cuộc gọi nhỡ");
        assert!(events.iter().any(|e| e["kind"] == "activity"), "thiếu @mention");
    }

    #[test]
    fn call_log_dedupes_by_call_id_and_preserves_duration() {
        let dir = TempDir::new("call-dedupe");
        let db = Db::open(&dir.0).expect("open db");
        let local_content = r#"{"action":"recommened.groupcall","title":"sendGroupCallMessage","description":"Cuộc gọi video nhóm","params":"{\"callId\":1448727589,\"groupId\":718482615,\"type\":1,\"duration\":45,\"isEnableCallback\":1}"}"#;
        assert!(db.cache_message(
            "559422071561687871",
            "me",
            "",
            "Cuộc gọi video nhóm",
            1_796_582_000_000,
            None,
            Some("grpcall-1448727589"),
            "chat.recommended",
            local_content,
        ));
        // Lần gọi lạc quan thứ 2 cùng callId phải bị dedupe.
        assert!(!db.cache_message(
            "559422071561687871",
            "me",
            "",
            "Cuộc gọi video nhóm",
            1_796_582_000_500,
            None,
            Some("grpcall-1448727589"),
            "chat.recommended",
            local_content,
        ));
        // Sau đó server đồng bộ về cùng callId (có msg_id nhưng không có duration) -> gộp 1 dòng, giữ duration=45.
        let server_content = r#"{"action":"recommened.groupcall","title":"sendGroupCallMessage","description":"Cuộc gọi nhóm","params":"{\"callId\":1448727589,\"type\":1}"}"#;
        assert!(!db.cache_message(
            "559422071561687871",
            "me",
            "",
            "sendGroupCallMessage",
            1_796_582_001_000,
            Some("78899001122"),
            Some("c-srv-1"),
            "chat.recommended",
            server_content,
        ));
        let hist = db.history("559422071561687871", None, None, 10).unwrap();
        assert_eq!(hist.len(), 1, "phải gộp thành 1 badge duy nhất theo callId");
        assert_eq!(hist[0]["msgId"], "78899001122");
        assert_eq!(
            Db::extract_call_duration(hist[0]["content"].as_str().unwrap_or("")),
            45,
            "phải bảo toàn duration đã đo cục bộ"
        );
    }

    #[test]
    fn delete_messages_by_ids_rolls_back_conversation_preview() {
        let dir = TempDir::new("del-preview");
        let db = Db::open(&dir.0).expect("open db");
        db.cache_message("cloud1", "me", "", "Ảnh cũ", 1_000, Some("m1"), Some("c1"), "chat.photo", "");
        db.cache_message("cloud1", "me", "", "Ảnh mới xoá", 2_000, Some("m2"), Some("c2"), "chat.photo", "");
        db.update_conversation_last("cloud1", "cloud", "Ảnh mới xoá", "chat.photo", 2_000, "m2", "c2");

        assert_eq!(db.delete_messages_by_ids(&["m2".to_string()]), 1);
        let conv = db
            .conversations()
            .into_iter()
            .find(|c| c.id == "cloud1")
            .expect("cloud1 phải tồn tại");
        assert_eq!(conv.last_text, "Ảnh cũ");
        assert_eq!(conv.last_ts, 1_000);
    }

    #[test]
    fn switch_account_isolates_history_and_backs_up_untagged_legacy_db() {
        let dir = TempDir::new("acct-isolation");
        // Giả lập DB legacy chưa gắn account_uid (trộn dữ liệu cũ).
        {
            let legacy = Db::open(&dir.0).expect("open legacy");
            legacy.cache_message("old_t", "them", "Old", "Tin cũ", 1000, Some("m0"), None, "webchat", "");
            legacy.set_setting("sync_ik", "old-ik");
        }
        let db = Db::open_for_account(&dir.0, "1001").expect("open acct 1001");
        assert_eq!(db.message_count(), 0, "DB tài khoản mới phải sạch hoàn toàn");
        assert!(db.setting("sync_ik").is_none(), "không được kế thừa sync_ik từ DB legacy");
        assert_eq!(db.setting("account_uid").as_deref(), Some("1001"));
        assert!(dir.0.join("zalo-lite.legacy.db.bak").exists(), "DB legacy phải được backup an toàn");

        // Ghi tin cho tài khoản 1001, sau đó chuyển sang 2002.
        db.cache_message("t_a", "me", "", "Xin chào A", 2000, Some("m1"), None, "webchat", "");
        db.remember_user("u_a", "Bạn A");
        db.switch_account(&dir.0, "2002").expect("switch to 2002");
        assert_eq!(db.message_count(), 0, "tài khoản 2002 không được thấy tin của 1001");
        assert!(db.user_names().is_empty());
        assert_eq!(db.setting("account_uid").as_deref(), Some("2002"));

        // Ghi tin cho 2002, đăng xuất -> switch_to_empty -> 0 tin.
        db.cache_message("t_b", "them", "B", "Tin B", 3000, Some("m2"), None, "webchat", "");
        db.switch_to_empty().expect("switch empty");
        assert_eq!(db.message_count(), 0);

        // Đăng nhập lại 1001 -> dữ liệu cũ của 1001 vẫn nguyên vẹn, không dính B.
        db.switch_account(&dir.0, "1001").expect("switch back 1001");
        assert_eq!(db.message_count(), 1);
        let h = db.history("t_a", None, None, 10).unwrap();
        assert_eq!(h.len(), 1);
        assert_eq!(h[0]["text"], "Xin chào A");
        assert!(db.history("t_b", None, None, 10).unwrap().is_empty());
    }

    #[test]
    fn wipe_all_clears_user_names_and_local_todos_and_sync_pins() {
        let dir = TempDir::new("wipe-and-pins");
        let db = Db::open(&dir.0).expect("open");
        db.remember_user("u1", "An");
        db.remember_conversation("u1", "An", "", "user");
        db.remember_conversation("u2", "Bình", "", "user");
        db.set_conversation_flags("u1", None, None, Some(true), None);
        db.sync_pinned_flags(&["u2".to_string()]);
        let convs = db.conversations();
        assert!(!convs.iter().find(|c| c.id == "u1").unwrap().pinned);
        assert!(convs.iter().find(|c| c.id == "u2").unwrap().pinned);

        db.wipe_all().expect("wipe");
        assert!(db.user_names().is_empty());
        assert!(db.conversations().is_empty());
    }

    #[test]
    fn set_group_avatars_roundtrips_and_caps_at_four() {
        let dir = TempDir::new("group-avatars");
        let db = Db::open(&dir.0).expect("open");
        db.remember_group("g100", "Nhóm A", "", 6);
        db.set_group_avatars(
            "g100",
            &[
                "https://avt/1.jpg".into(),
                "https://avt/default".into(),
                "   ".into(),
                "https://avt/2.jpg".into(),
                "https://avt/1.jpg".into(),
                "https://avt/3.jpg".into(),
                "https://avt/4.jpg".into(),
                "https://avt/5.jpg".into(),
            ],
        );
        // Danh sách rỗng / toàn default không được xoá dữ liệu đã lưu.
        db.set_group_avatars("g100", &["https://avt/default".into(), "".into()]);

        let row = db
            .conversations()
            .into_iter()
            .find(|r| r.id == "g100")
            .expect("g100 phải tồn tại");
        assert_eq!(
            row.member_avatars,
            vec![
                "https://avt/1.jpg",
                "https://avt/2.jpg",
                "https://avt/3.jpg",
                "https://avt/4.jpg",
            ]
        );
    }

    #[test]
    fn prune_empty_synced_conversations_cleans_only_phantom_rows() {
        let dir = TempDir::new("prune-empty-convs");
        {
            let db = Db::open(&dir.0).expect("open");
            // 1) Hàng rỗng thuần từ sync cũ -> PHẢI bị dọn.
            db.remember_conversation("phantom_user", "Bạn chưa chat", "", "user");
            db.remember_group("phantom_group", "Nhóm trống", "", 5);
            // 2) Hội thoại có last_text -> GIỮ.
            db.remember_conversation("chatted_preview", "Có preview", "", "user");
            db.update_conversation_last("chatted_preview", "user", "Xin chào", "webchat", 1000, "m1", "c1");
            // 3) Hội thoại last_text rỗng nhưng có tin trong bảng messages -> GIỮ.
            db.remember_conversation("has_msg", "Có tin", "", "user");
            db.cache_message("has_msg", "them", "A", "Hello", 2000, Some("m2"), None, "webchat", "");
            // 4) Hội thoại ghim -> GIỮ.
            db.remember_conversation("pinned_empty", "Ghim", "", "user");
            db.set_conversation_flags("pinned_empty", None, None, Some(true), None);
            // 5) Hội thoại ẩn -> GIỮ.
            db.remember_conversation("hidden_empty", "Ẩn", "", "user");
            db.set_conversation_flags("hidden_empty", Some(true), None, None, None);
            // 6) Cloud của tôi -> GIỮ.
            db.remember_conversation("cloud_empty", "Cloud của tôi", "", "cloud");

            let removed = db.prune_empty_synced_conversations();
            assert_eq!(removed, 2, "chỉ dọn đúng 2 hàng phantom rỗng");
            let ids: std::collections::HashSet<String> =
                db.conversations().into_iter().map(|c| c.id).collect();
            assert!(!ids.contains("phantom_user"));
            assert!(!ids.contains("phantom_group"));
            assert!(ids.contains("chatted_preview"));
            assert!(ids.contains("has_msg"));
            assert!(ids.contains("pinned_empty"));
            assert!(ids.contains("hidden_empty"));
            assert!(ids.contains("cloud_empty"));

            // Chèn thêm 1 hàng phantom rồi reopen để kiểm tra init_schema tự dọn.
            db.remember_conversation("phantom_reopen", "Rỗng reopen", "", "user");
        }
        let db2 = Db::open(&dir.0).expect("reopen");
        let ids2: std::collections::HashSet<String> =
            db2.conversations().into_iter().map(|c| c.id).collect();
        assert!(!ids2.contains("phantom_reopen"), "init_schema phải tự dọn hàng rỗng");
        assert!(ids2.contains("chatted_preview"));
        assert!(ids2.contains("has_msg"));
        assert!(ids2.contains("pinned_empty"));
        assert!(ids2.contains("hidden_empty"));
        assert!(ids2.contains("cloud_empty"));
    }

    #[test]
    fn save_sync_partition_batch_inserts_dedupes_and_updates_conversation_fast() {
        let dir = TempDir::new("sync-batch-fast");
        let db = Db::open(&dir.0).expect("open db");
        let rows: Vec<SyncMsgRow> = (1..=2000)
            .map(|i| SyncMsgRow {
                direction: if i % 2 == 0 { "me".into() } else { "them".into() },
                sender: if i % 2 == 0 { String::new() } else { "An".into() },
                text: format!("Tin số {i}"),
                ts: 1_700_000_000_000 + i,
                msg_id: Some(format!("mid_{i}")),
                cli_msg_id: Some(format!("cid_{i}")),
                msg_type: "webchat".into(),
                content: String::new(),
                recall_ids: Vec::new(),
                ..Default::default()
            })
            .collect();
        let conv = SyncConvUpdate {
            conv_type: "user".into(),
            name: "An".into(),
            hint_oa: false,
            last_label: "Tin số 2000".into(),
            last_msg_type: "webchat".into(),
            last_ts: 1_700_000_002_000,
            last_msg_id: "mid_2000".into(),
            last_cli_msg_id: "cid_2000".into(),
        };
        let t0 = std::time::Instant::now();
        let n1 = db.save_sync_partition_batch("u_fast", &rows, Some(&conv));
        let elapsed = t0.elapsed();
        assert_eq!(n1, 2000);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "2000 tin trong 1 transaction phải cực nhanh, thực tế {:?}",
            elapsed
        );
        // Chạy lại cùng batch -> dedupe hoàn toàn 0 tin mới.
        let n2 = db.save_sync_partition_batch("u_fast", &rows, Some(&conv));
        assert_eq!(n2, 0);
        let c = db
            .conversations()
            .into_iter()
            .find(|x| x.id == "u_fast")
            .expect("u_fast phải tồn tại");
        assert_eq!(c.last_text, "Tin số 2000");
        assert_eq!(c.last_ts, 1_700_000_002_000);
    }

    #[test]
    fn unresolved_senders_and_resolve_names_update_group_messages_and_backfill() {
        let dir = TempDir::new("resolve-senders");
        let db = Db::open(&dir.0).expect("open db");
        let gid1 = "26TNDJ1ISF3GGC0TDTE7B45Q9QNNP4O0";
        let gid2 = "2LFA3MOGNDT2K4G29KOID0BUK2EHDLG0";
        db.cache_message("g_res", "them", gid1, "Chào cả nhà", 1000, Some("m1"), None, "webchat", "");
        db.cache_message("g_res", "them", gid2, "Có ai ở sảnh không?", 2000, Some("m2"), None, "webchat", "");
        db.cache_message("g_res", "them", "Bạn Quen", "Có mình", 3000, Some("m3"), None, "webchat", "");

        let unresolved = db.unresolved_sender_ids(Some("g_res"), 50);
        assert_eq!(unresolved.len(), 2);
        assert!(unresolved.contains(&gid1.to_string()));
        assert!(unresolved.contains(&gid2.to_string()));

        let n = db.resolve_sender_names(&[
            (gid1.to_string(), "Thái Trang".to_string()),
            (gid2.to_string(), "Anh Minh B12".to_string()),
        ]);
        assert_eq!(n, 2);
        assert!(db.unresolved_sender_ids(Some("g_res"), 50).is_empty());

        let hist = db.history("g_res", None, None, 10).unwrap();
        let senders: Vec<&str> = hist.iter().filter_map(|v| v["sender"].as_str()).collect();
        assert_eq!(senders, vec!["Thái Trang", "Anh Minh B12", "Bạn Quen"]);

        // Tin mới đến mang lại gid1 -> backfill cập nhật ngay từ user_names.
        db.cache_message("g_res", "them", gid1, "Tin mới", 4000, Some("m4"), None, "webchat", "");
        assert_eq!(db.backfill_cached_sender_names(), 1);
        let hist2 = db.history("g_res", None, None, 10).unwrap();
        assert_eq!(hist2.last().unwrap()["sender"], "Thái Trang");
    }

    #[test]
    fn repair_synced_message_labels_fixes_video_doodle_link_and_contact() {
        let dir = TempDir::new("repair-labels");
        let db = Db::open(&dir.0).expect("open db");
        db.cache_message("t1", "them", "An", "[Tin nhắn]", 1000, Some("m1"), None, "chat.video.msg", "{}");
        db.cache_message("t1", "them", "An", "[Tin nhắn]", 2000, Some("m2"), None, "chat.doodle", "{}");
        db.cache_message(
            "t1",
            "them",
            "An",
            "[Cuộc gọi]",
            3000,
            Some("m3"),
            None,
            "chat.recommended",
            r#"{"action":"recommened.link","href":"https://example.com"}"#,
        );
        db.cache_message(
            "t1",
            "them",
            "An",
            "[Cuộc gọi]",
            4000,
            Some("m4"),
            None,
            "chat.recommended",
            r#"{"action":"recommened.user","params":"123"}"#,
        );
        db.cache_message(
            "t1",
            "them",
            "An",
            "[Cuộc gọi]",
            5000,
            Some("m5"),
            None,
            "chat.recommended",
            r#"{"action":"recommened.misscall"}"#,
        );

        let fixed = db.repair_synced_message_labels();
        assert_eq!(fixed, 4);

        let hist = db.history("t1", None, None, 10).unwrap();
        let texts: Vec<&str> = hist.iter().filter_map(|v| v["text"].as_str()).collect();
        assert_eq!(
            texts,
            vec!["[Video]", "[Hình vẽ]", "[Liên kết]", "[Danh thiếp]", "[Cuộc gọi]"]
        );
    }

    #[test]
    fn cache_message_dedupes_by_cli_msg_id_and_exact_ts_across_sources() {
        let dir = TempDir::new("dedupe-climid");
        let db = Db::open(&dir.0).expect("open db");

        // 1) Optimistic local message (chưa có msg_id) rồi WS/sync trả về cùng cli_msg_id có msg_id + mentions.
        assert!(db.cache_message(
            "t1",
            "me",
            "",
            "Chào @An",
            10_000,
            None,
            Some("cli_100"),
            "webchat",
            r#"{"text":"Chào @An","quote":{"msg":"hi"}}"#,
        ));
        assert!(!db.cache_message(
            "t1",
            "me",
            "",
            "Chào @An",
            10_200,
            Some("mid_100"),
            Some("cli_100"),
            "webchat",
            r#"{"text":"Chào @An","mentions":[{"uid":"u2","pos":5,"len":3,"type":0}]}"#,
        ));
        // Bản khác cùng cli_msg_id dù khác msg_id (vd. sync vs history) cũng KHÔNG được nhân đôi.
        assert!(!db.cache_message(
            "t1",
            "me",
            "",
            "Chào @An",
            10_250,
            Some("mid_100_alt"),
            Some("cli_100"),
            "webchat",
            "{}",
        ));
        // Trùng chính xác (thread_id, direction, ts, msg_type, text) với msg_id/cli_msg_id khác nguồn -> không nhân đôi.
        assert!(db.cache_message(
            "t1",
            "them",
            "An",
            "Hẹn 8h nhé",
            20_000,
            Some("mid_200a"),
            Some("cli_200a"),
            "webchat",
            "",
        ));
        assert!(!db.cache_message(
            "t1",
            "them",
            "An",
            "Hẹn 8h nhé",
            20_000,
            Some("mid_200b"),
            Some("cli_200b"),
            "webchat",
            "",
        ));

        let hist = db.history("t1", None, None, 20).expect("history");
        assert_eq!(hist.len(), 2, "không được tạo bản trùng theo cli_msg_id hoặc exact ts");
        assert_eq!(hist[0]["msgId"], "mid_100");
        let c0: Value = serde_json::from_str(hist[0]["content"].as_str().unwrap()).unwrap();
        assert!(c0.get("quote").is_some(), "phải giữ quote khi merge content");
        assert!(c0.get("mentions").is_some(), "phải giữ mentions khi merge content");
    }

    #[test]
    fn save_sync_partition_batch_dedupes_by_cli_msg_id_and_exact_signature() {
        let dir = TempDir::new("sync-dedupe-climid");
        let db = Db::open(&dir.0).expect("open db");

        // Tin đã có sẵn từ WS queue / preload với cli_msg_id = "c1" và msg_id khác / null.
        assert!(db.cache_message(
            "g1",
            "them",
            "Bình",
            "Báo cáo xong rồi",
            50_000,
            Some("mid_ws_1"),
            Some("c1"),
            "webchat",
            "",
        ));
        assert!(db.cache_message(
            "g1",
            "them",
            "Bình",
            "[Ảnh]",
            51_000,
            Some("mid_ws_2"),
            Some("c2"),
            "chat.photo",
            r#"{"href":"https://cdn.zalo/photo1.jpg"}"#,
        ));

        let rows = vec![
            // Cùng cli_msg_id = "c1" dù msg_id khác ("mid_sync_1") -> PHẢI bỏ qua!
            SyncMsgRow {
                direction: "them".into(),
                sender: "Bình".into(),
                text: "Báo cáo xong rồi".into(),
                ts: 50_005,
                msg_id: Some("mid_sync_1".into()),
                cli_msg_id: Some("c1".into()),
                msg_type: "webchat".into(),
                content: String::new(),
                recall_ids: Vec::new(),
                ..Default::default()
            },
            // Khác cả msg_id & cli_msg_id nhưng trùng chính xác (ts, direction, text) -> PHẢI bỏ qua!
            SyncMsgRow {
                direction: "them".into(),
                sender: "Bình".into(),
                text: "Báo cáo xong rồi".into(),
                ts: 50_000,
                msg_id: Some("mid_sync_1b".into()),
                cli_msg_id: Some("c1_alt".into()),
                msg_type: "webchat".into(),
                content: String::new(),
                recall_ids: Vec::new(),
                ..Default::default()
            },
            // Cùng (ts, msg_type, content_prefix) cho nhãn [Ảnh] -> PHẢI bỏ qua!
            SyncMsgRow {
                direction: "them".into(),
                sender: "Bình".into(),
                text: "[Ảnh]".into(),
                ts: 51_000,
                msg_id: Some("mid_sync_2".into()),
                cli_msg_id: Some("c2_alt".into()),
                msg_type: "chat.photo".into(),
                content: r#"{"href":"https://cdn.zalo/photo1.jpg"}"#.into(),
                recall_ids: Vec::new(),
                ..Default::default()
            },
            // Ảnh KHÁC trong cùng ms (content khác) -> PHẢI được chèn!
            SyncMsgRow {
                direction: "them".into(),
                sender: "Bình".into(),
                text: "[Ảnh]".into(),
                ts: 51_000,
                msg_id: Some("mid_sync_3".into()),
                cli_msg_id: Some("c3".into()),
                msg_type: "chat.photo".into(),
                content: r#"{"href":"https://cdn.zalo/photo2.jpg"}"#.into(),
                recall_ids: Vec::new(),
                ..Default::default()
            },
        ];

        let inserted = db.save_sync_partition_batch("g1", &rows, None);
        assert_eq!(inserted, 1, "chỉ được chèn duy nhất ảnh thứ 2 khác content");
        let hist = db.history("g1", None, None, 20).expect("history");
        assert_eq!(hist.len(), 3);
    }

    #[test]
    fn cleanup_duplicate_messages_merges_duplicate_cli_msg_id_rows() {
        let dir = TempDir::new("cleanup-climid");
        {
            let db = Db::open(&dir.0).expect("open db");
            let conn = db.lock().expect("lock");
            conn.execute(
                "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id, cli_msg_id, msg_type, content, reactions)
                 VALUES ('t1','me','','[Tin nhắn]',1000,NULL,'c99','webchat','{\"quote\":{\"msg\":\"q\"}}','{\"/-heart\":[\"u2\"]}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id, cli_msg_id, msg_type, content, reactions)
                 VALUES ('t1','me','','Tin đầy đủ hơn',1005,'m99','c99','webchat','{\"text\":\"Tin đầy đủ hơn\"}',NULL)",
                [],
            )
            .unwrap();
            // cli_msg_id = '0' hoặc rỗng KHÔNG được bị gộp nhầm.
            conn.execute(
                "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id, cli_msg_id, msg_type, content)
                 VALUES ('t1','them','An','Tin A',2000,'m_a','0','webchat','')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id, cli_msg_id, msg_type, content)
                 VALUES ('t1','them','An','Tin B',2001,'m_b','0','webchat','')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&dir.0).expect("reopen db");
        let hist = db.history("t1", None, None, 20).expect("history");
        assert_eq!(hist.len(), 3, "phải gộp 2 dòng cùng cli_msg_id='c99', giữ nguyên 2 dòng cli='0'");
        assert_eq!(hist[0]["msgId"], "m99");
        assert_eq!(hist[0]["text"], "Tin đầy đủ hơn");
        assert_eq!(hist[0]["reactions"]["/-heart"][0], "u2");
        let c0: Value = serde_json::from_str(hist[0]["content"].as_str().unwrap()).unwrap();
        assert!(c0.get("quote").is_some(), "phải bảo toàn quote khi gộp cli_msg_id");
    }

    #[test]
    fn conversation_name_and_sync_muted_flags_behave_cleanly() {
        let dir = TempDir::new("conv-name-muted");
        let db = Db::open(&dir.0).expect("open db");

        db.remember_conversation("1000001", "Nguyễn An", "", "user");
        db.remember_conversation("1000002", "1000002", "", "user");
        db.remember_conversation("1000003", "26TNDJ1ISF3GGC0TDTE7B45Q9QNNP4O0", "", "user");
        db.remember_conversation("g_muted", "Nhóm Dev", "", "group");
        db.update_conversation_last("1000001", "user", "hi", "webchat", 1000, "m1", "c1");
        db.update_conversation_last("g_muted", "group", "yo", "webchat", 2000, "m2", "c2");

        assert_eq!(db.conversation_name("1000001").as_deref(), Some("Nguyễn An"));
        assert_eq!(db.conversation_name("1000002"), None);
        assert_eq!(db.conversation_name("1000003"), None);
        assert_eq!(db.conversation_name("missing"), None);

        // Đặt muted=1 cho 1000001 trước, rồi sync_muted_flags chỉ chứa g_muted và 1 ID chưa có trong DB ("g_unknown").
        db.set_conversation_flags("1000001", None, Some(true), None, None);
        db.sync_muted_flags(&["g_muted".to_string(), "g_unknown".to_string()]);

        let convs = db.conversations();
        assert!(!convs.iter().any(|c| c.id == "g_unknown"), "KHÔNG được tạo dòng ma trong conversations");
        assert!(!convs.iter().find(|c| c.id == "1000001").unwrap().muted, "1000001 phải được gỡ muted=0");
        assert!(convs.iter().find(|c| c.id == "g_muted").unwrap().muted, "g_muted phải được bật muted=1");

        let server_muted = db.server_muted_ids();
        assert!(server_muted.contains("g_muted"));
        assert!(server_muted.contains("g_unknown"));
        assert!(!server_muted.contains("1000001"));
    }

    #[test]
    fn upgrade_oa_conversations_from_messages_separates_oa_from_friends() {
        let dir = TempDir::new("upgrade-oa");
        let db = Db::open(&dir.0).expect("open db");

        // OA bị sync lưu nhầm là 'user' (Zalo, Zalo Video, ZA War)
        db.remember_conversation("oa_zalo", "Zalo", "", "user");
        db.update_conversation_last("oa_zalo", "user", "Đăng nhập thành công", "chat.list.action", 1000, "m1", "c1");

        db.remember_conversation("oa_game", "ZA War - Survival VN", "", "user");
        db.cache_message(
            "oa_game",
            "them",
            "ZA War",
            "Khuyến mãi",
            2000,
            Some("m2"),
            Some("c2"),
            "chat.webcontent",
            r#"{"params":"{\"item\":{\"zinstantdata_id\":\"templateId=15573\"}}"}"#,
        );

        // Bạn bè thật chia sẻ 1 link zinstant -> KHÔNG ĐƯỢC biến thành OA!
        db.remember_conversation("friend_1", "Nguyễn An", "", "user");
        db.cache_message(
            "friend_1",
            "them",
            "Nguyễn An",
            "Xem nè",
            3000,
            Some("m3"),
            Some("c3"),
            "chat.webcontent",
            r#"{"params":"{\"item\":{\"zinstantdata_id\":\"templateId=15573\"}}"}"#,
        );

        // Người lạ nhắn text thường -> giữ nguyên 'user' (vẫn là người lạ).
        db.remember_conversation("stranger_1", "Khách lạ", "", "user");
        db.cache_message("stranger_1", "them", "Khách lạ", "Xin chào", 4000, Some("m4"), Some("c4"), "webchat", "");

        let mut friends = std::collections::HashSet::new();
        friends.insert("friend_1".to_string());

        let upgraded = db.upgrade_oa_conversations_from_messages(&friends);
        assert_eq!(upgraded, 2);

        let convs = db.conversations();
        assert_eq!(convs.iter().find(|c| c.id == "oa_zalo").unwrap().conv_type, "oa");
        assert_eq!(convs.iter().find(|c| c.id == "oa_game").unwrap().conv_type, "oa");
        assert_eq!(convs.iter().find(|c| c.id == "friend_1").unwrap().conv_type, "user");
        assert_eq!(convs.iter().find(|c| c.id == "stranger_1").unwrap().conv_type, "user");
    }

    #[test]
    fn cleanup_recalled_notices_updates_conversation_last_text() {
        let dir = TempDir::new("cleanup-recalled-last-text");
        {
            let db = Db::open(&dir.0).expect("open db");
            db.remember_conversation("t_undo", "An", "", "user");
            db.update_conversation_last("t_undo", "user", "Nội dung gốc", "webchat", 1000, "991001", "c991");
            db.cache_message(
                "t_undo",
                "them",
                "An",
                "Nội dung gốc",
                1000,
                Some("991001"),
                Some("c991"),
                "webchat",
                "",
            );
            db.cache_message(
                "t_undo",
                "them",
                "An",
                "[Tin nhắn]",
                2000,
                Some("991002"),
                Some("c992"),
                "chat.undo",
                r#"{"content":{"globalMsgId":991001,"cliMsgId":0,"deleteMsg":0}}"#,
            );
        }
        // Mở lại DB để kích hoạt `cleanup_recalled_notices` và kiểm tra `conversations.last_text`.
        let db = Db::open(&dir.0).expect("reopen db");
        let conv = db
            .conversations()
            .into_iter()
            .find(|c| c.id == "t_undo")
            .expect("conversation t_undo");
        assert_eq!(conv.last_text, "Tin nhắn đã được thu hồi");
    }

    #[test]
    fn wipe_all_clears_sync_watermarks() {
        let dir = TempDir::new("wipe-watermarks");
        let db = Db::open(&dir.0).expect("open db");
        db.upsert_sync_watermark("oneone/ABC", "u1", 100, 200, true);
        assert_eq!(db.get_sync_watermarks().len(), 1);
        db.wipe_all().expect("wipe_all");
        assert!(
            db.get_sync_watermarks().is_empty(),
            "wipe_all phải xoá sạch bảng sync_watermarks"
        );
    }

    #[test]
    fn latest_sender_meta_batch_resolves_names_and_skips_deleted() {
        let dir = TempDir::new("sender-meta-batch");
        let db = Db::open(&dir.0).expect("open db");
        db.remember_user("u_an", "Nguyễn An");
        db.cache_message("g1", "them", "u_an", "Chào nhóm", 1000, Some("m1"), None, "webchat", "");
        db.cache_message("g1", "them", "u_other", "Tin sẽ xoá", 2000, Some("m2"), None, "webchat", "");
        db.cache_message(
            "g1",
            "them",
            "u_other",
            "",
            2100,
            Some("m3"),
            None,
            "chat.delete",
            r#"[{"globalDelMsgId": "m2"}]"#,
        );
        db.cache_message("g2", "me", "", "Mình gửi", 3000, Some("m4"), None, "webchat", "");

        let names = db.user_names();
        let tids = vec!["g1".to_string(), "g2".to_string(), "g_empty".to_string()];
        let batch = db.latest_sender_meta_batch(&tids, &names);
        assert_eq!(batch.get("g1"), Some(&(false, "Nguyễn An".to_string())));
        assert_eq!(batch.get("g2"), Some(&(true, String::new())));
        assert!(!batch.contains_key("g_empty"));
    }

    #[test]
    fn switch_account_same_path_short_circuits_and_indexes_updated() {
        let dir = TempDir::new("switch-same-path");
        let db = Db::open_for_account(&dir.0, "5555").expect("open acct 5555");
        // Kiểm tra index thừa đã bị gỡ và partial index mới đã được tạo + shrink_memory không lỗi.
        {
            let conn = db.lock().unwrap();
            let has_redundant: i64 = conn
                .query_row(
                    "SELECT COUNT(1) FROM sqlite_master WHERE type='index' AND name='idx_messages_thread'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(has_redundant, 0, "idx_messages_thread thừa phải được gỡ");
            let has_msgid: i64 = conn
                .query_row(
                    "SELECT COUNT(1) FROM sqlite_master WHERE type='index' AND name='idx_messages_msgid_only'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(has_msgid, 1);
            let has_climid: i64 = conn
                .query_row(
                    "SELECT COUNT(1) FROM sqlite_master WHERE type='index' AND name='idx_messages_climid_only'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(has_climid, 1);
            // Tạo TEMP TABLE chỉ tồn tại trên kết nối hiện tại để chứng minh switch cùng path không mở lại kết nối.
            conn.execute_batch("CREATE TEMP TABLE _same_conn_probe (v INTEGER); INSERT INTO _same_conn_probe VALUES (42);")
                .expect("create temp probe");
        }
        db.switch_account(&dir.0, "5555").expect("same-path short-circuit");
        {
            let conn = db.lock().unwrap();
            let v: i64 = conn
                .query_row("SELECT v FROM _same_conn_probe LIMIT 1", [], |r| r.get(0))
                .expect("temp table phải còn nguyên khi switch_account cùng path");
            assert_eq!(v, 42);
        }
        db.shrink_memory();
    }

    #[test]
    fn compact_message_content_strips_telemetry_keeps_mentions_decor_and_quote() {
        let telemetry = r#"{"propertyExt":{"ext":"{\"shouldParseLinkOrContact\":1}","type":1}}"#;
        assert_eq!(compact_message_content(telemetry), "");

        let with_quote =
            r#"{"propertyExt":{"ext":"{\"shouldParseLinkOrContact\":0}","type":1},"quote":{"msg":"hi"}}"#;
        let q = compact_message_content(with_quote);
        assert!(!q.contains("propertyExt"));
        assert!(q.contains("\"quote\""));

        let with_mentions = r#"{"propertyExt":{"mentions":"[{\"uid\":\"1\",\"pos\":0,\"len\":3}]"}}"#;
        assert_eq!(compact_message_content(with_mentions), with_mentions);

        let with_decor = r#"{"propertyExt":{"ext":"{\"decorInfo\":{\"style\":1}}"}}"#;
        assert_eq!(compact_message_content(with_decor), with_decor);
    }

    #[test]
    fn optimize_storage_if_needed_runs_once_and_preserves_messages() {
        let dir = TempDir::new("db-opt-v2");
        let db = Db::open(&dir.0.join("z.db")).unwrap();
        // Mô phỏng DB cũ nâng cấp (chưa có cờ `db_opt_v2`) và chèn trực tiếp 1 dòng có telemetry `propertyExt`.
        {
            let conn = db.lock().unwrap();
            conn.execute("DELETE FROM settings WHERE key = 'db_opt_v2'", [])
                .unwrap();
            conn.execute(
                "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id, cli_msg_id, msg_type, content)
                 VALUES ('t1', 'in', 'A', 'hello', 1000, 'm1', 'c1', 'webchat', '{\"propertyExt\":{\"ext\":\"{\\\"shouldParseLinkOrContact\\\":1}\",\"type\":1}}')",
                [],
            )
            .unwrap();
        }
        assert!(db.optimize_storage_if_needed().is_some());
        // Lần 2 phải là no-op (`None`).
        assert!(db.optimize_storage_if_needed().is_none());
        let (cnt, content): (i64, String) = db
            .with_read(|c| {
                c.query_row(
                    "SELECT COUNT(*), COALESCE(MAX(content),'') FROM messages WHERE thread_id='t1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(cnt, 1);
        assert_eq!(content, "");
    }

    #[test]
    fn local_msg_map_caps_recent_threads_and_byte_budget() {
        let dir = TempDir::new("db-lmm-cap");
        let db = Db::open(&dir.0.join("z.db")).unwrap();
        for i in 1..=120usize {
            let tid = format!("22361031018426{:04}", i);
            let mid = format!("7890123456{:04}", i);
            db.cache_message(
                &tid,
                "them",
                "U",
                "hi",
                (i as i64) * 1000,
                Some(&mid),
                None,
                "webchat",
                "",
            );
        }
        let (json, ts_map) = db.local_latest_ts_and_msg_map(
            Db::LOCAL_MSG_MAP_MAX_THREADS,
            Db::LOCAL_MSG_MAP_MAX_BYTES,
        );
        assert_eq!(ts_map.len(), 120, "bảng ts cục bộ phải giữ đủ toàn bộ 120 hội thoại");
        assert!(
            json.len() <= Db::LOCAL_MSG_MAP_MAX_BYTES,
            "JSON gửi GET query phải nằm trong ngân sách byte: len={}",
            json.len()
        );
        let parsed: serde_json::Map<String, Value> = serde_json::from_str(&json).unwrap();
        assert!(parsed.len() <= Db::LOCAL_MSG_MAP_MAX_THREADS);
        assert!(!parsed.is_empty());
        // Hội thoại mới nhất (#120) phải có mặt, hội thoại cũ nhất (#1) bị cắt bỏ.
        assert!(parsed.contains_key("223610310184260120"));
        assert!(!parsed.contains_key("223610310184260001"));
    }

    #[test]
    fn cache_message_backfills_empty_or_raw_uid_sender_on_duplicate_msg_id() {
        let dir = TempDir::new("db-backfill-sender");
        let db = Db::open(&dir.0.join("z.db")).unwrap();
        // Lần 1: tin nhóm vào DB bị trống sender.
        assert!(db.cache_message("g1", "them", "", "Chào nhóm", 1000, Some("m100"), None, "webchat", ""));
        // Lần 2: cùng msg_id nhưng có uidFrom -> phải tự bù uidFrom và trả true.
        assert!(db.cache_message("g1", "them", "223610310184261264", "Chào nhóm", 1000, Some("m100"), None, "webchat", ""));
        // Lần 3: cùng msg_id có tên hiển thị thật -> nâng cấp từ UID thô sang tên thật.
        assert!(db.cache_message("g1", "them", "Nguyễn Văn A", "Chào nhóm", 1000, Some("m100"), None, "webchat", ""));
        // Lần 4: gặp lại UID thô không được ghi đè mất tên thật.
        assert!(!db.cache_message("g1", "them", "223610310184261264", "Chào nhóm", 1000, Some("m100"), None, "webchat", ""));

        let hist = db.history("g1", None, None, 10).unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0]["sender"], "Nguyễn Văn A");
    }

    #[test]
    fn deleted_message_tombstone_blocks_resurrection_across_reopen() {
        let dir = TempDir::new("db-delete-tombstone");
        {
            let db = Db::open(&dir.0).unwrap();
            assert!(db.cache_message("cloud1", "me", "", "file.txt", 1000, Some("m1"), Some("c1"), "share.file", ""));
            assert!(db.cache_message("cloud1", "me", "", "secret-del", 2000, Some("m2"), Some("c2"), "webchat", ""));
            assert_eq!(db.delete_messages_by_ids(&["m2".to_string()]), 1);
            assert!(db.is_message_deleted("cloud1", Some("m2"), None, 2000));
            assert!(db.is_message_deleted("cloud1", None, Some("c2"), 0));
            assert!(db.is_message_deleted("cloud1", None, None, 2000));
            // Hồi sinh lại bằng msg_id, cli_msg_id hoặc cặp (thread, ts) đều phải bị chặn.
            assert!(!db.cache_message("cloud1", "me", "", "secret-del", 2000, Some("m2"), Some("c2"), "webchat", ""));
            assert!(!db.cache_message("cloud1", "me", "", "secret-del", 2000, None, Some("c2"), "webchat", ""));
            assert!(!db.cache_message("cloud1", "me", "", "secret-del", 2000, None, None, "webchat", ""));
        }
        // Mở lại DB mới — tombstone trong settings vẫn phải có hiệu lực.
        let db2 = Db::open(&dir.0).unwrap();
        assert!(db2.is_message_deleted("cloud1", Some("m2"), None, 2000));
        assert!(db2.is_message_deleted("cloud1", None, Some("c2"), 0));
        assert!(db2.is_message_deleted("cloud1", None, None, 2000));
        assert!(!db2.cache_message("cloud1", "me", "", "secret-del", 2000, Some("m2"), Some("c2"), "webchat", ""));
        let hist = db2.history("cloud1", None, None, 10).unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0]["text"], "file.txt");
    }

    #[test]
    fn sqlcipher_migrates_plaintext_db_and_encrypts_at_rest() {
        let dir = TempDir::new("db-sqlcipher-migrate");
        let db_file = dir.0.join("zalo-lite.db");
        let secret_msg = "Tin nhan bi mat phai ma hoa AES256 SQLCipher 998877";
        // 1) Tạo DB thường (plaintext) như phiên bản cũ.
        {
            let plain_db = Db::open(&dir.0).unwrap();
            assert!(plain_db.cache_message(
                "u1",
                "me",
                "Tuấn",
                secret_msg,
                1796800000000,
                Some("m_sec_1"),
                Some("c_sec_1"),
                "webchat",
                ""
            ));
            plain_db.set_conversation_pin("u1", Some("2468"));
        }
        assert!(
            is_plaintext_sqlite_file(&db_file),
            "DB ban đầu phải có header SQLite format 3"
        );

        // 2) Mở lại với khoá SQLCipher -> tự di trú nguyên tử sang DB mã hoá AES-256.
        let key_hex = crate::vault::derive_db_key_hex(&[0x55u8; 32], "u1");
        {
            let enc_db = Db::open_with_key(&dir.0, Some(&key_hex)).unwrap();
            let hist = enc_db.history("u1", None, None, 10).unwrap();
            assert_eq!(hist.len(), 1);
            assert_eq!(hist[0]["text"], secret_msg);
            // Xác minh kết nối đọc WAL cũng mở giải mã được.
            let previews = enc_db.latest_previews_batch(&["u1".to_string()]);
            assert_eq!(
                previews.get("u1").map(|p| p.1.as_str()),
                Some(secret_msg)
            );
            // Xác minh PIN đã lưu bằng Argon2id.
            let (salt, hash) = enc_db.conversation_pin("u1").expect("pin tồn tại");
            assert!(hash.starts_with("argon2id$"));
            assert_eq!(crate::vault::verify_pin_hash(&salt, &hash, "2468"), (true, false));
        }

        // 3) Kiểm tra file trên đĩa thực sự đã mã hoá (không còn header SQLite và không chứa chữ thường).
        assert!(
            !is_plaintext_sqlite_file(&db_file),
            "DB sau di trú không được còn header SQLite format 3"
        );
        let raw_bytes = std::fs::read(&db_file).unwrap();
        assert!(
            !raw_bytes
                .windows(secret_msg.len())
                .any(|w| w == secret_msg.as_bytes()),
            "nội dung tin nhắn không được xuất hiện dạng chữ thường trong file DB"
        );
        // Không thể mở DB mã hoá khi thiếu khoá (OS Keyring tắt).
        assert!(Db::open_with_key(&dir.0, None).is_err());

        // 4) Mở lại lần 2 với đúng khoá SQLCipher -> đọc bình thường không migrate lại.
        let enc_db2 = Db::open_with_key(&dir.0, Some(&key_hex)).unwrap();
        let hist2 = enc_db2.history("u1", None, None, 10).unwrap();
        assert_eq!(hist2.len(), 1);
        assert_eq!(hist2[0]["text"], secret_msg);
    }

    #[test]
    fn fts5_search_matches_vietnamese_with_and_without_diacritics_and_history_around_jumps_deep() {
        let dir = TempDir::new("db-fts5-and-around");
        let db = Db::open(&dir.0).unwrap();
        // Chèn 120 tin (mốc ts tăng dần 1000..=120000), trong đó tin #5 (rất xa hiện tại) chứa tiếng Việt có dấu.
        for i in 1..=120i64 {
            let txt = if i == 5 {
                "Báo cáo tài chính quý 4 cần gửi gấp cho sếp".to_string()
            } else {
                format!("Tin nhắn thường số {i}")
            };
            assert!(db.cache_message(
                "t_deep",
                "them",
                "An",
                &txt,
                i * 1000,
                Some(&format!("m{i}")),
                Some(&format!("c{i}")),
                "webchat",
                ""
            ));
        }
        // Thêm 1 hội thoại khác có chữ "Báo cáo" để chứng minh FTS5 v2 tách đúng `thread_id`.
        assert!(db.cache_message(
            "t_other_group",
            "them",
            "Bình",
            "Báo cáo khác ở nhóm khác @An",
            125_000,
            Some("m_other"),
            Some("c_other"),
            "webchat",
            ""
        ));

        // FTS5 tìm khớp cả không dấu lẫn có dấu.
        let hits_no_accent = db.search_messages(None, "bao cao tai chinh", 20).unwrap();
        assert_eq!(hits_no_accent.len(), 1);
        assert_eq!(hits_no_accent[0]["ts"], 5000);

        let hits_accent = db.search_messages(Some("t_deep"), "Báo cáo", 20).unwrap();
        assert_eq!(hits_accent.len(), 1);
        assert_eq!(hits_accent[0]["msgId"], "m5");

        // Kiểm chứng tìm kiếm cụm từ chính xác như "chị 2":
        // - Phải khớp "Gọi chị 2 đi ăn"
        // - KHÔNG được khớp tin rời rạc kiểu "Hôm nay chính thức mở bán ngày 20/12" hay "chỉ 2 người" (khi gõ có dấu).
        assert!(db.cache_message(
            "t_deep",
            "them",
            "An",
            "Gọi chị 2 đi ăn tối nha",
            130_000,
            Some("m_chi2"),
            Some("c_chi2"),
            "webchat",
            ""
        ));
        assert!(db.cache_message(
            "t_deep",
            "them",
            "An",
            "Hôm nay chính thức triển khai ngày 20/12/2026",
            131_000,
            Some("m_chinh20"),
            Some("c_chinh20"),
            "webchat",
            ""
        ));
        assert!(db.cache_message(
            "t_deep",
            "them",
            "An",
            "Chỉ 2 người đi thôi",
            132_000,
            Some("m_chi_hoi2"),
            Some("c_chi_hoi2"),
            "webchat",
            ""
        ));
        let exact_chi2 = db.search_messages(None, "chị 2", 20).unwrap();
        assert_eq!(exact_chi2.len(), 1, "gõ có dấu 'chị 2' chỉ khớp đúng cụm 'chị 2'");
        assert_eq!(exact_chi2[0]["msgId"], "m_chi2");

        let unaccented_chi2 = db.search_messages(None, "chi 2", 20).unwrap();
        assert_eq!(
            unaccented_chi2.len(),
            2,
            "gõ không dấu 'chi 2' khớp 'chị 2' & 'Chỉ 2', KHÔNG khớp 'chính ... 20/12'"
        );

        let hits_both = db.search_messages(None, "Báo cáo", 20).unwrap();
        assert_eq!(hits_both.len(), 2);
        assert_eq!(hits_both[0]["msgId"], "m_other", "phải sắp giảm dần theo ts");

        // Kiểm chứng list_hidden_or_trashed_messages, list_recalled_messages_page và filter_messages_global
        // hoạt động đúng + EXPLAIN QUERY PLAN dùng index (không full table SCAN messages).
        db.set_message_hidden("t_deep", "m10", "", 10_000, true).unwrap();
        let hidden_list = db.list_hidden_or_trashed_messages(50);
        assert_eq!(hidden_list.len(), 1);
        assert_eq!(hidden_list[0]["msg_id"], "m10");

        let mentions = db.filter_messages_global("mentions", "u1", "An", 20).unwrap();
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0]["msgId"], "m_other");

        let plan_summary = db
            .with_read(|conn| {
                let mut plans = Vec::new();
                for sql in [
                    "EXPLAIN QUERY PLAN SELECT id FROM messages WHERE hidden = 1 ORDER BY ts DESC LIMIT 10",
                    "EXPLAIN QUERY PLAN SELECT id FROM messages WHERE trashed = 1 ORDER BY ts DESC LIMIT 10",
                    "EXPLAIN QUERY PLAN SELECT id FROM messages WHERE msg_type IN ('chat.undo', 'recall') ORDER BY ts DESC LIMIT 10",
                    "EXPLAIN QUERY PLAN SELECT id FROM messages WHERE reactions IS NOT NULL AND length(reactions) > 2 ORDER BY ts DESC LIMIT 10",
                    "EXPLAIN QUERY PLAN SELECT id FROM messages WHERE instr(text, '@') > 0 ORDER BY ts DESC LIMIT 10",
                ] {
                    let mut st = conn.prepare(sql).unwrap();
                    let detail: Vec<String> = st
                        .query_map([], |r| r.get::<_, String>(3))
                        .unwrap()
                        .flatten()
                        .collect();
                    plans.push(detail.join(" | "));
                }
                plans
            })
            .unwrap();
        for p in &plan_summary {
            assert!(
                p.contains("USING") || p.contains("SEARCH"),
                "truy vấn phải đi qua partial index thay vì full table scan: {p}"
            );
        }

        // history_around nhảy trực tiếp tới mốc ts=5000 (cách hiện tại 115 tin) chỉ trong 1 lượt đọc!
        let (win, has_older, has_newer) = db.history_around("t_deep", 5000, 3, 4).unwrap();
        assert!(has_older, "phải còn tin cũ hơn (1..=2)");
        assert!(has_newer, "phải còn tin mới hơn (10..=120)");
        assert_eq!(win.len(), 7, "3 tin <=5000 (3000,4000,5000) + 4 tin >5000 (6000..=9000)");
        assert_eq!(win[0]["ts"], 3000);
        assert_eq!(win[2]["ts"], 5000);
        assert_eq!(win[6]["ts"], 9000);
    }

    #[test]
    fn crit_01_sqlite_busy_does_not_rename_or_wipe_db_while_not_a_database_rotates() {
        let dir = TempDir::new("crit01-busy-vs-notadb");
        let db_file = dir.0.join("zalo-lite.db");
        let key_a = crate::vault::derive_db_key_hex(&[0x11u8; 32], "u_crit01");
        let key_b = crate::vault::derive_db_key_hex(&[0x22u8; 32], "u_crit01");

        {
            let db = Db::open_with_key(&dir.0, Some(&key_a)).expect("open encrypted db");
            db.set_setting("account_uid", "u_crit01");
            assert!(db.cache_message(
                "t1",
                "me",
                "",
                "Tin quan trọng không được mất khi SQLITE_BUSY",
                1_000,
                Some("m_keep_1"),
                Some("c_keep_1"),
                "webchat",
                "",
            ));
        }

        let count_locked_baks = |p: &Path| -> usize {
            std::fs::read_dir(p)
                .unwrap()
                .flatten()
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.contains(".locked-") && n.ends_with(".bak")
                })
                .count()
        };

        // 1) Giữ khoá độc quyền (BEGIN EXCLUSIVE) trên kết nối khác để gây SQLITE_BUSY:
        //    PHẢI trả về Err và TUYỆT ĐỐI KHÔNG đổi tên DB sang .locked-*.bak hay xoá dữ liệu!
        {
            let blocker = rusqlite::Connection::open(&db_file).expect("open blocker");
            apply_sqlcipher_key(&blocker, &key_a).expect("key blocker");
            blocker
                .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; INSERT INTO settings(key,value) VALUES ('_lock_probe','1') ON CONFLICT(key) DO UPDATE SET value='1';")
                .expect("acquire exclusive lock");

            let busy_res = open_connection_at_with_timeout(&db_file, Some(&key_a), 40);
            assert!(
                busy_res.is_err(),
                "SQLITE_BUSY phải trả về Err thay vì ghi đè DB trống"
            );
            assert_eq!(
                count_locked_baks(&dir.0),
                0,
                "SQLITE_BUSY không bao giờ được đổi tên DB thành .locked-*.bak"
            );
            // read_account_uid_from_db cũng phải trả None sạch sẽ khi DB đang bận mà không phá hỏng file.
            let _ = read_account_uid_from_db(&db_file, None);

            let _ = blocker.execute_batch("ROLLBACK; PRAGMA locking_mode=NORMAL;");
        }

        // Mở lại với key_a sau khi nhả lock -> toàn bộ tin nhắn còn nguyên 100%!
        {
            let db = Db::open_with_key(&dir.0, Some(&key_a)).expect("reopen after busy");
            let hist = db.history("t1", None, None, 10).expect("history");
            assert_eq!(hist.len(), 1);
            assert_eq!(
                hist[0]["text"],
                "Tin quan trọng không được mất khi SQLITE_BUSY"
            );
        }

        // 2) Mở bằng sai khoá SQLCipher (NotADatabase) -> lúc này mới xoay vòng sang .locked-*.bak an toàn.
        {
            let _fresh = open_connection_at_with_timeout(&db_file, Some(&key_b), 100)
                .expect("NotADatabase rotates to .locked-*.bak and opens fresh DB");
            assert!(
                count_locked_baks(&dir.0) >= 1,
                "NotADatabase phải sao lưu DB cũ sang .locked-*.bak"
            );
        }
    }

    #[test]
    fn wallpaper_scopes_reset_wipe_and_account_switch() {
        let dir = TempDir::new("wallpaper");
        let db = Db::open_for_account(&dir.0, "1001").unwrap();
        let g = db.current_db_gen();
        let thread = Some("default");
        let shared = Some((b"shared".as_slice(), wallpaper::Effects::default()));
        let other = Some((b"chat".as_slice(), wallpaper::Effects::default()));
        let root = dir.0.join("accounts/1001/wallpapers");
        db.set_wallpaper("1001", g, None, shared).unwrap();
        db.set_wallpaper("1001", g, thread, shared).unwrap();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        let meta = db.setting("chat_wallpaper:default").unwrap();
        assert!(meta.len() < 200 && !meta.contains("jpeg"));
        db.set_wallpaper("1001", g, thread, other).unwrap();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        assert_eq!(db.wallpaper("1001", g, thread).unwrap().unwrap().0, b"chat");
        assert_eq!(db.wallpaper("1001", g, Some("other")).unwrap(), None);
        db.set_wallpaper("1001", g, thread, None).unwrap();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(db.wallpaper("1001", g, thread).unwrap(), None);
        assert_eq!(db.wallpaper("1001", g, None).unwrap().unwrap().0, b"shared");
        db.switch_account(&dir.0, "2002").unwrap();
        let next = db.current_db_gen();
        assert!(db.wallpaper("1001", next, None).is_err());
        assert!(db.set_wallpaper("2002", g, thread, other).is_err());
        assert_eq!(db.wallpaper("2002", next, None).unwrap(), None);
        db.set_wallpaper("2002", next, thread, other).unwrap();
        db.wipe_all().unwrap();
        assert_eq!(db.wallpaper("2002", next, thread).unwrap(), None);
        assert!(!dir.0.join("accounts/2002/wallpapers").exists());
        assert!(root.is_dir());
        db.switch_account(&dir.0, "1001").unwrap();
        assert_eq!(db.wallpaper("1001", db.current_db_gen(), None).unwrap().unwrap().0, b"shared");
    }

    #[test]
    fn wallpaper_migrates_legacy_and_keeps_previous_file_on_failed_save() {
        let dir = TempDir::new("wallpaper-legacy");
        let db = Db::open_for_account(&dir.0, "123").unwrap();
        let g = db.current_db_gen();
        let key = "chat_wallpaper:default";
        db.set_setting(key, r#"{"jpeg":"YWJj","effects":{"opacity":60,"brightness":0,"blur":4}}"#);
        let (bytes, effects) = db.wallpaper("123", g, None).unwrap().unwrap();
        assert_eq!(bytes, b"abc");
        assert_eq!(effects.blur, 4);
        assert!(!db.setting(key).unwrap().contains("jpeg"));
        db.lock().unwrap().execute_batch(
            "CREATE TRIGGER fail_wall BEFORE UPDATE ON settings BEGIN SELECT RAISE(ABORT,'error'); END"
        ).unwrap();
        assert!(db.set_wallpaper("123", g, None, Some((b"other", effects))).is_err());
        assert_eq!(db.wallpaper("123", g, None).unwrap().unwrap().0, b"abc");
        assert_eq!(std::fs::read_dir(dir.0.join("accounts/123/wallpapers")).unwrap().count(), 1);
    }

    #[test]
    fn crit_02_account_owner_uid_and_db_gen_advance_across_switches() {
        let dir = TempDir::new("crit02-owner-gen");
        let plain = Db::open(&dir.0.join("plain.db")).expect("open plain");
        assert_eq!(plain.current_owner_uid(), None);
        assert!(!plain.matches_owner("1001"));
        assert!(!plain.matches_owner(""));

        let db = Db::open_for_account(&dir.0, " 1001 ").expect("open acct 1001");
        assert_eq!(db.current_owner_uid().as_deref(), Some("1001"));
        assert!(db.matches_owner("1001"));
        assert!(db.matches_owner(" 1001 "));
        assert!(!db.matches_owner("2002"));
        let g1 = db.current_db_gen();

        db.switch_account(&dir.0, "2002").expect("switch 2002");
        let g2 = db.current_db_gen();
        assert!(g2 > g1, "switch_account sang tài khoản mới phải tăng db_gen");
        assert_eq!(db.current_owner_uid().as_deref(), Some("2002"));
        assert!(db.matches_owner("2002"));
        assert!(!db.matches_owner("1001"));

        db.switch_to_empty().expect("switch_to_empty");
        let g3 = db.current_db_gen();
        assert!(g3 > g2, "switch_to_empty phải tăng db_gen");
        assert_eq!(db.current_owner_uid(), None);
        assert!(!db.matches_owner("2002"));
    }

    #[test]
    fn crit_03_fts5_large_db_backfill_zero_trigger_overlap_and_survives_restart_cursor() {
        let dir = TempDir::new("crit03-fts5-no-corrupt-vtab");
        let db = Db::open(&dir.0).expect("open db");

        // Nạp nhanh 5.200 dòng (> ngưỡng 5.000 dòng của DB lớn) rồi giả lập trạng thái cần backfill FTS5 v2.
        {
            let mut conn = db.lock().unwrap();
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            {
                let mut ins = tx
                    .prepare(
                        "INSERT INTO messages (thread_id, direction, sender, text, ts, msg_id, cli_msg_id, msg_type)
                         VALUES ('t_big', 'them', 'An', ?1, ?2, ?3, ?4, 'webchat')",
                    )
                    .unwrap();
                for i in 1..=5200i64 {
                    ins.execute(rusqlite::params![
                        format!("Nội dung kiểm thử FTS5 dòng số {i}"),
                        i * 100,
                        format!("mb_{i}"),
                        format!("cb_{i}"),
                    ])
                    .unwrap();
                }
            }
            tx.execute(
                "INSERT INTO settings(key, value) VALUES ('fts5_ready_v2', '0')
                 ON CONFLICT(key) DO UPDATE SET value = '0'",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO settings(key, value) VALUES ('fts5_cursor_id', '0')
                 ON CONFLICT(key) DO UPDATE SET value = '0'",
                [],
            )
            .unwrap();
            tx.commit().unwrap();
            init_schema(&conn).expect("init_schema large db");

            // Khi fts5_ready_v2 != '1' và DB > 5000 dòng, init_schema PHẢI gỡ sạch messages_ai/ad/au!
            let main_trig_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name IN ('messages_ai','messages_ad','messages_au')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                main_trig_cnt, 0,
                "messages_ai/ad/au phải bị gỡ khi đang chờ backfill nền để 0% nhân đôi rowid"
            );
        }
        db.fts_ready
            .store(false, std::sync::atomic::Ordering::Release);

        // Bước 1: backfill 2.000 dòng đầu (cur = 0 -> 2000).
        assert_eq!(db.run_fts5_backfill_step(2000).unwrap(), false);
        assert_eq!(db.setting("fts5_cursor_id").as_deref(), Some("2000"));

        // Ghi xen kẽ khi cur = 2000:
        // - Chèn tin mới (id > 5200, chưa tới lượt backfill -> KHÔNG được bắn trigger chèn sớm!)
        assert!(db.cache_message(
            "t_big",
            "them",
            "An",
            "Tin mới chèn lúc đang backfill dở dang",
            999_000,
            Some("mb_new_during"),
            Some("cb_new_during"),
            "webchat",
            "",
        ));
        // - Cập nhật 1 tin đã backfill (id <= 2000) và 1 tin chưa backfill (id > 2000).
        {
            let conn = db.lock().unwrap();
            conn.execute(
                "UPDATE messages SET text = 'Đã sửa dòng 150 đã qua cursor' WHERE msg_id = 'mb_150'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE messages SET text = 'Đã sửa dòng 3500 chưa qua cursor' WHERE msg_id = 'mb_3500'",
                [],
            )
            .unwrap();
        }
        // - Xoá 1 tin đã backfill (id <= 2000) và 1 tin chưa backfill (id > 2000).
        assert_eq!(
            db.delete_messages_by_ids(&["mb_250".to_string(), "mb_3600".to_string()]),
            2
        );

        // Giả lập app restart giữa chừng tại cur = 2000 -> chạy lại init_schema rồi hoàn tất các bước còn lại.
        {
            let conn = db.lock().unwrap();
            init_schema(&conn).expect("re-init at cur=2000");
        }
        assert_eq!(db.run_fts5_backfill_step(2000).unwrap(), false);
        assert_eq!(db.run_fts5_backfill_step(2000).unwrap(), true);
        assert_eq!(db.setting("fts5_ready_v2").as_deref(), Some("1"));
        assert_eq!(db.setting("fts5_cursor_id").as_deref(), Some("0"));

        // Hậu backfill: trigger chính đã khôi phục, thử UPDATE + DELETE + INSERT trực tiếp và chạy FTS5 integrity-check!
        assert!(db.cache_message(
            "t_big",
            "me",
            "",
            "Tin chèn sau khi hoàn tất backfill",
            1_000_000,
            Some("mb_after"),
            Some("cb_after"),
            "webchat",
            "",
        ));
        assert_eq!(db.recall_messages_by_ids(&["mb_500".to_string()]), 1);
        assert_eq!(db.delete_messages_by_ids(&["mb_501".to_string()]), 1);

        {
            let conn = db.lock().unwrap();
            conn.execute(
                "INSERT INTO messages_fts(messages_fts) VALUES('integrity-check')",
                [],
            )
            .expect("FTS5 integrity-check phải PASS tuyệt đối (0% SQLITE_CORRUPT_VTAB)");
        }

        let hit1 = db.search_messages(Some("t_big"), "dòng 150 đã qua cursor", 10).unwrap();
        assert_eq!(hit1.len(), 1);
        let hit2 = db.search_messages(Some("t_big"), "dòng 3500 chưa qua cursor", 10).unwrap();
        assert_eq!(hit2.len(), 1);
        let hit3 = db.search_messages(Some("t_big"), "bắt đầu", 10).unwrap();
        assert!(hit3.is_empty());
        let hit_during = db.search_messages(Some("t_big"), "đang backfill dở dang", 10).unwrap();
        assert_eq!(hit_during.len(), 1);
        let hit_after = db.search_messages(Some("t_big"), "hoàn tất backfill", 10).unwrap();
        assert_eq!(hit_after.len(), 1);
    }

    #[test]
    fn crit_04_query_plans_use_indexes_without_table_scan_and_history_repairs_reactions_on_writer() {
        let dir = TempDir::new("crit04-eqp-and-reactions-repair");
        let db = Db::open(&dir.0).expect("open db");
        db.run_pragma_optimize();

        let plans = db
            .with_read(|conn| {
                let queries = [
                    "EXPLAIN QUERY PLAN SELECT content FROM messages WHERE thread_id = ?1 AND msg_type = 'chat.delete'",
                    "EXPLAIN QUERY PLAN SELECT id FROM messages WHERE msg_id = ?1",
                    "EXPLAIN QUERY PLAN SELECT id FROM messages WHERE cli_msg_id = ?1",
                    "EXPLAIN QUERY PLAN SELECT rowid, action_id FROM reaction_actions WHERE msg_id = ?1",
                    "EXPLAIN QUERY PLAN SELECT rowid, action_id FROM reaction_actions WHERE cli_msg_id = ?1",
                ];
                let mut out = Vec::new();
                for sql in queries {
                    let mut st = conn.prepare(sql).unwrap();
                    let detail: Vec<String> = st
                        .query_map(rusqlite::params!["probe_id"], |r| r.get::<_, String>(3))
                        .unwrap()
                        .flatten()
                        .collect();
                    out.push((sql.to_string(), detail.join(" | ")));
                }
                out
            })
            .unwrap();

        for (sql, plan) in &plans {
            assert!(
                !plan.contains("SCAN messages") && !plan.contains("SCAN reaction_actions"),
                "Truy vấn bị full table scan: {sql} => {plan}"
            );
            assert!(
                plan.contains("SEARCH") && plan.contains("USING"),
                "Truy vấn phải dùng index O(log N): {sql} => {plan}"
            );
        }

        // Reaction đến TRƯỚC khi tin nhắn đồng bộ về DB -> lưu trong sổ cái `reaction_actions`.
        assert!(db.apply_reaction_ids_action(
            "m_early_react",
            "c_early_react",
            "9001",
            "/-heart",
            "u_friend",
            false,
        ));
        // Tin nhắn sync về sau với `reactions = NULL`.
        let sync_rows = vec![SyncMsgRow {
            direction: "them".into(),
            sender: "Bạn".into(),
            sender_uid: "u_friend".into(),
            text: "Tin nhận tim sớm".into(),
            ts: 55_000,
            msg_id: Some("m_early_react".into()),
            cli_msg_id: Some("c_early_react".into()),
            msg_type: "webchat".into(),
            ..Default::default()
        }];
        assert_eq!(db.save_sync_partition_batch("t_react", &sync_rows, None), 1);

        // `history()` chạy trên `read_conn` (`query_only = ON`) nhưng tự gom và ghi sửa `messages.reactions`
        // qua writer `self.lock()` sau khi nhả `read_conn` -> không bị lỗi SQLITE_READONLY!
        let hist = db.history("t_react", None, None, 10).expect("history");
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0]["reactions"]["/-heart"], serde_json::json!(["u_friend"]));

        // Xác nhận cột `messages.reactions` trên đĩa đã thực sự được writer cập nhật bền vững.
        let global_reacts = db
            .filter_messages_global("reactions", "me_uid", "Tôi", 10)
            .expect("filter reactions");
        assert_eq!(global_reacts.len(), 1);
        assert_eq!(global_reacts[0]["msgId"], "m_early_react");
    }

    #[test]
    fn crit_05_hidden_pin_conversations_never_leak_in_global_queries_and_fail_closed_pin_check() {
        let dir = TempDir::new("crit05-hidden-pin-isolation");
        let db = Db::open_for_account(&dir.0, "u_me").expect("open for account");

        // Tạo 1 hội thoại công khai và 1 hội thoại ẩn có khoá PIN.
        db.remember_conversation("t_pub", "Nhóm Công Khai", "", "group");
        db.remember_conversation("t_pin", "Hội Thoại Bí Mật", "", "user");
        db.set_conversation_flags("t_pin", Some(true), None, None, None);
        db.set_conversation_pin("t_pin", Some("2580"));

        assert_eq!(db.is_conversation_hidden("t_pin"), Ok(true));
        assert_eq!(db.is_conversation_hidden("t_pub"), Ok(false));
        assert!(db.verify_conversation_pin_status("t_pin").unwrap().is_some());
        assert!(db.verify_conversation_pin_status("t_pub").unwrap().is_none());

        let mention_json = r#"{"mentions":[{"uid":"u_me","pos":5,"len":4}]}"#;
        for (tid, pfx) in [("t_pub", "pub"), ("t_pin", "pin")] {
            // 1) Tin thu hồi có orig_text (Anti-Recall)
            db.cache_message(
                tid,
                "them",
                "An",
                "Khóa bí mật dự án Alpha",
                1_000,
                Some(&format!("{pfx}_rec")),
                None,
                "webchat",
                "",
            );
            db.recall_messages_by_ids(&[format!("{pfx}_rec")]);

            // 2) Tin ẩn cấp tin nhắn
            db.cache_message(
                tid,
                "them",
                "An",
                "Tin ẩn lẻ",
                2_000,
                Some(&format!("{pfx}_hid")),
                None,
                "webchat",
                "",
            );
            db.set_message_hidden(tid, &format!("{pfx}_hid"), "", 2_000, true)
                .unwrap();

            // 3) Tin tìm kiếm + nhắc tên (cả qua mentions[].uid lẫn @All) + thả tim
            db.cache_message(
                tid,
                "them",
                "An",
                "Tài liệu mật mã học @NgườiDùng",
                3_000,
                Some(&format!("{pfx}_search")),
                None,
                "webchat",
                mention_json,
            );
            db.apply_reaction(&format!("{pfx}_search"), "/-heart", "u2", false);

            // 4) Nhắc việc gắn hội thoại
            let _ = db.todo_insert_local(&format!(" Việc cần làm {pfx}"), 9_000, tid);
        }

        let (recalled_items, recalled_total) = db.list_recalled_messages_page(None, 50);
        assert_eq!(recalled_total, 1, "không được đếm tin thu hồi của hội thoại ẩn PIN");
        assert_eq!(recalled_items.len(), 1);
        assert_eq!(recalled_items[0]["thread_id"], "t_pub");

        let hidden_items = db.list_hidden_or_trashed_messages(50);
        assert_eq!(hidden_items.len(), 1);
        assert_eq!(hidden_items[0]["thread_id"], "t_pub");

        let search_hits = db.search_messages(None, "mật mã học", 50).unwrap();
        assert_eq!(search_hits.len(), 1);
        assert_eq!(search_hits[0]["thread_id"], "t_pub");

        let mention_hits = db.filter_messages_global("mentions", "u_me", "KhácTên", 50).unwrap();
        assert_eq!(mention_hits.len(), 1);
        assert_eq!(mention_hits[0]["thread_id"], "t_pub");

        let react_hits = db.filter_messages_global("reactions", "u_me", "KhácTên", 50).unwrap();
        assert_eq!(react_hits.len(), 1);
        assert_eq!(react_hits[0]["thread_id"], "t_pub");

        // recent_activity_events cũng phải khớp mention theo UID `[MED-05]` và loại sạch `t_pin` `[CRIT-05]`.
        let events = db.recent_activity_events("TênKhôngKhớpText", 50);
        assert!(
            events.iter().all(|e| e["thread_id"] != "t_pin"),
            "recent_activity_events rò rỉ hội thoại khoá PIN: {events:?}"
        );
        assert!(
            events.iter().any(|e| e["kind"] == "activity" && e["thread_id"] == "t_pub"),
            "recent_activity_events phải nhận diện mention qua mentions[].uid"
        );
    }

    #[test]
    fn crit_06_and_med_02_sync_respects_tombstones_preserves_antirecall_and_blocks_late_undo_overwrite() {
        let dir = TempDir::new("crit06-med02-sync-recall-delete");
        let db = Db::open(&dir.0).expect("open db");

        // 1) [MED-02]: Tin gửi lạc quan chỉ có `cli_msg_id` (`msg_id` rỗng/"0"), khi sync về cùng `cli_msg_id`
        //    PHẢI tự bù `msg_id` + `sender_uid` mà không nhân đôi dòng.
        assert!(db.cache_message_with_uid(
            "t1",
            true,
            "",
            "",
            "Tin gửi lạc quan",
            1_000,
            Some("0"),
            Some("cli_opt_1"),
            "webchat",
            "",
        ));
        let backfill_batch = vec![SyncMsgRow {
            direction: "me".into(),
            sender: String::new(),
            sender_uid: "999001".into(),
            text: "Tin gửi lạc quan".into(),
            ts: 1_005,
            msg_id: Some("srv_mid_opt_1".into()),
            cli_msg_id: Some("cli_opt_1".into()),
            msg_type: "webchat".into(),
            ..Default::default()
        }];
        assert_eq!(db.save_sync_partition_batch("t1", &backfill_batch, None), 0);
        let h1 = db.history("t1", None, None, 10).unwrap();
        assert_eq!(h1.len(), 1);
        assert_eq!(h1[0]["msgId"], "srv_mid_opt_1", "phải backfill msg_id từ sync");

        // 2) [CRIT-06]: Tin đã bị `chat.undo` TUYỆT ĐỐI KHÔNG bị gói tin thường > 31 byte đến trễ ghi đè ngược!
        assert!(db.cache_message(
            "t1",
            "them",
            "An",
            "Nội dung gốc dài hơn ba mươi mốt byte trước khi thu hồi",
            2_000,
            Some("m_undo_1"),
            Some("c_undo_1"),
            "webchat",
            "",
        ));
        assert_eq!(db.recall_messages_by_ids(&["m_undo_1".to_string()]), 1);
        assert!(!db.cache_message(
            "t1",
            "them",
            "An",
            "Nội dung gốc dài hơn ba mươi mốt byte đến trễ từ hàng đợi mạng WS",
            2_000,
            Some("m_undo_1"),
            Some("c_undo_1"),
            "webchat",
            "",
        ));
        let h2 = db.history("t1", None, None, 10).unwrap();
        let u1 = h2.iter().find(|r| r["msgId"] == "m_undo_1").unwrap();
        assert_eq!(u1["msg_type"], "chat.undo");
        assert_eq!(u1["text"], "Tin nhắn đã được thu hồi");
        assert!(u1["content"]
            .as_str()
            .unwrap_or("")
            .contains("trước khi thu hồi"));

        // 3) Out-of-order: lệnh `chat.undo` đến TRƯỚC tin gốc -> khi tin gốc > 31B đến trễ, giữ nguyên
        //    `chat.undo` nhưng thu nạp nội dung gốc vào `orig_text` cho Anti-Recall!
        assert!(db.cache_message(
            "t1",
            "them",
            "An",
            "Tin nhắn đã được thu hồi",
            3_000,
            Some("m_undo_first"),
            Some("c_undo_first"),
            "chat.undo",
            r#"{"recalled":true}"#,
        ));
        assert!(!db.cache_message(
            "t1",
            "them",
            "An",
            "Tin gốc bí mật dài hơn 31 byte đến sau gói thu hồi",
            3_000,
            Some("m_undo_first"),
            Some("c_undo_first"),
            "webchat",
            "",
        ));
        let h3 = db.history("t1", None, None, 10).unwrap();
        let u2 = h3.iter().find(|r| r["msgId"] == "m_undo_first").unwrap();
        assert_eq!(u2["msg_type"], "chat.undo");
        assert_eq!(u2["text"], "Tin nhắn đã được thu hồi");
        assert!(u2["content"]
            .as_str()
            .unwrap_or("")
            .contains("đến sau gói thu hồi"));

        // 4) Sync batch: tôn trọng tombstone đã xoá, thực thi `delete_ids`/`chat.delete` không chèn dòng rác,
        //    và bảo toàn `orig_text` Anti-Recall cho cả tin cũ trong DB lẫn tin cùng batch!
        assert!(db.cache_message(
            "t2",
            "them",
            "Bình",
            "Tin đã xoá cục bộ",
            1_000,
            Some("m_tomb"),
            Some("c_tomb"),
            "webchat",
            "",
        ));
        assert_eq!(db.delete_messages_by_ids(&["m_tomb".to_string()]), 1);

        assert!(db.cache_message(
            "t2",
            "them",
            "Bình",
            "Tin sẽ bị sync xoá",
            2_000,
            Some("m_to_del"),
            Some("c_to_del"),
            "webchat",
            "",
        ));
        assert!(db.cache_message(
            "t2",
            "them",
            "Bình",
            "Tin cũ trong DB sẽ bị sync thu hồi",
            3_000,
            Some("m_db_rec"),
            Some("c_db_rec"),
            "webchat",
            "",
        ));
        db.apply_reaction("m_db_rec", "/-heart", "u1", false);

        let batch = vec![
            // Đã có tombstone -> PHẢI bị chặn!
            SyncMsgRow {
                direction: "them".into(),
                sender: "Bình".into(),
                text: "Tin đã xoá cục bộ".into(),
                ts: 1_000,
                msg_id: Some("m_tomb".into()),
                cli_msg_id: Some("c_tomb".into()),
                msg_type: "webchat".into(),
                ..Default::default()
            },
            // Tin mới trong cùng batch bị thu hồi bởi lệnh recall phía dưới -> lưu orig_text!
            SyncMsgRow {
                direction: "them".into(),
                sender: "Bình".into(),
                text: "Tin cùng batch bị thu hồi".into(),
                ts: 4_000,
                msg_id: Some("m_batch_rec".into()),
                cli_msg_id: Some("c_batch_rec".into()),
                msg_type: "webchat".into(),
                ..Default::default()
            },
            // Lệnh thu hồi nhắm tới cả `m_db_rec` và `m_batch_rec`
            SyncMsgRow {
                direction: "them".into(),
                sender: "Bình".into(),
                text: "Tin nhắn đã được thu hồi".into(),
                ts: 4_500,
                msg_id: Some("m_undo_notice".into()),
                msg_type: "chat.undo".into(),
                recall_ids: vec!["m_db_rec".into(), "m_batch_rec".into()],
                ..Default::default()
            },
            // Lệnh xoá từ sync nhắm tới `m_to_del`
            SyncMsgRow {
                direction: "them".into(),
                sender: "Bình".into(),
                text: String::new(),
                ts: 5_000,
                msg_id: Some("m_del_notice".into()),
                msg_type: "chat.delete".into(),
                delete_ids: vec!["m_to_del".into()],
                ..Default::default()
            },
        ];
        db.save_sync_partition_batch("t2", &batch, None);

        let h_t2 = db.history("t2", None, None, 20).unwrap();
        assert_eq!(h_t2.len(), 2, "chỉ còn đúng 2 tin đã thu hồi, không có tin xoá hay notice thừa");
        for item in &h_t2 {
            assert_eq!(item["msg_type"], "chat.undo");
            assert_eq!(item["text"], "Tin nhắn đã được thu hồi");
            assert_eq!(
                item["reactions"],
                serde_json::json!({}),
                "thu hồi phải xoá reactions"
            );
            assert!(
                item["content"].as_str().unwrap_or("").contains("\"orig_text\""),
                "phải bảo toàn orig_text cho Anti-Recall: {item:?}"
            );
        }
        let non_null_reactions: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE thread_id = 't2' AND reactions IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(non_null_reactions, 0, "cột SQLite reactions phải về NULL khi thu hồi");
        assert!(db.is_message_deleted("t2", Some("m_to_del"), None, 2_000));
    }

    #[test]
    fn high_05_and_med_04_sender_uid_survives_name_resolution_and_history_keeps_same_ms_album() {
        let dir = TempDir::new("high05-med04-sender-uid-and-album");
        let db = Db::open(&dir.0).expect("open db");
        let gid_alice = "26TNDJ1ISF3GGC0TDTE7B45Q9QNNP4O0";

        assert!(db.cache_message_with_uid(
            "g_team",
            false,
            gid_alice,
            gid_alice,
            "Chào nhóm nhé",
            1_000,
            Some("m_alice_1"),
            Some("c_alice_1"),
            "webchat",
            "",
        ));

        // 1) Phân giải tên hiển thị -> `sender` đổi sang tên người, nhưng `sender_uid` giữ nguyên ID!
        assert_eq!(
            db.resolve_sender_names(&[(gid_alice.to_string(), "Alice Nguyễn".to_string())]),
            1
        );
        let h1 = db.history("g_team", None, None, 10).unwrap();
        assert_eq!(h1[0]["sender"], "Alice Nguyễn");
        assert_eq!(h1[0]["senderUid"], gid_alice);

        // 2) Di trú `globalId -> uid` số -> `sender_uid` nâng cấp sang UID số, `sender` vẫn là `"Alice Nguyễn"`.
        db.migrate_global_ids(
            &[(
                gid_alice.to_string(),
                "223610310184269999".to_string(),
                "Alice Nguyễn".to_string(),
            )],
            "",
        );
        let h2 = db.history("g_team", None, None, 10).unwrap();
        assert_eq!(h2[0]["sender"], "Alice Nguyễn");
        assert_eq!(h2[0]["senderUid"], "223610310184269999");

        // 3) [MED-04]: Album 4 ảnh cùng mili-giây `ts = 5000` + 2 tin mới hơn `ts = 6000, 7000`.
        //    Khi gọi `history(limit = 4)` cắt trúng mốc `ts = 5000`, DB phải tự kéo đủ cả 4 ảnh anh em
        //    ở `ts = 5000` để trang kế tiếp `before_ts = Some(5000)` không bao giờ làm rơi ảnh album!
        for idx in 1..=4 {
            assert!(db.cache_message_with_uid(
                "g_album",
                false,
                "Alice Nguyễn",
                "223610310184269999",
                "[Ảnh]",
                5_000,
                Some(&format!("alb_{idx}")),
                Some(&format!("calb_{idx}")),
                "chat.photo",
                &format!(r#"{{"href":"https://cdn.zalo/alb_{idx}.jpg"}}"#),
            ));
        }
        for (ts, mid) in [(2_000i64, "older_1"), (6_000, "newer_1"), (7_000, "newer_2")] {
            assert!(db.cache_message("g_album", "me", "", mid, ts, Some(mid), None, "webchat", ""));
        }

        let page1 = db.history("g_album", None, None, 4).unwrap();
        assert_eq!(
            page1.len(),
            6,
            "2 tin mới (7000, 6000) + đủ trọn bộ 4 ảnh cùng mốc ts=5000"
        );
        let oldest_ts = page1[0]["ts"].as_i64().unwrap();
        assert_eq!(oldest_ts, 5_000);
        let page2 = db.history("g_album", Some(oldest_ts), None, 4).unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0]["msgId"], "older_1");
    }

    #[test]
    fn high_08_deleted_tombstones_retain_recent_short_ids_above_2000_and_wipe_all_cleans_everything() {
        let dir = TempDir::new("high08-tombstones-and-wipe");
        {
            let db = Db::open(&dir.0).expect("open db");
            // Chèn và xoá 850 tin -> tạo 850 * 3 = 2.550 khoá tombstone (> ngưỡng cũ 2.000).
            // Trước đây sort theo độ dài `b.len().cmp(&a.len())` khiến các `msg_id` ngắn mới nhất bị đuổi!
            let rows: Vec<SyncMsgRow> = (1..=850i64)
                .map(|i| SyncMsgRow {
                    direction: "them".into(),
                    sender: "An".into(),
                    text: format!("Tin {i}"),
                    ts: 1_700_000_000_000 + i * 1000,
                    msg_id: Some(format!("m{i}")),
                    cli_msg_id: Some(format!("c{i}")),
                    msg_type: "webchat".into(),
                    ..Default::default()
                })
                .collect();
            assert_eq!(
                db.save_sync_partition_batch("t_very_long_thread_identifier_12345", &rows, None),
                850
            );
            let del_ids: Vec<String> = (1..=850).map(|i| format!("m{i}")).collect();
            assert_eq!(db.delete_messages_by_ids(&del_ids), 850);
            assert!(db.is_message_deleted(
                "t_very_long_thread_identifier_12345",
                Some("m850"),
                None,
                0
            ));
            assert!(db.is_message_deleted(
                "t_very_long_thread_identifier_12345",
                None,
                Some("c850"),
                0
            ));
        }

        // Mở lại DB và kiểm tra các `msg_id`/`cli_msg_id` ngắn vẫn còn hiệu lực chặn hồi sinh + wipe_all xoá sạch mọi bảng phụ.
        let db2 = Db::open(&dir.0).expect("reopen db");
        assert!(
            db2.is_message_deleted("t_very_long_thread_identifier_12345", Some("m850"), None, 0),
            "tombstone msg_id ngắn gần nhất phải sống sót qua reopen khi > 2000 mục"
        );
        assert!(
            db2.is_message_deleted("t_very_long_thread_identifier_12345", None, Some("c850"), 0),
            "tombstone cli_msg_id ngắn gần nhất phải sống sót qua reopen khi > 2000 mục"
        );

        db2.apply_reaction_ids_action("m_x", "c_x", "act_99", "/-heart", "u1", false);
        db2.upsert_local_file(&LocalFileRow {
            file_key: "fk_1".into(),
            thread_id: "t1".into(),
            msg_id: "m1".into(),
            kind: "image".into(),
            file_name: "a.jpg".into(),
            local_path: "/tmp/nonexistent.jpg".into(),
            size_bytes: 123,
            downloaded_at: 1000,
            last_accessed_at: 1000,
        });
        db2.upsert_msg_status("t1", "u1", 10, 10, 1000);
        db2.upsert_sync_watermark("p1", "t1", 1, 2, true);
        assert!(db2.cache_message("t1", "me", "", "hi", 5000, Some("m_hi"), None, "webchat", ""));
        db2.set_message_hidden("t1", "m_hi", "", 5000, true).unwrap();

        db2.wipe_all().expect("wipe_all");

        assert!(!db2.is_message_deleted(
            "t_very_long_thread_identifier_12345",
            Some("m850"),
            None,
            0
        ));
        assert!(db2.list_local_files().is_empty());
        assert!(db2.list_msg_status("t1").is_empty());
        assert!(db2.get_sync_watermarks().is_empty());
        let leftover: i64 = db2
            .with_read(|conn| {
                let a: i64 = conn
                    .query_row("SELECT COUNT(*) FROM reaction_actions", [], |r| r.get(0))
                    .unwrap();
                let b: i64 = conn
                    .query_row("SELECT COUNT(*) FROM deleted_tombstones", [], |r| r.get(0))
                    .unwrap();
                let c: i64 = conn
                    .query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))
                    .unwrap();
                a + b + c
            })
            .unwrap();
        assert_eq!(
            leftover, 0,
            "wipe_all phải dọn sạch reaction_actions, deleted_tombstones và messages_fts"
        );
    }

    #[test]
    fn user_conversation_updates_never_overwrite_group_or_cloud_name() {
        let dir = TempDir::new("guard_group_name");
        let db = Db::open(&dir.0).expect("open");
        db.remember_group(
            "777000111222",
            "Nhóm Cư Dân Phú Đông Premier",
            "https://avt/phudong.jpg",
            52,
        );
        db.remember_conversation("999000111", "Cloud của tôi", "", "cloud");

        // Giả lập va chạm ID số: hồ sơ cá nhân cố cập nhật cùng ID với nhóm hoặc Cloud.
        db.update_existing_user_conversation("777000111222", "User Lạ", "https://avt/stranger.jpg");
        db.confirm_user_conversation("777000111222", "User Lạ 2", "https://avt/stranger2.jpg");
        db.update_existing_user_conversation("999000111", "Tên Giả", "https://avt/fake.jpg");
        db.confirm_user_conversation("999000111", "Tên Giả 2", "https://avt/fake2.jpg");

        let rows = db.conversations();
        let grp = rows.iter().find(|r| r.id == "777000111222").expect("group row");
        assert_eq!(grp.name, "Nhóm Cư Dân Phú Đông Premier");
        assert_eq!(grp.avatar, "https://avt/phudong.jpg");
        assert_eq!(grp.conv_type, "group");

        let cld = rows.iter().find(|r| r.id == "999000111").expect("cloud row");
        assert_eq!(cld.name, "Cloud của tôi");
        assert_eq!(cld.conv_type, "cloud");
    }

    #[test]
    fn sync_dedupe_queries_always_use_msgid_indexes_without_analyze() {
        let dir = TempDir::new("sync_eqp_no_analyze");
        let db = Db::open(&dir.0).expect("open");
        // DB mới tinh (0 dòng, chưa hề chạy ANALYZE / sqlite_stat1 trống) — vẫn phải chọn
        // `idx_messages_msgid_only` và `idx_messages_climid_only`, TUYỆT ĐỐI không quét `thread_id`.
        let plans = db
            .with_read(|conn| {
                let mut out = Vec::new();
                for sql in [
                    "EXPLAIN QUERY PLAN SELECT id, COALESCE(msg_type,''), COALESCE(content,'') FROM messages WHERE msg_id = ?1 AND msg_id IS NOT NULL AND +thread_id = ?2 LIMIT 1",
                    "EXPLAIN QUERY PLAN SELECT id, COALESCE(msg_type,''), COALESCE(content,'') FROM messages WHERE cli_msg_id = ?1 AND cli_msg_id IS NOT NULL AND +thread_id = ?2 LIMIT 1",
                ] {
                    let mut st = conn.prepare(sql).expect("prep");
                    let rows: Vec<String> = st
                        .query_map(rusqlite::params!["12345", "t1"], |r| r.get::<_, String>(3))
                        .expect("map")
                        .flatten()
                        .collect();
                    out.push(rows.join(" | "));
                }
                out
            })
            .expect("plans");
        assert!(
            plans[0].contains("idx_messages_msgid_only") && !plans[0].contains("idx_messages_thread_ts_id"),
            "chk_mid phải dùng idx_messages_msgid_only kể cả khi sqlite_stat1 trống, nhận được: {}",
            plans[0]
        );
        assert!(
            plans[1].contains("idx_messages_climid_only") && !plans[1].contains("idx_messages_thread_ts_id"),
            "chk_cid phải dùng idx_messages_climid_only kể cả khi sqlite_stat1 trống, nhận được: {}",
            plans[1]
        );
    }

    #[test]
    fn pause_and_resume_fts5_for_bulk_sync_reindexes_cleanly() {
        let dir = TempDir::new("bulk_sync_fts_pause");
        let db = Db::open(&dir.0).expect("open");
        assert_eq!(db.setting("fts5_ready_v2").as_deref(), Some("1"));
        db.pause_fts5_for_bulk_sync();
        assert_eq!(db.setting("fts5_ready_v2").as_deref(), Some("0"));
        let batch = vec![SyncMsgRow {
            direction: "in".into(),
            sender: "An".into(),
            sender_uid: "u1".into(),
            text: "Tài liệu dự án Zalux tốc độ cao".into(),
            ts: 1_700_000_000_000,
            msg_id: Some("m-fts-1".into()),
            cli_msg_id: Some("c-fts-1".into()),
            msg_type: "webchat".into(),
            content: String::new(),
            recall_ids: Vec::new(),
            delete_ids: Vec::new(),
        }];
        assert_eq!(db.save_sync_partition_batch("t1", &batch, None), 1);
        assert!(db.run_fts5_backfill_step(100).expect("backfill step"));
        assert_eq!(db.setting("fts5_ready_v2").as_deref(), Some("1"));
        let hits = db.search_messages(Some("t1"), "Zalux", 10).expect("search");
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn backfill_reactions_from_ledger_restores_reactions_arriving_before_sync() {
        let dir = TempDir::new("backfill_reactions_ledger");
        let db = Db::open(&dir.0).expect("open");

        // 1) Queue 610/611 về trước lúc sync ghi tin nhắn -> lưu vào sổ cái `reaction_actions`.
        assert!(db.apply_reaction_ids_action("m-rx-1", "c-rx-1", "9001", "/-heart", "u1", false));
        assert!(db.apply_reaction_ids_action("m-rx-1", "c-rx-1", "9002", "/-heart", "u2", false));
        assert!(db.apply_reaction_ids_action("m-rx-1", "c-rx-1", "9003", "/-strong", "u3", false));

        // 2) Sau đó `transfer-sync-v2` mới ghi tin nhắn với `reactions = NULL`.
        let batch = vec![SyncMsgRow {
            direction: "them".into(),
            sender: "An".into(),
            sender_uid: "u1".into(),
            text: "Tin cũ có 3 cảm xúc".into(),
            ts: 1_700_000_123_000,
            msg_id: Some("m-rx-1".into()),
            cli_msg_id: Some("c-rx-1".into()),
            msg_type: "webchat".into(),
            content: String::new(),
            recall_ids: Vec::new(),
            delete_ids: Vec::new(),
        }];
        assert_eq!(db.save_sync_partition_batch("g1", &batch, None), 1);

        // 3) Hậu kỳ sync gọi backfill -> phải ghép đủ 3 lượt thả cảm xúc vào `messages.reactions`.
        let fixed = db.backfill_reactions_from_ledger();
        assert_eq!(fixed, 1);

        let hist = db.history("g1", None, None, 10).expect("history");
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0]["reactions"]["/-heart"].as_array().unwrap().len(), 2);
        assert_eq!(hist[0]["reactions"]["/-strong"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn batched_sync_watermarks_and_remember_users_persist_in_single_tx() {
        let dir = TempDir::new("sync_batch_helpers");
        let db = Db::open(&dir.0).expect("open");
        db.remember_users_batch(&[
            ("u1".into(), "An".into()),
            ("u2".into(), "Bình".into()),
            ("".into(), "Skip".into()),
        ]);
        let names = db.user_names();
        assert_eq!(names.get("u1").map(String::as_str), Some("An"));
        assert_eq!(names.get("u2").map(String::as_str), Some("Bình"));

        db.upsert_sync_watermarks_batch(&[
            ("oneone/A".into(), "u1".into(), 100, 500, false),
            ("group/B".into(), "g1".into(), 200, 900, true),
        ]);
        db.upsert_sync_watermarks_batch(&[("oneone/A".into(), "".into(), 50, 600, true)]);
        let wms = db.get_sync_watermarks();
        assert_eq!(wms.get("oneone/A"), Some(&(50, 600, true)));
        assert_eq!(wms.get("group/B"), Some(&(200, 900, true)));
    }

    #[test]
    fn fresh_db_sets_maint_and_opt_flags_so_optimize_is_noop() {
        let dir = TempDir::new("fresh_db_flags");
        let db = Db::open(&dir.0).expect("open");
        assert_eq!(db.setting("db_maint_done_v1").as_deref(), Some("1"));
        assert_eq!(db.setting("db_opt_v2").as_deref(), Some("1"));
        // Không chạy lại `optimize_storage_if_needed` (không DROP/CREATE index hay VACUUM) trên DB mới.
        assert!(db.optimize_storage_if_needed().is_none());
    }

    #[test]
    fn bg_read_conn_does_not_block_ui_read_conn() {
        let dir = TempDir::new("bg_read_isolation");
        let db = Db::open(&dir.0).expect("open");
        db.cache_message("t1", "them", "An", "xin chào", 1000, Some("m1"), None, "webchat", "");

        let (tx_hold, rx_hold) = std::sync::mpsc::channel::<()>();
        let (tx_rel, rx_rel) = std::sync::mpsc::channel::<()>();
        let db_bg = db.clone();
        let handle = std::thread::spawn(move || {
            let _ = db_bg.with_bg_read(|conn| {
                let _ = tx_hold.send(());
                let _ = rx_rel.recv_timeout(std::time::Duration::from_secs(3));
                conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0))
                    .unwrap_or(0)
            });
        });
        rx_hold
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("bg_read_conn acquired");

        // Khi `bg_read_conn` đang bị giữ chặt, `with_read` (UI) vẫn phải hoàn tất tức thì (< 500ms).
        let t0 = std::time::Instant::now();
        let hist = db.history("t1", None, None, 10).expect("ui history");
        assert_eq!(hist.len(), 1);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(500),
            "UI read bị chặn bởi bg_read_conn: {:?}",
            t0.elapsed()
        );

        let _ = tx_rel.send(());
        let _ = handle.join();
    }

    #[test]
    fn unresolved_sender_ids_global_uses_bounded_subquery_and_dedupes() {
        let dir = TempDir::new("unresolved_global_plan");
        let db = Db::open(&dir.0).expect("open");
        for i in 0..5 {
            db.cache_message(
                "g1",
                "them",
                "1234567890",
                "msg",
                1000 + i,
                Some(&format!("m{i}")),
                None,
                "webchat",
                "",
            );
        }
        let ids = db.unresolved_sender_ids(None, 50);
        assert_eq!(ids, vec!["1234567890".to_string()]);

        let plan: String = db
            .with_bg_read(|conn| {
                let mut st = conn
                    .prepare(
                        "EXPLAIN QUERY PLAN
                         SELECT DISTINCT cand FROM (
                             SELECT CASE WHEN sender IS NOT NULL AND sender != '' THEN sender ELSE sender_uid END AS cand
                             FROM messages
                             WHERE direction = 'them'
                               AND ((sender IS NOT NULL AND sender != '') OR sender_uid != '')
                             ORDER BY ts DESC, id DESC LIMIT 4000
                         )",
                    )
                    .unwrap();
                st.query_map([], |r| r.get::<_, String>(3))
                    .unwrap()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .unwrap();
        assert!(
            plan.contains("idx_messages_ts"),
            "truy vấn global phải đi qua idx_messages_ts thay vì full scan: {plan}"
        );
    }

    #[test]
    fn save_sync_partition_batch_cancellable_stops_immediately() {
        let dir = TempDir::new("sync_cancel_batch");
        let db = Db::open(&dir.0).expect("open");
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let rows = vec![SyncMsgRow {
            direction: "them".into(),
            sender: "An".into(),
            sender_uid: "u1".into(),
            text: "không được chèn khi đã huỷ".into(),
            ts: 2000,
            msg_id: Some("mc1".into()),
            cli_msg_id: None,
            msg_type: "webchat".into(),
            content: String::new(),
            recall_ids: Vec::new(),
            delete_ids: Vec::new(),
        }];
        let inserted = db.save_sync_partition_batch_cancellable("t1", &rows, None, Some(&cancel));
        assert_eq!(inserted, 0);
        assert_eq!(db.count_messages("t1"), 0);
    }

    #[test]
    fn interrupt_all_and_switch_to_empty_allows_immediate_dir_delete() {
        let dir = TempDir::new("logout_wipe_handles");
        let db = Db::open_for_account(&dir.0, "998877").expect("open account");
        db.cache_message("t1", "me", "Me", "bye", 3000, Some("mb1"), None, "webchat", "");
        db.interrupt_all();
        db.switch_to_empty().expect("switch_to_empty");
        let acct_dir = dir.0.join("accounts").join("998877");
        std::fs::remove_dir_all(&acct_dir).expect("xoá sạch thư mục tài khoản sau khi đóng handle");
        assert!(!acct_dir.exists());
    }

    #[test]
    fn latest_preview_and_sender_batch_matches_legacy_methods() {
        let dir = TempDir::new("merged_preview_sender");
        let db = Db::open(&dir.0).expect("open");
        db.remember_user("111222333", "Lan Anh");
        db.cache_message(
            "g9",
            "them",
            "111222333",
            "chào cả nhóm",
            5000,
            Some("mg9"),
            None,
            "webchat",
            "",
        );
        let names = db.user_names();
        let tids = vec!["g9".to_string()];
        let (previews, senders) = db.latest_preview_and_sender_batch(&tids, &names);
        assert_eq!(previews.get("g9").map(|p| p.1.as_str()), Some("chào cả nhóm"));
        assert_eq!(
            senders.get("g9"),
            Some(&(false, "Lan Anh".to_string()))
        );
    }

    #[test]
    fn threads_with_my_messages_uses_partial_covering_index() {
        let dir = TempDir::new("me_active_thread_idx");
        let db = Db::open(&dir.0).expect("open");
        db.cache_message("t_me", "me", "Me", "hi", 1000, Some("m1"), None, "webchat", "");
        db.cache_message("t_them", "them", "Other", "yo", 1001, Some("m2"), None, "webchat", "");
        let mine = db.threads_with_my_messages();
        assert!(mine.contains("t_me"));
        assert!(!mine.contains("t_them"));

        let plan: Vec<String> = db
            .with_read(|conn| {
                let mut st = conn
                    .prepare(
                        "EXPLAIN QUERY PLAN SELECT DISTINCT thread_id FROM messages WHERE direction = 'me' AND COALESCE(trashed, 0) = 0",
                    )
                    .expect("prepare");
                let rows = st.query_map([], |r| r.get::<_, String>(3)).expect("query");
                rows.flatten().collect()
            })
            .expect("explain");
        assert!(
            plan.iter().any(|line| line.contains("idx_messages_me_active_thread")),
            "truy vấn threads_with_my_messages phải dùng partial covering index idx_messages_me_active_thread, nhận được: {plan:?}"
        );
    }

    #[test]
    fn conversation_type_and_delete_with_threads_return_exact_affected_threads() {
        let dir = TempDir::new("conv_type_and_del_threads");
        let db = Db::open(&dir.0).expect("open");
        db.update_conversation_last("777888999", "group", "hello", "webchat", 1000, "gm1", "gc1");
        assert_eq!(db.conversation_type("777888999").as_deref(), Some("group"));

        db.cache_message("777888999", "me", "Me", "hello", 1000, Some("gm1"), Some("gc1"), "webchat", "");
        let (removed, touched) = db.delete_messages_by_ids_with_threads(&["gm1".to_string()]);
        assert_eq!(removed, 1);
        assert_eq!(touched, vec!["777888999".to_string()]);
    }

    #[test]
    fn delete_messages_by_ids_preserves_trashed_copy_on_server_echo() {
        let dir = TempDir::new("preserve_trashed_on_echo");
        let db = Db::open(&dir.0).expect("open");
        db.cache_message(
            "t_trash",
            "me",
            "Me",
            "tin cần giữ trong thùng rác",
            2000,
            Some("m_keep"),
            Some("c_keep"),
            "webchat",
            "",
        );
        // Người dùng bấm "Xoá chỉ ở phía tôi" -> đánh dấu `trashed = 1` trước khi gọi server.
        let marked = db
            .set_message_trashed("t_trash", "m_keep", "c_keep", 0, true)
            .expect("set_message_trashed");
        assert_eq!(marked, 1);
        assert!(db.history("t_trash", None, None, 50).expect("history").is_empty());

        // Server Zalo đẩy echo `chat.delete` -> `delete_messages_by_ids_with_threads`
        // PHẢI bảo toàn bản sao `trashed = 1` thay vì xoá cứng khỏi SQLite.
        let (removed, touched) = db.delete_messages_by_ids_with_threads(&["m_keep".to_string()]);
        assert_eq!(removed, 0);
        assert_eq!(touched, vec!["t_trash".to_string()]);
        let trash_items = db.list_hidden_or_trashed_messages(50);
        assert!(
            trash_items
                .iter()
                .any(|x| x["msg_id"] == "m_keep" && x["trashed"] == true),
            "bản sao Thùng rác phải còn nguyên sau echo chat.delete"
        );

        // Khôi phục từ Thùng rác đưa tin nhắn trở lại hội thoại gốc.
        let restored = db
            .set_message_trashed("t_trash", "m_keep", "c_keep", 0, false)
            .expect("restore");
        assert_eq!(restored, 1);
        let msgs = db.history("t_trash", None, None, 50).expect("history");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["text"], "tin cần giữ trong thùng rác");
    }

    #[test]
    fn permanently_delete_handles_zero_id_and_clear_trash_preserves_hidden_messages() {
        let dir = TempDir::new("perm_del_and_clear_trash");
        let db = Db::open(&dir.0).expect("open");

        // Tin chỉ có msg_id="0" -> xoá hẳn bằng fallback (thread_id, ts).
        db.cache_message("t1", "me", "Me", "zero id msg", 5001, Some("0"), None, "webchat", "");
        db.set_message_trashed("t1", "0", "", 5001, true).expect("trash zero id");
        let deleted = db
            .permanently_delete_trashed_message("t1", "0", "", 5001)
            .expect("perm delete zero id");
        assert_eq!(deleted, 1);
        assert!(db.list_hidden_or_trashed_messages(50).is_empty());

        // Tin bình thường trong thùng rác + tin vừa ẩn vừa thùng rác (hidden=1, trashed=1).
        db.cache_message("t1", "me", "Me", "trash only", 6001, Some("m_tr"), None, "webchat", "");
        db.cache_message("t1", "me", "Me", "hidden+trash", 6002, Some("m_ht"), None, "webchat", "");
        db.set_message_trashed("t1", "m_tr", "", 0, true).expect("trash m_tr");
        db.set_message_hidden("t1", "m_ht", "", 0, true).expect("hide m_ht");
        db.set_message_trashed("t1", "m_ht", "", 0, true).expect("trash m_ht");

        // clear_all_trashed_messages chỉ xoá m_tr, KHÔNG xoá m_ht (có hidden=1).
        let cleared = db
            .clear_all_trashed_messages()
            .expect("clear_all_trashed_messages");
        assert_eq!(cleared, 1);
        let remaining = db.list_hidden_or_trashed_messages(50);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["msg_id"], "m_ht");
    }

    #[test]
    fn server_ts_replaces_local_clock_ts() {
        let dir = std::env::temp_dir().join(format!("zalux-ts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir).unwrap();
        let local = 1_800_000_600_000; // đồng hồ máy nhanh 10 phút
        let server = 1_800_000_000_000;
        db.cache_message("u1", "me", "", "chào", local, Some("m1"), Some("c1"), "webchat", "");
        db.update_conversation_last("u1", "user", "chào", "webchat", local, "m1", "c1");
        // Bản echo trùng msgId không tự đổi giờ.
        db.cache_message("u1", "me", "", "chào", server, Some("m1"), None, "webchat", "");
        assert!(!db.adopt_server_ts("u1", Some("m1"), 0));
        assert!(db.adopt_server_ts("u1", Some("m1"), server));
        assert!(!db.adopt_server_ts("u1", Some("m1"), server));
        let row = db.conversations().into_iter().find(|r| r.id == "u1").unwrap();
        assert_eq!(row.last_ts, server);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
