//! Trình phát video trực tiếp đa nền tảng (Linux / macOS / Windows) cho GPUI Lightbox.
//!
//! Kiến trúc giải mã & trình chiếu trực tiếp thuần Rust:
//! - Giải mã khung hình BGRA trực tiếp qua `ffmpeg` (`-pix_fmt bgra -f rawvideo`) và đẩy thẳng
//!   vào `gpui::RenderImage` (GPU texture upload 0 lần đảo kênh màu).
//! - Giải mã & phát âm thanh đồng bộ đa nền tảng qua `cpal` (PipeWire/Pulse/ALSA trên Linux,
//!   CoreAudio trên macOS, WASAPI trên Windows).
//! - Hỗ trợ Play / Pause, Tua (Seek), Tắt tiếng (Mute), Phát lại (Replay) và dọn sạch toàn bộ
//!   tiến trình `ffmpeg` + stream `cpal` ngay khi đóng hoặc chuyển slide.

use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use gpui::RenderImage;
use image::{Frame, RgbaImage};
use smallvec::SmallVec;

/// Thông tin luồng video/audio thu được từ `ffprobe`.
#[derive(Clone, Debug)]
pub struct VideoProbe {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration: f64,
    pub has_audio: bool,
}

impl Default for VideoProbe {
    fn default() -> Self {
        Self {
            width: 640,
            height: 360,
            fps: 30.0,
            duration: 0.0,
            has_audio: true,
        }
    }
}

/// Ảnh chụp trạng thái hiện hành để GPUI `LightboxView` render ở 60/120Hz không khóa lâu.
#[derive(Clone, Default)]
pub struct VideoSnapshot {
    pub frame: Option<Arc<RenderImage>>,
    pub frame_seq: u64,
    pub width: u32,
    pub height: u32,
    pub position: f64,
    pub duration: f64,
    pub playing: bool,
    pub loading: bool,
    pub ended: bool,
    pub muted: bool,
    pub error: Option<String>,
}

struct SharedState {
    frame: Option<Arc<RenderImage>>,
    frame_seq: u64,
    width: u32,
    height: u32,
    position: f64,
    duration: f64,
    loading: bool,
    ended: bool,
    error: Option<String>,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            frame: None,
            frame_seq: 0,
            width: 0,
            height: 0,
            position: 0.0,
            duration: 0.0,
            loading: false,
            ended: false,
            error: None,
        }
    }
}

/// Trần độ phân giải giải mã cho video Lightbox (~720p cho cả ngang 16:9 lẫn dọc 9:16,
/// mỗi khung ≤ ~3.5 MB BGRA thay vì 8–12 MB với video dọc 1080p/4K).
const VIDEO_MAX_SIDE: u32 = 1280;
const VIDEO_MAX_PIXELS: u64 = 1280 * 720;

fn replace_frame(slot: &mut Option<Arc<RenderImage>>, next: Option<Arc<RenderImage>>) {
    if let Some(old) = std::mem::replace(slot, next) {
        crate::app::media_cache::queue_drop_image(old);
    }
}

/// Trạng thái gọn nhẹ cho vòng tick Lightbox (không clone `RenderImage` hay `String`).
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoTickState {
    pub frame_seq: u64,
    pub playing: bool,
    pub loading: bool,
    pub ended: bool,
    pub has_error: bool,
}

type ChildSlot = Arc<Mutex<Option<std::process::Child>>>;
type ActiveChildren = Arc<Mutex<Vec<ChildSlot>>>;

fn register_child(active: &ActiveChildren, child: std::process::Child) -> ChildSlot {
    let slot = Arc::new(Mutex::new(Some(child)));
    if let Ok(mut list) = active.lock() {
        list.retain(|s| s.lock().map(|g| g.is_some()).unwrap_or(false));
        list.push(Arc::clone(&slot));
    }
    slot
}

fn kill_all_children(active: &ActiveChildren) {
    let slots: Vec<ChildSlot> = match active.lock() {
        Ok(mut list) => std::mem::take(&mut *list),
        Err(_) => return,
    };
    for slot in slots {
        if let Ok(mut g) = slot.lock() {
            if let Some(child) = g.as_mut() {
                let _ = child.kill();
            }
        }
    }
}

