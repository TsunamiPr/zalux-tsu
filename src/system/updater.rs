//! Bộ tự cập nhật thuần Rust (Phương án 1) cho Zalux đa nền tảng (Linux / Windows / macOS).
//!
//! Quy trình an toàn:
//! 1. Đọc `latest.json` từ GitHub Releases (`todo-laterx/zalux-r`), có fallback nhẹ sang
//!    GitHub Releases API nếu bản phát hành chưa kèm `latest.json`.
//! 2. So sánh phiên bản theo chuẩn SemVer (`semver::Version`).
//! 3. Tải bản đầy đủ cho đúng OS/kiến trúc vào thư mục tạm (`<data_dir>/updates/`) với tiến
//!    trình streaming và chỉ chấp nhận URL HTTPS thuộc GitHub Releases.
//! 4. Xác thực `SHA-256` (bắt buộc khi manifest có `sha256`) và chữ ký số `Ed25519` qua `ring`
//!    (bắt buộc khi binary có nhúng `ZALUX_UPDATER_PUBKEY`).
//! 5. Thay thế nguyên khối (atomic swap) theo đúng cơ chế từng hệ điều hành rồi khởi động lại:
//!    - Linux AppImage / Portable: `chmod +x` → POSIX `rename()` → spawn tiến trình mới.
//!    - Linux cài gói hệ thống (`/usr/bin` từ `.deb`/`.rpm`): tự phát hiện không ghi đè trực tiếp
//!      được và dẫn người dùng mở trang phát hành / trình quản lý gói.
//!    - Windows Portable/User-local: giải nén/đặt `.new` → đổi tên `.exe` đang chạy sang `.old` →
//!      đưa `.new` vào vị trí chính → spawn lại (dọn `.old` ở lần khởi động sau).
//!    - macOS `.app`: giải nén `.tar.gz` vào thư mục tạm → swap `.app` → `open -n`.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::system::window_state;

pub const GITHUB_REPO: &str = "todo-laterx/zalux-r";
pub const GITHUB_URL: &str = "https://github.com/todo-laterx/zalux-r";
pub const RELEASES_URL: &str = "https://github.com/todo-laterx/zalux-r/releases";
pub const ISSUES_URL: &str = "https://github.com/todo-laterx/zalux-r/issues";
pub const LATEST_MANIFEST_URL: &str =
    "https://github.com/todo-laterx/zalux-r/releases/latest/download/latest.json";
pub const LATEST_API_URL: &str =
    "https://api.github.com/repos/todo-laterx/zalux-r/releases/latest";
pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/todo-laterx/zalux-r/releases?per_page=15";

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Khoá công khai Ed25519 (32 byte, mã hoá Base64 chuẩn) được nhúng lúc CI build release
/// thông qua biến môi trường biên dịch `ZALUX_UPDATER_PUBKEY`.
pub const EMBEDDED_PUBKEY_B64: Option<&str> = option_env!("ZALUX_UPDATER_PUBKEY");

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallKind {
    /// Linux chạy từ file `.AppImage` (`$APPIMAGE` ghi được).
    LinuxAppImage(PathBuf),
    /// Binary chạy độc lập nằm trong thư mục user có quyền ghi (Linux portable hoặc Windows `.exe`).
    PortableBinary(PathBuf),
    /// Cài đặt cấp hệ thống (vd `/usr/bin/zalux-r` từ `.deb`/`.rpm`/AUR) — không tự ghi đè.
    SystemPackage,
    /// macOS chạy bên trong bundle `Zalux.app`.
    MacAppBundle(PathBuf),
}

