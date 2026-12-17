//! Opus 16k mono + thu/phát âm thanh đa nền tảng (Linux PulseAudio/PipeWire AEC; Windows WASAPI & macOS CoreAudio qua `cpal`).

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;

pub const SAMPLE_RATE: u32 = 16_000;
pub const CHANNELS: u8 = 1;
/// 20 ms @ 16 kHz.
pub const FRAME_SAMPLES: usize = 320;
pub const MAX_PACKET: usize = 4000;

fn normalize_pulse_device(dev: &str) -> String {
    let trimmed = dev.trim();
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

#[allow(dead_code)]
fn spawn_pulse_capture(input: &str) -> Option<Child> {
    Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            // giảm buffer để mic không bị trễ
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-thread_queue_size",
            "2048",
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-f",
            "pulse",
            // 480 @16k = 30 ms — đệm đủ để không rẹc khi CPU bận decode video
            "-fragment_size",
            "480",
            "-i",
            input,
            "-ar",
            "16000",
            "-ac",
            "1",
            "-flush_packets",
            "1",
            "-f",
            "s16le",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

#[allow(dead_code)]
fn spawn_pulse_playback(output: &str) -> Option<(Child, ChildStdin)> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            // loa: không đệm, phát ngay để giảm delay
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-thread_queue_size",
            "2048",
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-f",
            "s16le",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-i",
            "-",
            "-flush_packets",
            "1",
            "-f",
            "pulse",
            "-fragment_size",
            "320",
            output,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdin = child.stdin.take()?;
    Some((child, stdin))
}

/// Playback riêng cho `GroupAudioEngine` (không chạm `AudioEngine` của gọi 1-1):
/// `-fragment_size 1280` (= 40 ms @ 16 kHz mono s16le = 2 khung 20 ms) để PipeWire
/// không cạn buffer mỗi lần scheduler trễ 1–2 ms gây tiếng "rẹc rẹc".
#[allow(dead_code)]
fn spawn_group_pulse_playback(output: &str) -> Option<(Child, ChildStdin)> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-thread_queue_size",
            "2048",
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-f",
            "s16le",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-i",
            "-",
            "-flush_packets",
            "1",
            "-f",
            "pulse",
            "-fragment_size",
            "1280",
            output,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdin = child.stdin.take()?;
    Some((child, stdin))
}

// ---------------------------------------------------------------------------
// Khử vọng (AEC) + khử ồn (NS) bằng `libpipewire-module-echo-cancel` trong một
// tiến trình `pipewire` riêng. Module tạo:
//   - `<tag>_source`: micro đã xử lý (AEC lấy luồng loa làm tham chiếu),
//   - `<tag>_sink`: loa nhận tiếng đối phương, đồng thời là tham chiếu echo.
// ffmpeg thu/phát qua hai node này nên không đụng default device của hệ thống.
// Nếu máy không có PipeWire/AEC plugin (thuần PulseAudio/ALSA) thì trả `None`
// và engine quay về thu/phát trực tiếp như cũ.

#[allow(dead_code)]
static EC_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[allow(dead_code)]
const EC_CONFIG: &str = r#"context.properties = {
    log.level = 0
    default.clock.rate = 48000
    default.clock.quantum = 256
    default.clock.min-quantum = 256
    default.clock.max-quantum = 256
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-rt flags = [ ifexists nofail ] }
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-echo-cancel
      args = {
        library.name = aec/libspa-aec-webrtc
        aec.args = {
            webrtc.gain_control = false
            webrtc.noise_suppression = @NS@
            webrtc.high_pass_filter = true
            webrtc.voice_detection = false
            webrtc.transient_suppression = false
            webrtc.delay_agnostic = false
            webrtc.extended_filter = true
        }
        audio.rate = 16000
        audio.channels = 1
        audio.position = [ MONO ]
        capture.props  = { node.name = "@TAG@.capture" node.passive = true node.force-quantum = 256 @MIC@ }
        source.props   = { node.name = "@TAG@_source" node.description = "Zalux call microphone (AEC)" node.force-quantum = 256 priority.session = 0 priority.driver = 0 }
        sink.props     = { node.name = "@TAG@_sink" node.description = "Zalux call speaker (AEC reference)" node.force-quantum = 256 priority.session = 0 priority.driver = 0 }
        playback.props = { node.name = "@TAG@.playback" node.passive = true node.force-quantum = 256 @SPEAKER@ }
      }
    }
]
"#;

#[allow(dead_code)]
fn command_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

fn env_flag(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !(v == "0" || v == "false" || v == "off" || v == "no")
        }
        Err(_) => default,
    }
}

#[allow(dead_code)]
fn pactl_device_names(kind: &str) -> Vec<String> {
    let Ok(out) = Command::new("pactl")
        .args(["list", "short", kind])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            line.split('\t')
                .nth(1)
                .or_else(|| line.split_whitespace().nth(1))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect()
}

#[allow(dead_code)]
fn ec_target(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() || name == "default" {
        return String::new();
    }
    let clean: String = name
        .chars()
        .filter(|c| *c != '"' && *c != '\\' && *c != '\n' && *c != '\r')
        .collect();
    format!("target.object = \"{clean}\" node.dont-reconnect = true")
}

/// Thư mục riêng của user cho config PipeWire tạm: ưu tiên `$XDG_RUNTIME_DIR`
/// (0700, chỉ user sở hữu), không có thì mới rơi về temp dir.
#[cfg(target_os = "linux")]
fn private_runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

/// Tạo `path` độc quyền (`O_CREAT|O_EXCL`: không dùng lại / không đi theo file
/// hay symlink có sẵn) với quyền 0600 rồi ghi `data`. Chặn user khác trên cùng
/// máy tạo trước hoặc tráo file config mà `pipewire -c` sẽ nạp.
#[cfg(target_os = "linux")]
fn write_private_new_file(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)
}

struct EchoCancel {
    source: String,
    sink: String,
    conf: PathBuf,
    child: Child,
}

impl EchoCancel {
    fn start(mic: &str, speaker: &str, noise_suppression: bool) -> Option<Self> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (mic, speaker, noise_suppression);
            return None;
        }
        #[cfg(target_os = "linux")]
        {
            if !command_exists("pipewire") || !command_exists("pactl") {
                return None;
            }
            let tag = format!(
                "zalux_ec_{}_{}",
                std::process::id(),
                EC_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            );
            let source = format!("{tag}_source");
            let sink = format!("{tag}_sink");
            let conf = private_runtime_dir().join(format!("{tag}.conf"));
            let text = EC_CONFIG
                .replace("@TAG@", &tag)
                .replace("@MIC@", &ec_target(mic))
                .replace("@SPEAKER@", &ec_target(speaker))
                .replace("@NS@", if noise_suppression { "true" } else { "false" });
            write_private_new_file(&conf, text.as_bytes()).ok()?;

            let mut cmd = Command::new("pipewire");
            cmd.arg("-c")
                .arg(&conf)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            {
                use std::os::unix::process::CommandExt;
                unsafe {
                    cmd.pre_exec(|| {
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                        Ok(())
                    });
                }
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(_) => {
                    let _ = std::fs::remove_file(&conf);
                    return None;
                }
            };

            let deadline = Instant::now() + Duration::from_secs(3);
            let mut ready = false;
            while Instant::now() < deadline {
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                if pactl_device_names("sources").iter().any(|n| n == &source)
                    && pactl_device_names("sinks").iter().any(|n| n == &sink)
                {
                    ready = true;
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            if !ready {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&conf);
                return None;
            }
            Some(Self {
                source,
                sink,
                conf,
                child,
            })
        }
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.conf);
    }
}

impl Drop for EchoCancel {
    fn drop(&mut self) {
        self.stop();
    }
}

fn effective_devices(
    ec: &Option<EchoCancel>,
    mic: &str,
    speaker: &str,
) -> (String, String) {
    match ec {
        Some(ec) => (ec.source.clone(), ec.sink.clone()),
        None => (mic.to_string(), speaker.to_string()),
    }
}

fn kill_and_reap(slot: &Mutex<Option<Child>>) {
    if let Some(mut c) = slot.lock().unwrap().take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

// ---------------------------------------------------------------------------
// Backend âm thanh native đa nền tảng (`cpal`: Windows WASAPI / macOS CoreAudio)
// Biên dịch & kiểm kiểu trên mọi OS; kích hoạt tại runtime trên non-Linux.
// ---------------------------------------------------------------------------

#[allow(dead_code)]
struct StreamingDownsampler {
    src_rate: f64,
    dst_rate: f64,
    phase: f64,
    prev_sample: f32,
    has_prev: bool,
    pending: Vec<i16>,
}

#[allow(dead_code)]
impl StreamingDownsampler {
    fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            src_rate: src_rate.max(8_000) as f64,
            dst_rate: dst_rate.max(8_000) as f64,
            phase: 0.0,
            prev_sample: 0.0,
            has_prev: false,
            pending: Vec::with_capacity(FRAME_SAMPLES * 2),
        }
    }

    fn push_mono_f32(&mut self, samples: &[f32], mut on_frame: impl FnMut(Vec<i16>)) {
        if samples.is_empty() {
            return;
        }
        let step = self.src_rate / self.dst_rate;
        let len = samples.len();
        let mut pos = self.phase;
        while pos < len as f64 {
            let idx_f = pos.floor();
            let frac = (pos - idx_f) as f32;
            let s0 = if idx_f < 0.0 {
                if self.has_prev {
                    self.prev_sample
                } else {
                    samples[0]
                }
            } else {
                samples[idx_f as usize]
            };
            let next_i = (idx_f as isize + 1).clamp(0, (len - 1) as isize) as usize;
            let s1 = samples[next_i];
            let val = (s0 + (s1 - s0) * frac).clamp(-1.0, 1.0);
            self.pending.push((val * 32767.0).round() as i16);
            if self.pending.len() >= FRAME_SAMPLES {
                let frame: Vec<i16> = self.pending.drain(..FRAME_SAMPLES).collect();
                on_frame(frame);
            }
            pos += step;
        }
        self.phase = pos - len as f64;
        self.prev_sample = *samples.last().unwrap_or(&0.0);
        self.has_prev = true;
    }
}

