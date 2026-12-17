//! Lớp ứng dụng (`src/app/`) — quản lý trạng thái GPUI, Tokio runtime,
//! điều phối sự kiện realtime và toàn bộ luồng nghiệp vụ bất đồng bộ.

pub mod app_lock;
pub mod bank_qr;
pub mod call_actions;
pub mod chat_actions;
pub mod events;
pub mod folder_zip;
pub mod media_actions;
pub mod media_cache;
pub mod social_actions;
pub mod store;
pub mod types;
pub mod updater_actions;
pub mod video_player;
pub mod wallpaper;

use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

pub use store::AppStore;
pub use types::*;

static TOKIO_RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static DISPLAY_INFO: OnceLock<Mutex<DisplayInfo>> = OnceLock::new();
static LAST_MALLOC_TRIM_SECS: AtomicI64 = AtomicI64::new(0);

/// Tokio multi-thread runtime dùng chung cho mọi lệnh `api::*` / HTTP / SQLite / Call.
pub fn tokio_rt() -> &'static tokio::runtime::Runtime {
    TOKIO_RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .max_blocking_threads(12)
            .thread_keep_alive(std::time::Duration::from_secs(15))
            .enable_all()
            .build()
            .expect("khoi tao tokio runtime that bai")
    })
}

/// Chạy future trên Tokio pool (không bao giờ chặn luồng UI GPUI).
pub fn spawn_bg<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio_rt().spawn(fut)
}