impl InstallKind {
    pub fn can_self_replace(&self) -> bool {
        !matches!(self, Self::SystemPackage)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateRelease {
    pub version: String,
    pub notes: String,
    pub pub_date: String,
    pub release_url: String,
    pub asset_url: Option<String>,
    pub sha256: Option<String>,
    pub signature: Option<String>,
    pub size_bytes: Option<u64>,
    pub platform_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdatePhase {
    Idle,
    Checking,
    UpToDate,
    Available(UpdateRelease),
    Downloading {
        release: UpdateRelease,
        downloaded: u64,
        total: u64,
    },
    ReadyToRestart {
        release: UpdateRelease,
        staged_path: PathBuf,
    },
    Applying(UpdateRelease),
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseEntry {
    pub tag: String,
    pub version: String,
    pub title: String,
    pub body: String,
    pub published_at: String,
    pub html_url: String,
    pub prerelease: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateState {
    pub phase: UpdatePhase,
    pub last_checked_hm: Option<String>,
    pub install_kind: InstallKind,
    pub latest_known_version: Option<String>,
    pub releases: Vec<ReleaseEntry>,
    pub releases_loading: bool,
    pub releases_error: Option<String>,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            phase: UpdatePhase::Idle,
            last_checked_hm: None,
            install_kind: detect_install_kind(),
            latest_known_version: None,
            releases: Vec::new(),
            releases_loading: false,
            releases_error: None,
        }
    }
}

impl UpdateState {
    /// Có phiên bản mới cần hiển thị chấm thông báo tinh tế trên nút Cài đặt & tab Hệ thống.
    pub fn has_update_notice(&self) -> bool {
        matches!(
            self.phase,
            UpdatePhase::Available(_)
                | UpdatePhase::Downloading { .. }
                | UpdatePhase::ReadyToRestart { .. }
        )
    }

    pub fn available_version(&self) -> Option<&str> {
        match &self.phase {
            UpdatePhase::Available(r)
            | UpdatePhase::Downloading { release: r, .. }
            | UpdatePhase::ReadyToRestart { release: r, .. }
            | UpdatePhase::Applying(r) => Some(r.version.as_str()),
            _ => None,
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self.phase,
            UpdatePhase::Checking
                | UpdatePhase::Downloading { .. }
                | UpdatePhase::Applying(_)
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    UpToDate,
    Available(Box<UpdateRelease>),
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    version: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    pub_date: String,
    #[serde(default)]
    release_url: String,
    #[serde(default)]
    platforms: HashMap<String, ManifestPlatform>,
}

#[derive(Debug, Deserialize)]
struct ManifestPlatform {
    url: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    sig: String,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct GithubLatestRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// Khóa platform tương ứng trong `latest.json` của GitHub Releases.
pub fn current_platform_key() -> &'static str {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64-appimage"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-aarch64-appimage"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64-zip"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-aarch64-zip"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-aarch64-tar"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x86_64-tar"
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
    )))]
    {
        "unknown"
    }
}

/// Xác định cách cài đặt hiện tại để chọn chiến lược thay thế an toàn.
pub fn detect_install_kind() -> InstallKind {
    #[cfg(target_os = "linux")]
    {
        if let Some(appimage) = std::env::var_os("APPIMAGE") {
            let p = PathBuf::from(appimage);
            if is_parent_writable(&p) {
                return InstallKind::LinuxAppImage(p);
            }
            return InstallKind::SystemPackage;
        }
    }

    let Ok(exe) = std::env::current_exe() else {
        return InstallKind::SystemPackage;
    };

    #[cfg(target_os = "macos")]
    {
        if let Some(bundle) = find_macos_app_bundle(&exe) {
            if is_parent_writable(&bundle) {
                return InstallKind::MacAppBundle(bundle);
            }
            return InstallKind::SystemPackage;
        }
    }

    #[cfg(target_os = "linux")]
    {
        let exe_s = exe.to_string_lossy();
        if exe_s.starts_with("/usr/") || exe_s.starts_with("/opt/") || exe_s.starts_with("/nix/") {
            return InstallKind::SystemPackage;
        }
    }

    if is_parent_writable(&exe) {
        InstallKind::PortableBinary(exe)
    } else {
        InstallKind::SystemPackage
    }
}

#[cfg(target_os = "macos")]
fn find_macos_app_bundle(exe: &Path) -> Option<PathBuf> {
    // .../Zalux.app/Contents/MacOS/zalux-r -> .../Zalux.app
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    if app_dir.extension()?.to_str()? == "app" {
        Some(app_dir.to_path_buf())
    } else {
        None
    }
}

fn is_parent_writable(target: &Path) -> bool {
    let Some(parent) = target.parent() else {
        return false;
    };
    let probe = parent.join(format!(".zalux-write-probe-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Dọn file `.old` / file tạm còn sót sau lần tự cập nhật trước (đặc biệt trên Windows).
pub fn cleanup_stale_update_files() {
    if let Ok(exe) = std::env::current_exe() {
        let old = append_suffix(&exe, ".old");
        if old.exists() {
            let _ = fs::remove_file(&old);
        }
        let tmp = append_suffix(&exe, ".zalux-update.tmp");
        if tmp.exists() {
            let _ = fs::remove_file(&tmp);
        }
    }
    let updates_dir = updates_cache_dir();
    if let Ok(entries) = fs::read_dir(&updates_dir) {
        let cutoff = std::time::SystemTime::now()
            .checked_sub(Duration::from_secs(24 * 3600))
            .unwrap_or(std::time::UNIX_EPOCH);
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if modified < cutoff {
                        let p = entry.path();
                        if p.is_dir() {
                            let _ = fs::remove_dir_all(&p);
                        } else {
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
            }
        }
    }
}

fn updates_cache_dir() -> PathBuf {
    window_state::shell_data_dir().join("updates")
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub fn normalize_version(raw: &str) -> &str {
    raw.trim().trim_start_matches(['v', 'V'])
}

/// So sánh SemVer: trả về `true` nếu `candidate` mới hơn `current`.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let Ok(cur) = semver::Version::parse(normalize_version(current)) else {
        return false;
    };
    let Ok(cand) = semver::Version::parse(normalize_version(candidate)) else {
        return false;
    };
    cand > cur
}

/// Chỉ cho phép tải gói cập nhật qua HTTPS từ GitHub Releases hợp lệ của repo Zalux.
pub fn is_allowed_download_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host_lc = host.to_ascii_lowercase();
    if host_lc == "github.com" {
        let prefix = format!("/{GITHUB_REPO}/releases/");
        return url.path().starts_with(&prefix);
    }
    matches!(
        host_lc.as_str(),
        "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com"
    )
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn verify_sha256_hex(actual_hex: &str, expected_hex: &str) -> Result<(), String> {
    let exp = expected_hex.trim().to_ascii_lowercase();
    if exp.len() != 64 || !exp.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Mã SHA-256 trong manifest không hợp lệ".into());
    }
    if actual_hex.eq_ignore_ascii_case(&exp) {
        Ok(())
    } else {
        Err("Tệp cập nhật không khớp mã kiểm tra SHA-256".into())
    }
}

/// Xác thực chữ ký số Ed25519 trên chuỗi hex `sha256` (UTF-8 lowercase) bằng `ring`.
pub fn verify_ed25519_signature(
    sha256_hex: &str,
    sig_b64: &str,
    pubkey_b64: &str,
) -> Result<(), String> {
    let pub_bytes = base64::engine::general_purpose::STANDARD
        .decode(pubkey_b64.trim())
        .map_err(|_| "Khoá công khai Ed25519 không hợp lệ".to_string())?;
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(sig_b64.trim())
        .map_err(|_| "Chữ ký cập nhật Ed25519 không hợp lệ".to_string())?;
    let key = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &pub_bytes);
    key.verify(sha256_hex.to_ascii_lowercase().as_bytes(), &sig_bytes)
        .map_err(|_| "Xác thực chữ ký Ed25519 thất bại — huỷ cài đặt để bảo vệ an toàn".to_string())
}

pub fn parse_manifest(raw_json: &str, platform_key: &str) -> Result<UpdateRelease, String> {
    let manifest: ManifestFile = serde_json::from_str(raw_json)
        .map_err(|e| format!("Không đọc được manifest cập nhật: {e}"))?;
    let version = normalize_version(&manifest.version).to_string();
    if semver::Version::parse(&version).is_err() {
        return Err(format!("Phiên bản trong manifest không hợp lệ: {}", manifest.version));
    }
    let release_url = if manifest.release_url.trim().is_empty() {
        format!("{RELEASES_URL}/tag/v{version}")
    } else {
        manifest.release_url.trim().to_string()
    };

    let plat = manifest.platforms.get(platform_key);
    let (asset_url, sha256, signature, size_bytes) = if let Some(p) = plat {
        if !is_allowed_download_url(&p.url) {
            return Err("Đường dẫn tải gói cập nhật không thuộc GitHub Releases hợp lệ".into());
        }
        (
            Some(p.url.trim().to_string()),
            if p.sha256.trim().is_empty() {
                None
            } else {
                Some(p.sha256.trim().to_string())
            },
            if p.sig.trim().is_empty() {
                None
            } else {
                Some(p.sig.trim().to_string())
            },
            p.size,
        )
    } else {
        (None, None, None, None)
    };

    Ok(UpdateRelease {
        version,
        notes: compact_release_notes(&manifest.notes),
        pub_date: manifest.pub_date.trim().to_string(),
        release_url,
        asset_url,
        sha256,
        signature,
        size_bytes,
        platform_key: platform_key.to_string(),
    })
}

fn compact_release_notes(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim().trim_start_matches(['#', '-', '*', ' ']);
        if !trimmed.is_empty() {
            lines.push(trimmed);
            if lines.len() >= 3 {
                break;
            }
        }
    }
    let joined = lines.join(" · ");
    if joined.chars().count() > 180 {
        let cut: String = joined.chars().take(179).collect();
        format!("{cut}…")
    } else {
        joined
    }
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    zalo_core::proxy::client_builder()
        .user_agent(format!("zalux-r/{CURRENT_VERSION}"))
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("Không khởi tạo được HTTP client: {e}"))
}