#[allow(dead_code)]
fn find_cpal_input_device(name: &str) -> Option<cpal::Device> {
    let host = cpal::default_host();
    let trimmed = name.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("default") {
        let low = trimmed.to_ascii_lowercase();
        if let Ok(devs) = host.input_devices() {
            let mut sub_match: Option<cpal::Device> = None;
            for d in devs {
                let dn = dev_name(&d, "");
                if dn.eq_ignore_ascii_case(trimmed) {
                    return Some(d);
                }
                if sub_match.is_none() && dn.to_ascii_lowercase().contains(&low) {
                    sub_match = Some(d);
                }
            }
            if sub_match.is_some() {
                return sub_match;
            }
        }
    }
    host.default_input_device()
}

#[allow(dead_code)]
fn find_cpal_output_device(name: &str) -> Option<cpal::Device> {
    let host = cpal::default_host();
    let trimmed = name.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("default") {
        let low = trimmed.to_ascii_lowercase();
        if let Ok(devs) = host.output_devices() {
            let mut sub_match: Option<cpal::Device> = None;
            for d in devs {
                let dn = dev_name(&d, "");
                if dn.eq_ignore_ascii_case(trimmed) {
                    return Some(d);
                }
                if sub_match.is_none() && dn.to_ascii_lowercase().contains(&low) {
                    sub_match = Some(d);
                }
            }
            if sub_match.is_some() {
                return sub_match;
            }
        }
    }
    host.default_output_device()
}

#[allow(dead_code)]
fn build_input_for_sample<T>(
    device: &cpal::Device,
    stream_cfg: cpal::StreamConfig,
    src_rate: u32,
    channels: usize,
    tx: SyncSender<Vec<i16>>,
    alive_err: Arc<AtomicBool>,
) -> Result<cpal::Stream, cpal::Error>
where
    T: cpal::SizedSample + cpal::Sample,
    f32: cpal::FromSample<T>,
{
    let mut ds = StreamingDownsampler::new(src_rate, SAMPLE_RATE);
    device.build_input_stream(
        stream_cfg,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            let mut mono = Vec::with_capacity(data.len() / channels + 1);
            for frame in data.chunks(channels) {
                let sum: f32 = frame.iter().map(|&s| <f32 as cpal::FromSample<T>>::from_sample_(s)).sum();
                mono.push(sum / frame.len().max(1) as f32);
            }
            ds.push_mono_f32(&mono, |f| {
                let _ = tx.try_send(f);
            });
        },
        move |err: cpal::Error| {
            eprintln!("[audio] cpal input stream error: {err}");
            alive_err.store(false, Ordering::Relaxed);
        },
        None,
    )
}

#[allow(dead_code)]
fn build_output_for_sample<T>(
    device: &cpal::Device,
    stream_cfg: cpal::StreamConfig,
    channels: usize,
    ring_cb: Arc<Mutex<VecDeque<f32>>>,
    alive_err: Arc<AtomicBool>,
) -> Result<cpal::Stream, cpal::Error>
where
    T: cpal::SizedSample + cpal::FromSample<f32> + Send + 'static,
{
    let zero = <T as cpal::FromSample<f32>>::from_sample_(0.0);
    device.build_output_stream(
        stream_cfg,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            if let Ok(mut q) = ring_cb.lock() {
                for frame in data.chunks_mut(channels) {
                    let s = q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
                    frame.fill(<T as cpal::FromSample<f32>>::from_sample_(s));
                }
            } else {
                data.fill(zero);
            }
        },
        move |err: cpal::Error| {
            eprintln!("[audio] cpal output stream error: {err}");
            alive_err.store(false, Ordering::Relaxed);
        },
        None,
    )
}

#[allow(dead_code)]
struct CpalCapture {
    _stream: cpal::Stream,
    rx: Receiver<Vec<i16>>,
    alive: Arc<AtomicBool>,
}

#[allow(dead_code)]
impl CpalCapture {
    fn open_with_config(device: &cpal::Device, cfg: cpal::SupportedStreamConfig) -> Option<Self> {
        let src_rate = cfg.sample_rate().max(8_000);
        let channels = (cfg.channels() as usize).max(1);
        let fmt = cfg.sample_format();
        let stream_cfg: cpal::StreamConfig = cfg.into();

        let (tx, rx) = sync_channel::<Vec<i16>>(16);
        let alive = Arc::new(AtomicBool::new(true));
        let alive_err = alive.clone();

        let stream_res = match fmt {
            cpal::SampleFormat::F32 => {
                build_input_for_sample::<f32>(device, stream_cfg, src_rate, channels, tx, alive_err)
            }
            cpal::SampleFormat::F64 => {
                build_input_for_sample::<f64>(device, stream_cfg, src_rate, channels, tx, alive_err)
            }
            cpal::SampleFormat::I16 => {
                build_input_for_sample::<i16>(device, stream_cfg, src_rate, channels, tx, alive_err)
            }
            cpal::SampleFormat::I24 => build_input_for_sample::<cpal::I24>(
                device, stream_cfg, src_rate, channels, tx, alive_err,
            ),
            cpal::SampleFormat::I32 => {
                build_input_for_sample::<i32>(device, stream_cfg, src_rate, channels, tx, alive_err)
            }
            cpal::SampleFormat::I8 => {
                build_input_for_sample::<i8>(device, stream_cfg, src_rate, channels, tx, alive_err)
            }
            cpal::SampleFormat::U16 => {
                build_input_for_sample::<u16>(device, stream_cfg, src_rate, channels, tx, alive_err)
            }
            cpal::SampleFormat::U32 => {
                build_input_for_sample::<u32>(device, stream_cfg, src_rate, channels, tx, alive_err)
            }
            cpal::SampleFormat::U8 => {
                build_input_for_sample::<u8>(device, stream_cfg, src_rate, channels, tx, alive_err)
            }
            other => {
                eprintln!("[audio] cpal input unsupported sample format: {other:?}");
                return None;
            }
        };
        let stream = match stream_res {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[audio] cpal build_input_stream failed (fmt={fmt:?}, rate={src_rate}, ch={channels}): {e}");
                return None;
            }
        };
        if let Err(e) = stream.play() {
            eprintln!("[audio] cpal input stream.play() failed: {e}");
            return None;
        }
        eprintln!(
            "[audio] cpal input opened (fmt={fmt:?}, rate={src_rate}, ch={channels})"
        );
        Some(Self {
            _stream: stream,
            rx,
            alive,
        })
    }

    fn open_device(device: &cpal::Device) -> Option<Self> {
        if let Ok(def_cfg) = device.default_input_config() {
            if let Some(cap) = Self::open_with_config(device, def_cfg) {
                return Some(cap);
            }
        }
        // Fallback: thử cấu hình được thiết bị hỗ trợ (ưu tiên 48k/44.1k/16k) nếu default_input_config lỗi.
        if let Ok(ranges) = device.supported_input_configs() {
            for r in ranges {
                let target_rate = if r.min_sample_rate() <= 48_000 && r.max_sample_rate() >= 48_000 {
                    48_000
                } else if r.min_sample_rate() <= 44_100 && r.max_sample_rate() >= 44_100 {
                    44_100
                } else if r.min_sample_rate() <= 16_000 && r.max_sample_rate() >= 16_000 {
                    16_000
                } else {
                    r.max_sample_rate()
                };
                if let Some(cap) = Self::open_with_config(device, r.with_sample_rate(target_rate)) {
                    return Some(cap);
                }
            }
        }
        None
    }

    fn open(dev_name_hint: &str) -> Option<Self> {
        if let Some(device) = find_cpal_input_device(dev_name_hint) {
            if let Some(cap) = Self::open_device(&device) {
                return Some(cap);
            }
        }
        // Nếu thiết bị theo tên lưu cũ bị rút/lỗi, thử lại thiết bị micro mặc định của hệ thống.
        let trimmed = dev_name_hint.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("default") {
            if let Some(def_dev) = cpal::default_host().default_input_device() {
                if let Some(cap) = Self::open_device(&def_dev) {
                    return Some(cap);
                }
            }
        }
        eprintln!("[audio] CpalCapture::open failed for hint={dev_name_hint:?}");
        None
    }

    fn recv_frame(&self, stop: &AtomicBool, reload: &AtomicBool) -> Option<Vec<i16>> {
        while !stop.load(Ordering::Relaxed)
            && !reload.load(Ordering::Relaxed)
            && self.alive.load(Ordering::Relaxed)
        {
            match self.rx.recv_timeout(Duration::from_millis(40)) {
                Ok(frame) => return Some(frame),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
            }
        }
        None
    }
}

#[allow(dead_code)]
struct CpalPlayback {
    _stream: cpal::Stream,
    ring: Arc<Mutex<VecDeque<f32>>>,
    dst_rate: u32,
    max_ring_samples: usize,
    alive: Arc<AtomicBool>,
}

