//! Video 1-1: camera → H.264 (ffmpeg/v4l2) và H.264 nhận → JPEG cho UI.
//!
//! Chỉ dùng khi hai bên đã bật video (`callType=1` trong offer/answer). Nếu
//! không có `ffmpeg` hoặc camera thì chỉ log rồi tiếp tục gọi thoại.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::json;
use zalo_core::call::rtp::{RtpPacket, PT_HEVC, PT_HEVC_PARAM};
use zalo_core::call::transport::MediaTransport;
use zalo_media::video::VideoCapture;

use crate::core::AppCore;
use crate::video_decode::LiveVideoDecoder;

/// Khung video live mới nhất trong RAM cho các kênh (`1v1-peer`, `1v1-local`,
/// `grp-local`, `grp-{ssrc}`).
/// - Trên Linux: ưu tiên buffer `rgb` (3 byte/px) để cửa sổ GTK3 vẽ trực tiếp qua Cairo
///   với độ trễ 0ms, KHÔNG tốn CPU nén/giải JPEG.
/// - Trên Windows/macOS hoặc fallback ffmpeg MJPEG: phục vụ `jpeg` nhị phân qua `zasset://`.
#[derive(Clone)]
pub struct LiveFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub rgb: Option<Arc<Vec<u8>>>,
    pub jpeg: Arc<Vec<u8>>,
}

static LIVE_FRAME_SEQ: AtomicU64 = AtomicU64::new(1);

fn live_frame_store() -> &'static Mutex<HashMap<String, LiveFrame>> {
    static STORE: OnceLock<Mutex<HashMap<String, LiveFrame>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn rgba_to_rgb(rgba: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    if width == 0 || height == 0 || rgba.len() < pixel_count.checked_mul(4)? {
        return None;
    }
    let mut rgb = Vec::with_capacity(pixel_count * 3);
    for px in rgba[..pixel_count * 4].chunks_exact(4) {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    Some(rgb)
}

pub fn store_live_rgb_frame(slot: &str, width: u32, height: u32, rgb: Vec<u8>) -> u64 {
    let seq = LIVE_FRAME_SEQ.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut map) = live_frame_store().lock() {
        map.insert(
            slot.to_string(),
            LiveFrame {
                seq,
                width,
                height,
                rgb: Some(Arc::new(rgb)),
                jpeg: Arc::new(Vec::new()),
            },
        );
    }
    seq
}

pub fn store_live_frame(slot: &str, width: u32, height: u32, jpeg: Vec<u8>) -> u64 {
    let seq = LIVE_FRAME_SEQ.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut map) = live_frame_store().lock() {
        map.insert(
            slot.to_string(),
            LiveFrame {
                seq,
                width,
                height,
                rgb: None,
                jpeg: Arc::new(jpeg),
            },
        );
    }
    seq
}

/// Lưu khung từ decoder RGBA: trên Linux lưu thẳng RGB 0ms (không nén JPEG);
/// trên Windows/macOS nén JPEG nhị phân gọn nhẹ trong bộ nhớ đệm khung hình.
fn store_decoded_rgba(slot: &str, rgba: &[u8], width: u32, height: u32, quality: &str) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let _ = quality;
        let rgb = rgba_to_rgb(rgba, width, height)?;
        Some(store_live_rgb_frame(slot, width, height, rgb))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let jpg = rgba_to_jpeg(rgba, width, height, quality)?;
        Some(store_live_frame(slot, width, height, jpg))
    }
}

pub fn get_live_frame(slot: &str) -> Option<LiveFrame> {
    live_frame_store().lock().ok()?.get(slot).cloned()
}

pub fn clear_live_frame(slot: &str) {
    if let Ok(mut map) = live_frame_store().lock() {
        map.remove(slot);
    }
}

pub fn clear_live_frames_prefix(prefix: &str) {
    if let Ok(mut map) = live_frame_store().lock() {
        map.retain(|k, _| !k.starts_with(prefix));
    }
}

/// Nén buffer RGBA (`width * height * 4`) sang JPEG 3 kênh RGB thuần Rust (`image` crate).
/// Không dùng `gdk-pixbuf` với `has_alpha=true` vì trên Fedora/glycin `Pixbuf::save_to_bufferv("jpeg")`
/// xuất ảnh 1 kênh đen trắng (`mode: L`) khi đầu vào là 4 kênh RGBA.
pub fn rgba_to_jpeg(rgba: &[u8], width: u32, height: u32, quality: &str) -> Option<Vec<u8>> {
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    if width == 0 || height == 0 || rgba.len() < pixel_count.checked_mul(4)? {
        return None;
    }
    let q = quality.parse::<u8>().unwrap_or(80).clamp(1, 100);
    let mut rgb = Vec::with_capacity(pixel_count * 3);
    for px in rgba[..pixel_count * 4].chunks_exact(4) {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    let img = image::RgbImage::from_raw(width, height, rgb)?;
    let mut out = Vec::with_capacity(pixel_count / 2);
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, q);
    enc.encode_image(&img).ok()?;
    Some(out)
}

/// Đọc kích thước `(width, height)` từ JPEG SOF0/SOF1/SOF2 marker (fallback khi dùng ffmpeg).
fn jpeg_dimensions(jpeg: &[u8]) -> (u32, u32) {
    let mut i = 2usize;
    while i + 9 < jpeg.len() {
        if jpeg[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = jpeg[i + 1];
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        let seg_len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        if matches!(marker, 0xC0 | 0xC1 | 0xC2) && i + 8 < jpeg.len() {
            let h = u16::from_be_bytes([jpeg[i + 5], jpeg[i + 6]]) as u32;
            let w = u16::from_be_bytes([jpeg[i + 7], jpeg[i + 8]]) as u32;
            return (w, h);
        }
        if seg_len < 2 {
            break;
        }
        i += 2 + seg_len;
    }
    (0, 0)
}

/// Nhận diện camera hồng ngoại (IR / Windows Hello / Depth / cảm biến đơn sắc) giống Zalux.
pub fn is_ir_camera_label(label: &str) -> bool {
    let low = label.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    if low.contains("infra-red")
        || low.contains("infrared")
        || low.contains("windows hello")
        || low.contains("depth")
        || low.contains("ir camera")
        || low.contains("camera ir")
        || low.contains("ir webcam")
        || low.contains("grey")
        || low.contains("gray")
    {
        return true;
    }
    // Tách token biên từ cho `\bIR\b` (vd "Integrated IR", "FHD IR", "USB2.0 IR")
    if low
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "ir")
    {
        return true;
    }
    // Driver UVC Linux hay cắt ngắn 32 byte tên "USB2.0 FHD UVC WebCam: USB2.0 IR" → "...: USB2.0 I"
    if low.ends_with(" i") && low.contains("webcam") {
        return true;
    }
    false
}

/// Kiểm tra định dạng pixel V4L2 của thiết bị `/dev/videoN` bằng `ffmpeg -list_formats`:
/// - `Some(true)`: chỉ xuất ảnh xám/đơn sắc (`gray`/`grey`/`y16`/`y8`), không có màu → camera IR.
/// - `Some(false)`: có định dạng màu (`yuyv`/`nv12`/`rgb`/`bgr`/`uyvy`/`mjpeg` không kèm `gray`).
/// - `None`: không mở hoặc không xác định được (ví dụ metadata node).
#[cfg(target_os = "linux")]
fn probe_v4l2_is_ir(dev_path: &str) -> Option<bool> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-f", "v4l2", "-list_formats", "all", "-i", dev_path])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .to_ascii_lowercase();
    let has_raw_gray = text.contains("8-bit greyscale")
        || text.contains("16-bit greyscale")
        || text.contains(": gray ")
        || text.contains(" gray :")
        || text.contains(" y16 ")
        || text.contains(" grey ");
    let has_raw_color = text.contains("yuyv")
        || text.contains("nv12")
        || text.contains("uyvy")
        || text.contains("rgb24")
        || text.contains("bgr24")
        || text.contains("yu12");
    let has_mjpeg = text.contains("mjpeg") || text.contains("motion-jpeg");
    if !has_raw_gray && !has_raw_color && !has_mjpeg {
        return None;
    }
    Some(has_raw_gray && !has_raw_color)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoDeviceInfo {
    pub path: String,
    pub label: String,
    pub is_ir: bool,
}

/// Phân tích danh sách camera từ đầu ra `ffmpeg -list_devices true -f dshow -i dummy` (Windows).
#[allow(dead_code)]
pub(crate) fn parse_dshow_video_devices(stderr_text: &str) -> Vec<VideoDeviceInfo> {
    let mut list = Vec::new();
    let mut in_video_section = true;
    for line in stderr_text.lines() {
        let low = line.to_ascii_lowercase();
        if low.contains("directshow audio devices") {
            in_video_section = false;
            continue;
        }
        if low.contains("directshow video devices") {
            in_video_section = true;
            continue;
        }
        if low.contains("alternative name") {
            continue;
        }
        if line.contains("(audio)") {
            continue;
        }
        if !in_video_section && !line.contains("(video)") {
            continue;
        }
        if let Some(first_q) = line.find('"') {
            let rest = &line[first_q + 1..];
            if let Some(end_q) = rest.find('"') {
                let raw_name = rest[..end_q].trim();
                if !raw_name.is_empty() {
                    let is_ir = is_ir_camera_label(raw_name);
                    list.push(VideoDeviceInfo {
                        path: format!("video={raw_name}"),
                        label: raw_name.to_string(),
                        is_ir,
                    });
                }
            }
        }
    }
    list.sort_by_key(|d| d.is_ir);
    list
}