pub fn display_info() -> DisplayInfo {
    DISPLAY_INFO
        .get_or_init(|| Mutex::new(DisplayInfo::default()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn set_display_info(info: DisplayInfo) {
    if let Ok(mut g) = DISPLAY_INFO
        .get_or_init(|| Mutex::new(DisplayInfo::default()))
        .lock()
    {
        *g = info;
    }
}

/// Trả các trang C-heap đã `free()` (libsqlite3/Mesa/Vulkan) về OS, tối đa 1 lần / `min_interval_secs`.
pub fn trim_c_heap_throttled(min_interval_secs: u64) {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let prev = LAST_MALLOC_TRIM_SECS.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < min_interval_secs as i64 {
            return;
        }
        if LAST_MALLOC_TRIM_SECS
            .compare_exchange(prev, now, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            unsafe {
                extern "C" {
                    fn malloc_trim(pad: usize) -> std::ffi::c_int;
                }
                let _ = malloc_trim(0);
            }
        }
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    let _ = min_interval_secs;
}

pub fn clear_all_app_caches() {
    crate::api::clear_all_caches();
    media_cache::clear_cache();
    trim_c_heap_throttled(1);
}

pub fn copy_to_clipboard(text: &str) -> bool {
    // Linux: ưu tiên process độc lập (`wl-copy`/`xclip`/`xsel`) giữ ownership
    // clipboard vĩnh viễn — arboard drop instance cuối sẽ phá X11 selection server
    // và chỉ nhờ clipboard manager (GNOME mặc định không có) giữ nội dung, khiến
    // dán ra ngoài thất bại dù app còn sống. Pattern khớp `copy_image_to_clipboard`.
    #[cfg(target_os = "linux")]
    {
        if copy_text_via_clip_tool(text) {
            return true;
        }
    }
    if let Ok(mut cb) = arboard::Clipboard::new() {
        if cb.set_text(text.to_string()).is_ok() {
            return true;
        }
    }
    false
}

/// Spawn `wl-copy`/`xclip`/`xsel` (Linux) — process độc lập giữ clipboard ngay cả
/// sau khi Zalux thoát hoặc arboard bị drop. Trả `true` khi tool đã thực sự nhận
/// selection (không chỉ `spawn` thành công).
#[cfg(target_os = "linux")]
fn copy_text_via_clip_tool(text: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let env_set = |key: &str| {
        std::env::var_os(key)
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    };
    let wayland = env_set("WAYLAND_DISPLAY");
    let x11 = env_set("DISPLAY");
    // (binary, args, usable): chỉ chạy tool có backend màn hình tương ứng. xclip/xsel
    // thoát ngay vì "can't open display" khi DISPLAY rỗng nhưng `spawn` vẫn thành công,
    // nên lọc trước để không báo copy sai và bỏ qua arboard (#0113).
    let tools: &[(&str, &[&str], bool)] = if wayland {
        &[
            ("wl-copy", &[], true),
            ("xclip", &["-selection", "clipboard"], x11),
            ("xsel", &["--clipboard", "--input"], x11),
        ]
    } else {
        &[
            ("xclip", &["-selection", "clipboard"], x11),
            ("xsel", &["--clipboard", "--input"], x11),
            ("wl-copy", &[], wayland),
        ]
    };
    for &(bin, args, usable) in tools {
        if !usable {
            continue;
        }
        let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };

        // Thăm dò ngắn (~9ms): tool không kết nối được display/compositor sẽ thoát
        // ngay với mã lỗi; tool còn sống nghĩa là đã giữ selection (wl-copy fork
        // rồi parent thoát 0 → vẫn tính thành công, không chờ child).
        let mut early_exit: Option<std::process::ExitStatus> = None;
        for attempt in 0..3u8 {
            match child.try_wait() {
                Ok(Some(status)) => {
                    early_exit = Some(status);
                    break;
                }
                Ok(None) if attempt < 2 => std::thread::sleep(Duration::from_millis(3)),
                Ok(None) => break,
                Err(_) => break,
            }
        }
        if let Some(status) = early_exit {
            if status.success() {
                return true;
            }
            continue;
        }

        // write + wait trên thread riêng: tool không fork (biến thể/treo) sẽ block
        // thread clipboard, KHÔNG đóng băng UI thread (pattern copy_image_to_clipboard).
        // Giữ `child` trong slot chia sẻ để dọn được nếu spawn thread thất bại.
        let owned = text.to_string();
        let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
        let slot_bg = std::sync::Arc::clone(&slot);
        let spawned = std::thread::Builder::new()
            .name(format!("zalux-clip-{bin}"))
            .spawn(move || {
                let mut child = slot_bg.lock().ok().and_then(|mut g| g.take());
                if let Some(child) = child.as_mut() {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(owned.as_bytes());
                    }
                    let _ = child.wait();
                }
            });
        if spawned.is_ok() {
            return true;
        }
        // Không spawn được thread canh stdin → dọn child (tránh zombie) rồi thử tool kế.
        if let Some(mut c) = slot.lock().ok().and_then(|mut g| g.take()) {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
    false
}

/// Ghi hình ảnh (`image/png` + RGBA) vào clipboard hệ thống để dán sang ứng dụng khác.
/// Trên Linux ưu tiên `wl-copy --type image/png` (Wayland) / `xclip -t image/png` (X11) vì giữ
/// quyền sở hữu clipboard ngay cả sau khi trả về; fallback `arboard` giữ kết nối sống trong process.
pub fn copy_image_to_clipboard(
    png_bytes: &[u8],
    width: usize,
    height: usize,
    rgba: Vec<u8>,
) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let on_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let candidates: &[(&str, &[&str])] = if on_wayland {
            &[
                ("wl-copy", &["--type", "image/png"]),
                ("xclip", &["-selection", "clipboard", "-t", "image/png", "-i"]),
            ]
        } else {
            &[
                ("xclip", &["-selection", "clipboard", "-t", "image/png", "-i"]),
                ("wl-copy", &["--type", "image/png"]),
            ]
        };
        for &(bin, args) in candidates {
            if let Ok(mut child) = Command::new(bin)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let data = png_bytes.to_vec();
                std::thread::spawn(move || {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(&data);
                    }
                    let _ = child.wait();
                });
                return true;
            }
        }
    }

    static PERSISTENT_CB: std::sync::OnceLock<std::sync::Mutex<Option<arboard::Clipboard>>> =
        std::sync::OnceLock::new();
    let slot = PERSISTENT_CB.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut g) = slot.lock() {
        if g.is_none() {
            *g = arboard::Clipboard::new().ok();
        }
        if let Some(cb) = g.as_mut() {
            let img_data = arboard::ImageData {
                width,
                height,
                bytes: std::borrow::Cow::Owned(rgba),
            };
            if cb.set_image(img_data).is_ok() {
                return true;
            }
        }
    }
    false
}