#[allow(dead_code)]
impl CpalPlayback {
    fn open_with_config(device: &cpal::Device, cfg: cpal::SupportedStreamConfig) -> Option<Self> {
        let dst_rate = cfg.sample_rate().max(8_000);
        let channels = (cfg.channels() as usize).max(1);
        let fmt = cfg.sample_format();
        let stream_cfg: cpal::StreamConfig = cfg.into();

        // Giữ bộ đệm tối đa ~240 ms mono ở tốc độ mẫu thiết bị để giữ độ trễ thấp.
        let max_ring_samples = ((dst_rate as usize) * 240 / 1000).max(2048);
        let ring: Arc<Mutex<VecDeque<f32>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(max_ring_samples)));
        let alive = Arc::new(AtomicBool::new(true));
        let alive_err = alive.clone();

        let ring_cb = ring.clone();
        let stream_res = match fmt {
            cpal::SampleFormat::F32 => {
                build_output_for_sample::<f32>(device, stream_cfg, channels, ring_cb, alive_err)
            }
            cpal::SampleFormat::F64 => {
                build_output_for_sample::<f64>(device, stream_cfg, channels, ring_cb, alive_err)
            }
            cpal::SampleFormat::I16 => {
                build_output_for_sample::<i16>(device, stream_cfg, channels, ring_cb, alive_err)
            }
            cpal::SampleFormat::I24 => build_output_for_sample::<cpal::I24>(
                device, stream_cfg, channels, ring_cb, alive_err,
            ),
            cpal::SampleFormat::I32 => {
                build_output_for_sample::<i32>(device, stream_cfg, channels, ring_cb, alive_err)
            }
            cpal::SampleFormat::I8 => {
                build_output_for_sample::<i8>(device, stream_cfg, channels, ring_cb, alive_err)
            }
            cpal::SampleFormat::U16 => {
                build_output_for_sample::<u16>(device, stream_cfg, channels, ring_cb, alive_err)
            }
            cpal::SampleFormat::U32 => {
                build_output_for_sample::<u32>(device, stream_cfg, channels, ring_cb, alive_err)
            }
            cpal::SampleFormat::U8 => {
                build_output_for_sample::<u8>(device, stream_cfg, channels, ring_cb, alive_err)
            }
            other => {
                eprintln!("[audio] cpal output unsupported sample format: {other:?}");
                return None;
            }
        };
        let stream = stream_res.ok()?;
        stream.play().ok()?;
        Some(Self {
            _stream: stream,
            ring,
            dst_rate,
            max_ring_samples,
            alive,
        })
    }

    fn open_device(device: &cpal::Device) -> Option<Self> {
        if let Ok(def_cfg) = device.default_output_config() {
            if let Some(pb) = Self::open_with_config(device, def_cfg) {
                return Some(pb);
            }
        }
        if let Ok(ranges) = device.supported_output_configs() {
            for r in ranges {
                let target_rate = if r.min_sample_rate() <= 48_000 && r.max_sample_rate() >= 48_000 {
                    48_000
                } else if r.min_sample_rate() <= 44_100 && r.max_sample_rate() >= 44_100 {
                    44_100
                } else {
                    r.max_sample_rate()
                };
                if let Some(pb) = Self::open_with_config(device, r.with_sample_rate(target_rate)) {
                    return Some(pb);
                }
            }
        }
        None
    }

    fn open(dev_name_hint: &str) -> Option<Self> {
        if let Some(device) = find_cpal_output_device(dev_name_hint) {
            if let Some(pb) = Self::open_device(&device) {
                return Some(pb);
            }
        }
        let trimmed = dev_name_hint.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("default") {
            if let Some(def_dev) = cpal::default_host().default_output_device() {
                if let Some(pb) = Self::open_device(&def_dev) {
                    return Some(pb);
                }
            }
        }
        None
    }

    fn write_pcm_16k(&self, pcm: &[i16]) -> bool {
        if !self.alive.load(Ordering::Relaxed) {
            return false;
        }
        if pcm.is_empty() {
            return true;
        }
        let mono_f32: Vec<f32> = pcm.iter().map(|&s| s as f32 / 32768.0).collect();
        let out = resample_linear(&mono_f32, SAMPLE_RATE, self.dst_rate);
        if let Ok(mut q) = self.ring.lock() {
            while q.len().saturating_add(out.len()) > self.max_ring_samples {
                if q.pop_front().is_none() {
                    break;
                }
            }
            q.extend(out);
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("opus: {0}")]
    Opus(#[from] opus::Error),
    #[error("cpal: {0}")]
    Cpal(#[from] cpal::Error),
    #[error("không có thiết bị audio")]
    NoDevice,
    #[error("{0}")]
    Msg(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Mic + loa qua ffmpeg (Pulse/ALSA), Opus 16k mono 20 ms, hỗ trợ đổi nóng thiết bị thu/phát.
pub struct AudioEngine {
    /// Opus packet thu từ mic (20 ms); lấy bằng `take_captured()`.
    captured: Option<Receiver<Vec<u8>>>,
    /// Gửi `(seq mở rộng, Opus packet)` nhận được để phát ra loa.
    pub incoming: SyncSender<(u64, Vec<u8>)>,
    muted: Arc<AtomicBool>,
    speaker_off: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    input_dev: Arc<Mutex<String>>,
    output_dev: Arc<Mutex<String>>,
    pref_input: Arc<Mutex<String>>,
    pref_output: Arc<Mutex<String>>,
    ec: Arc<Mutex<Option<EchoCancel>>>,
    noise_suppression: bool,
    cap_reload: Arc<AtomicBool>,
    play_reload: Arc<AtomicBool>,
    capture: Arc<Mutex<Option<Child>>>,
    playback: Arc<Mutex<Option<Child>>>,
}

impl AudioEngine {
    pub fn start(input: &str, output: &str) -> Result<Self, AudioError> {
        let stop = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(false));
        let speaker_off = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Vec<u8>>(2);
        let (ptx, prx) = sync_channel::<(u64, Vec<u8>)>(64);

        let pref_input = normalize_pulse_device(input);
        let pref_output = normalize_pulse_device(output);
        let noise_suppression = env_flag("ZALUX_CALL_NOISE_SUPPRESSION", false);
        let ec = Arc::new(Mutex::new(EchoCancel::start(
            &pref_input,
            &pref_output,
            noise_suppression,
        )));
        let (eff_input, eff_output) = effective_devices(&ec.lock().unwrap(), &pref_input, &pref_output);
        let input_dev = Arc::new(Mutex::new(eff_input));
        let output_dev = Arc::new(Mutex::new(eff_output));
        let pref_input = Arc::new(Mutex::new(pref_input));
        let pref_output = Arc::new(Mutex::new(pref_output));
        let cap_reload = Arc::new(AtomicBool::new(false));
        let play_reload = Arc::new(AtomicBool::new(false));
        let cap_child = Arc::new(Mutex::new(None));
        let play_child = Arc::new(Mutex::new(None));

        // Capture: ffmpeg PCM 16k mono -> Opus (khi muted = true: mã hoá PCM im lặng `[0i16; 320]`
        // đúng chuẩn `autoSendMuteAudio` của ZaloCall để duy trì 50 pkt/s, tránh báo "Kết nối chập chờn").
        // Hỗ trợ hot-swap sang nguồn micro mới ngay trong cuộc gọi khi `cap_reload` bật.
        {
            let stop = stop.clone();
            let muted_cap = muted.clone();
            let store = cap_child.clone();
            let input_dev = input_dev.clone();
            let cap_reload = cap_reload.clone();
            let tx = tx.clone();
            thread::spawn(move || {
                let mut enc = match OpusEncoder::new() {
                    Ok(e) => e,
                    Err(_) => return,
                };
                let silence = [0i16; FRAME_SAMPLES];
                #[cfg(target_os = "linux")]
                let mut raw = [0u8; FRAME_SAMPLES * 2];

                while !stop.load(Ordering::Relaxed) {
                    cap_reload.store(false, Ordering::Relaxed);
                    let dev = input_dev.lock().unwrap().clone();
                    #[cfg(target_os = "linux")]
                    {
                        let child = spawn_pulse_capture(&dev).or_else(|| {
                            if dev != "default" {
                                spawn_pulse_capture("default")
                            } else {
                                None
                            }
                        });
                        let Some(mut child) = child else {
                            // Fallback Linux khi thiếu `ffmpeg` hoặc bản `ffmpeg` không biên dịch libpulse:
                            // dùng trực tiếp `CpalCapture` native (ALSA/PipeWire).
                            if let Some(cap) = CpalCapture::open(&dev) {
                                let mut closed = false;
                                while let Some(pcm) = cap.recv_frame(&stop, &cap_reload) {
                                    let pkt_res = if muted_cap.load(Ordering::Relaxed) {
                                        enc.encode(&silence)
                                    } else {
                                        enc.encode(&pcm)
                                    };
                                    if let Ok(pkt) = pkt_res {
                                        if tx.send(pkt).is_err() {
                                            closed = true;
                                            break;
                                        }
                                    }
                                }
                                drop(cap);
                                if closed || stop.load(Ordering::Relaxed) {
                                    break;
                                }
                                continue;
                            }
                            thread::sleep(Duration::from_millis(200));
                            continue;
                        };
                        let Some(mut stdout) = child.stdout.take() else {
                            let _ = child.kill();
                            let _ = child.wait();
                            thread::sleep(Duration::from_millis(200));
                            continue;
                        };
                        kill_and_reap(&store);
                        *store.lock().unwrap() = Some(child);

                        let mut closed = false;
                        while !stop.load(Ordering::Relaxed) && !cap_reload.load(Ordering::Relaxed) {
                            if stdout.read_exact(&mut raw).is_err() {
                                break;
                            }
                            let pkt_res = if muted_cap.load(Ordering::Relaxed) {
                                enc.encode(&silence)
                            } else {
                                let pcm: Vec<i16> = raw
                                    .chunks_exact(2)
                                    .map(|c| i16::from_le_bytes([c[0], c[1]]))
                                    .collect();
                                enc.encode(&pcm)
                            };
                            if let Ok(pkt) = pkt_res {
                                if tx.send(pkt).is_err() {
                                    closed = true;
                                    break;
                                }
                            }
                        }
                        kill_and_reap(&store);
                        if closed || stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if !cap_reload.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(120));
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = &store;
                        let Some(cap) = CpalCapture::open(&dev) else {
                            thread::sleep(Duration::from_millis(250));
                            continue;
                        };
                        let mut closed = false;
                        while let Some(pcm) = cap.recv_frame(&stop, &cap_reload) {
                            let pkt_res = if muted_cap.load(Ordering::Relaxed) {
                                enc.encode(&silence)
                            } else {
                                enc.encode(&pcm)
                            };
                            if let Ok(pkt) = pkt_res {
                                if tx.send(pkt).is_err() {
                                    closed = true;
                                    break;
                                }
                            }
                        }
                        drop(cap);
                        if closed || stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if !cap_reload.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(120));
                        }
                    }
                }
            });
        }

        // Playback: Opus -> jitter buffer 20 ms (FEC/PLC) -> PCM 16k -> ffmpeg pulse.
        // Hỗ trợ hot-swap sang thiết bị loa mới (`output_dev` + `play_reload`) ngay giữa cuộc gọi.
        {
            let stop = stop.clone();
            let speaker_off = speaker_off.clone();
            let store = play_child.clone();
            let output_dev = output_dev.clone();
            let play_reload = play_reload.clone();
            thread::spawn(move || {
                let mut dec = match OpusDecoder::new() {
                    Ok(d) => d,
                    Err(_) => return,
                };
                #[cfg(target_os = "linux")]
                let open_sink = |store: &Mutex<Option<Child>>, dev: &str| -> Option<ChildStdin> {
                    kill_and_reap(store);
                    let spawned = spawn_pulse_playback(dev).or_else(|| {
                        if dev != "default" {
                            spawn_pulse_playback("default")
                        } else {
                            None
                        }
                    });
                    let (child, stdin) = spawned?;
                    *store.lock().unwrap() = Some(child);
                    Some(stdin)
                };

                #[cfg(target_os = "linux")]
                let mut stdin_opt: Option<ChildStdin> = {
                    let initial = output_dev.lock().unwrap().clone();
                    open_sink(&store, &initial)
                };
                #[cfg(not(target_os = "linux"))]
                let mut cpal_sink: Option<CpalPlayback> = {
                    let initial = output_dev.lock().unwrap().clone();
                    CpalPlayback::open(&initial)
                };

                // seq mở rộng = (ROC << 16) | seq. Đệm 2 gói (~40 ms) trước khi phát;
                // thiếu gói thì FEC (gói kế) hoặc PLC, tránh khoảng lặng/nhấp nháy.
                let mut buf: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
                let mut next_seq: Option<u64> = None;
                let mut first_at: Option<Instant> = None;
                let mut underruns: u8 = 0;
                let mut pcm = [0i16; FRAME_SAMPLES];
                let tick = Duration::from_millis(20);
                let mut next_tick = Instant::now() + tick;

                while !stop.load(Ordering::Relaxed) {
                    #[cfg(target_os = "linux")]
                    if play_reload.swap(false, Ordering::Relaxed) || stdin_opt.is_none() {
                        drop(stdin_opt.take());
                        let dev = output_dev.lock().unwrap().clone();
                        stdin_opt = open_sink(&store, &dev);
                    }
                    #[cfg(not(target_os = "linux"))]
                    if play_reload.swap(false, Ordering::Relaxed) || cpal_sink.is_none() {
                        drop(cpal_sink.take());
                        let dev = output_dev.lock().unwrap().clone();
                        cpal_sink = CpalPlayback::open(&dev);
                    }

                    while let Ok((seq, pkt)) = prx.try_recv() {
                        if next_seq.is_some_and(|n| seq < n) {
                            continue; // gói đến muộn sau khi đã PLC
                        }
                        if buf.len() > 100 {
                            if let Some(k) = buf.keys().next().copied() {
                                buf.remove(&k);
                            }
                        }
                        buf.insert(seq, pkt);
                        if first_at.is_none() {
                            first_at = Some(Instant::now());
                        }
                    }

                    if next_seq.is_none() && !buf.is_empty() {
                        let ready = buf.len() >= 2
                            || first_at
                                .map(|t| t.elapsed() >= Duration::from_millis(80))
                                .unwrap_or(false);
                        if ready {
                            next_seq = buf.keys().next().copied();
                            underruns = 0;
                        }
                    }

                    let mut frame: Option<Vec<i16>> = None;
                    if let Some(seq) = next_seq {
                        if let Some(pkt) = buf.remove(&seq) {
                            underruns = 0;
                            if let Ok(n) = dec.decode(&pkt, &mut pcm, false) {
                                if n > 0 {
                                    frame = Some(pcm[..n].to_vec());
                                }
                            }
                            next_seq = Some(seq + 1);
                        } else {
                            let next_key = buf.range((seq + 1)..).next().map(|(k, _)| *k);
                            match next_key {
                                Some(k) if k.saturating_sub(seq) <= 5 => {
                                    let mut decoded = false;
                                    if k == seq + 1 {
                                        if let Some(pkt) = buf.get(&k) {
                                            if let Ok(n) = dec.decode(pkt, &mut pcm, true) {
                                                if n > 0 {
                                                    frame = Some(pcm[..n].to_vec());
                                                    decoded = true;
                                                }
                                            }
                                        }
                                    }
                                    if !decoded {
                                        if let Ok(n) = dec.decode(&[], &mut pcm, false) {
                                            if n > 0 {
                                                frame = Some(pcm[..n].to_vec());
                                            }
                                        }
                                    }
                                    underruns = underruns.saturating_add(1);
                                    next_seq = Some(seq + 1);
                                }
                                Some(k) => {
                                    // Mất một cụm dài: nhảy tới gói kế để resync.
                                    next_seq = Some(k);
                                }
                                None => {
                                    if underruns < 5 {
                                        if let Ok(n) = dec.decode(&[], &mut pcm, false) {
                                            if n > 0 {
                                                frame = Some(pcm[..n].to_vec());
                                            }
                                        }
                                        underruns = underruns.saturating_add(1);
                                        next_seq = Some(seq + 1);
                                    } else {
                                        // Im lặng >100 ms: chờ cụm gói kế tiếp.
                                        next_seq = None;
                                        first_at = None;
                                        underruns = 0;
                                    }
                                }
                            }
                        }
                    }

                    if let Some(frame) = frame {
                        if speaker_off.load(Ordering::Relaxed) {
                            // Loa đang tắt: vẫn tiến jitter buffer nhưng không ghi ra thiết bị.
                        } else {
                            #[cfg(target_os = "linux")]
                            if let Some(stdin) = stdin_opt.as_mut() {
                                let mut bytes = Vec::with_capacity(frame.len() * 2);
                                for s in frame {
                                    bytes.extend_from_slice(&s.to_le_bytes());
                                }
                                if stdin.write_all(&bytes).is_err() {
                                    drop(stdin_opt.take());
                                    kill_and_reap(&store);
                                } else {
                                    let _ = stdin.flush();
                                }
                            }
                            #[cfg(not(target_os = "linux"))]
                            if let Some(sink) = cpal_sink.as_ref() {
                                if !sink.write_pcm_16k(&frame) {
                                    drop(cpal_sink.take());
                                }
                            }
                        }
                    }

                    let now = Instant::now();
                    if next_tick > now {
                        thread::sleep(next_tick - now);
                        next_tick += tick;
                    } else {
                        next_tick = now + tick;
                    }
                }
                #[cfg(target_os = "linux")]
                drop(stdin_opt.take());
                #[cfg(not(target_os = "linux"))]
                drop(cpal_sink.take());
                kill_and_reap(&store);
            });
        }

        Ok(Self {
            captured: Some(rx),
            incoming: ptx,
            muted,
            speaker_off,
            stop,
            input_dev,
            output_dev,
            pref_input,
            pref_output,
            ec,
            noise_suppression,
            cap_reload,
            play_reload,
            capture: cap_child,
            playback: play_child,
        })
    }

    /// Khởi động lại graph AEC theo thiết bị người dùng đã chọn. Nếu không có
    /// PipeWire/AEC plugin thì rơi về thu/phát trực tiếp.
    fn reconfigure_echo_cancel(&self) {
        let mic = self.pref_input.lock().unwrap().clone();
        let speaker = self.pref_output.lock().unwrap().clone();
        let new_ec = EchoCancel::start(&mic, &speaker, self.noise_suppression);
        let (eff_in, eff_out) = effective_devices(&new_ec, &mic, &speaker);
        *self.ec.lock().unwrap() = new_ec;
        *self.input_dev.lock().unwrap() = eff_in;
        *self.output_dev.lock().unwrap() = eff_out;
        self.cap_reload.store(true, Ordering::Relaxed);
        self.play_reload.store(true, Ordering::Relaxed);
        kill_and_reap(&self.capture);
    }

    pub fn set_muted(&self, on: bool) {
        self.muted.store(on, Ordering::Relaxed);
    }

    pub fn set_speaker_off(&self, on: bool) {
        self.speaker_off.store(on, Ordering::Relaxed);
    }

    pub fn set_input_device(&self, input: &str) {
        let next = normalize_pulse_device(input);
        {
            let mut guard = self.pref_input.lock().unwrap();
            if *guard == next {
                return;
            }
            *guard = next;
        }
        self.reconfigure_echo_cancel();
    }

    pub fn set_output_device(&self, output: &str) {
        let next = normalize_pulse_device(output);
        {
            let mut guard = self.pref_output.lock().unwrap();
            if *guard == next {
                return;
            }
            *guard = next;
        }
        self.reconfigure_echo_cancel();
    }

    pub fn muted_flag(&self) -> Arc<AtomicBool> {
        self.muted.clone()
    }

    pub fn take_captured(&mut self) -> Option<Receiver<Vec<u8>>> {
        self.captured.take()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        kill_and_reap(&self.capture);
        kill_and_reap(&self.playback);
        *self.ec.lock().unwrap() = None;
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Ngưỡng RMS PCM 16-bit để bật trạng thái đang nói (`.speaking` trên lưới thành viên).
/// ~700 (≈ -33 dBFS) để tiếng ồn phòng không chớp viền xanh liên tục.
pub const SPEAKING_RMS_THRESHOLD: u16 = 700;
/// Số khung 20 ms giữ trạng thái đang nói sau âm tiết cuối (~300 ms chống nhấp nháy viền xanh).
pub const SPEAKING_HOLD_TICKS: u8 = 15;
const PEER_IDLE_EVICT_TICKS: u16 = 1_500; // ~30s @ 20ms
const MAX_GROUP_AUDIO_PEERS: usize = 32;

/// Tính RMS (biên độ hiệu dụng) của khung PCM 16-bit mono.
pub fn frame_rms(pcm: &[i16]) -> u16 {
    if pcm.is_empty() {
        return 0;
    }
    let sum_sq: u64 = pcm
        .iter()
        .map(|&s| {
            let v = s as i64;
            (v * v) as u64
        })
        .sum();
    ((sum_sq as f64 / pcm.len() as f64).sqrt().round() as u32).min(u16::MAX as u32) as u16
}

struct PeerDecodeStream {
    dec: OpusDecoder,
    /// Gói Opus chờ phát, khoá = seq mở rộng `(ROC << 16) | seq`.
    packets: BTreeMap<u64, Vec<u8>>,
    /// Hàng đợi PCM sau giải mã (hỗ trợ cả khung Opus 20 / 40 / 60 ms không rớt BufferTooSmall).
    pcm_queue: VecDeque<i16>,
    next: Option<u64>,
    first_at: Option<Instant>,
    underruns: u8,
    speaking_hold: u8,
    was_speaking: bool,
    idle_ticks: u16,
}

/// Bộ giải mã Opus đa-SSRC + trộn PCM 20 ms (`i32` soft-clamp) + phát hiện người đang nói theo RMS.
pub struct MultiStreamOpusMixer {
    peers: HashMap<u32, PeerDecodeStream>,
}

impl Default for MultiStreamOpusMixer {
    fn default() -> Self {
        Self::new()
    }
}

impl MultiStreamOpusMixer {
    pub fn new() -> Self {
        Self {
            peers: HashMap::new(),
        }
    }

    pub fn active_peer_count(&self) -> usize {
        self.peers.len()
    }

    /// Nhận 1 gói Opus của `ssrc` vào jitter buffer của thành viên đó.
    pub fn push_opus(&mut self, ssrc: u32, seq: u64, packet: &[u8]) {
        if ssrc == 0 || packet.is_empty() {
            return;
        }
        if !self.peers.contains_key(&ssrc) && self.peers.len() >= MAX_GROUP_AUDIO_PEERS {
            return;
        }
        let stream = match self.peers.entry(ssrc) {
            std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                let Ok(dec) = OpusDecoder::new() else {
                    return;
                };
                v.insert(PeerDecodeStream {
                    dec,
                    packets: BTreeMap::new(),
                    pcm_queue: VecDeque::with_capacity(FRAME_SAMPLES * 4),
                    next: None,
                    first_at: None,
                    underruns: 0,
                    speaking_hold: 0,
                    was_speaking: false,
                    idle_ticks: 0,
                })
            }
        };
        stream.idle_ticks = 0;
        if let Some(n) = stream.next {
            if seq < n {
                // Nếu đối phương phát chậm hơn nhẹ (vd. ~46 pkt/s so với 50 tick/s) khiến gói thật
                // đến trễ 1–3 nhịp ngay sau PLC, không vứt gói mà lùi `next` để phát tiếng mượt
                // thay vì rơi vào vòng lặp underrun/reset liên tục gây "rẹc rẹc".
                if stream.packets.is_empty()
                    && stream.underruns > 0
                    && n.saturating_sub(seq) <= 3
                {
                    stream.next = Some(seq);
                    stream.underruns = 0;
                } else {
                    return; // gói đến quá muộn sau khi đã phát gói mới hơn
                }
            }
        }
        // Giới hạn jitter buffer tối đa 10 gói (~200 ms) để giữ độ trễ thấp.
        while stream.packets.len() >= 10 {
            if let Some(k) = stream.packets.keys().next().copied() {
                stream.packets.remove(&k);
                if stream.next.is_some_and(|n| n <= k) {
                    stream.next = stream.packets.keys().next().copied();
                }
            } else {
                break;
            }
        }
        stream.packets.insert(seq, packet.to_vec());
        if stream.first_at.is_none() {
            stream.first_at = Some(Instant::now());
        }
    }

    fn pop_pcm_frame(queue: &mut VecDeque<i16>) -> Option<[i16; FRAME_SAMPLES]> {
        if queue.len() < FRAME_SAMPLES {
            return None;
        }
        let mut out = [0i16; FRAME_SAMPLES];
        for dst in out.iter_mut() {
            *dst = queue.pop_front().unwrap_or(0);
        }
        Some(out)
    }

    /// Lấy 1 khung 20 ms của stream (giải mã 20/40/60 ms, FEC hoặc PLC khi thiếu gói).
    fn next_frame(peer: &mut PeerDecodeStream) -> Option<[i16; FRAME_SAMPLES]> {
        if let Some(ready_pcm) = Self::pop_pcm_frame(&mut peer.pcm_queue) {
            return Some(ready_pcm);
        }
        if peer.next.is_none() && !peer.packets.is_empty() {
            let ready = peer.packets.len() >= 2
                || peer
                    .first_at
                    .map(|t| t.elapsed() >= Duration::from_millis(80))
                    .unwrap_or(false);
            if ready {
                peer.next = peer.packets.keys().next().copied();
                peer.underruns = 0;
            }
        }
        // Nếu tích tụ > 7 gói (~140 ms) do burst mạng, cắt nhẹ 1 gói cũ nhất để giữ độ trễ thấp.
        if peer.packets.len() > 7 {
            if let Some(oldest) = peer.packets.keys().next().copied() {
                peer.packets.remove(&oldest);
                if peer.next.is_some_and(|n| n <= oldest) {
                    peer.next = peer.packets.keys().next().copied();
                }
            }
        }
        let seq = peer.next?;
        let mut decode_buf = [0i16; FRAME_SAMPLES * 6];

        if let Some(pkt) = peer.packets.remove(&seq) {
            peer.underruns = 0;
            if let Ok(n) = peer.dec.decode(&pkt, &mut decode_buf, false) {
                if n > 0 {
                    peer.pcm_queue.extend(&decode_buf[..n]);
                }
            }
            peer.next = Some(seq + 1);
            return Self::pop_pcm_frame(&mut peer.pcm_queue);
        }

        let next_key = peer
            .packets
            .range((seq + 1)..)
            .next()
            .map(|(k, _)| *k);
        match next_key {
            Some(k) if k.saturating_sub(seq) <= 5 => {
                let mut decoded = false;
                if k == seq + 1 {
                    if let Some(pkt) = peer.packets.get(&k) {
                        if let Ok(n) = peer.dec.decode(pkt, &mut decode_buf[..FRAME_SAMPLES], true) {
                            if n > 0 {
                                peer.pcm_queue.extend(&decode_buf[..n]);
                                decoded = true;
                            }
                        }
                    }
                }
                if !decoded {
                    if let Ok(n) = peer.dec.decode(&[], &mut decode_buf[..FRAME_SAMPLES], false) {
                        if n > 0 {
                            peer.pcm_queue.extend(&decode_buf[..n]);
                        }
                    }
                }
                peer.underruns = peer.underruns.saturating_add(1);
                peer.next = Some(seq + 1);
            }
            Some(k) => {
                peer.next = Some(k); // mất cụm dài: resync
            }
            None => {
                if peer.underruns < 5 {
                    if let Ok(n) = peer.dec.decode(&[], &mut decode_buf[..FRAME_SAMPLES], false) {
                        if n > 0 {
                            peer.pcm_queue.extend(&decode_buf[..n]);
                        }
                    }
                    peer.underruns = peer.underruns.saturating_add(1);
                    peer.next = Some(seq + 1);
                } else {
                    peer.next = None;
                    peer.first_at = None;
                    peer.underruns = 0;
                }
            }
        }
        Self::pop_pcm_frame(&mut peer.pcm_queue)
    }

    /// Tiến 1 nhịp 20 ms: trộn tối đa 1 khung từ mỗi thành viên và trả danh sách thay đổi `(ssrc, speaking)`.
    pub fn mix_tick(&mut self) -> (Option<[i16; FRAME_SAMPLES]>, Vec<(u32, bool)>) {
        let mut acc = [0i32; FRAME_SAMPLES];
        let mut any_audio = false;
        let mut deltas = Vec::new();
        let mut to_evict = Vec::new();

        for (&ssrc, peer) in self.peers.iter_mut() {
            if let Some(frame) = Self::next_frame(peer) {
                any_audio = true;
                peer.idle_ticks = 0;
                for (dst, &sample) in acc.iter_mut().zip(frame.iter()) {
                    *dst += sample as i32;
                }
                if frame_rms(&frame) >= SPEAKING_RMS_THRESHOLD {
                    peer.speaking_hold = SPEAKING_HOLD_TICKS;
                } else {
                    peer.speaking_hold = peer.speaking_hold.saturating_sub(1);
                }
            } else {
                peer.idle_ticks = peer.idle_ticks.saturating_add(1);
                peer.speaking_hold = peer.speaking_hold.saturating_sub(1);
                if peer.idle_ticks >= PEER_IDLE_EVICT_TICKS {
                    to_evict.push(ssrc);
                }
            }

            let now_speaking = peer.speaking_hold > 0;
            if now_speaking != peer.was_speaking {
                peer.was_speaking = now_speaking;
                deltas.push((ssrc, now_speaking));
            }
        }

        for ssrc in to_evict {
            if let Some(removed) = self.peers.remove(&ssrc) {
                if removed.was_speaking {
                    deltas.push((ssrc, false));
                }
            }
        }

        let mixed = if any_audio {
            let mut out = [0i16; FRAME_SAMPLES];
            for (dst, &sum) in out.iter_mut().zip(acc.iter()) {
                *dst = sum.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            }
            Some(out)
        } else {
            None
        };
        (mixed, deltas)
    }
}

/// Engine âm thanh cho cuộc gọi nhóm: thu mic Opus 20 ms + giải mã/trộn đa-SSRC + báo active speaker.
pub struct GroupAudioEngine {
    captured: Option<Receiver<Vec<u8>>>,
    speaking: Option<Receiver<(u32, bool)>>,
    /// Mức mic tức thời 0.0..1.0 (peak/32768, gửi ~12 Hz); lấy bằng `take_level()`.
    level: Option<Receiver<f32>>,
    pub incoming: SyncSender<(u32, u64, Vec<u8>)>,
    muted: Arc<AtomicBool>,
    speaker_off: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    input_dev: Arc<Mutex<String>>,
    output_dev: Arc<Mutex<String>>,
    pref_input: Arc<Mutex<String>>,
    pref_output: Arc<Mutex<String>>,
    ec: Arc<Mutex<Option<EchoCancel>>>,
    noise_suppression: bool,
    cap_reload: Arc<AtomicBool>,
    play_reload: Arc<AtomicBool>,
    capture: Arc<Mutex<Option<Child>>>,
    playback: Arc<Mutex<Option<Child>>>,
}

impl GroupAudioEngine {
    pub fn start(local_ssrc: u32, input: &str, output: &str) -> Result<Self, AudioError> {
        let stop = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(false));
        let speaker_off = Arc::new(AtomicBool::new(false));
        let (tx, rx) = sync_channel::<Vec<u8>>(4);
        let (ptx, prx) = sync_channel::<(u32, u64, Vec<u8>)>(64);
        let (stx, srx) = sync_channel::<(u32, bool)>(64);
        let (ltx, lrx) = sync_channel::<f32>(8);

        let pref_input = normalize_pulse_device(input);
        let pref_output = normalize_pulse_device(output);
        let noise_suppression = env_flag("ZALUX_CALL_NOISE_SUPPRESSION", false);
        let ec = Arc::new(Mutex::new(EchoCancel::start(
            &pref_input,
            &pref_output,
            noise_suppression,
        )));
        let (eff_input, eff_output) =
            effective_devices(&ec.lock().unwrap(), &pref_input, &pref_output);
        let input_dev = Arc::new(Mutex::new(eff_input));
        let output_dev = Arc::new(Mutex::new(eff_output));
        let pref_input = Arc::new(Mutex::new(pref_input));
        let pref_output = Arc::new(Mutex::new(pref_output));
        let cap_reload = Arc::new(AtomicBool::new(false));
        let play_reload = Arc::new(AtomicBool::new(false));
        let cap_child = Arc::new(Mutex::new(None));
        let play_child = Arc::new(Mutex::new(None));

        // Luồng thu mic: Opus 16k mono 20 ms + phát hiện local active speaker theo RMS.
        {
            let stop = stop.clone();
            let muted_cap = muted.clone();
            let store = cap_child.clone();
            let input_dev = input_dev.clone();
            let cap_reload = cap_reload.clone();
            let tx = tx.clone();
            let stx = stx.clone();
            let ltx = ltx.clone();
            thread::spawn(move || {
                let mut enc = match OpusEncoder::new() {
                    Ok(e) => e,
                    Err(_) => return,
                };
                let silence = [0i16; FRAME_SAMPLES];
                #[cfg(target_os = "linux")]
                let mut raw = [0u8; FRAME_SAMPLES * 2];
                let mut local_hold: u8 = 0;
                let mut local_was_speaking = false;
                let mut frames: u32 = 0;

                while !stop.load(Ordering::Relaxed) {
                    cap_reload.store(false, Ordering::Relaxed);
                    let dev = input_dev.lock().unwrap().clone();
                    #[cfg(target_os = "linux")]
                    {
                        let child = spawn_pulse_capture(&dev).or_else(|| {
                            if dev != "default" {
                                spawn_pulse_capture("default")
                            } else {
                                None
                            }
                        });
                        let Some(mut child) = child else {
                            // Fallback Linux khi thiếu `ffmpeg` hoặc bản `ffmpeg` không biên dịch libpulse:
                            // dùng trực tiếp `CpalCapture` native (ALSA/PipeWire).
                            if let Some(cap) = CpalCapture::open(&dev) {
                                let mut closed = false;
                                while let Some(pcm) = cap.recv_frame(&stop, &cap_reload) {
                                    let pkt_res = if muted_cap.load(Ordering::Relaxed) {
                                        enc.encode(&silence)
                                    } else {
                                        enc.encode(&pcm)
                                    };
                                    if let Ok(pkt) = pkt_res {
                                        if tx.send(pkt).is_err() {
                                            closed = true;
                                            break;
                                        }
                                    }
                                }
                                drop(cap);
                                if closed || stop.load(Ordering::Relaxed) {
                                    break;
                                }
                                continue;
                            }
                            thread::sleep(Duration::from_millis(200));
                            continue;
                        };
                        let Some(mut stdout) = child.stdout.take() else {
                            let _ = child.kill();
                            let _ = child.wait();
                            thread::sleep(Duration::from_millis(200));
                            continue;
                        };
                        kill_and_reap(&store);
                        *store.lock().unwrap() = Some(child);

                        let mut closed = false;
                        while !stop.load(Ordering::Relaxed) && !cap_reload.load(Ordering::Relaxed) {
                            if stdout.read_exact(&mut raw).is_err() {
                                break;
                            }
                            let is_muted = muted_cap.load(Ordering::Relaxed);
                            let pkt_res = if is_muted {
                                local_hold = 0;
                                enc.encode(&silence)
                            } else {
                                let pcm: Vec<i16> = raw
                                    .chunks_exact(2)
                                    .map(|c| i16::from_le_bytes([c[0], c[1]]))
                                    .collect();
                                if frame_rms(&pcm) >= SPEAKING_RMS_THRESHOLD {
                                    local_hold = SPEAKING_HOLD_TICKS;
                                } else {
                                    local_hold = local_hold.saturating_sub(1);
                                }
                                enc.encode(&pcm)
                            };
                            if local_ssrc != 0 {
                                let now_sp = local_hold > 0;
                                if now_sp != local_was_speaking {
                                    local_was_speaking = now_sp;
                                    let _ = stx.try_send((local_ssrc, now_sp));
                                }
                            }
                            // Báo mức mic ~12 Hz cho đồng hồ đo trên UI (peak chuẩn hoá 0..1).
                            frames = frames.wrapping_add(1);
                            if frames % 4 == 0 {
                                let peak = raw
                                    .chunks_exact(2)
                                    .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs() as u32)
                                    .max()
                                    .unwrap_or(0) as f32
                                    / 32768.0;
                                let lvl = if is_muted { 0.0 } else { peak.min(1.0) };
                                let _ = ltx.try_send(lvl);
                            }
                            if let Ok(pkt) = pkt_res {
                                if tx.send(pkt).is_err() {
                                    closed = true;
                                    break;
                                }
                            }
                        }
                        kill_and_reap(&store);
                        if closed || stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if !cap_reload.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(120));
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = &store;
                        let Some(cap) = CpalCapture::open(&dev) else {
                            thread::sleep(Duration::from_millis(250));
                            continue;
                        };
                        let mut closed = false;
                        while let Some(pcm) = cap.recv_frame(&stop, &cap_reload) {
                            let is_muted = muted_cap.load(Ordering::Relaxed);
                            let pkt_res = if is_muted {
                                local_hold = 0;
                                enc.encode(&silence)
                            } else {
                                if frame_rms(&pcm) >= SPEAKING_RMS_THRESHOLD {
                                    local_hold = SPEAKING_HOLD_TICKS;
                                } else {
                                    local_hold = local_hold.saturating_sub(1);
                                }
                                enc.encode(&pcm)
                            };
                            if local_ssrc != 0 {
                                let now_sp = local_hold > 0;
                                if now_sp != local_was_speaking {
                                    local_was_speaking = now_sp;
                                    let _ = stx.try_send((local_ssrc, now_sp));
                                }
                            }
                            frames = frames.wrapping_add(1);
                            if frames % 4 == 0 {
                                let peak = pcm
                                    .iter()
                                    .map(|s| s.unsigned_abs() as u32)
                                    .max()
                                    .unwrap_or(0) as f32
                                    / 32768.0;
                                let lvl = if is_muted { 0.0 } else { peak.min(1.0) };
                                let _ = ltx.try_send(lvl);
                            }
                            if let Ok(pkt) = pkt_res {
                                if tx.send(pkt).is_err() {
                                    closed = true;
                                    break;
                                }
                            }
                        }
                        drop(cap);
                        if closed || stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if !cap_reload.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(120));
                        }
                    }
                }
                if local_ssrc != 0 && local_was_speaking {
                    let _ = stx.try_send((local_ssrc, false));
                }
            });
        }

        // Luồng trộn đa-SSRC nhịp 20 ms + xuất PCM ra loa qua ffmpeg pulse.
        {
            let stop = stop.clone();
            let speaker_off = speaker_off.clone();
            let store = play_child.clone();
            let output_dev = output_dev.clone();
            let play_reload = play_reload.clone();
            thread::spawn(move || {
                let mut mixer = MultiStreamOpusMixer::new();
                #[cfg(target_os = "linux")]
                let open_sink = |store: &Mutex<Option<Child>>, dev: &str| -> Option<ChildStdin> {
                    kill_and_reap(store);
                    let spawned = spawn_group_pulse_playback(dev).or_else(|| {
                        if dev != "default" {
                            spawn_group_pulse_playback("default")
                        } else {
                            None
                        }
                    });
                    let (child, stdin) = spawned?;
                    *store.lock().unwrap() = Some(child);
                    Some(stdin)
                };

                #[cfg(target_os = "linux")]
                let mut stdin_opt: Option<ChildStdin> = {
                    let initial = output_dev.lock().unwrap().clone();
                    open_sink(&store, &initial)
                };
                #[cfg(not(target_os = "linux"))]
                let mut cpal_sink: Option<CpalPlayback> = {
                    let initial = output_dev.lock().unwrap().clone();
                    CpalPlayback::open(&initial)
                };
                let tick = Duration::from_millis(20);
                let mut next_tick = Instant::now() + tick;
                #[cfg(target_os = "linux")]
                let mut sink_retry_ticks: u16 = if stdin_opt.is_none() { 50 } else { 0 };
                #[cfg(not(target_os = "linux"))]
                let mut sink_retry_ticks: u16 = if cpal_sink.is_none() { 50 } else { 0 };

                while !stop.load(Ordering::Relaxed) {
                    #[cfg(target_os = "linux")]
                    if play_reload.swap(false, Ordering::Relaxed)
                        || (stdin_opt.is_none() && sink_retry_ticks == 0)
                    {
                        drop(stdin_opt.take());
                        let dev = output_dev.lock().unwrap().clone();
                        stdin_opt = open_sink(&store, &dev);
                        sink_retry_ticks = if stdin_opt.is_none() { 50 } else { 0 };
                    } else if sink_retry_ticks > 0 {
                        sink_retry_ticks -= 1;
                    }
                    #[cfg(not(target_os = "linux"))]
                    if play_reload.swap(false, Ordering::Relaxed)
                        || (cpal_sink.is_none() && sink_retry_ticks == 0)
                    {
                        drop(cpal_sink.take());
                        let dev = output_dev.lock().unwrap().clone();
                        cpal_sink = CpalPlayback::open(&dev);
                        sink_retry_ticks = if cpal_sink.is_none() { 50 } else { 0 };
                    } else if sink_retry_ticks > 0 {
                        sink_retry_ticks -= 1;
                    }

                    let mut disconnected = false;
                    loop {
                        match prx.try_recv() {
                            Ok((ssrc, seq, pkt)) => mixer.push_opus(ssrc, seq, &pkt),
                            Err(std::sync::mpsc::TryRecvError::Empty) => break,
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                disconnected = true;
                                break;
                            }
                        }
                    }

                    let (mixed_opt, deltas) = mixer.mix_tick();
                    for delta in deltas {
                        let _ = stx.try_send(delta);
                    }
                    if !speaker_off.load(Ordering::Relaxed) {
                        #[cfg(target_os = "linux")]
                        {
                            let mut bytes = [0u8; FRAME_SAMPLES * 2];
                            if let Some(mixed) = mixed_opt {
                                for (i, &s) in mixed.iter().enumerate() {
                                    let le = s.to_le_bytes();
                                    bytes[i * 2] = le[0];
                                    bytes[i * 2 + 1] = le[1];
                                }
                            }
                            // Luôn ghi đủ 640 byte (20 ms) mỗi nhịp (kể cả im lặng khi chưa có tiếng)
                            // để PipeWire/PulseAudio không bị xrun/underrun gây tiếng "rẹc rẹc".
                            if let Some(stdin) = stdin_opt.as_mut() {
                                if stdin.write_all(&bytes).is_err() {
                                    drop(stdin_opt.take());
                                    kill_and_reap(&store);
                                    sink_retry_ticks = 50;
                                } else {
                                    let _ = stdin.flush();
                                }
                            }
                        }
                        #[cfg(not(target_os = "linux"))]
                        {
                            if let Some(mixed) = mixed_opt {
                                if let Some(sink) = cpal_sink.as_ref() {
                                    if !sink.write_pcm_16k(&mixed) {
                                        drop(cpal_sink.take());
                                        sink_retry_ticks = 50;
                                    }
                                }
                            }
                        }
                    }

                    if disconnected {
                        break;
                    }
                    let now = Instant::now();
                    if next_tick > now {
                        thread::sleep(next_tick - now);
                        next_tick += tick;
                    } else {
                        next_tick = now + tick;
                    }
                }
                #[cfg(target_os = "linux")]
                drop(stdin_opt.take());
                #[cfg(not(target_os = "linux"))]
                drop(cpal_sink.take());
                kill_and_reap(&store);
            });
        }

        Ok(Self {
            captured: Some(rx),
            speaking: Some(srx),
            level: Some(lrx),
            incoming: ptx,
            muted,
            speaker_off,
            stop,
            input_dev,
            output_dev,
            pref_input,
            pref_output,
            ec,
            noise_suppression,
            cap_reload,
            play_reload,
            capture: cap_child,
            playback: play_child,
        })
    }

    fn reconfigure_echo_cancel(&self) {
        let mic = self.pref_input.lock().unwrap().clone();
        let speaker = self.pref_output.lock().unwrap().clone();
        let new_ec = EchoCancel::start(&mic, &speaker, self.noise_suppression);
        let (eff_in, eff_out) = effective_devices(&new_ec, &mic, &speaker);
        *self.ec.lock().unwrap() = new_ec;
        *self.input_dev.lock().unwrap() = eff_in;
        *self.output_dev.lock().unwrap() = eff_out;
        self.cap_reload.store(true, Ordering::Relaxed);
        self.play_reload.store(true, Ordering::Relaxed);
        kill_and_reap(&self.capture);
    }

    pub fn set_muted(&self, on: bool) {
        self.muted.store(on, Ordering::Relaxed);
    }

    pub fn set_speaker_off(&self, on: bool) {
        self.speaker_off.store(on, Ordering::Relaxed);
    }

    pub fn set_input_device(&self, input: &str) {
        let next = normalize_pulse_device(input);
        {
            let mut guard = self.pref_input.lock().unwrap();
            if *guard == next {
                return;
            }
            *guard = next;
        }
        self.reconfigure_echo_cancel();
    }

    pub fn set_output_device(&self, output: &str) {
        let next = normalize_pulse_device(output);
        {
            let mut guard = self.pref_output.lock().unwrap();
            if *guard == next {
                return;
            }
            *guard = next;
        }
        self.reconfigure_echo_cancel();
    }

    pub fn muted_flag(&self) -> Arc<AtomicBool> {
        self.muted.clone()
    }

    pub fn take_captured(&mut self) -> Option<Receiver<Vec<u8>>> {
        self.captured.take()
    }

    pub fn take_speaking(&mut self) -> Option<Receiver<(u32, bool)>> {
        self.speaking.take()
    }

    pub fn take_level(&mut self) -> Option<Receiver<f32>> {
        self.level.take()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        kill_and_reap(&self.capture);
        kill_and_reap(&self.playback);
        *self.ec.lock().unwrap() = None;
    }
}