/// Tải danh sách tối đa 15 bản phát hành gần nhất từ GitHub Releases để hiển thị
/// Release Notes dạng diff theo phiên bản ngay trong ứng dụng.
pub async fn fetch_releases_history() -> Result<Vec<ReleaseEntry>, String> {
    let client = build_http_client(Duration::from_secs(15))?;
    let resp = client
        .get(RELEASES_API_URL)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("Không thể tải lịch sử phiên bản từ GitHub: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "GitHub Releases trả về mã lỗi {}",
            resp.status()
        ));
    }

    let items: Vec<GithubLatestRelease> = resp
        .json()
        .await
        .map_err(|e| format!("Lỗi phân tích danh sách GitHub Releases: {e}"))?;

    let mut out: Vec<ReleaseEntry> = items
        .into_iter()
        .filter(|r| !r.draft)
        .map(|r| {
            let version = normalize_version(&r.tag_name).to_string();
            let title = r
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| r.tag_name.clone());
            let html_url = if r.html_url.trim().is_empty() {
                format!("{RELEASES_URL}/tag/{}", r.tag_name)
            } else {
                r.html_url
            };
            ReleaseEntry {
                tag: r.tag_name,
                version,
                title,
                body: r.body.unwrap_or_default(),
                published_at: r.published_at.unwrap_or_default(),
                html_url,
                prerelease: r.prerelease,
            }
        })
        .collect();

    out.sort_by(|a, b| {
        match (
            semver::Version::parse(&a.version),
            semver::Version::parse(&b.version),
        ) {
            (Ok(va), Ok(vb)) => vb.cmp(&va),
            _ => b.published_at.cmp(&a.published_at),
        }
    });

    Ok(out)
}