fn reap_child_slot(slot: &ChildSlot) {
    let child = slot.lock().ok().and_then(|mut g| g.take());
    if let Some(mut c) = child {
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// Ghi khung hình mới vào `SharedState` chỉ khi `gen_ref == my_gen` ngay bên trong khoá mutex,
/// triệt tiêu hoàn toàn race condition ghi ngược 3.7 MB `RenderImage` sau khi `stop()` đã dọn.
fn try_commit_frame(
    shared_ref: &Mutex<SharedState>,
    gen_ref: &AtomicU64,
    my_gen: u64,
    render_img: Arc<RenderImage>,
    pos: f64,
    duration: f64,
) -> bool {
    if let Ok(mut s) = shared_ref.lock() {
        if gen_ref.load(Ordering::SeqCst) != my_gen {
            return false;
        }
        replace_frame(&mut s.frame, Some(render_img));
        s.frame_seq = s.frame_seq.wrapping_add(1);
        s.position = if duration > 0.0 {
            pos.min(duration)
        } else {
            pos
        };
        s.loading = false;
        return true;
    }
    false
}

/// Bộ điều khiển phát video trực tiếp (1 phiên phát hoạt động tại một thời điểm).
pub struct VideoPlayer {
    gen: Arc<AtomicU64>,
    playing: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedState>>,
    active_children: ActiveChildren,
    current_path: Option<PathBuf>,
    current_probe: Option<VideoProbe>,
}

impl Default for VideoPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoPlayer {
    pub fn new() -> Self {
        Self {
            gen: Arc::new(AtomicU64::new(0)),
            playing: Arc::new(AtomicBool::new(false)),
            muted: Arc::new(AtomicBool::new(false)),
            shared: Arc::new(Mutex::new(SharedState::default())),
            active_children: Arc::new(Mutex::new(Vec::new())),
            current_path: None,
            current_probe: None,
        }
    }

    pub fn snapshot(&self) -> VideoSnapshot {
        let g = self.shared.lock().ok();
        let playing = self.playing.load(Ordering::Relaxed);
        let muted = self.muted.load(Ordering::Relaxed);
        match g {
            Some(s) => VideoSnapshot {
                frame: s.frame.clone(),
                frame_seq: s.frame_seq,
                width: s.width,
                height: s.height,
                position: s.position,
                duration: s.duration,
                playing,
                loading: s.loading,
                ended: s.ended,
                muted,
                error: s.error.clone(),
            },
            None => VideoSnapshot {
                playing,
                muted,
                ..Default::default()
            },
        }
    }

    pub fn tick_state(&self) -> VideoTickState {
        let playing = self.playing.load(Ordering::Relaxed);
        match self.shared.lock() {
            Ok(s) => VideoTickState {
                frame_seq: s.frame_seq,
                playing,
                loading: s.loading,
                ended: s.ended,
                has_error: s.error.is_some(),
            },
            Err(_) => VideoTickState {
                playing,
                ..Default::default()
            },
        }
    }

    pub fn set_loading(&mut self, loading: bool) {
        if let Ok(mut s) = self.shared.lock() {
            s.loading = loading;
            if loading {
                s.error = None;
                s.ended = false;
            }
        }
    }

    pub fn set_error(&mut self, err: String) {
        self.playing.store(false, Ordering::SeqCst);
        if let Ok(mut s) = self.shared.lock() {
            s.loading = false;
            s.error = Some(err);
        }
    }

    /// Dừng hẳn phiên phát hiện tại, giải phóng GPU texture khung hình cũ và huỷ tức thì tiến trình `ffmpeg` nền.
    pub fn stop(&mut self) {
        self.gen.fetch_add(1, Ordering::SeqCst);
        self.playing.store(false, Ordering::SeqCst);
        kill_all_children(&self.active_children);
        self.current_path = None;
        self.current_probe = None;
        if let Ok(mut s) = self.shared.lock() {
            replace_frame(&mut s.frame, None);
            *s = SharedState::default();
        }
    }

    /// Mở file video cục bộ với thông số đã `probe_video` sẵn trên luồng nền (không chặn UI).
    pub fn open_file_probed(&mut self, path: PathBuf, probe: VideoProbe, start_sec: f64) {
        self.current_path = Some(path.clone());
        self.current_probe = Some(probe.clone());
        self.start_pipeline(path, probe, start_sec.max(0.0));
    }

    /// Mở file video cục bộ và bắt đầu phát trực tiếp từ mốc `start_sec`.
    #[allow(dead_code)]
    pub fn open_file(&mut self, path: PathBuf, start_sec: f64) {
        let probe = probe_video(&path);
        self.open_file_probed(path, probe, start_sec);
    }

    pub fn toggle_play(&mut self) {
        let snap = self.snapshot();
        if snap.ended {
            if let (Some(path), Some(probe)) =
                (self.current_path.clone(), self.current_probe.clone())
            {
                self.start_pipeline(path, probe, 0.0);
                return;
            }
        }
        let next = !self.playing.load(Ordering::SeqCst);
        self.playing.store(next, Ordering::SeqCst);
    }

    pub fn toggle_mute(&mut self) {
        let next = !self.muted.load(Ordering::SeqCst);
        self.muted.store(next, Ordering::SeqCst);
    }

    pub fn seek(&mut self, target_sec: f64) {
        let (Some(path), Some(probe)) = (self.current_path.clone(), self.current_probe.clone())
        else {
            return;
        };
        let clamped = if probe.duration > 0.0 {
            target_sec.clamp(0.0, (probe.duration - 0.1).max(0.0))
        } else {
            target_sec.max(0.0)
        };
        self.start_pipeline(path, probe, clamped);
    }

    fn start_pipeline(&mut self, path: PathBuf, probe: VideoProbe, start_sec: f64) {
        let my_gen = self.gen.fetch_add(1, Ordering::SeqCst) + 1;
        kill_all_children(&self.active_children);
        self.playing.store(true, Ordering::SeqCst);

        // Tính kích thước giải mã chẵn, giới hạn cả 2 chiều lẫn tổng điểm ảnh (≤ ~720p) để vừa sắc nét vừa nhẹ CPU/GPU.
        let (dec_w, dec_h) = scaled_even_dims(probe.width, probe.height, VIDEO_MAX_SIDE);
        let dec_fps = probe.fps.clamp(12.0, 30.0);

        if let Ok(mut s) = self.shared.lock() {
            s.width = dec_w;
            s.height = dec_h;
            s.duration = probe.duration;
            s.position = start_sec;
            s.loading = true;
            s.ended = false;
            s.error = None;
        }

        // 1. Luồng giải mã khung hình BGRA -> GPUI RenderImage
        {
            let gen_ref = Arc::clone(&self.gen);
            let playing_ref = Arc::clone(&self.playing);
            let shared_ref = Arc::clone(&self.shared);
            let children_ref = Arc::clone(&self.active_children);
            let path_v = path.clone();

            std::thread::Builder::new()
                .name("zalux-video-dec".to_string())
                .spawn(move || {
                    run_video_decode_loop(
                        path_v,
                        dec_w,
                        dec_h,
                        dec_fps,
                        start_sec,
                        probe.duration,
                        my_gen,
                        gen_ref,
                        playing_ref,
                        shared_ref,
                        children_ref,
                    );
                })
                .ok();
        }

        // 2. Luồng giải mã & phát âm thanh đồng bộ qua cpal (đa nền tảng Linux/macOS/Windows)
        if probe.has_audio {
            let gen_ref = Arc::clone(&self.gen);
            let playing_ref = Arc::clone(&self.playing);
            let muted_ref = Arc::clone(&self.muted);
            let children_ref = Arc::clone(&self.active_children);
            let path_a = path;

            std::thread::Builder::new()
                .name("zalux-video-aud".to_string())
                .spawn(move || {
                    run_audio_decode_loop(
                        path_a,
                        start_sec,
                        my_gen,
                        gen_ref,
                        playing_ref,
                        muted_ref,
                        children_ref,
                    );
                })
                .ok();
        }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn resolve_media_bin(name: &str) -> PathBuf {
    zalo_app::resolve_media_tool(name)
}

fn configure_hidden_command(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd;
}

pub fn scaled_even_dims(src_w: u32, src_h: u32, max_side: u32) -> (u32, u32) {
    let w = src_w.max(16);
    let h = src_h.max(16);
    let max_s = max_side.max(16);
    let mut scale = 1.0_f64;
    let longest = w.max(h);
    if longest > max_s {
        scale = scale.min(max_s as f64 / longest as f64);
    }
    let pixels = (w as u64).saturating_mul(h as u64);
    let max_pixels = VIDEO_MAX_PIXELS.min((max_s as u64).saturating_mul(max_s as u64));
    if pixels > max_pixels {
        scale = scale.min((max_pixels as f64 / pixels as f64).sqrt());
    }
    let (tw, th) = if scale < 0.999 {
        (
            ((w as f64 * scale).round() as u32).max(16),
            ((h as f64 * scale).round() as u32).max(16),
        )
    } else {
        (w, h)
    };
    let ew = (tw & !1).max(16);
    let eh = (th & !1).max(16);
    (ew, eh)
}

/// Dò nhanh thông số video bằng `ffprobe` (không phụ thuộc OS).
pub fn probe_video(path: &Path) -> VideoProbe {
    let mut cmd = Command::new(resolve_media_bin("ffprobe"));
    configure_hidden_command(&mut cmd);
    cmd.args([
        "-v",
        "quiet",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
    ])
    .arg(path)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let Ok(out) = cmd.output() else {
        return VideoProbe::default();
    };
    if !out.status.success() {
        return VideoProbe::default();
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return VideoProbe::default();
    };

    let mut probe = VideoProbe::default();
    probe.has_audio = false;

    if let Some(dur) = v
        .pointer("/format/duration")
        .and_then(|x| x.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0)
    {
        probe.duration = dur;
    }

    if let Some(streams) = v.get("streams").and_then(|x| x.as_array()) {
        for st in streams {
            let codec_type = st.get("codec_type").and_then(|x| x.as_str()).unwrap_or("");
            if codec_type == "video" && probe.width == 640 && probe.height == 360 {
                let mut w = st.get("width").and_then(|x| x.as_u64()).unwrap_or(640) as u32;
                let mut h = st.get("height").and_then(|x| x.as_u64()).unwrap_or(360) as u32;
                // Xử lý rotation metadata từ video quay dọc trên điện thoại (90° / 270°)
                let rot = st
                    .pointer("/tags/rotate")
                    .and_then(|x| x.as_str())
                    .and_then(|s| s.parse::<i32>().ok())
                    .or_else(|| {
                        st.get("side_data_list")
                            .and_then(|x| x.as_array())
                            .and_then(|arr| {
                                arr.iter()
                                    .find_map(|sd| sd.get("rotation").and_then(|r| r.as_i64()))
                            })
                            .map(|r| r as i32)
                    })
                    .unwrap_or(0);
                if rot.abs() % 180 == 90 {
                    std::mem::swap(&mut w, &mut h);
                }
                if w > 0 && h > 0 {
                    probe.width = w;
                    probe.height = h;
                }
                if let Some(fps_str) = st
                    .get("avg_frame_rate")
                    .or_else(|| st.get("r_frame_rate"))
                    .and_then(|x| x.as_str())
                {
                    if let Some((num, den)) = fps_str.split_once('/') {
                        if let (Ok(n), Ok(d)) = (num.parse::<f64>(), den.parse::<f64>()) {
                            if d > 0.0 && n > 0.0 {
                                let f = n / d;
                                if f.is_finite() && (5.0..=120.0).contains(&f) {
                                    probe.fps = f;
                                }
                            }
                        }
                    }
                }
                if probe.duration <= 0.0 {
                    if let Some(sdur) = st
                        .get("duration")
                        .and_then(|x| x.as_str())
                        .and_then(|s| s.parse::<f64>().ok())
                        .filter(|d| d.is_finite() && *d > 0.0)
                    {
                        probe.duration = sdur;
                    }
                }
            } else if codec_type == "audio" {
                probe.has_audio = true;
            }
        }
    }

    probe
}

fn spawn_ffmpeg_video(
    path: &Path,
    width: u32,
    height: u32,
    fps: f64,
    start_sec: f64,
) -> std::io::Result<std::process::Child> {
    let mut cmd = Command::new(resolve_media_bin("ffmpeg"));
    configure_hidden_command(&mut cmd);
    // Xuất BGRA qua pipe CPU không dùng `-hwaccel auto` vì đọc ngược frame từ VRAM qua PCIe
    // chậm hơn và tốn độ trễ khởi tạo GPU mỗi lần mở/tua video; giới hạn 2 luồng đủ giải mã
    // 1080p→720p nhanh gấp ~10× thời gian thực (~8–10% của 1 nhân CPU).
    cmd.args(["-v", "error", "-nostdin", "-threads", "2", "-filter_threads", "2"]);
    if start_sec > 0.05 {
        cmd.args(["-ss", &format!("{start_sec:.3}")]);
    }
    let vf = format!("scale={width}:{height}:flags=fast_bilinear,fps={fps:.3}");
    cmd.arg("-i")
        .arg(path)
        .args([
            "-an",
            "-sn",
            "-dn",
            "-vf",
            &vf,
            "-pix_fmt",
            "bgra",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd.spawn()
}

#[allow(clippy::too_many_arguments)]
fn run_video_decode_loop(
    path: PathBuf,
    width: u32,
    height: u32,
    fps: f64,
    start_sec: f64,
    duration: f64,
    my_gen: u64,
    gen_ref: Arc<AtomicU64>,
    playing_ref: Arc<AtomicBool>,
    shared_ref: Arc<Mutex<SharedState>>,
    active_children: ActiveChildren,
) {
    if gen_ref.load(Ordering::SeqCst) != my_gen {
        return;
    }
    let mut child = match spawn_ffmpeg_video(&path, width, height, fps, start_sec) {
        Ok(c) => c,
        Err(e) => {
            if let Ok(mut s) = shared_ref.lock() {
                if gen_ref.load(Ordering::SeqCst) == my_gen {
                    playing_ref.store(false, Ordering::SeqCst);
                    s.loading = false;
                    s.error = Some(format!(
                        "Không tìm thấy ffmpeg (cài ffmpeg vào PATH hoặc đặt cạnh zalux-r): {e}"
                    ));
                }
            }
            return;
        }
    };

    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    let child_slot = register_child(&active_children, child);
    if gen_ref.load(Ordering::SeqCst) != my_gen {
        reap_child_slot(&child_slot);
        return;
    }

    let frame_bytes = (width as usize) * (height as usize) * 4;
    let frame_period = Duration::from_secs_f64(1.0 / fps.max(1.0));
    let mut scratch = vec![0u8; frame_bytes];
    let mut frame_idx: u64 = 0;
    let mut skipped_streak: u32 = 0;
    let mut playback_origin = Instant::now();
    let mut paused_accum = Duration::ZERO;

    loop {
        if gen_ref.load(Ordering::SeqCst) != my_gen {
            break;
        }

        // Chờ mượt khi đang tạm dừng mà không đánh mất nhịp đồng bộ.
        if !playing_ref.load(Ordering::SeqCst) {
            let pause_start = Instant::now();
            while !playing_ref.load(Ordering::SeqCst) && gen_ref.load(Ordering::SeqCst) == my_gen {
                std::thread::sleep(Duration::from_millis(24));
            }
            paused_accum += pause_start.elapsed();
            if gen_ref.load(Ordering::SeqCst) != my_gen {
                break;
            }
        }

        if stdout.read_exact(&mut scratch).is_err() {
            // EOF: hết video bình thường, hoặc ffmpeg thoát SỚM (file hỏng/cache rác/
            // codec lỗi — #84). Nếu chưa decode được frame nào thì chắc chắn không phải
            // kết thúc bình thường → surface lỗi rõ thay vì im lặng như "kết thúc".
            if let Ok(mut s) = shared_ref.lock() {
                if gen_ref.load(Ordering::SeqCst) == my_gen {
                    playing_ref.store(false, Ordering::SeqCst);
                    s.loading = false;
                    // Ngoại lệ false-positive: tua sát cuối (probe duration > stream thật
                    // rất phổ biến với container overhead) — ffmpeg -ss sát cuối cho
                    // EOF 0 frame, đó là "ended" chứ không phải lỗi (#84 audit).
                    let near_end = duration > 0.0 && start_sec >= duration - 1.0;
                    if frame_idx == 0 && !near_end {
                        s.error = Some(
                            "Không đọc được nội dung video (tệp lỗi hoặc codec không hỗ trợ). Thử “Tải lại”."
                                .to_string(),
                        );
                        eprintln!(
                            "[video] ffmpeg EOF với 0 frame decode: path={} w={width} h={height} fps={fps} start={start_sec}",
                            path.display()
                        );
                    } else {
                        s.ended = true;
                        if duration > 0.0 {
                            s.position = duration;
                        }
                    }
                }
            }
            break;
        }

        let mut skip_upload = false;
        if frame_idx == 0 {
            playback_origin = Instant::now();
            paused_accum = Duration::ZERO;
        } else {
            let target = frame_period.mul_f64(frame_idx as f64);
            let elapsed = playback_origin.elapsed().saturating_sub(paused_accum);
            if target > elapsed {
                let mut rem = target - elapsed;
                while rem > Duration::ZERO && gen_ref.load(Ordering::SeqCst) == my_gen {
                    let step = rem.min(Duration::from_millis(12));
                    std::thread::sleep(step);
                    rem = rem.saturating_sub(step);
                }
            } else if elapsed.saturating_sub(target) > frame_period.mul_f64(1.5)
                && skipped_streak < 3
            {
                // Trễ nhịp khi máy đang bận: bỏ qua upload texture thừa để bắt kịp âm thanh & hạ tải GPU.
                skip_upload = true;
                skipped_streak += 1;
            }
        }

        if gen_ref.load(Ordering::SeqCst) != my_gen {
            break;
        }

        if !skip_upload {
            skipped_streak = 0;
            if let Some(rgba) = RgbaImage::from_raw(width, height, scratch.clone()) {
                let mut frames = SmallVec::<[Frame; 1]>::new();
                frames.push(Frame::new(rgba));
                let render_img = Arc::new(RenderImage::new(frames));
                let pos = start_sec + (frame_idx as f64 / fps.max(1.0));
                if !try_commit_frame(&shared_ref, &gen_ref, my_gen, render_img, pos, duration) {
                    break;
                }
            }
        }

        frame_idx = frame_idx.saturating_add(1);
    }

    drop(scratch);
    reap_child_slot(&child_slot);
}

fn run_audio_decode_loop(
    path: PathBuf,
    start_sec: f64,
    my_gen: u64,
    gen_ref: Arc<AtomicU64>,
    playing_ref: Arc<AtomicBool>,
    muted_ref: Arc<AtomicBool>,
    active_children: ActiveChildren,
) {
    let host = cpal::default_host();
    let Some(device) = host.default_output_device() else {
        return;
    };
    let Ok(def_cfg) = device.default_output_config() else {
        return;
    };
    let sample_rate = def_cfg.sample_rate().max(8000);
    let channels = def_cfg.channels().clamp(1, 2);
    let stream_cfg = cpal::StreamConfig {
        channels,
        sample_rate,
        buffer_size: cpal::BufferSize::Default,
    };

    let ring: Arc<Mutex<VecDeque<f32>>> = Arc::new(Mutex::new(VecDeque::with_capacity(
        (sample_rate as usize) * (channels as usize) / 2,
    )));
    let max_ring_samples = ((sample_rate as usize) * (channels as usize) / 4).max(4096);

    let ring_cb = Arc::clone(&ring);
    let play_cb = Arc::clone(&playing_ref);
    let mute_cb = Arc::clone(&muted_ref);
    let gen_cb = Arc::clone(&gen_ref);

    let stream = match device.build_output_stream(
        stream_cfg,
        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
            let active = gen_cb.load(Ordering::Relaxed) == my_gen
                && play_cb.load(Ordering::Relaxed);
            let muted = mute_cb.load(Ordering::Relaxed);
            if !active {
                data.fill(0.0);
                return;
            }
            if let Ok(mut q) = ring_cb.lock() {
                for slot in data.iter_mut() {
                    let s = q.pop_front().unwrap_or(0.0);
                    *slot = if muted { 0.0 } else { s };
                }
            } else {
                data.fill(0.0);
            }
        },
        |_err| {},
        None,
    ) {
        Ok(s) => s,
        Err(_) => return,
    };

    if stream.play().is_err() {
        return;
    }

    let mut cmd = Command::new(resolve_media_bin("ffmpeg"));
    configure_hidden_command(&mut cmd);
    cmd.args(["-v", "error", "-nostdin", "-threads", "1"]);
    if start_sec > 0.05 {
        cmd.args(["-ss", &format!("{start_sec:.3}")]);
    }
    cmd.arg("-i")
        .arg(&path)
        .args([
            "-vn",
            "-sn",
            "-dn",
            "-f",
            "f32le",
            "-ac",
            &channels.to_string(),
            "-ar",
            &sample_rate.to_string(),
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    let child_slot = register_child(&active_children, child);
    if gen_ref.load(Ordering::SeqCst) != my_gen {
        reap_child_slot(&child_slot);
        drop(stream);
        return;
    }

    let mut raw = [0u8; 4096];
    loop {
        if gen_ref.load(Ordering::SeqCst) != my_gen {
            break;
        }
        if !playing_ref.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(16));
            continue;
        }
        // Backpressure: giữ bộ đệm nhỏ (~250ms) để đồng bộ chặt với video và dừng tức thì.
        let buffered = ring.lock().map(|q| q.len()).unwrap_or(0);
        if buffered >= max_ring_samples {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }

        match stdout.read(&mut raw) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let usable = n - (n % 4);
                if usable == 0 {
                    continue;
                }
                if let Ok(mut q) = ring.lock() {
                    for chunk in raw[..usable].chunks_exact(4) {
                        q.push_back(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                    }
                }
            }
        }
    }

    // Chờ xả nốt phần âm thanh còn lại trong ring buffer nếu chưa bị huỷ.
    while gen_ref.load(Ordering::SeqCst) == my_gen {
        let rem = ring.lock().map(|q| q.len()).unwrap_or(0);
        if rem == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(16));
    }

    reap_child_slot(&child_slot);
    drop(stream);
}

pub fn fmt_video_time(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let m = total / 60;
    let s = total % 60;
    format!("{m}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_even_dims_caps_landscape_portrait_and_4k_pixels() {
        // 1080p ngang -> 1280x720
        assert_eq!(scaled_even_dims(1920, 1080, VIDEO_MAX_SIDE), (1280, 720));
        // 1080p dọc 9:16 -> 720x1280 (không giữ nguyên 1080x1920 = 8.3 MB/frame)
        assert_eq!(scaled_even_dims(1080, 1920, VIDEO_MAX_SIDE), (720, 1280));
        // 4K dọc 2160x3840 -> 720x1280 (giảm >3x so với 1280x2276)
        assert_eq!(scaled_even_dims(2160, 3840, VIDEO_MAX_SIDE), (720, 1280));
        // Vuông 1080x1080 -> 960x960
        assert_eq!(scaled_even_dims(1080, 1080, VIDEO_MAX_SIDE), (960, 960));
        // Video nhỏ giữ nguyên, không upscale
        assert_eq!(scaled_even_dims(640, 360, VIDEO_MAX_SIDE), (640, 360));

        for (w, h) in [(3840, 2160), (2160, 3840), (1440, 2560), (1080, 1920)] {
            let (ew, eh) = scaled_even_dims(w, h, VIDEO_MAX_SIDE);
            assert_eq!(ew % 2, 0);
            assert_eq!(eh % 2, 0);
            assert!(ew <= VIDEO_MAX_SIDE && eh <= VIDEO_MAX_SIDE);
            assert!((ew as u64) * (eh as u64) <= VIDEO_MAX_PIXELS + 4096);
        }
    }

    #[test]
    fn replace_frame_queues_old_texture_for_gpu_drop() {
        let make_frame = || {
            let rgba = RgbaImage::from_raw(16, 16, vec![0u8; 16 * 16 * 4]).unwrap();
            let mut frames = SmallVec::<[Frame; 1]>::new();
            frames.push(Frame::new(rgba));
            Arc::new(RenderImage::new(frames))
        };
        let before = crate::app::media_cache::pending_drop_count();
        let mut slot = Some(make_frame());
        replace_frame(&mut slot, Some(make_frame()));
        replace_frame(&mut slot, None);
        let after = crate::app::media_cache::pending_drop_count();
        assert!(after >= before + 2);
    }

    #[test]
    fn try_commit_frame_rejects_stale_generation_after_stop() {
        let shared = Mutex::new(SharedState::default());
        let gen = AtomicU64::new(2);
        let rgba = RgbaImage::from_raw(16, 16, vec![0u8; 16 * 16 * 4]).unwrap();
        let mut frames = SmallVec::<[Frame; 1]>::new();
        frames.push(Frame::new(rgba));
        let img = Arc::new(RenderImage::new(frames));
        assert!(!try_commit_frame(&shared, &gen, 1, img, 1.0, 10.0));
        assert!(shared.lock().unwrap().frame.is_none());
    }
}