impl Drop for GroupAudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct OpusEncoder {
    enc: opus::Encoder,
}

impl OpusEncoder {
    pub fn new() -> Result<Self, AudioError> {
        let mut enc = opus::Encoder::new(
            SAMPLE_RATE,
            opus::Channels::Mono,
            opus::Application::Voip,
        )?;
        // 16 kbps, đủ cho thoại; có thể chỉnh sau.
        let _ = enc.set_bitrate(opus::Bitrate::Bits(16_000));
        // FEC trong băng cho gói kế (đối phương đỡ mất tiếng khi mạng chập chờn);
        // 10% là mức dự phòng thường dùng cho thoại.
        let _ = enc.set_inband_fec(true);
        let _ = enc.set_packet_loss_perc(10);
        Ok(Self { enc })
    }

    /// PCM 16-bit mono đúng 320 mẫu (20 ms).
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, AudioError> {
        if pcm.len() != FRAME_SAMPLES {
            return Err(AudioError::Msg(format!(
                "opus frame phải {FRAME_SAMPLES} mẫu, nhận {}",
                pcm.len()
            )));
        }
        let mut out = vec![0u8; MAX_PACKET];
        let n = self.enc.encode(pcm, &mut out)?;
        out.truncate(n);
        Ok(out)
    }
}