/// Lọc các bản phát hành mới hơn phiên bản `current` (dạng diff từ bản hiện tại → bản mới nhất).
pub fn releases_newer_than<'a>(
    releases: &'a [ReleaseEntry],
    current: &str,
) -> Vec<&'a ReleaseEntry> {
    releases
        .iter()
        .filter(|r| is_newer_version(current, &r.version))
        .collect()
}

/// Định dạng ngày ISO-8601 (`2026-04-12T10:20:30Z`) thành `12/04/2026` gọn gàng.
pub fn format_release_date(iso: &str) -> String {
    let date_part = iso.trim().split('T').next().unwrap_or("");
    let mut parts = date_part.split('-');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(y), Some(m), Some(d)) if y.len() == 4 && m.len() == 2 && d.len() == 2 => {
            format!("{d}/{m}/{y}")
        }
        _ => date_part.to_string(),
    }
}

/// Cho phép ghi đè URL manifest bằng `ZALUX_UPDATE_MANIFEST_URL` khi test bản build nội bộ
/// (chỉ chấp nhận `https://` hoặc `http://127.0.0.1` / `http://localhost`).
fn effective_manifest_url() -> String {
    if let Ok(custom) = std::env::var("ZALUX_UPDATE_MANIFEST_URL") {
        let u = custom.trim();
        if u.starts_with("https://")
            || u.starts_with("http://127.0.0.1")
            || u.starts_with("http://localhost")
        {
            return u.to_string();
        }
    }
    LATEST_MANIFEST_URL.to_string()
}

/// Kiểm tra phiên bản mới từ `latest.json` (fallback nhẹ sang GitHub Releases API khi 404).
pub async fn check_for_updates() -> Result<CheckOutcome, String> {
    let client = build_http_client(Duration::from_secs(15))?;
    let plat_key = current_platform_key();
    let manifest_url = effective_manifest_url();

    let resp = client
        .get(&manifest_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| format!("Không thể kết nối máy chủ cập nhật: {e}"))?;

    if resp.status().is_success() {
        let body = resp
            .text()
            .await
            .map_err(|e| format!("Lỗi đọc manifest cập nhật: {e}"))?;
        let release = parse_manifest(&body, plat_key)?;
        return if is_newer_version(CURRENT_VERSION, &release.version) {
            Ok(CheckOutcome::Available(Box::new(release)))
        } else {
            Ok(CheckOutcome::UpToDate)
        };
    }

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        // Fallback: kiểm tra release mới nhất qua GitHub API (khi bản phát hành chưa kèm latest.json).
        let api_resp = client
            .get(LATEST_API_URL)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| format!("Không thể kiểm tra GitHub Releases: {e}"))?;
        if api_resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(CheckOutcome::UpToDate);
        }
        if !api_resp.status().is_success() {
            return Err(format!("Máy chủ trả về mã lỗi {}", api_resp.status()));
        }
        let gh: GithubLatestRelease = api_resp
            .json()
            .await
            .map_err(|e| format!("Lỗi phân tích dữ liệu GitHub Release: {e}"))?;
        let version = normalize_version(&gh.tag_name).to_string();
        if !is_newer_version(CURRENT_VERSION, &version) {
            return Ok(CheckOutcome::UpToDate);
        }
        let release_url = if gh.html_url.trim().is_empty() {
            format!("{RELEASES_URL}/tag/v{version}")
        } else {
            gh.html_url
        };
        let gh_body = gh.body.unwrap_or_default();
        let gh_pub = gh.published_at.unwrap_or_default();
        return Ok(CheckOutcome::Available(Box::new(UpdateRelease {
            version,
            notes: compact_release_notes(&gh_body),
            pub_date: gh_pub,
            release_url,
            asset_url: None,
            sha256: None,
            signature: None,
            size_bytes: None,
            platform_key: plat_key.to_string(),
        })));
    }

    Err(format!(
        "Không thể kiểm tra cập nhật (HTTP {})",
        resp.status().as_u16()
    ))
}

