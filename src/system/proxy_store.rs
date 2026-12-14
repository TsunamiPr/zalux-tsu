//! Lưu cấu hình proxy nhập từ giao diện (`<data_dir>/proxy.conf`, quyền 0600).
//! Tệp nằm ngoài dữ liệu phiên nên đăng xuất không xoá mất.

use std::io::Write as _;
use std::path::PathBuf;

fn path() -> Option<PathBuf> {
    zalo_app::default_data_dir().ok().map(|d| d.join("proxy.conf"))
}

pub fn load() -> Option<String> {
    let raw = std::fs::read_to_string(path()?).ok()?;
    Some(raw.trim().to_string()).filter(|s| !s.is_empty())
}

/// `None` = tắt proxy (xoá tệp).
pub fn save(value: Option<&str>) -> std::io::Result<()> {
    let path = path().ok_or_else(|| std::io::Error::other("không xác định được thư mục dữ liệu"))?;
    let Some(value) = value else {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("conf.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    opts.open(&tmp)?.write_all(value.as_bytes())?;
    std::fs::rename(&tmp, &path)
}