pub struct OpusDecoder {
    dec: opus::Decoder,
    buf: Vec<i16>,
}

impl OpusDecoder {
    pub fn new() -> Result<Self, AudioError> {
        Ok(Self {
            dec: opus::Decoder::new(SAMPLE_RATE, opus::Channels::Mono)?,
            buf: vec![0i16; FRAME_SAMPLES * 6], // tối đa 120 ms
        })
    }

    /// Trả về số mẫu PCM đã decode.
    pub fn decode(&mut self, packet: &[u8], out: &mut [i16], fec: bool) -> Result<usize, AudioError> {
        let n = self.dec.decode(packet, out, fec)?;
        Ok(n)
    }

    pub fn decode_vec(&mut self, packet: &[u8]) -> Result<Vec<i16>, AudioError> {
        let n = self.dec.decode(packet, &mut self.buf, false)?;
        Ok(self.buf[..n].to_vec())
    }
}

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub name: String,
    pub is_input: bool,
    pub channels: u16,
    pub sample_rate: u32,
}

fn cfg_info(cfg: &cpal::SupportedStreamConfig, input: bool, name: String) -> DeviceInfo {
    DeviceInfo {
        name,
        is_input: input,
        channels: cfg.channels(),
        sample_rate: cfg.sample_rate(),
    }
}