/// Tải gói cập nhật về thư mục tạm, kiểm tra SHA-256 + chữ ký Ed25519, trả về đường dẫn đã sẵn sàng.
pub async fn download_and_verify<F>(
    release: &UpdateRelease,
    on_progress: F,
) -> Result<PathBuf, String>
where
    F: Fn(u64, u64) + Send + Sync + 'static,
{
    let Some(url) = release.asset_url.as_deref() else {
        return Err("Bản phát hành chưa có gói tải tự động cho hệ điều hành này".into());
    };
    if !is_allowed_download_url(url) {
        return Err("Đường dẫn tải không hợp lệ".into());
    }

    let client = build_http_client(Duration::from_secs(300))?;
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Tải gói cập nhật thất bại: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "Không thể tải gói cập nhật (HTTP {})",
            resp.status().as_u16()
        ));
    }

    let total = resp
        .content_length()
        .or(release.size_bytes)
        .unwrap_or(0);

    let dir = updates_cache_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Không tạo được thư mục tạm: {e}"))?;

    let ext = url_asset_extension(url);
    let tmp_path = dir.join(format!("zalux-{}.part", release.version));
    let final_path = dir.join(format!("zalux-{}{}", release.version, ext));
    let _ = fs::remove_file(&tmp_path);

    let mut file =
        fs::File::create(&tmp_path).map_err(|e| format!("Không tạo được tệp tạm: {e}"))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Lỗi trong khi tải gói cập nhật: {e}"))?
    {
        file.write_all(&chunk)
            .map_err(|e| format!("Lỗi ghi tệp cập nhật: {e}"))?;
        hasher.update(&chunk);
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if last_emit.elapsed() >= Duration::from_millis(80) {
            on_progress(downloaded, total);
            last_emit = Instant::now();
        }
    }
    file.flush()
        .map_err(|e| format!("Lỗi hoàn tất ghi tệp cập nhật: {e}"))?;
    drop(file);
    on_progress(downloaded, total.max(downloaded));

    let digest = hasher.finalize();
    let mut actual_hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut actual_hex, "{b:02x}");
    }

    let Some(expected) = release
        .sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        let _ = fs::remove_file(&tmp_path);
        return Err("Bản phát hành thiếu mã kiểm tra SHA-256 bắt buộc".into());
    };
    if let Err(err) = verify_sha256_hex(&actual_hex, expected) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Some(pubkey) = EMBEDDED_PUBKEY_B64.filter(|s| !s.trim().is_empty()) {
        let Some(sig) = release.signature.as_deref() else {
            let _ = fs::remove_file(&tmp_path);
            return Err("Bản phát hành thiếu chữ ký Ed25519 bắt buộc".into());
        };
        if let Err(err) = verify_ed25519_signature(&actual_hex, sig, pubkey) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    }

    let _ = fs::remove_file(&final_path);
    fs::rename(&tmp_path, &final_path)
        .map_err(|e| format!("Không thể hoàn tất tệp cập nhật: {e}"))?;

    Ok(final_path)
}

fn url_asset_extension(url: &str) -> &'static str {
    let lower = url.to_ascii_lowercase();
    if lower.ends_with(".appimage") {
        ".AppImage"
    } else if lower.ends_with(".tar.gz") {
        ".tar.gz"
    } else if lower.ends_with(".zip") {
        ".zip"
    } else if lower.ends_with(".exe") {
        ".exe"
    } else {
        ".bin"
    }
}

/// Áp dụng gói cập nhật đã xác thực và khởi động lại Zalux (atomic swap theo OS).
pub fn apply_and_relaunch(kind: &InstallKind, staged_path: &Path) -> Result<(), String> {
    if !staged_path.exists() {
        return Err("Không tìm thấy tệp cập nhật đã tải".into());
    }
    match kind {
        InstallKind::SystemPackage => {
            Err("Bản cài đặt cấp hệ thống cần cập nhật qua trình quản lý gói hoặc trang phát hành".into())
        }
        InstallKind::LinuxAppImage(target) | InstallKind::PortableBinary(target) => {
            apply_binary_swap_and_relaunch(target, staged_path)
        }
        InstallKind::MacAppBundle(bundle_path) => {
            apply_macos_bundle_swap_and_relaunch(bundle_path, staged_path)
        }
    }
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)
        .map_err(|e| format!("Không đọc được quyền tệp: {e}"))?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).map_err(|e| format!("Không đặt được quyền chạy: {e}"))
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), String> {
    Ok(())
}