/// Phân tích danh sách camera từ đầu ra `ffmpeg -f avfoundation -list_devices true -i ""` (macOS).
#[allow(dead_code)]
pub(crate) fn parse_avfoundation_video_devices(stderr_text: &str) -> Vec<VideoDeviceInfo> {
    let mut list = Vec::new();
    let mut in_video = false;
    for line in stderr_text.lines() {
        if line.contains("AVFoundation video devices") {
            in_video = true;
            continue;
        }
        if line.contains("AVFoundation audio devices") {
            break;
        }
        if !in_video {
            continue;
        }
        if let Some(after) = line.split("] [").nth(1) {
            if let Some((idx_raw, name_raw)) = after.split_once(']') {
                let idx = idx_raw.trim();
                let name = name_raw.trim();
                if idx.is_empty()
                    || !idx.chars().all(|c| c.is_ascii_digit())
                    || name.is_empty()
                    || name.to_ascii_lowercase().contains("capture screen")
                {
                    continue;
                }
                let is_ir = is_ir_camera_label(name);
                list.push(VideoDeviceInfo {
                    path: format!("{idx}:none"),
                    label: name.to_string(),
                    is_ir,
                });
            }
        }
    }
    list.sort_by_key(|d| d.is_ir);
    list
}

/// Quét danh sách camera thật theo từng OS:
/// - Linux: `/sys/class/video4linux/video*` (bỏ node metadata `index != 0`).
/// - Windows: `ffmpeg -list_devices true -f dshow -i dummy`.
/// - macOS: `ffmpeg -f avfoundation -list_devices true -i ""`.
/// Tự gắn cờ & đẩy camera hồng ngoại (IR) xuống cuối danh sách (camera màu luôn ưu tiên trước).
pub fn list_video_devices() -> Vec<VideoDeviceInfo> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        let mut cmd = Command::new(zalo_media::video::ffmpeg_executable());
        cmd.creation_flags(0x0800_0000)
            .args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Ok(out) = cmd.output() {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return parse_dshow_video_devices(&text);
        }
        return Vec::new();
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new(zalo_media::video::ffmpeg_executable())
            .args(["-hide_banner", "-f", "avfoundation", "-list_devices", "true", "-i", ""])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return parse_avfoundation_video_devices(&text);
        }
        return Vec::new();
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        return Vec::new();
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(entries) = std::fs::read_dir("/sys/class/video4linux") else {
            return Vec::new();
        };
        let mut nodes: Vec<(u32, String, String)> = Vec::new();
        for ent in entries.flatten() {
            let fname = ent.file_name().to_string_lossy().to_string();
            let Some(num_str) = fname.strip_prefix("video") else {
                continue;
            };
            let Ok(num) = num_str.parse::<u32>() else {
                continue;
            };
            let base = ent.path();
            // Bỏ qua node metadata (index > 0 trong cặp V4L2 video0/video1, video2/video3...).
            let idx = std::fs::read_to_string(base.join("index"))
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(0);
            if idx != 0 {
                continue;
            }
            let name = std::fs::read_to_string(base.join("name"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| fname.clone());
            nodes.push((num, format!("/dev/{fname}"), name));
        }
        nodes.sort_by_key(|(n, _, _)| *n);

        let mut list = Vec::new();
        for (_, path, raw_name) in nodes {
            // Đọc tên USB interface đầy đủ từ sysfs (không bị cắt 32 byte, KHÔNG mở thiết bị
            // để tránh kích hoạt đèn/cảm biến hồng ngoại IR khi chỉ quét danh sách!).
            let dev_fname = path.strip_prefix("/dev/").unwrap_or("");
            let iface = std::fs::read_to_string(format!(
                "/sys/class/video4linux/{dev_fname}/device/interface"
            ))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
            let label_is_ir = is_ir_camera_label(&raw_name) || is_ir_camera_label(&iface);
            let is_ir = if label_is_ir {
                true
            } else {
                probe_v4l2_is_ir(&path) == Some(true)
            };
            let base_label = if !iface.is_empty() && iface.len() > raw_name.len() {
                iface
            } else {
                raw_name
            };
            let label = if is_ir && !base_label.to_ascii_lowercase().contains("ir") {
                format!("{base_label} (IR)")
            } else {
                base_label
            };
            list.push(VideoDeviceInfo { path, label, is_ir });
        }
        // Đưa camera màu lên trước, camera IR xuống cuối.
        list.sort_by_key(|d| d.is_ir);
        list
    }
}

/// Camera mặc định thông minh: ưu tiên `ZALUX_CAMERA`, kế tiếp chọn camera màu (tự loại bỏ camera IR),
/// fallback `/dev/video0`.
pub fn camera_device() -> String {
    if let Ok(env_cam) = std::env::var("ZALUX_CAMERA") {
        if !env_cam.trim().is_empty() {
            return env_cam;
        }
    }
    let devs = list_video_devices();
    if let Some(color) = devs.iter().find(|d| !d.is_ir) {
        return color.path.clone();
    }
    if let Some(first) = devs.first() {
        return first.path.clone();
    }
    #[cfg(target_os = "windows")]
    {
        return "video=Integrated Camera".to_string();
    }
    #[cfg(target_os = "macos")]
    {
        return "0:none".to_string();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        "/dev/video0".to_string()
    }
}

// ---------------------------------------------------------------------------
// Camera → Annex-B theo từng Access Unit hoàn chỉnh (chống rách hình)
// ---------------------------------------------------------------------------

/// Gom các NAL H.264 từ pipe `ffmpeg` thành đúng từng **Access Unit (1 frame trọn vẹn)**
/// theo ranh giới AUD (NAL 9) / SPS (7) / PPS (8) / `first_mb_in_slice == 0` để không bao giờ
/// cắt đôi khung hình giữa 2 RTP timestamp.
#[derive(Default)]
struct AuAssembler {
    cur: Vec<u8>,
    has_vcl: bool,
}

impl AuAssembler {
    fn push_nal(&mut self, nal: &[u8]) -> Option<Vec<u8>> {
        let body = strip_prefix(nal);
        let Some(&hdr) = body.first() else {
            return None;
        };
        let ntype = hdr & 0x1f;
        let is_vcl = matches!(ntype, 1..=5);
        // Trong H.264 slice_header, bit cao nhất của byte đầu (`body[1] & 0x80`) == 1 tương ứng
        // Exp-Golomb `first_mb_in_slice == 0` (bắt đầu một frame mới).
        let is_first_slice = is_vcl && body.get(1).is_some_and(|b| (b & 0x80) != 0);
        let starts_new_au = self.has_vcl
            && (ntype == 9 || matches!(ntype, 6 | 7 | 8) || is_first_slice);

        let emitted = if starts_new_au {
            self.has_vcl = false;
            let out = std::mem::take(&mut self.cur);
            (!out.is_empty()).then_some(out)
        } else {
            None
        };

        // Không cần gửi AUD (type 9) ra mạng — chỉ dùng làm dấu phân tách frame.
        if ntype != 9 {
            self.cur.extend_from_slice(nal);
            if is_vcl {
                self.has_vcl = true;
            }
        }
        emitted
    }
}

fn au_has_key(annexb: &[u8]) -> bool {
    for nal in split_annexb_nals(annexb) {
        let body = strip_prefix(&nal);
        if let Some(&hdr) = body.first() {
            if matches!(hdr & 0x1f, 5 | 7) {
                return true;
            }
        }
    }
    false
}

/// Bật camera và đẩy H.264 độ trễ thấp lên transport (`VideoCapture::start_realtime` có IDR định kỳ mỗi 1.5s
/// để điện thoại mở hình ngay không báo kết nối yếu), đồng thời tách giải mã Self-Preview PiP sang luồng riêng
/// để không bao giờ chặn luồng gửi RTP.
pub fn start_capture_with_preview(
    core: Arc<AppCore>,
    call_id: u64,
    transport: Arc<MediaTransport>,
    stop: Arc<AtomicBool>,
    fps: u32,
) {
    std::thread::spawn(move || {
        let device = crate::call_engine::preferred_camera_device(&core.data_dir);
        eprintln!("[call] mở camera màu độ trễ thấp: {device} (640x480 @{fps}fps)");
        let capture = match VideoCapture::start_realtime(&device, 640, 480, fps) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[call] không mở được camera {device}: {e}");
                return;
            }
        };
        run_1v1_capture_loop(core, call_id, transport, stop, fps, capture, "camera");
    });
}

/// Đẩy luồng `VideoCapture` đã mở sẵn (dùng cho chia sẻ màn hình 1:1 qua Portal/PipeWire hoặc X11)
/// vào cùng đường truyền H.264/SRTP + Self-Preview PiP `1v1-local`.
pub fn start_stream_with_preview(
    core: Arc<AppCore>,
    call_id: u64,
    transport: Arc<MediaTransport>,
    stop: Arc<AtomicBool>,
    fps: u32,
    capture: VideoCapture,
    label: &'static str,
) {
    std::thread::spawn(move || {
        run_1v1_capture_loop(core, call_id, transport, stop, fps, capture, label);
    });
}