/// Ảnh dán từ clipboard cũ hơn ngưỡng này bị dọn khi dán ảnh mới.
const PASTE_FILE_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Thư mục chứa ảnh dán tạm: `<data_dir>/paste` (nằm trong thư mục dữ liệu 0700
/// của app) thay vì temp dir dùng chung — trên Linux `/tmp` cho mọi user đọc được.
fn paste_dir() -> Option<std::path::PathBuf> {
    let dir = crate::api::paste_dir();
    std::fs::create_dir_all(&dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Some(dir)
}

/// Ghi ảnh dán ra file mới (tạo độc quyền, quyền 0600 trên Unix) và dọn ảnh dán cũ.
fn write_paste_file(png: &[u8]) -> Option<std::path::PathBuf> {
    use std::io::Write as _;
    let dir = paste_dir()?;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let stale = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > PASTE_FILE_TTL);
            if stale {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let ts = crate::system::unix_ms();
    for n in 0..16u32 {
        let name = if n == 0 {
            format!("zalux-paste-{ts}.png")
        } else {
            format!("zalux-paste-{ts}-{n}.png")
        };
        let path = dir.join(name);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut f) => {
                if f.write_all(png).is_ok() {
                    return Some(path);
                }
                let _ = std::fs::remove_file(&path);
                return None;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Đọc ảnh hoặc danh sách file từ clipboard (hỗ trợ Wayland `wl-paste` / `arboard`).
pub fn read_clipboard_media() -> Option<Vec<String>> {
    // 1. Thử đọc ảnh qua arboard trước (đa nền tảng).
    if let Ok(mut cb) = arboard::Clipboard::new() {
        if let Ok(img) = cb.get_image() {
            if let Some(rgba) =
                image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.bytes.into_owned())
            {
                let mut png = std::io::Cursor::new(Vec::new());
                if rgba.write_to(&mut png, image::ImageFormat::Png).is_ok() {
                    if let Some(path) = write_paste_file(png.get_ref()) {
                        return Some(vec![path.to_string_lossy().into_owned()]);
                    }
                }
            }
        }
    }
    // 2. Linux Wayland/X11: kiểm tra `text/uri-list` hoặc `image/png` từ `wl-paste` / `xclip`.
    #[cfg(target_os = "linux")]
    {
        use std::process::Command;
        let on_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        if on_wayland {
            if let Ok(out) = Command::new("wl-paste").args(["--list-types"]).output() {
                if out.status.success() {
                    let types = String::from_utf8_lossy(&out.stdout);
                    if types.lines().any(|l| l.trim() == "text/uri-list") {
                        if let Ok(uri_out) =
                            Command::new("wl-paste").args(["--type", "text/uri-list"]).output()
                        {
                            let paths = parse_uri_list(&String::from_utf8_lossy(&uri_out.stdout));
                            if !paths.is_empty() {
                                return Some(paths);
                            }
                        }
                    }
                    if types.lines().any(|l| l.trim() == "image/png") {
                        if let Ok(img_out) =
                            Command::new("wl-paste").args(["--type", "image/png"]).output()
                        {
                            if !img_out.stdout.is_empty() {
                                if let Some(path) = write_paste_file(&img_out.stdout) {
                                    return Some(vec![path.to_string_lossy().into_owned()]);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// Đọc dữ liệu HTML có định dạng (`text/html`) từ clipboard hệ thống để hỗ trợ dán văn bản
/// giàu định dạng (từ trình duyệt, trình soạn thảo văn bản, tài liệu trực tuyến…) vào chế độ Rich Text (`Aa`).
pub fn read_clipboard_html() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        use std::process::Command;
        let on_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        if on_wayland {
            if let Ok(out) = Command::new("wl-paste").args(["--list-types"]).output() {
                if out.status.success() {
                    let types = String::from_utf8_lossy(&out.stdout);
                    let html_mime = types
                        .lines()
                        .map(str::trim)
                        .find(|t| *t == "text/html" || t.starts_with("text/html;"));
                    if let Some(mime) = html_mime {
                        if let Ok(html_out) = Command::new("wl-paste")
                            .args(["--no-newline", "--type", mime])
                            .output()
                        {
                            if html_out.status.success() && !html_out.stdout.is_empty() {
                                let s = String::from_utf8_lossy(&html_out.stdout).into_owned();
                                if !s.trim().is_empty() {
                                    return Some(s);
                                }
                            }
                        }
                    }
                }
            }
        }
        // Fallback X11 / XWayland qua `xclip`.
        if let Ok(out) = Command::new("xclip")
            .args(["-selection", "clipboard", "-o", "-t", "text/html"])
            .output()
        {
            if out.status.success() && !out.stdout.is_empty() {
                let s = String::from_utf8_lossy(&out.stdout).into_owned();
                if !s.trim().is_empty() {
                    return Some(s);
                }
            }
        }
    }
    None
}

fn parse_uri_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        if let Some(rest) = s.strip_prefix("file://") {
            let decoded = percent_decode_path(rest);
            if Path::new(&decoded).exists() {
                out.push(decoded);
            }
        }
    }
    out
}

pub fn percent_decode_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(s) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(s, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn is_image_path(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp", ".heic", ".avif"]
        .iter()
        .any(|ext| low.ends_with(ext))
}

pub async fn pick_files_native(title: &str, images_only: bool, multiple: bool) -> Vec<String> {
    let mut dlg = rfd::AsyncFileDialog::new().set_title(title);
    if images_only {
        dlg = dlg.add_filter(
            "Images",
            &["png", "jpg", "jpeg", "webp", "gif", "bmp", "avif"],
        );
    }
    if multiple {
        dlg.pick_files()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.path().to_string_lossy().into_owned())
            .collect()
    } else {
        dlg.pick_file()
            .await
            .map(|f| vec![f.path().to_string_lossy().into_owned()])
            .unwrap_or_default()
    }
}

/// Mở hộp thoại chọn thư mục gốc của hệ điều hành (dùng cho chọn thư mục tải xuống mặc định).
pub async fn pick_folder_native(title: &str, initial_dir: Option<&Path>) -> Option<String> {
    let mut dlg = rfd::AsyncFileDialog::new().set_title(title);
    if let Some(dir) = initial_dir.filter(|d| d.is_dir()) {
        dlg = dlg.set_directory(dir);
    }
    dlg.pick_folder()
        .await
        .map(|h| h.path().to_string_lossy().into_owned())
}

/// Mở hộp thoại Lưu tệp (Save As) trỏ sẵn vào thư mục tải xuống mặc định với tên gợi ý
/// (đã tự gắn `(1)`, `(2)`… nếu trùng tên).
pub async fn save_file_dialog_native(
    title: &str,
    initial_dir: &Path,
    suggested_name: &str,
) -> Option<std::path::PathBuf> {
    let _ = std::fs::create_dir_all(initial_dir);
    let mut dlg = rfd::AsyncFileDialog::new()
        .set_title(title)
        .set_file_name(suggested_name);
    #[cfg(target_os = "windows")]
    if let Some(extension) = Path::new(suggested_name)
        .extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| !extension.is_empty() && extension.chars().all(char::is_alphanumeric))
    {
        dlg = dlg.add_filter(extension, &[extension]);
    }
    if initial_dir.is_dir() {
        dlg = dlg.set_directory(initial_dir);
    }
    dlg.save_file().await.map(|h| h.path().to_path_buf())
}

fn spawn_shell_open(target: String) {
    tokio_rt().spawn_blocking(move || {
        #[cfg(target_os = "windows")]
        {
            use std::ffi::OsStr;
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::System::Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
            };
            use windows_sys::Win32::UI::Shell::ShellExecuteW;
            use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

            let hr = unsafe {
                CoInitializeEx(
                    std::ptr::null_mut(),
                    (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
                )
            };
            let com_inited = hr >= 0;

            let verb: Vec<u16> = OsStr::new("open")
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let wide: Vec<u16> = OsStr::new(&target)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let res = unsafe {
                ShellExecuteW(
                    std::ptr::null_mut(),
                    verb.as_ptr(),
                    wide.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    SW_SHOWNORMAL,
                )
            };
            if com_inited {
                unsafe {
                    CoUninitialize();
                }
            }
            if (res as isize) <= 32 {
                let _ = open::that_detached(&target);
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = open::that_detached(&target);
        }
    });
}

pub fn open_external(url: &str) {
    let u = url.trim();
    let low = u.to_ascii_lowercase();
    if !low.starts_with("http://") && !low.starts_with("https://") {
        return;
    }
    spawn_shell_open(u.to_string());
}

pub fn open_local(path: &str) {
    let p = path.trim();
    if p.is_empty() {
        return;
    }
    spawn_shell_open(p.to_string());
}

/// Mở thư mục chứa tệp trên trình quản lý tệp hệ thống (ưu tiên highlight đúng tệp qua DBus FileManager1 trên Linux).
#[cfg(target_os = "linux")]
fn percent_encode_file_uri(abs: &Path) -> String {
    let mut out = String::from("file://");
    for &b in abs.as_os_str().as_encoded_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

pub fn reveal_in_folder(path: &str) {
    let p = path.trim().to_string();
    if p.is_empty() {
        return;
    }
    // Chạy nền qua `spawn_blocking` để không bao giờ chặn luồng UI chính (ổ mạng/FUSE/dbus-send).
    drop(tokio_rt().spawn_blocking(move || {
        let pb = Path::new(&p);
        #[cfg(target_os = "linux")]
        {
            if pb.exists() {
                let abs = std::fs::canonicalize(pb).unwrap_or_else(|_| pb.to_path_buf());
                let uri = percent_encode_file_uri(&abs);
                // Thư mục → ShowFolders (mở chính thư mục đó); file → ShowItems (mở
                // thư mục cha và highlight file). Dùng ShowItems cho thư mục khiến
                // Dolphin chỉ chọn thư mục trong parent → mở sai folder cha.
                let method = if pb.is_dir() {
                    "org.freedesktop.FileManager1.ShowFolders"
                } else {
                    "org.freedesktop.FileManager1.ShowItems"
                };
                // Chờ reply (spawn_blocking) để biết D-Bus thật sự thành công mới
                // return; nếu thất bại sẽ fallback mở thư mục trực tiếp bên dưới.
                let dbus_ok = std::process::Command::new("dbus-send")
                    .args([
                        "--session",
                        "--print-reply",
                        "--dest=org.freedesktop.FileManager1",
                        "--type=method_call",
                        "/org/freedesktop/FileManager1",
                        method,
                        &format!("array:string:{uri}"),
                        "string:",
                    ])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if dbus_ok {
                    return;
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            if pb.is_file() {
                use std::os::windows::process::CommandExt as _;
                let mut cmd = std::process::Command::new("explorer");
                cmd.creation_flags(0x0800_0000).arg("/select,").arg(pb);
                if cmd.spawn().is_ok() {
                    return;
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            if pb.is_file()
                && std::process::Command::new("open")
                    .arg("-R")
                    .arg(pb)
                    .spawn()
                    .is_ok()
            {
                return;
            }
        }
        let target = if pb.is_dir() {
            pb.to_path_buf()
        } else {
            pb.parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| pb.to_path_buf())
        };
        let _ = open::that_detached(target);
    }));
}

pub fn is_openable_local(path: &str) -> bool {
    !path.trim().is_empty() && Path::new(path.trim()).exists()
}