fn apply_binary_swap_and_relaunch(target: &Path, staged_path: &Path) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| "Không xác định được thư mục cài đặt hiện tại".to_string())?;
    let incoming = append_suffix(target, ".zalux-update.tmp");
    let _ = fs::remove_file(&incoming);

    // Nếu trên Windows tải về dạng .zip thì giải nén zalux-r.exe ra `incoming`.
    #[cfg(target_os = "windows")]
    if staged_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("zip"))
        .unwrap_or(false)
    {
        extract_windows_exe_from_zip(staged_path, parent, &incoming)?;
    } else {
        fs::copy(staged_path, &incoming)
            .map_err(|e| format!("Không thể chuẩn bị tệp cập nhật: {e}"))?;
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = parent;
        fs::copy(staged_path, &incoming)
            .map_err(|e| format!("Không thể chuẩn bị tệp cập nhật: {e}"))?;
    }

    set_executable(&incoming)?;

    #[cfg(target_os = "windows")]
    {
        let backup = append_suffix(target, ".old");
        let _ = fs::remove_file(&backup);
        fs::rename(target, &backup)
            .map_err(|e| format!("Không thể dự phòng tệp cũ trên Windows: {e}"))?;
        if let Err(err) = fs::rename(&incoming, target) {
            let _ = fs::rename(&backup, target);
            return Err(format!("Không thể thay thế tệp thực thi mới: {err}"));
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        fs::rename(&incoming, target)
            .map_err(|e| format!("Không thể thay thế tệp thực thi mới: {e}"))?;
    }

    let _ = fs::remove_file(staged_path);

    std::process::Command::new(target)
        .spawn()
        .map_err(|e| format!("Đã cập nhật xong nhưng không thể tự mở lại ứng dụng: {e}"))?;

    Ok(())
}

/// Lệnh PowerShell giải nén an toàn qua biến môi trường (tránh lỗi `-Command` nối chuỗi
/// bỏ qua `$args[0]`/`$args[1]` và tránh lỗi escape đường dẫn có dấu cách / tiếng Việt).
#[allow(dead_code)]
const WINDOWS_EXPAND_ARCHIVE_CMD: &str =
    "Expand-Archive -LiteralPath $env:ZALUX_UPDATE_ZIP -DestinationPath $env:ZALUX_UPDATE_DEST -Force";

/// Đồng bộ các tài nguyên đi kèm gói Windows (`bin/ffmpeg.exe`, `bin/ffprobe.exe`,
/// `bin/FFMPEG-LICENSE.txt`, `zalux.png`, `zalux.ico`) từ thư mục giải nén sang thư mục cài đặt.
///
/// Cho phép người dùng đang ở bản cũ (vd `v1.0.1`) tự cập nhật bằng `.zip` nhận luôn bộ giải mã
/// video `bin/ffmpeg.exe` + `bin/ffprobe.exe` mà không cần cài lại `Setup.exe`.
#[allow(dead_code)]
fn sync_windows_bundle_dir(extract_dir: &Path, install_dir: &Path) -> Result<(), String> {
    let src_bin = extract_dir.join("bin");
    if src_bin.is_dir() {
        let dst_bin = install_dir.join("bin");
        fs::create_dir_all(&dst_bin)
            .map_err(|e| format!("Không tạo được thư mục bin cho bộ giải mã video: {e}"))?;
        for name in ["ffmpeg.exe", "ffprobe.exe", "FFMPEG-LICENSE.txt"] {
            let src = src_bin.join(name);
            if !src.is_file() {
                continue;
            }
            let dst = dst_bin.join(name);
            let tmp = append_suffix(&dst, ".zalux-update.tmp");
            let _ = fs::remove_file(&tmp);
            if let Err(e) = fs::copy(&src, &tmp) {
                let _ = fs::remove_file(&tmp);
                if dst.is_file() {
                    continue;
                }
                return Err(format!("Không thể chép {name}: {e}"));
            }
            if let Err(e) = fs::rename(&tmp, &dst) {
                let _ = fs::remove_file(&tmp);
                // Nếu `ffmpeg.exe` cũ đang bận chạy nhưng đã tồn tại trên đĩa, giữ nguyên bản cũ
                // thay vì làm hỏng lượt cập nhật chính `zalux-r.exe`.
                if dst.is_file() {
                    continue;
                }
                return Err(format!("Không thể cài đặt {name}: {e}"));
            }
        }
    }
    for asset in ["zalux.png", "zalux.ico"] {
        let src = extract_dir.join(asset);
        let dst = install_dir.join(asset);
        if src.is_file() && !dst.is_file() {
            let _ = fs::copy(&src, &dst);
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn extract_windows_exe_from_zip(
    zip_path: &Path,
    parent: &Path,
    out_exe: &Path,
) -> Result<(), String> {
    let extract_dir = updates_cache_dir().join("win-extract");
    let _ = fs::remove_dir_all(&extract_dir);
    fs::create_dir_all(&extract_dir).map_err(|e| format!("Không tạo được thư mục giải nén: {e}"))?;

    let mut cmd = std::process::Command::new("powershell");
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x0800_0000);
    }
    let status = cmd
        .env("ZALUX_UPDATE_ZIP", zip_path)
        .env("ZALUX_UPDATE_DEST", &extract_dir)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            WINDOWS_EXPAND_ARCHIVE_CMD,
        ])
        .status()
        .map_err(|e| format!("Không chạy được PowerShell giải nén: {e}"))?;
    if !status.success() {
        return Err("Giải nén gói cập nhật Windows thất bại".into());
    }

    let candidate = extract_dir.join("zalux-r.exe");
    let found = if candidate.exists() {
        Some(candidate)
    } else {
        fs::read_dir(&extract_dir).ok().and_then(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .find(|p| p.extension().and_then(|x| x.to_str()) == Some("exe"))
        })
    };
    let Some(exe) = found else {
        return Err("Không tìm thấy zalux-r.exe trong gói cập nhật".into());
    };
    fs::copy(&exe, out_exe).map_err(|e| format!("Không thể chép tệp thực thi mới: {e}"))?;
    if let Err(err) = sync_windows_bundle_dir(&extract_dir, parent) {
        tracing::warn!("[updater] Không đồng bộ được bin/ffmpeg khi cập nhật: {err}");
    }
    let _ = fs::remove_dir_all(&extract_dir);
    Ok(())
}