fn dev_name(d: &cpal::Device, fallback: &str) -> String {
    d.description()
        .map(|desc| desc.name().to_string())
        .unwrap_or_else(|_| fallback.to_string())
}

/// Liệt kê đầy đủ thiết bị input/output (ưu tiên thiết bị mặc định lên đầu, khử trùng theo tên).
pub fn list_devices() -> Result<Vec<DeviceInfo>, AudioError> {
    let host = cpal::default_host();
    let mut out = Vec::new();
    let mut seen_in = std::collections::HashSet::<String>::new();
    let mut seen_out = std::collections::HashSet::<String>::new();

    if let Some(d) = host.default_input_device() {
        if let Ok(cfg) = d.default_input_config() {
            let name = dev_name(&d, "input");
            seen_in.insert(name.clone());
            out.push(cfg_info(&cfg, true, name));
        }
    }
    if let Ok(devs) = host.input_devices() {
        for d in devs {
            if let Ok(cfg) = d.default_input_config() {
                let name = dev_name(&d, "");
                if !name.is_empty() && seen_in.insert(name.clone()) {
                    out.push(cfg_info(&cfg, true, name));
                }
            }
        }
    }
    if let Some(d) = host.default_output_device() {
        if let Ok(cfg) = d.default_output_config() {
            let name = dev_name(&d, "output");
            seen_out.insert(name.clone());
            out.push(cfg_info(&cfg, false, name));
        }
    }
    if let Ok(devs) = host.output_devices() {
        for d in devs {
            if let Ok(cfg) = d.default_output_config() {
                let name = dev_name(&d, "");
                if !name.is_empty() && seen_out.insert(name.clone()) {
                    out.push(cfg_info(&cfg, false, name));
                }
            }
        }
    }
    if out.is_empty() {
        return Err(AudioError::NoDevice);
    }
    Ok(out)
}