fn run_1v1_capture_loop(
    core: Arc<AppCore>,
    call_id: u64,
    transport: Arc<MediaTransport>,
    stop: Arc<AtomicBool>,
    fps: u32,
    capture: VideoCapture,
    label: &'static str,
) {
        // Tách giải mã preview cục bộ sang luồng riêng (bounded channel = 2) giống cuộc gọi nhóm
        // để không bao giờ gây trễ hay tắc đường gửi H.264 sang điện thoại.
        let (prev_tx, prev_rx) = sync_channel::<Vec<u8>>(2);
        let core_prev = core.clone();
        let stop_prev = stop.clone();
        std::thread::spawn(move || {
            let mut preview_dec = LiveVideoDecoder::new(false).ok();
            let ff_fallback = if preview_dec.is_none() {
                start_ffmpeg_mjpeg_pipe(
                    core_prev.clone(),
                    call_id,
                    None,
                    Some("1v1-local"),
                    stop_prev.clone(),
                    360,
                )
            } else {
                None
            };
            let mut last_prev = Instant::now() - Duration::from_secs(1);
            while !stop_prev.load(Ordering::Relaxed) {
                match prev_rx.recv_timeout(Duration::from_millis(120)) {
                    Ok(au) => {
                        if let Some(dec) = preview_dec.as_mut() {
                            if let Some(df) = dec.decode_rgba_scaled(&au, 360) {
                                if last_prev.elapsed() >= Duration::from_millis(40) {
                                    if let Some(seq) = store_decoded_rgba(
                                        "1v1-local",
                                        &df.rgba,
                                        df.width,
                                        df.height,
                                        "76",
                                    ) {
                                        last_prev = Instant::now();
                                        core_prev.emit(
                                            "call-local-video",
                                            json!({
                                                "call_id": call_id,
                                                "slot": "1v1-local",
                                                "seq": seq,
                                                "width": df.width,
                                                "height": df.height,
                                            }),
                                        );
                                    }
                                }
                            }
                        } else if let Some(tx) = ff_fallback.as_ref() {
                            if tx.try_send((au, false)).is_err() {
                                // giữ luồng không chặn nếu decoder chậm tạm thời
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            drop(ff_fallback);
            clear_live_frame("1v1-local");
            core_prev.emit(
                "call-local-video",
                json!({ "call_id": call_id, "slot": "1v1-local", "seq": 0, "width": 0, "height": 0 }),
            );
        });

        let t0 = Instant::now();
        let frame_step_us = 1_000_000u64 / fps.clamp(10, 30) as u64;
        let mut last_cap_us: Option<u64> = None;
        let mut key_sent = false;
        let mut tx_keys = 0u32;
        let mut asm = AuAssembler::default();
        while !stop.load(Ordering::Relaxed) {
            match capture.nals.recv_timeout(Duration::from_millis(120)) {
                Ok(nal) => {
                    if let Some(au) = asm.push_nal(&nal) {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let key = au_has_key(&au);
                        let _ = prev_tx.try_send(au.clone());
                        // Chờ khung hình khoá (IDR + SPS/PPS) đầu tiên giống cuộc gọi nhóm để điện thoại giải mã tức thì.
                        if !key && !key_sent {
                            continue;
                        }
                        let raw_us = t0.elapsed().as_micros() as u64;
                        let cap_us = smooth_capture_us(last_cap_us, raw_us, frame_step_us);
                        last_cap_us = Some(cap_us);
                        if let Err(e) = transport.send_video_annexb_at_us(&au, key, Some(cap_us)) {
                            eprintln!("[call] gửi {label} video lỗi: {e}");
                            break;
                        }
                        if key {
                            key_sent = true;
                            tx_keys += 1;
                            if tx_keys <= 3 {
                                eprintln!("[call] đã gửi 1:1 {label} keyframe #{tx_keys} len={}", au.len());
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        drop(prev_tx);
        capture.stop();
}

/// Bật camera nhóm (preview cục bộ `grp-local` ngay từ giai đoạn `calling`) và tự động đẩy Annex-B
/// vào kênh của `GroupMediaRunner` ngay khi `sink` được gắn mà không cần đóng/mở lại V4L2.
/// Dừng ngay lập tức khi `stop` (kết thúc cuộc gọi) HOẶC `cam_stop` (tắt camera / đổi thiết bị) bật `true`.
pub fn start_capture_to_with_preview(
    core: Arc<AppCore>,
    call_id: String,
    sink: Arc<Mutex<Option<SyncSender<(Vec<u8>, bool, Option<u64>)>>>>,
    stop: Arc<AtomicBool>,
    cam_stop: Arc<AtomicBool>,
    fps: u32,
) {
    std::thread::spawn(move || {
        let device = crate::call_engine::preferred_camera_device(&core.data_dir);
        eprintln!("[group] mở camera màu độ trễ thấp: {device} (640x480 @{fps}fps)");
        let capture = match VideoCapture::start_realtime(&device, 640, 480, fps) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[group] không mở được camera {device}: {e}");
                return;
            }
        };
        // Tách giải mã preview cục bộ sang luồng riêng (bounded channel = 2) để không bao giờ
        // chặn hoặc tăng độ trễ trên đường đẩy H.264 sang SFU/điện thoại.
        let (prev_tx, prev_rx) = sync_channel::<Vec<u8>>(2);
        let core_prev = core.clone();
        let cid_prev = call_id.clone();
        let stop_prev = stop.clone();
        let cam_stop_prev = cam_stop.clone();
        std::thread::spawn(move || {
            let mut preview_dec = LiveVideoDecoder::new(false).ok();
            let stop_local = Arc::new(AtomicBool::new(false));
            let ff_fallback = if preview_dec.is_none() {
                start_ffmpeg_mjpeg_pipe(
                    core_prev.clone(),
                    cid_prev.parse::<u64>().unwrap_or(0),
                    Some((cid_prev.clone(), 0)),
                    Some("grp-local"),
                    stop_local.clone(),
                    420,
                )
            } else {
                None
            };
            let mut last_prev = Instant::now() - Duration::from_secs(1);
            while !stop_prev.load(Ordering::Relaxed) && !cam_stop_prev.load(Ordering::Relaxed) {
                match prev_rx.recv_timeout(Duration::from_millis(120)) {
                    Ok(au) => {
                        if let Some(dec) = preview_dec.as_mut() {
                            if let Some(df) = dec.decode_rgba_scaled(&au, 420) {
                                if last_prev.elapsed() >= Duration::from_millis(40) {
                                    if let Some(seq) = store_decoded_rgba(
                                        "grp-local",
                                        &df.rgba,
                                        df.width,
                                        df.height,
                                        "76",
                                    ) {
                                        last_prev = Instant::now();
                                        core_prev.emit(
                                            "group-call-local-video",
                                            json!({
                                                "call_id": cid_prev,
                                                "slot": "grp-local",
                                                "seq": seq,
                                                "width": df.width,
                                                "height": df.height,
                                            }),
                                        );
                                    }
                                }
                            }
                        } else if let Some(tx) = ff_fallback.as_ref() {
                            let _ = tx.try_send((au, false));
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            stop_local.store(true, Ordering::Relaxed);
            drop(ff_fallback);
            clear_live_frame("grp-local");
            core_prev.emit(
                "group-call-local-video",
                json!({ "call_id": cid_prev, "slot": "grp-local", "seq": 0, "width": 0, "height": 0 }),
            );
        });

        let t0 = Instant::now();
        let frame_step_us = 1_000_000u64 / fps.clamp(12, 30) as u64;
        let mut last_cap_us: Option<u64> = None;
        let mut asm = AuAssembler::default();
        while !stop.load(Ordering::Relaxed) && !cam_stop.load(Ordering::Relaxed) {
            match capture.nals.recv_timeout(Duration::from_millis(120)) {
                Ok(nal) => {
                    if let Some(au) = asm.push_nal(&nal) {
                        if stop.load(Ordering::Relaxed) || cam_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let raw_us = t0.elapsed().as_micros() as u64;
                        let cap_us = smooth_capture_us(last_cap_us, raw_us, frame_step_us);
                        last_cap_us = Some(cap_us);
                        let key = au_has_key(&au);
                        let _ = prev_tx.try_send(au.clone());
                        // Đẩy thẳng lên SFU kèm timestamp chụp đã làm phẳng `cap_us` để nhịp 90 kHz mượt.
                        if let Ok(mut guard) = sink.lock() {
                            if let Some(tx) = guard.as_ref() {
                                match tx.try_send((au, key, Some(cap_us))) {
                                    Ok(()) | Err(TrySendError::Full(_)) => {}
                                    Err(TrySendError::Disconnected(_)) => {
                                        *guard = None;
                                    }
                                }
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        drop(prev_tx);
        capture.stop();
    });
}

/// Đẩy luồng H.264 Annex-B từ `VideoCapture` chia sẻ màn hình (Portal/PipeWire hoặc X11)
/// vào đúng `video_sink` của cuộc gọi nhóm kèm preview cục bộ ở slot `"grp-local"`.
pub fn start_screen_capture_to_with_preview(
    core: Arc<AppCore>,
    call_id: String,
    capture: VideoCapture,
    sink: Arc<Mutex<Option<SyncSender<(Vec<u8>, bool, Option<u64>)>>>>,
    stop: Arc<AtomicBool>,
    screen_stop: Arc<AtomicBool>,
    fps: u32,
) {
    std::thread::spawn(move || {
        let (prev_tx, prev_rx) = sync_channel::<Vec<u8>>(2);
        let core_prev = core.clone();
        let cid_prev = call_id.clone();
        let stop_prev = stop.clone();
        let scr_stop_prev = screen_stop.clone();
        std::thread::spawn(move || {
            let mut preview_dec = LiveVideoDecoder::new(false).ok();
            let mut last_prev = Instant::now() - Duration::from_secs(1);
            while !stop_prev.load(Ordering::Relaxed) && !scr_stop_prev.load(Ordering::Relaxed) {
                match prev_rx.recv_timeout(Duration::from_millis(120)) {
                    Ok(au) => {
                        if let Some(dec) = preview_dec.as_mut() {
                            if let Some(df) = dec.decode_rgba_scaled(&au, 640) {
                                if last_prev.elapsed() >= Duration::from_millis(60) {
                                    if let Some(seq) = store_decoded_rgba(
                                        "grp-local",
                                        &df.rgba,
                                        df.width,
                                        df.height,
                                        "78",
                                    ) {
                                        last_prev = Instant::now();
                                        core_prev.emit(
                                            "group-call-local-video",
                                            json!({
                                                "call_id": cid_prev,
                                                "slot": "grp-local",
                                                "seq": seq,
                                                "width": df.width,
                                                "height": df.height,
                                            }),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            clear_live_frame("grp-local");
            core_prev.emit(
                "group-call-local-video",
                json!({ "call_id": cid_prev, "slot": "grp-local", "seq": 0, "width": 0, "height": 0 }),
            );
        });

        let t0 = Instant::now();
        let frame_step_us = 1_000_000u64 / fps.clamp(8, 30) as u64;
        let mut last_cap_us: Option<u64> = None;
        let mut asm = AuAssembler::default();
        while !stop.load(Ordering::Relaxed) && !screen_stop.load(Ordering::Relaxed) {
            match capture.nals.recv_timeout(Duration::from_millis(120)) {
                Ok(nal) => {
                    if let Some(au) = asm.push_nal(&nal) {
                        if stop.load(Ordering::Relaxed) || screen_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let raw_us = t0.elapsed().as_micros() as u64;
                        let cap_us = smooth_capture_us(last_cap_us, raw_us, frame_step_us);
                        last_cap_us = Some(cap_us);
                        let key = au_has_key(&au);
                        let _ = prev_tx.try_send(au.clone());
                        if let Ok(mut guard) = sink.lock() {
                            if let Some(tx) = guard.as_ref() {
                                match tx.try_send((au, key, Some(cap_us))) {
                                    Ok(()) | Err(TrySendError::Full(_)) => {}
                                    Err(TrySendError::Disconnected(_)) => {
                                        *guard = None;
                                    }
                                }
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        drop(prev_tx);
        capture.stop();
    });
}

/// Giữ timestamp chụp (µs) bám sát thời gian thực `raw_us` của webcam (hỗ trợ cả camera VFR
/// 10–30 fps mà không bị nhảy cóc đồng hồ 90 kHz), chỉ tách tối thiểu `min_step_us` (15 ms) nếu
/// 2 frame ra dính nhau trong cùng một lần `read()` từ pipe `ffmpeg`.
fn smooth_capture_us(prev_us: Option<u64>, raw_us: u64, _frame_step_us: u64) -> u64 {
    const MIN_FRAME_GAP_US: u64 = 15_000;
    let Some(prev) = prev_us else {
        return raw_us;
    };
    let floor_us = prev.saturating_add(MIN_FRAME_GAP_US);
    if raw_us < floor_us {
        floor_us
    } else {
        raw_us
    }
}

// ---------------------------------------------------------------------------
// H.264 / HEVC nhận → LiveVideoDecoder (0-frame delay) → JPEG kèm (w, h) cho UI
// ---------------------------------------------------------------------------

/// Khởi động bộ giải mã H.264/HEVC độ trễ 0 frame (`LiveVideoDecoder` libavcodec/libswscale,
/// fallback ffmpeg `-fflags nobuffer`) phát `call-video` kèm kích thước thật `(width, height)`.
pub fn start_video_pipe(
    core: Arc<AppCore>,
    call_id: u64,
    stop: Arc<AtomicBool>,
) -> Option<SyncSender<(Vec<u8>, bool)>> {
    video_pipe_with_id(core, call_id, None, stop)
}

/// Như [`start_video_pipe`] nhưng phát `group-call-video` kèm `ssrc` + `(width, height)`.
pub fn start_video_pipe_ssrc(
    core: Arc<AppCore>,
    call_id: String,
    ssrc: u32,
    stop: Arc<AtomicBool>,
) -> Option<SyncSender<(Vec<u8>, bool)>> {
    let id: u64 = call_id.parse().unwrap_or(0);
    video_pipe_with_id(core, id, Some((call_id, ssrc)), stop)
}

fn video_pipe_with_id(
    core: Arc<AppCore>,
    call_id: u64,
    extra: Option<(String, u32)>,
    stop: Arc<AtomicBool>,
) -> Option<SyncSender<(Vec<u8>, bool)>> {
    // Ưu tiên `LiveVideoDecoder` FFI (`libavcodec` + `libswscale`, 0-frame buffering,
    // an toàn stride 64-byte cho mobile dọc 360x640, tự chuyển H.264 ↔ HEVC).
    if let Ok(initial_dec) = LiveVideoDecoder::new(false) {
        let (tx, rx) = sync_channel::<(Vec<u8>, bool)>(32);
        // 1-1 / share màn hình giải mã tới Full HD 1920px để chữ sắc nét;
        // gọi nhóm nhiều ô giữ 960px để tiết kiệm CPU/VRAM.
        let max_dim: u32 = if extra.is_some() { 960 } else { 1920 };
        std::thread::spawn(move || {
            let mut dec = initial_dec;
            let mut last = Instant::now() - Duration::from_secs(1);
            while !stop.load(Ordering::Relaxed) {
                let Ok((annexb, hevc)) = rx.recv_timeout(Duration::from_millis(200)) else {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    continue;
                };
                if dec.is_hevc() != hevc {
                    if let Ok(next) = LiveVideoDecoder::new(hevc) {
                        dec = next;
                    }
                }
                let Some(df) = dec.decode_rgba_scaled(&annexb, max_dim) else {
                    continue;
                };
                // Giới hạn ~30 fps (33ms) — trên Linux lưu thẳng RGB 0ms, không nén JPEG.
                if last.elapsed() < Duration::from_millis(33) {
                    continue;
                }
                last = Instant::now();
                if let Some((cid, ssrc)) = &extra {
                    let slot = format!("grp-{ssrc}");
                    let Some(s) = store_decoded_rgba(&slot, &df.rgba, df.width, df.height, "80") else {
                        continue;
                    };
                    core.emit(
                        "group-call-video",
                        json!({
                            "call_id": cid,
                            "ssrc": ssrc,
                            "slot": slot,
                            "seq": s,
                            "width": df.width,
                            "height": df.height,
                        }),
                    );
                } else {
                    let Some(s) = store_decoded_rgba("1v1-peer", &df.rgba, df.width, df.height, "80") else {
                        continue;
                    };
                    core.emit(
                        "call-video",
                        json!({
                            "call_id": call_id,
                            "slot": "1v1-peer",
                            "seq": s,
                            "width": df.width,
                            "height": df.height,
                        }),
                    );
                }
            }
        });
        return Some(tx);
    }

    // Fallback đa nền tảng (Windows / máy chưa có `libavcodec` động): dùng `ffmpeg` với
    // cờ tương thích FFmpeg 6/7/8/9 (`-flags low_delay -threads 1 -probesize 4096`, KHÔNG dùng
    // `-fflags nobuffer` vốn khiến FFmpeg 7+ vứt khung đầu, bắt buộc `-pix_fmt yuvj420p -strict -1`
    // để MJPEG không chết với `exit=234` trên YUV limited range) và tự chuyển `h264` ↔ `hevc`.
    let ff_bin = zalo_media::video::ffmpeg_executable();
    crate::call_engine::log_call(
        &core,
        format!(
            "[call-video] fallback ffmpeg mjpeg decoder (bin={})",
            ff_bin.display()
        ),
    );
    let max_dim: u32 = if extra.is_some() { 960 } else { 1280 };
    start_ffmpeg_mjpeg_pipe(core, call_id, extra, None, stop, max_dim)
}

/// Kiểm tra một Access Unit Annex-B có chứa keyframe kèm parameter sets hợp lệ để khởi động
/// sạch bộ giải mã `ffmpeg` (tránh bơm P-frame thiếu SPS/PPS làm `ffmpeg -probesize 4096` lỗi).
pub(crate) fn annexb_has_decodable_keyframe(annexb: &[u8], hevc: bool) -> bool {
    let mut has_key = false;
    let mut has_sps = false;
    let mut has_pps = false;
    let mut has_vps = !hevc;
    for nal in split_annexb_nals(annexb) {
        let body = strip_prefix(&nal);
        let Some(&hdr) = body.first() else {
            continue;
        };
        if hevc {
            match (hdr >> 1) & 0x3f {
                16..=21 => has_key = true,
                32 => has_vps = true,
                33 => has_sps = true,
                34 => has_pps = true,
                _ => {}
            }
        } else {
            match hdr & 0x1f {
                5 => has_key = true,
                7 => has_sps = true,
                8 => has_pps = true,
                _ => {}
            }
        }
    }
    has_key && has_vps && has_sps && has_pps
}

/// Rút các parameter-set NAL (`SPS+PPS` cho H.264 hoặc `VPS+SPS+PPS` cho HEVC) từ một Access Unit
/// Annex-B để bơm lại khi cần khởi động lại `ffmpeg` decoder mà chưa gặp keyframe mới (#109).
pub(crate) fn extract_annexb_param_sets(annexb: &[u8], hevc: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in split_annexb_nals(annexb) {
        let body = strip_prefix(&nal);
        let Some(&hdr) = body.first() else {
            continue;
        };
        let is_param = if hevc {
            matches!((hdr >> 1) & 0x3f, 32..=34)
        } else {
            matches!(hdr & 0x1f, 7 | 8)
        };
        if is_param {
            out.extend_from_slice(&nal);
        }
    }
    out
}

/// Tham số `ffmpeg` giải mã luồng Annex-B (`h264` hoặc `hevc`) ra luồng JPEG nối tiếp độ trễ thấp,
/// tương thích cả FFmpeg 6, 7, 8, 9 trên Windows/macOS/Linux.
/// Dùng `setpts=N` + `-fps_mode vfr` thay vì `-fps_mode passthrough` vì luồng Annex-B thô không có
/// timestamp container — FFmpeg 7/8 sẽ báo `[mjpeg] Invalid pts (0) <= last (0)` và thoát sau khung 1 (#109).
pub(crate) fn ffmpeg_mjpeg_decode_args(hevc: bool, max_dim: u32) -> Vec<String> {
    let codec_fmt = if hevc { "hevc" } else { "h264" };
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-flags".into(),
        "low_delay".into(),
        "-threads".into(),
        "1".into(),
        "-probesize".into(),
        "4096".into(),
        "-analyzeduration".into(),
        "0".into(),
        "-f".into(),
        codec_fmt.into(),
        "-i".into(),
        "-".into(),
        "-fps_mode".into(),
        "vfr".into(),
    ];
    if max_dim > 0 {
        args.push("-vf".into());
        args.push(format!(
            "setpts=N,scale='min({max_dim},iw)':'min({max_dim},ih)':force_original_aspect_ratio=decrease,format=yuvj420p"
        ));
    } else {
        args.push("-vf".into());
        args.push("setpts=N,format=yuvj420p".into());
    }
    args.extend([
        "-strict".into(),
        "-1".into(),
        "-f".into(),
        "image2pipe".into(),
        "-vcodec".into(),
        "mjpeg".into(),
        "-q:v".into(),
        "5".into(),
        "-flush_packets".into(),
        "1".into(),
        "-".into(),
    ]);
    args
}

fn spawn_ffmpeg_mjpeg_worker(
    hevc: bool,
    max_dim: u32,
    core: Arc<AppCore>,
    call_id: u64,
    extra: Option<(String, u32)>,
    local_slot: Option<&'static str>,
    stop: Arc<AtomicBool>,
) -> Option<(std::process::ChildStdin, Arc<AtomicBool>)> {
    let ff_bin = zalo_media::video::ffmpeg_executable();
    let codec_label = if hevc { "hevc" } else { "h264" };
    let mut ff_cmd = Command::new(&ff_bin);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        ff_cmd.creation_flags(0x0800_0000);
    }
    let args = ffmpeg_mjpeg_decode_args(hevc, max_dim);
    let mut child = match ff_cmd
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => {
            crate::call_engine::log_call(
                &core,
                format!(
                    "[call-video] spawned ffmpeg decoder ({codec_label}, bin={}, slot={})",
                    ff_bin.display(),
                    local_slot.unwrap_or("remote")
                ),
            );
            c
        }
        Err(e) => {
            crate::call_engine::log_call(
                &core,
                format!(
                    "[call-video] không khởi chạy được ffmpeg decoder ({codec_label}, bin={}): {e}",
                    ff_bin.display()
                ),
            );
            return None;
        }
    };
    let stdin = child.stdin.take()?;
    let mut stdout = child.stdout.take()?;
    let stderr = child.stderr.take();
    let worker_stop = Arc::new(AtomicBool::new(false));
    let worker_stop_rd = worker_stop.clone();

    if let Some(mut err_pipe) = stderr {
        let core_err = core.clone();
        std::thread::spawn(move || {
            let mut msg = String::new();
            let _ = err_pipe.read_to_string(&mut msg);
            let trimmed = msg.trim();
            if !trimmed.is_empty() {
                let preview: String = trimmed.chars().take(600).collect();
                crate::call_engine::log_call(
                    &core_err,
                    format!("[call-video] ffmpeg stderr ({codec_label}): {preview}"),
                );
            }
        });
    }

    std::thread::spawn(move || {
        let mut acc: Vec<u8> = Vec::new();
        let mut buf = [0u8; 16384];
        let mut last = Instant::now() - Duration::from_secs(1);
        let mut logged_first = false;
        while !stop.load(Ordering::Relaxed) && !worker_stop_rd.load(Ordering::Relaxed) {
            let n = match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            acc.extend_from_slice(&buf[..n]);
            loop {
                let Some(soi) = acc.windows(2).position(|w| w == [0xFF, 0xD8]) else {
                    if acc.len() > 1 {
                        acc.drain(..acc.len() - 1);
                    }
                    break;
                };
                if soi > 0 {
                    acc.drain(..soi);
                }
                let Some(eoi) = acc[2..].windows(2).position(|w| w == [0xFF, 0xD9]).map(|p| p + 2) else {
                    break;
                };
                let end = eoi + 2;
                let frame = acc[..end].to_vec();
                acc.drain(..end);
                if last.elapsed() < Duration::from_millis(33) {
                    continue;
                }
                last = Instant::now();
                let (w, h) = jpeg_dimensions(&frame);
                if !logged_first {
                    logged_first = true;
                    crate::call_engine::log_call(
                        &core,
                        format!(
                            "[call-video] ffmpeg decoded first frame ({codec_label}, slot={}) {}x{} bytes={}",
                            local_slot.unwrap_or("remote"),
                            w,
                            h,
                            frame.len()
                        ),
                    );
                }
                if let Some(slot) = local_slot {
                    let seq = store_live_frame(slot, w, h, frame);
                    if let Some((cid, _)) = &extra {
                        core.emit(
                            "group-call-local-video",
                            json!({
                                "call_id": cid,
                                "slot": slot,
                                "seq": seq,
                                "width": w,
                                "height": h,
                            }),
                        );
                    } else {
                        core.emit(
                            "call-local-video",
                            json!({
                                "call_id": call_id,
                                "slot": slot,
                                "seq": seq,
                                "width": w,
                                "height": h,
                            }),
                        );
                    }
                } else if let Some((cid, ssrc)) = &extra {
                    let slot = format!("grp-{ssrc}");
                    let seq = store_live_frame(&slot, w, h, frame);
                    core.emit(
                        "group-call-video",
                        json!({
                            "call_id": cid,
                            "ssrc": ssrc,
                            "slot": slot,
                            "seq": seq,
                            "width": w,
                            "height": h,
                        }),
                    );
                } else {
                    let seq = store_live_frame("1v1-peer", w, h, frame);
                    core.emit(
                        "call-video",
                        json!({
                            "call_id": call_id,
                            "slot": "1v1-peer",
                            "seq": seq,
                            "width": w,
                            "height": h,
                        }),
                    );
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    });

    Some((stdin, worker_stop))
}

fn start_ffmpeg_mjpeg_pipe(
    core: Arc<AppCore>,
    call_id: u64,
    extra: Option<(String, u32)>,
    local_slot: Option<&'static str>,
    stop: Arc<AtomicBool>,
    max_dim: u32,
) -> Option<SyncSender<(Vec<u8>, bool)>> {
    let (tx, rx) = sync_channel::<(Vec<u8>, bool)>(24);
    std::thread::spawn(move || {
        let mut active: Option<(bool, std::process::ChildStdin, Arc<AtomicBool>)> = None;
        let mut skipped_pre_key: u32 = 0;
        let mut last_spawn_fail: Option<Instant> = None;
        let mut last_param_sets: Option<(bool, Vec<u8>)> = None;
        while !stop.load(Ordering::Relaxed) {
            let (data, hevc) = match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(item) => item,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let frame_params = extract_annexb_param_sets(&data, hevc);
            if !frame_params.is_empty() {
                last_param_sets = Some((hevc, frame_params.clone()));
            }
            let need_spawn = match active.as_ref() {
                Some((cur_hevc, _, _)) => *cur_hevc != hevc,
                None => true,
            };
            let mut prepend_params = false;
            if need_spawn {
                // Chờ đúng keyframe (SPS+PPS+IDR hoặc VPS+SPS+PPS+IRAP) trước khi khởi động `ffmpeg`
                // để tránh bơm P-frame rác làm `ffmpeg -probesize 4096` lỗi hoặc kẹt đầu luồng.
                // Nếu quá 30 khung vẫn không thấy keyframe (vd nguồn intra-refresh), vẫn thử mở
                // và bơm lại SPS/PPS đã lưu để tránh lỗi `non-existing PPS 0 referenced` (#109).
                if !annexb_has_decodable_keyframe(&data, hevc) && skipped_pre_key < 30 {
                    skipped_pre_key += 1;
                    continue;
                }
                if last_spawn_fail.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
                    continue;
                }
                if let Some((_, old_stdin, old_stop)) = active.take() {
                    old_stop.store(true, Ordering::Relaxed);
                    drop(old_stdin);
                }
                if let Some((stdin, wstop)) = spawn_ffmpeg_mjpeg_worker(
                    hevc,
                    max_dim,
                    core.clone(),
                    call_id,
                    extra.clone(),
                    local_slot,
                    stop.clone(),
                ) {
                    skipped_pre_key = 0;
                    last_spawn_fail = None;
                    prepend_params = frame_params.is_empty();
                    active = Some((hevc, stdin, wstop));
                } else {
                    // Không thoát vĩnh viễn luồng decode — giãn 3s để thử hồi phục nếu có keyframe mới.
                    last_spawn_fail = Some(Instant::now());
                    continue;
                }
            }
            if let Some((_, stdin, wstop)) = active.as_mut() {
                let mut write_ok = true;
                if prepend_params {
                    if let Some((ps_hevc, ps_bytes)) = last_param_sets.as_ref() {
                        if *ps_hevc == hevc && !ps_bytes.is_empty() {
                            write_ok = stdin.write_all(ps_bytes).is_ok();
                        }
                    }
                }
                if !write_ok || stdin.write_all(&data).is_err() || stdin.flush().is_err() {
                    crate::call_engine::log_call(
                        &core,
                        format!(
                            "[call-video] ffmpeg stdin broken pipe (slot={}) -> đợi keyframe để khởi động lại",
                            local_slot.unwrap_or("remote")
                        ),
                    );
                    wstop.store(true, Ordering::Relaxed);
                    active = None;
                    skipped_pre_key = 0;
                }
            }
        }
        if let Some((_, old_stdin, old_stop)) = active.take() {
            old_stop.store(true, Ordering::Relaxed);
            drop(old_stdin);
        }
    });
    Some(tx)
}

// ---------------------------------------------------------------------------
// Ghép gói RTP H.264 thành Annex-B (ZRTC + FU-A + STAP-A)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct H264Assembler {
    pending: BTreeMap<u32, PendingUnit>,
    last_ts: Option<u32>,
    last_sps: Vec<u8>,
    last_pps: Vec<u8>,
    last_hevc_vps: Vec<u8>,
    last_hevc_sps: Vec<u8>,
    last_hevc_pps: Vec<u8>,
    last_emitted_idx: Option<u64>,
    /// Các `ext_seq` đã xác nhận là gói `PT 100` (stats/probe) dùng chung không gian seq video,
    /// giúp `is_contiguous` không vứt nguyên khung share màn hình lớn khi `PT 100` xen giữa.
    skipped_seqs: BTreeSet<u64>,
}

#[derive(Default)]
struct PendingUnit {
    packets: BTreeMap<u64, RtpPacket>,
    has_marker: bool,
}

pub struct VideoFrame {
    pub annexb: Vec<u8>,
    pub key: bool,
    pub hevc: bool,
}

fn is_zrtc_fragment(p: &[u8]) -> bool {
    p.len() >= 2 && p[0] == 0x1c && (p[1] & 0x3f) == 0
}

fn is_continuation_fragment(p: &[u8]) -> bool {
    if is_zrtc_fragment(p) {
        return (p[1] & 0x80) == 0;
    }
    p.len() >= 2 && (p[0] & 0x1f) == 28 && (p[1] & 0x80) == 0
}

/// Kiểm tra mảnh đầu/cuối của một unit đã khép kín chưa: nếu gói đầu là mảnh bắt đầu
/// (`1c 80` ZRTC hoặc FU-A Start) thì gói cuối BẮT BUỘC phải mang cờ kết thúc (`0x40`),
/// tránh xuất nửa frame bị cụt vào `libavcodec` gây lỗi macroblock / rách hình.
fn has_valid_fragment_end(first: &[u8], last: &[u8]) -> bool {
    if is_zrtc_fragment(first) {
        return is_zrtc_fragment(last) && (last[1] & 0x40) != 0;
    }
    if first.len() >= 2 && (first[0] & 0x1f) == 28 && (first[1] & 0x80) != 0 {
        return last.len() >= 2 && (last[0] & 0x1f) == 28 && (last[1] & 0x40) != 0;
    }
    true
}

impl H264Assembler {
    /// Ghi nhận 1 `ext_seq` thuộc gói non-media (`PT 100`) xen trong không gian `video_seq`.
    pub fn note_skipped_seq(&mut self, idx: u64) {
        self.skipped_seqs.insert(idx);
        while self.skipped_seqs.len() > 256 {
            let Some(&oldest) = self.skipped_seqs.iter().next() else {
                break;
            };
            self.skipped_seqs.remove(&oldest);
        }
    }

    /// Xoá buffer khung hình đang ghép dở (khi đối phương bật/tắt share màn hình hoặc đổi luồng).
    pub fn reset(&mut self) {
        self.pending.clear();
        self.last_ts = None;
        self.last_emitted_idx = None;
        self.skipped_seqs.clear();
    }

    fn is_unit_contiguous(&self, u: &PendingUnit) -> bool {
        let Some(&min_i) = u.packets.keys().next() else {
            return false;
        };
        let Some(&max_i) = u.packets.keys().next_back() else {
            return false;
        };
        let span = max_i.saturating_sub(min_i) + 1;
        let len = u.packets.len() as u64;
        if span == len {
            return true;
        }
        let missing = span.saturating_sub(len);
        if missing > 8 || self.skipped_seqs.is_empty() {
            return false;
        }
        (min_i..=max_i).all(|s| u.packets.contains_key(&s) || self.skipped_seqs.contains(&s))
    }

    pub fn push(&mut self, pkt: RtpPacket, roc: u32) -> (Vec<VideoFrame>, bool) {
        let (out, gap, _) = self.push_with_loss(pkt, roc);
        (out, gap)
    }

    /// Như [`Self::push`] nhưng tách riêng cờ `frame_lost`: chỉ `true` khi có khung thực sự
    /// bị rơi/cụt mảnh (không bật khi chỉ nhảy 1 seq vô hại do gói stats PT 100 chen giữa).
    pub fn push_with_loss(&mut self, pkt: RtpPacket, roc: u32) -> (Vec<VideoFrame>, bool, bool) {
        let idx = ((roc as u64) << 16) | (pkt.seq as u64);
        let ts = pkt.timestamp;
        // Zavi SFU không set marker bit trên phần lớn gói video (log thực:
        // pt=98 marker=false cho cả frame). Khi timestamp đổi, frame cũ đã kết
        // thúc theo thời gian → coi như đủ, không chờ marker nữa.
        if self.last_ts.is_some_and(|prev| prev != ts) {
            for (&old_ts, unit) in self.pending.iter_mut() {
                if old_ts != ts {
                    unit.has_marker = true;
                }
            }
        }
        self.last_ts = Some(ts);
        let is_end_frag = (is_zrtc_fragment(&pkt.payload) && (pkt.payload[1] & 0x40) != 0)
            || (pkt.payload.len() >= 2
                && (pkt.payload[0] & 0x1f) == 28
                && (pkt.payload[1] & 0x40) != 0);
        {
            let unit = self.pending.entry(ts).or_default();
            if pkt.marker || is_end_frag {
                unit.has_marker = true;
            }
            unit.packets.insert(idx, pkt);
        }

        let mut out = Vec::new();
        let mut gap = false;
        let mut frame_lost = false;
        loop {
            let ready = self
                .pending
                .iter()
                .filter_map(|(&uts, u)| {
                    if !u.has_marker || u.packets.is_empty() {
                        return None;
                    }
                    let min_i = *u.packets.keys().next()?;
                    let contiguous = self.is_unit_contiguous(u);
                    let first = u.packets.values().next()?;
                    let last = u.packets.values().next_back()?;
                    if contiguous
                        && !is_continuation_fragment(&first.payload)
                        && has_valid_fragment_end(&first.payload, &last.payload)
                    {
                        Some((min_i, uts))
                    } else {
                        None
                    }
                })
                .min_by_key(|&(min_i, _)| min_i)
                .map(|(_, uts)| uts);
            let Some(uts) = ready else { break };
            if let Some(unit) = self.pending.remove(&uts) {
                let min_i = unit.packets.keys().next().copied().unwrap_or(0);
                let prev_emitted = self.last_emitted_idx;
                let mut emitted_key = false;
                if let Some((frame, unit_gap)) = self.assemble(unit, true) {
                    gap |= unit_gap;
                    if let Some(f) = frame {
                        emitted_key = f.key;
                        // Nhảy >= 2 seq (không phải 1 gói stats PT 100 xen giữa) trên delta frame
                        // → có ít nhất 1 gói video đã mất trên mạng.
                        if !f.key && prev_emitted.is_some_and(|p| min_i > p + 2) {
                            frame_lost = true;
                        }
                        out.push(f);
                    } else if unit_gap {
                        frame_lost = true;
                    }
                }
                let stale: Vec<u32> = self
                    .pending
                    .iter()
                    .filter_map(|(&old_ts, old)| {
                        let old_max = *old.packets.keys().next_back()?;
                        if emitted_key && old_max < min_i {
                            Some(old_ts)
                        } else if min_i > old_max.saturating_add(2) {
                            Some(old_ts)
                        } else {
                            None
                        }
                    })
                    .collect();
                for old_ts in stale {
                    if let Some(old) = self.pending.remove(&old_ts) {
                        let _ = self.assemble(old, false);
                        if !emitted_key {
                            gap = true;
                            frame_lost = true;
                        }
                    }
                }
            }
        }
        while self.pending.len() > 4 {
            let Some(oldest) = self
                .pending
                .iter()
                .filter_map(|(&uts, u)| u.packets.keys().next().map(|&m| (m, uts)))
                .min_by_key(|&(m, _)| m)
                .map(|(_, uts)| uts)
            else {
                break;
            };
            if let Some(unit) = self.pending.remove(&oldest) {
                gap = true;
                frame_lost = true;
                if let Some((Some(f), _)) = self.assemble(unit, false) {
                    out.push(f);
                }
            }
        }
        (out, gap, frame_lost)
    }

    fn assemble(&mut self, unit: PendingUnit, complete: bool) -> Option<(Option<VideoFrame>, bool)> {
        let min_i = *unit.packets.keys().next()?;
        let max_i = *unit.packets.keys().next_back()?;
        let contiguous = self.is_unit_contiguous(&unit);
        let first = unit.packets.values().next()?;
        let last = unit.packets.values().next_back()?;
        let is_hevc = matches!(first.payload_type, PT_HEVC | PT_HEVC_PARAM);
        let valid_start = !is_continuation_fragment(&first.payload);
        let valid_end = has_valid_fragment_end(&first.payload, &last.payload);
        let mut seq_gap = !complete || !contiguous || !valid_start || !valid_end;
        if let Some(prev) = self.last_emitted_idx {
            if min_i > prev + 1 {
                seq_gap = true;
            }
        }
        self.last_emitted_idx = Some(self.last_emitted_idx.map_or(max_i, |p| p.max(max_i)));

        let mut raw = Vec::new();
        for pkt in unit.packets.into_values() {
            append_payload(&mut raw, &pkt.payload);
            if raw.len() > 2 * 1024 * 1024 {
                return Some((None, true));
            }
        }
        if raw.is_empty() {
            return Some((None, seq_gap));
        }
        if is_hevc {
            self.cache_hevc_param_sets(&raw);
        } else {
            self.cache_param_sets(&raw);
        }
        if !contiguous || !valid_start || !valid_end || !complete {
            return Some((None, true));
        }
        let frame = if is_hevc {
            self.build_hevc_frame(&raw)
        } else {
            self.build_frame(&raw)
        };
        let need_pli = match &frame {
            Some(f) if f.key => false,
            _ => seq_gap,
        };
        Some((frame, need_pli))
    }

    fn cache_param_sets(&mut self, annexb: &[u8]) {
        for nal in split_annexb_nals(annexb) {
            if let Some(&hdr) = strip_prefix(&nal).first() {
                match hdr & 0x1f {
                    7 => self.last_sps = nal,
                    8 => self.last_pps = nal,
                    _ => {}
                }
            }
        }
    }

    fn cache_hevc_param_sets(&mut self, annexb: &[u8]) {
        for nal in split_annexb_nals(annexb) {
            if let Some(&hdr) = strip_prefix(&nal).first() {
                match (hdr >> 1) & 0x3f {
                    32 => self.last_hevc_vps = nal,
                    33 => self.last_hevc_sps = nal,
                    34 => self.last_hevc_pps = nal,
                    _ => {}
                }
            }
        }
    }

    fn build_hevc_frame(&self, raw: &[u8]) -> Option<VideoFrame> {
        let mut has_vcl = false;
        let mut has_irap = false;
        let mut has_vps = false;
        let mut has_sps = false;
        let mut has_pps = false;
        let mut nals = Vec::new();
        for nal in split_annexb_nals(raw) {
            let body = strip_prefix(&nal);
            let Some(&hdr) = body.first() else { continue };
            match (hdr >> 1) & 0x3f {
                16..=21 => {
                    has_vcl = true;
                    has_irap = true;
                }
                0..=9 => has_vcl = true,
                32 => has_vps = true,
                33 => has_sps = true,
                34 => has_pps = true,
                _ => {}
            }
            nals.push(nal);
        }
        if !has_vcl {
            return None;
        }
        let mut annexb = Vec::new();
        if has_irap {
            if !has_vps && !self.last_hevc_vps.is_empty() {
                annexb.extend_from_slice(&self.last_hevc_vps);
            }
            if !has_sps && !self.last_hevc_sps.is_empty() {
                annexb.extend_from_slice(&self.last_hevc_sps);
            }
            if !has_pps && !self.last_hevc_pps.is_empty() {
                annexb.extend_from_slice(&self.last_hevc_pps);
            }
        }
        for nal in nals {
            annexb.extend_from_slice(&nal);
        }
        Some(VideoFrame {
            annexb,
            key: has_irap,
            hevc: true,
        })
    }

    fn build_frame(&self, raw: &[u8]) -> Option<VideoFrame> {
        let mut has_vcl = false;
        let mut has_idr = false;
        let mut has_sps = false;
        let mut has_pps = false;
        let mut nals = Vec::new();
        for nal in split_annexb_nals(raw) {
            let body = strip_prefix(&nal);
            let Some(&hdr) = body.first() else { continue };
            let ntype = hdr & 0x1f;
            // Bỏ NAL SVC để decoder H.264 chuẩn không từ chối.
            if matches!(ntype, 14 | 15 | 20) {
                continue;
            }
            match ntype {
                5 => {
                    has_vcl = true;
                    has_idr = true;
                }
                1..=4 => has_vcl = true,
                7 => has_sps = true,
                8 => has_pps = true,
                _ => {}
            }
            nals.push(nal);
        }
        if !has_vcl {
            return None;
        }
        let mut annexb = Vec::new();
        if has_idr {
            if !has_sps && !self.last_sps.is_empty() {
                annexb.extend_from_slice(&self.last_sps);
            }
            if !has_pps && !self.last_pps.is_empty() {
                annexb.extend_from_slice(&self.last_pps);
            }
        }
        for nal in nals {
            annexb.extend_from_slice(&nal);
        }
        Some(VideoFrame {
            annexb,
            key: has_idr,
            hevc: false,
        })
    }
}

fn append_payload(cur: &mut Vec<u8>, payload: &[u8]) {
    if payload.is_empty() {
        return;
    }
    if is_zrtc_fragment(payload) {
        let start = (payload[1] & 0x80) != 0;
        let body = &payload[2..];
        if body.is_empty() {
            return;
        }
        if start {
            if body.starts_with(&[0, 0, 0, 1]) || body.starts_with(&[0, 0, 1]) {
                cur.extend_from_slice(body);
            } else {
                cur.extend_from_slice(&[0, 0, 0, 1]);
                cur.extend_from_slice(body);
            }
        } else if !cur.is_empty() {
            cur.extend_from_slice(body);
        }
        return;
    }
    if payload.starts_with(&[0, 0, 0, 1]) || payload.starts_with(&[0, 0, 1]) {
        cur.extend_from_slice(payload);
        return;
    }
    let ntype = payload[0] & 0x1f;
    match ntype {
        28 if payload.len() >= 2 => {
            let fu = payload[1];
            let start = (fu & 0x80) != 0;
            let inner = fu & 0x1f;
            let body = &payload[2..];
            if start {
                if body.starts_with(&[0, 0, 0, 1]) || body.starts_with(&[0, 0, 1]) {
                    cur.extend_from_slice(body);
                } else {
                    cur.extend_from_slice(&[0, 0, 0, 1, (payload[0] & 0xe0) | inner]);
                    cur.extend_from_slice(body);
                }
            } else if !cur.is_empty() {
                cur.extend_from_slice(body);
            }
        }
        24 if payload.len() >= 3 => {
            let mut pos = 1;
            while pos + 2 <= payload.len() {
                let len = u16::from_be_bytes([payload[pos], payload[pos + 1]]) as usize;
                pos += 2;
                if len == 0 || pos + len > payload.len() {
                    break;
                }
                let nal = &payload[pos..pos + len];
                pos += len;
                cur.extend_from_slice(&[0, 0, 0, 1]);
                cur.extend_from_slice(nal);
            }
        }
        1..=23 => {
            cur.extend_from_slice(&[0, 0, 0, 1]);
            cur.extend_from_slice(payload);
        }
        _ => {}
    }
}

fn strip_prefix(nal: &[u8]) -> &[u8] {
    if nal.starts_with(&[0, 0, 0, 1]) {
        &nal[4..]
    } else if nal.starts_with(&[0, 0, 1]) {
        &nal[3..]
    } else {
        nal
    }
}

fn split_annexb_nals(buf: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            let s = if i > 0 && buf[i - 1] == 0 { i - 1 } else { i };
            starts.push(s);
            i = if buf[s + 2] == 1 { s + 3 } else { s + 4 };
        } else {
            i += 1;
        }
    }
    if starts.is_empty() {
        return if buf.is_empty() {
            Vec::new()
        } else {
            let mut single = vec![0, 0, 0, 1];
            single.extend_from_slice(buf);
            vec![single]
        };
    }
    let mut out = Vec::with_capacity(starts.len());
    for (idx, &start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(buf.len());
        if end > start {
            out.push(buf[start..end].to_vec());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ir_camera_label_detection_matches_zalux_rules() {
        assert!(is_ir_camera_label("Integrated IR Camera"));
        assert!(is_ir_camera_label("Intel RealSense Depth Camera"));
        assert!(is_ir_camera_label("Windows Hello Camera"));
        assert!(is_ir_camera_label("USB2.0 FHD UVC WebCam: USB2.0 I"));
        assert!(is_ir_camera_label("Infrared Sensor"));
        assert!(!is_ir_camera_label("USB2.0 FHD UVC WebCam: USB2.0 F"));
        assert!(!is_ir_camera_label("Logitech C920 HD Pro Webcam"));
        assert!(!is_ir_camera_label("Integrated Webcam"));
    }

    #[test]
    fn rgba_to_jpeg_preserves_full_rgb_color() {
        // Ảnh 16x16 màu đỏ tươi RGBA — đảm bảo JPEG đầu ra giữ nguyên 3 kênh RGB, không bị đen trắng.
        let mut rgba = Vec::with_capacity(16 * 16 * 4);
        for _ in 0..(16 * 16) {
            rgba.extend_from_slice(&[240, 24, 24, 255]);
        }
        let jpg = rgba_to_jpeg(&rgba, 16, 16, "85").expect("jpeg encoded");
        let decoded = image::load_from_memory(&jpg).expect("jpeg decoded").to_rgb8();
        let px = decoded.get_pixel(8, 8);
        assert!(px[0] > 200 && px[1] < 60 && px[2] < 60, "expected red RGB, got {:?}", px);
    }

    #[test]
    fn live_frame_store_roundtrip_and_prefix_clear() {
        let s1 = store_live_frame("test-1v1-peer", 240, 426, vec![0xFF, 0xD8, 1, 2, 0xFF, 0xD9]);
        let s2 = store_live_frame("test-1v1-local", 640, 480, vec![0xFF, 0xD8, 3, 4, 0xFF, 0xD9]);
        assert!(s2 > s1);
        let f1 = get_live_frame("test-1v1-peer").expect("peer frame stored");
        assert_eq!((f1.width, f1.height, f1.seq), (240, 426, s1));
        assert_eq!(f1.jpeg.as_slice(), &[0xFF, 0xD8, 1, 2, 0xFF, 0xD9]);
        clear_live_frames_prefix("test-1v1-");
        assert!(get_live_frame("test-1v1-peer").is_none());
        assert!(get_live_frame("test-1v1-local").is_none());
    }

    #[test]
    fn h264_assembler_drops_truncated_zrtc_fragment_without_end_flag() {
        let mut asm = H264Assembler::default();
        let frag1 = RtpPacket {
            payload_type: 97,
            marker: false,
            seq: 10,
            timestamp: 90_000,
            ssrc: 100589984,
            ext_counter: 0,
            payload: vec![0x1c, 0x80, 0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x01],
        };
        let (out1, _) = asm.push(frag1, 0);
        assert!(out1.is_empty());

        let complete_next = RtpPacket {
            payload_type: 97,
            marker: true,
            seq: 12,
            timestamp: 93_000,
            ssrc: 100589984,
            ext_counter: 1,
            payload: vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x02],
        };
        let (out2, _gap2) = asm.push(complete_next, 0);
        assert_eq!(out2.len(), 1, "mảnh 1c 80 cụt không được phép xuất ra decoder");
        assert_eq!(out2[0].annexb, vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x02]);

        // Khi vượt cửa sổ reorder (+2 seq), mảnh cụt ts=90000 bị dọn và báo gap=true.
        let next_after_window = RtpPacket {
            payload_type: 97,
            marker: true,
            seq: 13,
            timestamp: 96_000,
            ssrc: 100589984,
            ext_counter: 2,
            payload: vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x03],
        };
        let (out3, gap3) = asm.push(next_after_window, 0);
        assert_eq!(out3.len(), 1);
        assert!(gap3, "phải báo gap khi dọn mảnh cụt quá cửa sổ reorder");
        assert_eq!(out3[0].annexb, vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x03]);
    }

    #[test]
    fn smooth_capture_us_eliminates_pipe_burst_jitter() {
        let step = 50_000;
        let t0 = smooth_capture_us(None, 100_000, step);
        assert_eq!(t0, 100_000);
        // Frame kế về liền sau 0.1ms trong cùng buffer read() → tách tối thiểu 15ms.
        let t1 = smooth_capture_us(Some(t0), 100_100, step);
        assert_eq!(t1, 115_000);
        // Camera thực tế chạy 10 fps (cách 100ms) → giữ nguyên wall-clock, không ép về 50ms.
        let t2 = smooth_capture_us(Some(t1), 215_000, step);
        assert_eq!(t2, 215_000);
    }

    #[test]
    fn h264_assembler_handles_interleaved_pt100_skipped_seq() {
        let mut asm = H264Assembler::default();
        let p1 = RtpPacket {
            payload_type: 97,
            marker: false,
            seq: 100,
            timestamp: 90_000,
            ssrc: 2002,
            ext_counter: 1,
            payload: vec![0x1c, 0x80, 0x00, 0x00, 0x00, 0x01, 0x41, 0x9a],
        };
        let (out1, _) = asm.push(p1, 0);
        assert!(out1.is_empty());

        // Gói PT=100 xen giữa ở seq=101:
        asm.note_skipped_seq(101);

        let p2 = RtpPacket {
            payload_type: 97,
            marker: true,
            seq: 102,
            timestamp: 90_000,
            ssrc: 2002,
            ext_counter: 3,
            payload: vec![0x1c, 0x40, 0xaa, 0xbb],
        };
        let (out2, gap2) = asm.push(p2, 0);
        assert_eq!(out2.len(), 1, "khung có PT=100 xen giữa vẫn phải ghép đủ thay vì bị vứt");
        assert!(!gap2);
        assert_eq!(
            out2[0].annexb,
            vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0xaa, 0xbb]
        );
    }

    #[test]
    fn parses_windows_dshow_and_macos_avfoundation_cameras_and_sorts_ir_last() {
        let dshow_sample = "\
[dshow @ 000001] \"Integrated IR Camera\" (video)\n\
[dshow @ 000001]   Alternative name \"@device_pnp_\\\\?\\usb#vid_1\"\n\
[dshow @ 000001] \"HD Pro Webcam C920\" (video)\n\
[dshow @ 000001] \"Microphone Array\" (audio)\n";
        let win_cams = parse_dshow_video_devices(dshow_sample);
        assert_eq!(win_cams.len(), 2);
        assert_eq!(win_cams[0].path, "video=HD Pro Webcam C920");
        assert!(!win_cams[0].is_ir);
        assert_eq!(win_cams[1].path, "video=Integrated IR Camera");
        assert!(win_cams[1].is_ir);

        let avf_sample = "\
[AVFoundation indev @ 0x1] AVFoundation video devices:\n\
[AVFoundation indev @ 0x1] [0] FaceTime HD Camera\n\
[AVFoundation indev @ 0x1] [1] Capture screen 0\n\
[AVFoundation indev @ 0x1] AVFoundation audio devices:\n\
[AVFoundation indev @ 0x1] [0] MacBook Pro Microphone\n";
        let mac_cams = parse_avfoundation_video_devices(avf_sample);
        assert_eq!(mac_cams.len(), 1);
        assert_eq!(mac_cams[0].path, "0:none");
        assert_eq!(mac_cams[0].label, "FaceTime HD Camera");
    }

    #[test]
    fn ffmpeg_mjpeg_decode_args_supports_h264_hevc_and_avoids_nobuffer_drop() {
        let h264 = ffmpeg_mjpeg_decode_args(false, 1280);
        assert!(h264.windows(2).any(|w| w == ["-f", "h264"]));
        assert!(h264.windows(2).any(|w| w == ["-strict", "-1"]));
        assert!(h264.windows(2).any(|w| w == ["-fps_mode", "vfr"]));
        assert!(h264.windows(2).any(|w| w == ["-flush_packets", "1"]));
        assert!(h264.iter().any(|a| a.contains("setpts=N") && a.contains("yuvj420p")));
        assert!(!h264.iter().any(|a| a == "nobuffer"));

        let h264_unscaled = ffmpeg_mjpeg_decode_args(false, 0);
        assert!(h264_unscaled.iter().any(|a| a == "setpts=N,format=yuvj420p"));

        let hevc = ffmpeg_mjpeg_decode_args(true, 960);
        assert!(hevc.windows(2).any(|w| w == ["-f", "hevc"]));
        assert!(hevc.iter().any(|a| a.contains("setpts=N") && a.contains("min(960,iw)")));
    }

    #[test]
    fn extract_annexb_param_sets_keeps_only_sps_pps_and_hevc_vps_sps_pps() {
        let idr_full = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e,
            0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80,
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00,
        ];
        let ps = extract_annexb_param_sets(&idr_full, false);
        assert_eq!(ps, &idr_full[..16]);

        let p_only = [0, 0, 0, 1, 0x41, 0x9a, 0x01];
        assert!(extract_annexb_param_sets(&p_only, false).is_empty());

        let hevc_key = [
            0, 0, 0, 1, 32 << 1, 0x01, 0x00,
            0, 0, 0, 1, 33 << 1, 0x01, 0x00,
            0, 0, 0, 1, 34 << 1, 0x01, 0x00,
            0, 0, 0, 1, 19 << 1, 0x01, 0x00,
        ];
        let hps = extract_annexb_param_sets(&hevc_key, true);
        assert_eq!(hps, &hevc_key[..21]);
    }

    #[test]
    fn annexb_keyframe_gate_requires_param_sets_before_spawning_ffmpeg() {
        // P-frame đơn lẻ (NAL type 1) không đủ điều kiện khởi chạy ffmpeg.
        let p_only = [0, 0, 0, 1, 0x41, 0x9a, 0x01];
        assert!(!annexb_has_decodable_keyframe(&p_only, false));

        // SPS (7) + PPS (8) + IDR (5) đủ điều kiện khởi chạy sạch.
        let idr_full = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e,
            0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80,
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00,
        ];
        assert!(annexb_has_decodable_keyframe(&idr_full, false));

        // HEVC trail slice (type 1 → hdr 0x02) không đủ; VPS(32)+SPS(33)+PPS(34)+IDR(19) đủ.
        let hevc_p = [0, 0, 0, 1, 0x02, 0x01, 0xaa];
        assert!(!annexb_has_decodable_keyframe(&hevc_p, true));
        let hevc_key = [
            0, 0, 0, 1, 32 << 1, 0x01, 0x00,
            0, 0, 0, 1, 33 << 1, 0x01, 0x00,
            0, 0, 0, 1, 34 << 1, 0x01, 0x00,
            0, 0, 0, 1, 19 << 1, 0x01, 0x00,
        ];
        assert!(annexb_has_decodable_keyframe(&hevc_key, true));
    }
}