fn apply_macos_bundle_swap_and_relaunch(
    bundle_path: &Path,
    staged_path: &Path,
) -> Result<(), String> {
    let extract_dir = updates_cache_dir().join("mac-extract");
    let _ = fs::remove_dir_all(&extract_dir);
    fs::create_dir_all(&extract_dir).map_err(|e| format!("Không tạo được thư mục giải nén: {e}"))?;

    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(staged_path)
        .arg("-C")
        .arg(&extract_dir)
        .status()
        .map_err(|e| format!("Không giải nén được gói macOS: {e}"))?;
    if !status.success() {
        return Err("Giải nén gói cập nhật macOS thất bại".into());
    }

    let new_bundle = fs::read_dir(&extract_dir)
        .ok()
        .and_then(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .find(|p| p.extension().and_then(|x| x.to_str()) == Some("app"))
        })
        .ok_or_else(|| "Không tìm thấy Zalux.app trong gói cập nhật".to_string())?;

    let backup = append_suffix(bundle_path, ".old");
    let _ = fs::remove_dir_all(&backup);
    fs::rename(bundle_path, &backup)
        .map_err(|e| format!("Không thể dự phòng Zalux.app cũ: {e}"))?;
    if let Err(err) = fs::rename(&new_bundle, bundle_path) {
        let _ = fs::rename(&backup, bundle_path);
        return Err(format!("Không thể thay thế Zalux.app mới: {err}"));
    }
    let _ = fs::remove_dir_all(&backup);
    let _ = fs::remove_dir_all(&extract_dir);
    let _ = fs::remove_file(staged_path);

    std::process::Command::new("open")
        .arg("-n")
        .arg(bundle_path)
        .spawn()
        .map_err(|e| format!("Đã cập nhật xong nhưng không thể mở lại Zalux.app: {e}"))?;

    Ok(())
}

/// Format giờ:phút cục bộ gọn cho dòng trạng thái `"Kiểm tra lúc 20:45"`.
pub fn now_hhmm() -> String {
    time::OffsetDateTime::now_local()
        .ok()
        .map(|dt| format!("{:02}:{:02}", dt.hour(), dt.minute()))
        .unwrap_or_default()
}