/// Resample đơn giản (linear) mono f32 giữa 2 sample rate.
pub fn resample_linear(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || input.is_empty() {
        return input.to_vec();
    }
    let ratio = from as f64 / to as f64;
    let out_len = ((input.len() as f64) / ratio).round() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = input.get(idx).copied().unwrap_or(0.0);
        let b = input.get(idx + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_roundtrip() {
        let mut enc = OpusEncoder::new().unwrap();
        let pcm = vec![0i16; FRAME_SAMPLES];
        let pkt = enc.encode(&pcm).unwrap();
        assert!(!pkt.is_empty());
        assert!(pkt.len() < MAX_PACKET);

        let mut dec = OpusDecoder::new().unwrap();
        let out = dec.decode_vec(&pkt).unwrap();
        assert_eq!(out.len(), FRAME_SAMPLES);
    }

    #[test]
    fn rejects_wrong_frame_size() {
        let mut enc = OpusEncoder::new().unwrap();
        assert!(enc.encode(&[0i16; 100]).is_err());
    }

    #[test]
    fn resample() {
        let in48 = vec![0.0f32; 480];
        let out = resample_linear(&in48, 48_000, 16_000);
        assert_eq!(out.len(), 160);
    }

    #[test]
    fn multi_stream_opus_mixer_combines_peers_clamps_and_tracks_speaking() {
        let mut enc_a = OpusEncoder::new().unwrap();
        let mut enc_b = OpusEncoder::new().unwrap();
        let mut enc_c = OpusEncoder::new().unwrap();

        let tone = |amp: f64, freq_hz: f64| -> [i16; FRAME_SAMPLES] {
            let mut out = [0i16; FRAME_SAMPLES];
            for (i, dst) in out.iter_mut().enumerate() {
                let t = i as f64 / SAMPLE_RATE as f64;
                *dst = (amp * (2.0 * std::f64::consts::PI * freq_hz * t).sin()) as i16;
            }
            out
        };

        // Đẩy 3 khung mồi để bộ mã hoá Opus ổn định biên độ rồi trộn đồng thời 3 SSRC lớn.
        let mut mixer = MultiStreamOpusMixer::new();
        for i in 0..3 {
            let pa = enc_a.encode(&tone(18_000.0, 440.0)).unwrap();
            let pb = enc_b.encode(&tone(18_000.0, 660.0)).unwrap();
            let pc = enc_c.encode(&tone(18_000.0, 880.0)).unwrap();
            let seq = i as u64 + 1;
            mixer.push_opus(1001, seq, &pa);
            mixer.push_opus(3003, seq, &pb);
            mixer.push_opus(4004, seq, &pc);
        }
        assert_eq!(mixer.active_peer_count(), 3);

        let mut turned_on = Vec::new();
        let mut mixed_rms = 0u16;
        for _ in 0..3 {
            let (mixed, deltas) = mixer.mix_tick();
            let pcm = mixed.expect("phải có khung trộn khi 3 thành viên đang nói");
            mixed_rms = mixed_rms.max(frame_rms(&pcm));
            for (ssrc, on) in deltas {
                if on {
                    turned_on.push(ssrc);
                }
            }
        }
        turned_on.sort_unstable();
        assert_eq!(turned_on, vec![1001, 3003, 4004]);
        assert!(mixed_rms > 2_000, "khung trộn phải có năng lượng thoại rõ rệt: {mixed_rms}");

        // Sau đúng SPEAKING_HOLD_TICKS nhịp im lặng, cả 3 SSRC đều hạ cờ speaking=false.
        let mut turned_off = Vec::new();
        for i in 0..(SPEAKING_HOLD_TICKS as usize + 16) {
            let (mixed, deltas) = mixer.mix_tick();
            // 5 khung PLC (~100 ms) đầu vẫn phát comfort noise; sau đó im lặng.
            if i >= 6 {
                assert!(mixed.is_none());
            }
            for (ssrc, on) in deltas {
                if !on {
                    turned_off.push(ssrc);
                }
            }
        }
        turned_off.sort_unstable();
        assert_eq!(turned_off, vec![1001, 3003, 4004]);
    }
    #[test]
    fn echo_cancel_target_is_optional_for_default() {
        assert_eq!(ec_target("default"), "");
        assert_eq!(ec_target("  "), "");
        assert!(ec_target("easyeffects_source")
            .contains("target.object = \"easyeffects_source\""));
        assert_eq!(ec_target("bad\"name").matches('"').count(), 2);
    }

    #[test]
    fn mixer_fills_small_gap_with_plc_then_resyncs() {
        let mut enc = OpusEncoder::new().unwrap();
        let tone = |n: i16| -> [i16; FRAME_SAMPLES] {
            let mut out = [0i16; FRAME_SAMPLES];
            for (i, dst) in out.iter_mut().enumerate() {
                *dst = ((i as i32 * n as i32) % 8000) as i16;
            }
            out
        };
        let a = enc.encode(&tone(3)).unwrap();
        let b = enc.encode(&tone(5)).unwrap();
        let c = enc.encode(&tone(7)).unwrap();

        let mut mixer = MultiStreamOpusMixer::new();
        mixer.push_opus(7, 10, &a);
        mixer.push_opus(7, 11, &b);
        // 2 gói → bắt đầu phát; thiếu 12..14 rồi có 15.
        assert!(mixer.mix_tick().0.is_some());
        assert!(mixer.mix_tick().0.is_some());
        mixer.push_opus(7, 15, &c);
        // PLC/FEC cho 12, 13, 14 rồi giải mã 15 — luôn có khung hoặc resync, không panic.
        let mut got = 0;
        for _ in 0..6 {
            if mixer.mix_tick().0.is_some() {
                got += 1;
            }
        }
        assert!(got >= 3, "phải có khung PLC/FEC khi mất gói, got={got}");
    }

    #[test]
    fn mixer_recovers_slightly_late_packet_under_clock_drift() {
        let mut enc = OpusEncoder::new().unwrap();
        let tone = |freq: f64| -> [i16; FRAME_SAMPLES] {
            let mut out = [0i16; FRAME_SAMPLES];
            for (i, dst) in out.iter_mut().enumerate() {
                let t = i as f64 / SAMPLE_RATE as f64;
                *dst = (12_000.0 * (2.0 * std::f64::consts::PI * freq * t).sin()) as i16;
            }
            out
        };
        let p1 = enc.encode(&tone(440.0)).unwrap();
        let p2 = enc.encode(&tone(440.0)).unwrap();
        let p3 = enc.encode(&tone(520.0)).unwrap();

        let mut mixer = MultiStreamOpusMixer::new();
        mixer.push_opus(99, 1, &p1);
        mixer.push_opus(99, 2, &p2);
        assert!(mixer.mix_tick().0.is_some()); // phát seq=1
        assert!(mixer.mix_tick().0.is_some()); // phát seq=2
        // Tick thứ 3 bị lệch nhịp (seq=3 chưa tới) → chạy 1 lần PLC, next=4.
        assert!(mixer.mix_tick().0.is_some());
        // Ngay sau đó seq=3 đến trễ 1 nhịp → phải được thu hồi phát tiếng thật, không vứt bỏ!
        mixer.push_opus(99, 3, &p3);
        let recovered = mixer.mix_tick().0.expect("gói trễ 1 nhịp phải được phát lại mượt");
        assert!(frame_rms(&recovered) > 1_000, "phải mang năng lượng âm thanh thật");
    }
    #[test]
    #[ignore = "cần PipeWire/PulseAudio thật (chạy: cargo test -p zalo-media echo_cancel_graph -- --ignored)"]
    fn echo_cancel_graph_starts_and_stops() {
        let ec = EchoCancel::start("default", "default", false).expect("PipeWire AEC graph");
        assert!(pactl_device_names("sources").iter().any(|n| n == &ec.source));
        assert!(pactl_device_names("sinks").iter().any(|n| n == &ec.sink));
        let source = ec.source.clone();
        drop(ec);
        let mut gone = false;
        for _ in 0..40 {
            if !pactl_device_names("sources").iter().any(|n| n == &source) {
                gone = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(gone, "node AEC phải biến mất sau khi dừng engine");
    }
    #[test]
    #[ignore = "cần PipeWire/PulseAudio thật (chạy: cargo test -p zalo-media audio_engine_uses_aec -- --ignored)"]
    fn audio_engine_uses_aec_nodes_when_available() {
        let eng = AudioEngine::start("default", "default").expect("audio engine");
        let input = eng.input_dev.lock().unwrap().clone();
        let output = eng.output_dev.lock().unwrap().clone();
        assert!(input.ends_with("_source"), "mic phải thu qua node AEC: {input}");
        assert!(output.ends_with("_sink"), "loa phải phát qua node AEC: {output}");
        eng.stop();
        // Node AEC phải được dọn khi stop().
        let mut gone = false;
        for _ in 0..40 {
            if !pactl_device_names("sources").iter().any(|n| n == &input) {
                gone = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(gone, "node AEC còn sót sau stop(): {input}");
    }

    #[test]
    fn streaming_downsampler_48k_to_16k_produces_exact_20ms_frames() {
        let mut ds = StreamingDownsampler::new(48_000, SAMPLE_RATE);
        let mut frames = Vec::new();
        // 48000 Hz * 0.06s = 2880 samples -> đúng 3 khung 20ms @ 16kHz (3 * 320 = 960 samples).
        let input: Vec<f32> = (0..2880)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin() * 0.5)
            .collect();
        // Đẩy từng lát lẻ (512 samples) giống callback WASAPI/CoreAudio.
        for chunk in input.chunks(512) {
            ds.push_mono_f32(chunk, |f| frames.push(f));
        }
        assert_eq!(frames.len(), 3);
        for f in &frames {
            assert_eq!(f.len(), FRAME_SAMPLES);
            assert!(frame_rms(f) > 5_000, "phải giữ nguyên năng lượng sóng sin 440Hz");
        }
    }
}
