//! Khoá giao diện theo hồ sơ người dùng, độc lập với PIN ẩn từng cuộc trò chuyện.
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use zalo_app::vault;

pub const INTERVALS: [u8; 4] = [1, 5, 15, 30];
/// Độ dài PIN hợp lệ.
pub const PIN_LENGTHS: [usize; 3] = [4, 6, 8];
pub const MAX_PIN: usize = 8;

pub fn pin_complete(len: usize) -> bool {
    PIN_LENGTHS.contains(&len)
}

/// Khung chấm: 4; tới số thứ 5 mở rộng 6; tới số thứ 7 mở rộng 8.
pub fn pin_frame(len: usize) -> usize {
    PIN_LENGTHS
        .into_iter()
        .find(|&n| len <= n)
        .unwrap_or(MAX_PIN)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleTimer {
    #[serde(rename = "auto_lock", default = "legacy_auto_lock")]
    pub enabled: bool,
    pub minutes: u8,
}

// Cấu hình cũ chỉ có số phút và luôn tự khoá.
fn legacy_auto_lock() -> bool {
    true
}

impl Default for IdleTimer {
    fn default() -> Self {
        Self {
            enabled: false,
            minutes: 30,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Config {
    salt: String,
    hash: String,
    #[serde(flatten)]
    timer: IdleTimer,
}

impl Config {
    fn load(path: &Path) -> Result<Option<Self>, ()> {
        let data = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(()),
        };
        let cfg: Self = serde_json::from_slice(&data).map_err(|_| ())?;
        let hash = cfg.hash.strip_prefix("argon2id$").ok_or(())?;
        if !INTERVALS.contains(&cfg.timer.minutes)
            || cfg.salt.len() != 32
            || hash.len() != 64
            || !cfg
                .salt
                .bytes()
                .chain(hash.bytes())
                .all(|b| b.is_ascii_hexdigit())
        {
            return Err(());
        }
        Ok(Some(cfg))
    }

    fn create(path: &Path, pin: &str) -> Result<Self, ()> {
        if !valid_pin(pin) || path.try_exists().map_err(|_| ())? {
            return Err(());
        }
        let (salt, hash) = vault::hash_pin_argon2id(pin).map_err(|_| ())?;
        let cfg = Self {
            salt,
            hash,
            timer: IdleTimer::default(),
        };
        cfg.save(path)?;
        Ok(cfg)
    }

    fn update_timer(path: &Path, timer: IdleTimer) -> Result<(), ()> {
        let mut cfg = Self::load(path)?.ok_or(())?;
        cfg.timer = timer;
        cfg.save(path)
    }

    fn save(&self, path: &Path) -> Result<(), ()> {
        if !INTERVALS.contains(&self.timer.minutes) {
            return Err(());
        }
        let bytes = serde_json::to_vec(self).map_err(|_| ())?;
        fs::create_dir_all(path.parent().ok_or(())?).map_err(|_| ())?;
        let nonce = vault::random_bytes::<8>().map_err(|_| ())?;
        let temp = path.with_extension(format!("{}.tmp", vault::encode_hex(&nonce)));
        let mut file = fs::File::create_new(&temp).map_err(|_| ())?;
        let written = file.write_all(&bytes).and_then(|_| file.sync_all());
        drop(file);
        if written.and_then(|_| fs::rename(&temp, path)).is_err() {
            let _ = fs::remove_file(temp);
            return Err(());
        }
        Ok(())
    }
}

pub fn save_timer(timer: IdleTimer) -> Result<(), ()> {
    let dir = zalo_app::default_data_dir().map_err(|_| ())?;
    Config::update_timer(&dir.join("app-lock.json"), timer)
}

fn valid_pin(pin: &str) -> bool {
    pin_complete(pin.len()) && pin.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Loading,
    Unavailable,
    Ready,
    Create,
    Confirm,
    Disable,
    Unlock,
    ConfirmLogout,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LockError {
    Mismatch,
    Invalid,
    Storage,
    Native,
    Logout,
}

pub fn normalize_key(key: &str) -> &str {
    match key {
        "numpad_enter" => "enter",
        _ => key
            .strip_prefix("numpad")
            .filter(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_digit())
            .unwrap_or(key),
    }
}

pub fn clear_pin_after_logout(dir: &Path) -> Result<(), ()> {
    if zalo_app::session::session_path(dir)
        .try_exists()
        .map_err(|_| ())?
    {
        return Err(());
    }
    match fs::remove_file(dir.join("app-lock.json")) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(_) => Err(()),
    }
}

pub struct AppLock {
    pub mode: Mode,
    pub timer: IdleTimer,
    pub enabled: bool,
    pub busy: bool,
    pub input: String,
    first: String,
    pub error: Option<LockError>,
    pub max_shake_seq: usize,
    pub boot_pending: bool,
    pub closed: bool,
    failures: u8,
    retry_at: Option<Instant>,
    last_input: Instant,
}

impl Default for AppLock {
    fn default() -> Self {
        Self {
            mode: Mode::Loading,
            timer: IdleTimer::default(),
            enabled: false,
            busy: false,
            input: String::new(),
            first: String::new(),
            error: None,
            max_shake_seq: 0,
            boot_pending: true,
            closed: false,
            failures: 0,
            retry_at: None,
            last_input: Instant::now(),
        }
    }
}

impl AppLock {
    pub fn locked(&self) -> bool {
        matches!(
            self.mode,
            Mode::Loading | Mode::Unavailable | Mode::Unlock | Mode::ConfirmLogout
        )
    }

    pub fn enter(&mut self, mode: Mode) {
        self.mode = mode;
        self.error = None;
        self.max_shake_seq = 0;
        self.first.clear();
        self.input.clear();
        self.last_input = Instant::now();
    }

    pub fn shortcut(&mut self) {
        if self.mode == Mode::Ready {
            self.enter(if self.enabled {
                Mode::Unlock
            } else {
                Mode::Create
            });
        }
    }

    pub fn begin_timer_save(&mut self, timer: IdleTimer) -> bool {
        if self.mode != Mode::Ready
            || !self.enabled
            || self.busy
            || self.timer == timer
            || self.due()
        {
            return false;
        }
        self.busy = true;
        true
    }

    pub fn finish_timer_save(&mut self, saved: Option<IdleTimer>) {
        self.busy = false;
        if let Some(timer) = saved {
            self.timer = timer;
            self.last_input = Instant::now();
        }
    }

    pub fn activity(&mut self) {
        if !self.due() {
            self.last_input = Instant::now();
        }
    }

    pub fn due(&self) -> bool {
        self.enabled
            && self.timer.enabled
            && !self.locked()
            && self.last_input.elapsed() >= Duration::from_secs(self.timer.minutes as u64 * 60)
    }

    pub fn cooling_down(&self) -> bool {
        self.retry_at.is_some_and(|t| Instant::now() < t)
    }

    pub fn expire_cooldown(&mut self) -> bool {
        if self.retry_at.is_some() && !self.cooling_down() {
            self.retry_at = None;
            self.error = None;
            return true;
        }
        false
    }

    pub fn begin_native(&mut self) -> bool {
        if self.mode != Mode::Unlock || !self.enabled || self.busy {
            return false;
        }
        self.busy = true;
        self.closed = false;
        self.input.clear();
        self.error = None;
        self.max_shake_seq = 0;
        true
    }

    pub fn begin(&mut self) -> Option<(Mode, String)> {
        if self.busy
            || self.cooling_down()
            || matches!(self.mode, Mode::Ready | Mode::ConfirmLogout)
        {
            return None;
        }
        if !matches!(self.mode, Mode::Loading | Mode::Unavailable)
            && !pin_complete(self.input.len())
        {
            return None;
        }
        let input = std::mem::take(&mut self.input);
        if self.mode == Mode::Create {
            self.enter(Mode::Confirm);
            self.first = input;
            return None;
        }
        if self.mode == Mode::Confirm && std::mem::take(&mut self.first) != input {
            self.enter(Mode::Create);
            self.error = Some(LockError::Mismatch);
            return None;
        }
        self.busy = true;
        self.closed = false;
        Some((self.mode, input))
    }

    pub fn finish(&mut self, result: Outcome) {
        self.busy = false;
        match result {
            Outcome::Ready(None) if self.enabled && self.mode == Mode::Unavailable => {
                self.enter(Mode::Unavailable);
            }
            Outcome::Ready(timer) => {
                self.enabled = timer.is_some();
                self.timer = timer.unwrap_or_default();
                self.failures = 0;
                self.retry_at = None;
                self.enter(if self.enabled && self.closed {
                    Mode::Unlock
                } else {
                    Mode::Ready
                });
            }
            Outcome::Locked(timer) => {
                self.enabled = true;
                self.timer = timer;
                self.enter(Mode::Unlock);
            }
            Outcome::NativeFailed => self.error = Some(LockError::Native),
            Outcome::Invalid => {
                self.error = Some(LockError::Invalid);
                self.failures += 1;
                if self.failures >= 5 {
                    self.failures = 0;
                    self.retry_at = Some(Instant::now() + Duration::from_secs(30));
                }
            }
            Outcome::StorageError => {
                if self.locked() {
                    self.enter(Mode::Unavailable);
                } else {
                    self.enter(if self.enabled {
                        Mode::Disable
                    } else {
                        Mode::Create
                    });
                    self.error = Some(LockError::Storage);
                }
            }
        }
    }
}

pub enum Outcome {
    Ready(Option<IdleTimer>),
    Locked(IdleTimer),
    Invalid,
    NativeFailed,
    StorageError,
}

pub fn run(mode: Mode, input: String) -> Outcome {
    let Ok(dir) = zalo_app::default_data_dir() else {
        return Outcome::StorageError;
    };
    perform(&dir.join("app-lock.json"), mode, &input).unwrap_or(Outcome::StorageError)
}

fn perform(path: &Path, mode: Mode, pin: &str) -> Result<Outcome, ()> {
    if mode == Mode::Confirm {
        let cfg = Config::create(path, pin)?;
        return Ok(Outcome::Ready(Some(cfg.timer)));
    }
    let saved = Config::load(path)?;
    if matches!(mode, Mode::Loading | Mode::Unavailable) {
        return Ok(match saved {
            Some(cfg) => Outcome::Locked(cfg.timer),
            None => Outcome::Ready(None),
        });
    }
    if !matches!(mode, Mode::Unlock | Mode::Disable) {
        return Err(());
    }
    let cfg = saved.ok_or(())?;
    if !valid_pin(pin) || !vault::verify_pin_hash(&cfg.salt, &cfg.hash, pin).0 {
        return Ok(Outcome::Invalid);
    }
    if mode == Mode::Disable {
        fs::remove_file(path).map_err(|_| ())?;
        Ok(Outcome::Ready(None))
    } else {
        Ok(Outcome::Ready(Some(cfg.timer)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_path() -> std::path::PathBuf {
        std::env::temp_dir()
            .join(format!(
                "zalux-pin-{}",
                vault::encode_hex(&vault::random_bytes::<12>().unwrap())
            ))
            .join("app-lock.json")
    }

    #[test]
    fn pin_roundtrip_requires_old_pin_to_disable() {
        let path = test_path();
        assert!(matches!(
            perform(&path, Mode::Loading, ""),
            Ok(Outcome::Ready(None))
        ));
        assert!(matches!(
            perform(&path, Mode::Confirm, "012345"),
            Ok(Outcome::Ready(Some(timer))) if timer == IdleTimer::default()
        ));
        let data = fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&data).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 4);
        assert_eq!(json["auto_lock"], false);
        assert_eq!(json["minutes"], 30);
        assert!(json["hash"].as_str().unwrap().starts_with("argon2id$"));
        assert!(matches!(
            perform(&path, Mode::Loading, ""),
            Ok(Outcome::Locked(timer)) if timer == IdleTimer::default()
        ));
        assert!(perform(&path, Mode::Confirm, "123456").is_err());
        for mode in [Mode::Disable, Mode::Unlock] {
            assert!(matches!(
                perform(&path, mode, "654321"),
                Ok(Outcome::Invalid)
            ));
            assert_eq!(fs::read_to_string(&path).unwrap(), data);
        }
        assert!(matches!(
            perform(&path, Mode::Unlock, "012345"),
            Ok(Outcome::Ready(Some(timer))) if timer == IdleTimer::default()
        ));
        assert!(matches!(
            perform(&path, Mode::Disable, "012345"),
            Ok(Outcome::Ready(None))
        ));
        assert!(!path.exists());
        fs::remove_dir(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn pin_lengths_are_4_6_8_and_frame_expands() {
        let frames: Vec<usize> = (0..=8).map(pin_frame).collect();
        assert_eq!(frames, [4, 4, 4, 4, 4, 6, 6, 8, 8]);
        for (pin, ok) in [
            ("1234", true),
            ("123456", true),
            ("12345678", true),
            ("123", false),
            ("12345", false),
            ("1234567", false),
            ("123456789", false),
        ] {
            assert_eq!(valid_pin(pin), ok, "{pin}");
        }
        for pin in ["1234", "12345678"] {
            let path = test_path();
            assert!(matches!(
                perform(&path, Mode::Confirm, pin),
                Ok(Outcome::Ready(Some(_)))
            ));
            assert!(matches!(
                perform(&path, Mode::Unlock, pin),
                Ok(Outcome::Ready(Some(_)))
            ));
            assert!(matches!(
                perform(&path, Mode::Disable, pin),
                Ok(Outcome::Ready(None))
            ));
            fs::remove_dir(path.parent().unwrap()).unwrap();
        }
        let mut lock = AppLock::default();
        lock.finish(Outcome::Ready(None));
        lock.enter(Mode::Create);
        lock.input = "12345".into();
        assert!(lock.begin().is_none() && lock.mode == Mode::Create);
        lock.input = "12345678".into();
        assert!(lock.begin().is_none() && lock.mode == Mode::Confirm);
    }

    #[test]
    fn timer_changes_preserve_pin_and_legacy_intervals() {
        let path = test_path();
        let cfg = Config::create(&path, "012345").unwrap();
        let mut legacy = serde_json::to_value(&cfg).unwrap();
        legacy.as_object_mut().unwrap().remove("auto_lock");
        legacy["minutes"] = 5.into();
        fs::write(&path, legacy.to_string()).unwrap();
        assert!(matches!(
            perform(&path, Mode::Loading, ""),
            Ok(Outcome::Locked(IdleTimer {
                enabled: true,
                minutes: 5
            }))
        ));
        for minutes in INTERVALS {
            for enabled in [true, false] {
                let timer = IdleTimer { enabled, minutes };
                Config::update_timer(&path, timer).unwrap();
                let saved = Config::load(&path).unwrap().unwrap();
                assert_eq!(saved.timer, timer);
                assert_eq!(saved.salt, cfg.salt);
                assert_eq!(saved.hash, cfg.hash);
            }
        }
        let data = fs::read(&path).unwrap();
        assert!(Config::update_timer(
            &path,
            IdleTimer {
                enabled: true,
                minutes: 0
            }
        )
        .is_err());
        assert_eq!(fs::read(&path).unwrap(), data);
        assert!(matches!(
            perform(&path, Mode::Unlock, "012345"),
            Ok(Outcome::Ready(Some(_)))
        ));
        fs::remove_file(&path).unwrap();
        fs::remove_dir(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn shortcut_creates_then_locks_without_turning_on_timer() {
        let mut lock = AppLock::default();
        lock.finish(Outcome::Ready(None));
        lock.shortcut();
        assert!(lock.mode == Mode::Create);
        lock.finish(Outcome::Ready(Some(IdleTimer::default())));
        lock.last_input -= Duration::from_secs(3600);
        assert!(!lock.due());
        lock.shortcut();
        assert!(lock.locked());
        lock.shortcut();
        assert!(lock.locked());
        lock.finish(Outcome::Ready(Some(IdleTimer::default())));
        assert!(lock.enabled && !lock.timer.enabled && !lock.locked());
    }

    #[test]
    fn timer_switch_resets_idle_time_and_cannot_undo_a_lock() {
        let mut lock = AppLock::default();
        let on = IdleTimer {
            enabled: true,
            minutes: 15,
        };
        let off = IdleTimer {
            enabled: false,
            ..on
        };
        lock.finish(Outcome::Ready(None));
        assert!(!lock.begin_timer_save(on));
        lock.finish(Outcome::Ready(Some(IdleTimer::default())));
        lock.last_input -= Duration::from_secs(3600);
        assert!(lock.begin_timer_save(on));
        assert!(!lock.begin_timer_save(off));
        lock.finish_timer_save(Some(on));
        assert!(!lock.due());
        assert!(lock.begin_timer_save(off));
        lock.finish_timer_save(None);
        assert_eq!(lock.timer, on);
        lock.last_input -= Duration::from_secs(900);
        assert!(lock.due());
        assert!(!lock.begin_timer_save(off));
        lock.enter(Mode::Ready);
        assert!(lock.begin_timer_save(off));
        lock.shortcut();
        lock.finish_timer_save(Some(off));
        assert!(lock.locked() && lock.enabled && !lock.timer.enabled);
        assert!(!lock.begin_timer_save(on));
    }

    #[test]
    fn reject_broken_storage_and_invalid_setup() {
        let path = test_path();
        for bad in ["", "12345", "12345a", " 12345", "1234567", "123456789"] {
            assert!(perform(&path, Mode::Confirm, bad).is_err());
        }
        assert!(Config::update_timer(&path, IdleTimer::default()).is_err());
        assert!(perform(&path, Mode::Unlock, "987654").is_err());
        fs::create_dir_all(&path).unwrap();
        assert!(Config::load(&path).is_err());
        fs::remove_dir(&path).unwrap();
        for bad in ["{", r#"{"salt":"x","hash":"legacy","minutes":5}"#] {
            fs::write(&path, bad).unwrap();
            assert!(perform(&path, Mode::Loading, "").is_err());
        }
        fs::remove_file(&path).unwrap();
        fs::remove_dir(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn locked_until_read_and_verified_and_close_overrides_late_unlock() {
        let mut lock = AppLock::default();
        assert!(lock.locked() && lock.boot_pending);
        lock.finish(Outcome::StorageError);
        assert!(lock.locked());
        lock.finish(Outcome::Locked(IdleTimer::default()));
        lock.finish(Outcome::StorageError);
        lock.finish(Outcome::Ready(None));
        assert!(lock.locked());
        lock.closed = true;
        lock.finish(Outcome::Ready(Some(IdleTimer::default())));
        assert!(lock.locked());
        lock.closed = false;
        lock.finish(Outcome::Ready(Some(IdleTimer::default())));
        assert!(!lock.locked());
    }

    #[test]
    fn setup_requires_two_matching_entries_and_blocks_double_submit() {
        let mut lock = AppLock::default();
        assert!(matches!(lock.begin(), Some((Mode::Loading, _))));
        assert!(lock.locked() && lock.busy);
        lock.finish(Outcome::Ready(None));
        lock.enter(Mode::Create);
        lock.input = "123".into();
        assert!(lock.begin().is_none() && lock.mode == Mode::Create);
        lock.input = "123456".into();
        assert!(lock.begin().is_none() && lock.mode == Mode::Confirm);
        lock.input = "999999".into();
        assert!(lock.begin().is_none() && lock.mode == Mode::Create);
        assert!(
            lock.error == Some(LockError::Mismatch)
                && lock.first.is_empty()
                && lock.input.is_empty()
        );
        lock.input = "123456".into();
        assert!(lock.begin().is_none());
        lock.input = "123456".into();
        assert!(matches!(lock.begin(), Some((Mode::Confirm, _))));
        assert!(lock.busy && lock.first.is_empty() && lock.input.is_empty());
        assert!(lock.begin().is_none());
    }

    #[test]
    fn logout_confirmation_cannot_unlock_or_remove_pin_before_session() {
        let mut lock = AppLock::default();
        lock.finish(Outcome::Locked(IdleTimer::default()));
        lock.enter(Mode::ConfirmLogout);
        lock.input = "012345".into();
        assert!(lock.locked() && lock.begin().is_none());
        let path = test_path();
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir).unwrap();
        fs::write(&path, "pin").unwrap();
        fs::write(dir.join("session.json"), "{}").unwrap();
        assert!(clear_pin_after_logout(dir).is_err());
        assert!(path.exists());
        fs::remove_file(dir.join("session.json")).unwrap();
        clear_pin_after_logout(dir).unwrap();
        assert!(!path.exists());
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn native_auth_only_unlocks_an_open_lock_screen_and_keeps_pin() {
        let mut lock = AppLock::default();
        assert!(!lock.begin_native());
        let timer = IdleTimer {
            enabled: true,
            minutes: 5,
        };
        lock.finish(Outcome::Locked(timer));
        assert!(lock.begin_native());
        assert!(!lock.begin_native());
        lock.finish(Outcome::NativeFailed);
        assert!(lock.locked() && !lock.busy && lock.enabled);
        lock.input = "012345".into();
        assert!(matches!(lock.begin(), Some((Mode::Unlock, _))));
        lock.finish(Outcome::Invalid);
        assert!(lock.begin_native());
        lock.closed = true;
        lock.finish(Outcome::Ready(Some(timer)));
        assert!(lock.locked());
        assert!(lock.begin_native());
        lock.finish(Outcome::Ready(Some(timer)));
        assert!(!lock.locked() && lock.enabled);
        assert_eq!(lock.timer, timer);
        assert!(!lock.begin_native());
    }

    #[test]
    fn numpad_keys_match_pin_pad() {
        for digit in 0..=9 {
            assert_eq!(normalize_key(&format!("numpad{digit}")), digit.to_string());
        }
        assert_eq!(normalize_key("numpad_enter"), "enter");
        assert_eq!(normalize_key("numpad12"), "numpad12");
        assert_eq!(normalize_key("numpad_add"), "numpad_add");
    }

    #[test]
    fn inactivity_and_failed_attempts() {
        let mut lock = AppLock::default();
        lock.finish(Outcome::Ready(Some(IdleTimer {
            enabled: true,
            minutes: 1,
        })));
        lock.last_input -= Duration::from_secs(60);
        assert!(lock.due());
        lock.activity();
        assert!(lock.due(), "a late input must not undo a timeout");
        lock.enter(Mode::Ready);
        lock.activity();
        assert!(!lock.due());
        lock.enter(Mode::Unlock);
        for _ in 0..5 {
            lock.finish(Outcome::Invalid);
        }
        assert!(lock.cooling_down());
        lock.input = "123456".into();
        assert!(lock.begin().is_none());
        lock.enter(Mode::Unlock);
        assert!(lock.cooling_down());
        lock.retry_at = Some(Instant::now() - Duration::from_secs(1));
        assert!(lock.expire_cooldown());
        assert!(lock.locked() && !lock.cooling_down());
    }
}