pub fn format_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};

    #[test]
    fn semver_comparison_handles_v_prefix_and_prerelease() {
        assert!(is_newer_version("1.0.0", "1.0.1"));
        assert!(is_newer_version("v1.0.0", "v1.1.0"));
        assert!(is_newer_version("1.0.0-rc.1", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "1.0.0"));
        assert!(!is_newer_version("1.2.0", "1.1.9"));
        assert!(!is_newer_version("1.0.0", "not-a-semver"));
    }

    #[test]
    fn download_url_allowlist_blocks_http_and_untrusted_hosts() {
        assert!(is_allowed_download_url(
            "https://github.com/todo-laterx/zalux-r/releases/download/v2.0.0/zalux.AppImage"
        ));
        assert!(is_allowed_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset/foo"
        ));
        assert!(!is_allowed_download_url(
            "http://github.com/todo-laterx/zalux-r/releases/download/v2.0.0/zalux.AppImage"
        ));
        assert!(!is_allowed_download_url(
            "https://github.com/evil-user/zalux-r/releases/download/v2.0.0/zalux.AppImage"
        ));
        assert!(!is_allowed_download_url("https://example.com/zalux.AppImage"));
    }

    #[test]
    fn sha256_and_ed25519_verification_roundtrip() {
        let payload = b"zalux-release-binary-bytes";
        let digest = sha256_hex(payload);
        assert!(verify_sha256_hex(&digest, &digest).is_ok());
        assert!(verify_sha256_hex(&digest, &"0".repeat(64)).is_err());

        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let sig = kp.sign(digest.as_bytes());
        let pub_b64 = base64::engine::general_purpose::STANDARD.encode(kp.public_key().as_ref());
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode(sig.as_ref());

        assert!(verify_ed25519_signature(&digest, &sig_b64, &pub_b64).is_ok());
        assert!(verify_ed25519_signature(&"f".repeat(64), &sig_b64, &pub_b64).is_err());
    }

    #[test]
    fn manifest_parses_platform_and_rejects_bad_url() {
        let ok_json = r###"{
            "version": "v2.1.0",
            "notes": "## Highlights\n- Faster sync\n- Better call audio",
            "pub_date": "2026-12-09T12:00:00Z",
            "platforms": {
                "linux-x86_64-appimage": {
                    "url": "https://github.com/todo-laterx/zalux-r/releases/download/v2.1.0/Zalux-2.1.0-x86_64.AppImage",
                    "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "sig": "AAAA",
                    "size": 25000000
                }
            }
        }"###;
        let rel = parse_manifest(ok_json, "linux-x86_64-appimage").unwrap();
        assert_eq!(rel.version, "2.1.0");
        assert!(rel.asset_url.is_some());
        assert_eq!(rel.size_bytes, Some(25_000_000));
        assert!(rel.notes.contains("Faster sync"));

        let missing_plat = parse_manifest(ok_json, "windows-x86_64-zip").unwrap();
        assert!(missing_plat.asset_url.is_none());
        assert_eq!(
            missing_plat.release_url,
            "https://github.com/todo-laterx/zalux-r/releases/tag/v2.1.0"
        );

        let bad_json = r#"{
            "version": "2.1.0",
            "platforms": {
                "linux-x86_64-appimage": {
                    "url": "https://evil.example/zalux.AppImage"
                }
            }
        }"#;
        assert!(parse_manifest(bad_json, "linux-x86_64-appimage").is_err());
    }

    #[test]
    fn windows_expand_command_uses_env_vars_not_broken_powershell_args() {
        assert!(WINDOWS_EXPAND_ARCHIVE_CMD.contains("$env:ZALUX_UPDATE_ZIP"));
        assert!(WINDOWS_EXPAND_ARCHIVE_CMD.contains("$env:ZALUX_UPDATE_DEST"));
        assert!(!WINDOWS_EXPAND_ARCHIVE_CMD.contains("$args"));
    }

    #[test]
    fn releases_newer_than_filters_and_formats_dates() {
        let list = vec![
            ReleaseEntry {
                tag: "v1.2.0".into(),
                version: "1.2.0".into(),
                title: "v1.2.0".into(),
                body: "- New feature".into(),
                published_at: "2026-12-10T08:00:00Z".into(),
                html_url: String::new(),
                prerelease: false,
            },
            ReleaseEntry {
                tag: "v1.1.0".into(),
                version: "1.1.0".into(),
                title: "v1.1.0".into(),
                body: "- Fix sync".into(),
                published_at: "2026-12-05T08:00:00Z".into(),
                html_url: String::new(),
                prerelease: false,
            },
            ReleaseEntry {
                tag: "v1.0.1".into(),
                version: "1.0.1".into(),
                title: "v1.0.1".into(),
                body: "- Current".into(),
                published_at: "2026-12-01T08:00:00Z".into(),
                html_url: String::new(),
                prerelease: false,
            },
        ];
        let diff = releases_newer_than(&list, "1.0.1");
        assert_eq!(diff.len(), 2);
        assert_eq!(diff[0].version, "1.2.0");
        assert_eq!(diff[1].version, "1.1.0");
        assert_eq!(format_release_date("2026-12-10T08:00:00Z"), "10/12/2026");
    }

    #[test]
    fn sync_windows_bundle_dir_copies_ffmpeg_tools_and_missing_assets() {
        let base = std::env::temp_dir().join(format!(
            "zalux-updater-bundle-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let extract = base.join("extract");
        let install = base.join("install");
        fs::create_dir_all(extract.join("bin")).unwrap();
        fs::create_dir_all(&install).unwrap();

        fs::write(extract.join("bin/ffmpeg.exe"), b"fake-ffmpeg").unwrap();
        fs::write(extract.join("bin/ffprobe.exe"), b"fake-ffprobe").unwrap();
        fs::write(extract.join("bin/FFMPEG-LICENSE.txt"), b"GPL-3.0").unwrap();
        fs::write(extract.join("zalux.png"), b"png-bytes").unwrap();

        sync_windows_bundle_dir(&extract, &install).unwrap();

        assert_eq!(
            fs::read(install.join("bin/ffmpeg.exe")).unwrap(),
            b"fake-ffmpeg"
        );
        assert_eq!(
            fs::read(install.join("bin/ffprobe.exe")).unwrap(),
            b"fake-ffprobe"
        );
        assert_eq!(
            fs::read(install.join("bin/FFMPEG-LICENSE.txt")).unwrap(),
            b"GPL-3.0"
        );
        assert_eq!(fs::read(install.join("zalux.png")).unwrap(), b"png-bytes");

        let _ = fs::remove_dir_all(&base);
    }
}
