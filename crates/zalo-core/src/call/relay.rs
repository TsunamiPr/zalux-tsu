//! Relay UDP client: echo probe → handshake (stream_id) → SRTP media.
//! Đóng gói khung UDP, thăm dò độ trễ đa đường và duy trì kết nối phiên thoại/video.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::zrtc::{
    build_echo_probe, build_end_call_packet, build_req_forward, build_req_forward_camera,
    build_req_forward_cmd,
    build_req_forward_init, build_req_forward_status, parse_peer_addr, parse_relay_response,
    parse_req_forward, parse_server_end_call, wrap_relay, RelayHandshake, RelayReply,
    REQ_FWD_CAM_OFF, REQ_FWD_CAM_ON, REQ_FWD_PING, REQ_FWD_PONG, TYPE_AUDIO_RTCP, TYPE_VIDEO_RTCP,
};

/// Tham số cho packet init `01 7e`.
pub struct InitParams<'a> {
    /// UID ngắn 32-bit của **chính mình** — dùng thống nhất cho cả hai chiều gọi/nhận,
    /// (bất kể vai gọi hay nhận), trùng với SSRC của media đi.
    pub ssrc: u32,
    pub call_id: u32,
    /// uid ngắn của **đối phương**.
    pub caller: u32,
    pub session: &'a str,
    /// 1 = thoại, 2 = video.
    pub mode: u8,
    /// Byte 18 của gói khởi tạo (`0x0b` mặc định; `0x0c` cho vai bên nhận).
    pub byte18: u8,
}

pub struct RelayClient {
    sock: UdpSocket,
    stream_id: Option<[u8; 4]>,
    peer: Option<SocketAddr>,
    server: Option<SocketAddr>,
    own_ssrc: Option<u32>,
    /// `ssrc` relay echo từ gói init — dùng cho stream register (xem `register_ssrc`).
    handshake_ssrc: Option<u32>,
    call_id: u32,
    /// Địa chỉ P2P học được từ packet `7f 00 …` của đối phương.
    p2p_peer: Mutex<Option<SocketAddr>>,
    /// Các nguồn đã thấy (chẩn đoán chiều vào: log gói đầu tiên của mỗi nguồn).
    seen_srcs: Mutex<std::collections::HashSet<SocketAddr>>,
    /// Đếm packet điều khiển P2P (chẩn đoán).
    p2p_dbg: std::sync::atomic::AtomicU32,
    /// Candidate P2P của đối phương (từ `extendData.p2p`) — để chủ động gửi hello.
    p2p_candidates: Mutex<Vec<SocketAddr>>,
    /// Số vòng hello P2P đã gửi.
    p2p_round: std::sync::atomic::AtomicU32,
    /// Địa chỉ đã trả lời (đã nhận được packet P2P) → không gửi hello nữa.
    p2p_confirmed: Mutex<std::collections::HashSet<SocketAddr>>,
    /// 0 = phía gọi, 1 = phía nhận (byte `side` trong prefix P2P 9 byte).
    p2p_side: u8,
    /// Cờ báo relay active vừa gửi `SERVER_REPLY cmd=3` (đối phương cúp máy).
    peer_ended: AtomicBool,
    /// Cờ báo đối phương gửi RTCP PLI/FIR xin keyframe H.264 mới.
    keyframe_req: AtomicBool,
    /// Tổng gói hợp lệ nhận từ đối phương (media/RTCP/P2P, loại trừ echo probe của relay) cho watchdog đứt kết nối.
    peer_rx_packets: AtomicU64,
    /// Bitmask các loại stream media đã thấy từ relay (`1 << type`).
    seen_media_types: AtomicU32,
    /// `(lsr, received_at)` từ gói Audio RTCP SR gần nhất của đối phương.
    peer_audio_sr: Mutex<Option<(u32, Instant)>>,
    /// Cờ đã xác nhận P2P hai chiều (nhận `0x02`/`0x03`/`0x04`/`0x06`..`0x09` từ đối phương) và mốc nhận gần nhất.
    p2p_bidirectional: AtomicBool,
    last_p2p_rx: Mutex<Option<Instant>>,
    /// Trạng thái camera đối phương qua `ReqForward` (`0`: chưa đổi, `1`: bật cam `sub=7`, `2`: tắt cam `sub=8`).
    peer_cam_state: AtomicU8,
    /// Số thứ tự tăng dần cho gói `ReqForward` (`cmd=0x20`).
    fwd_seq: AtomicU32,
    /// Đếm gói P2P theo loại để chẩn đoán live (`[hello01, report02, keepalive04, audio06, rtcp07, other]`).
    p2p_kind_counts: [AtomicU64; 6],
    /// Đếm gói media nhận từ relay (`unwrap_relay_in` thành công).
    relay_media_rx: AtomicU64,
}

fn dbg(line: &str) {
    if std::env::var_os("ZCALL_DEBUG_MEDIA").is_none() {
        return;
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join("zalo-relay-debug.log"))
    {
        let _ = writeln!(f, "{line}");
    }
}

impl RelayClient {
    pub fn bind() -> io::Result<Self> {
        crate::proxy::check_calls_allowed()
            .map_err(|m| io::Error::new(io::ErrorKind::PermissionDenied, m))?;
        let sock = UdpSocket::bind("0.0.0.0:0")?;
        sock.set_read_timeout(Some(Duration::from_millis(200)))?;
        Ok(Self {
            sock,
            stream_id: None,
            peer: None,
            server: Option::None,
            own_ssrc: None,
            handshake_ssrc: None,
            call_id: 0,
            p2p_peer: Mutex::new(None),
            seen_srcs: Mutex::new(std::collections::HashSet::new()),
            p2p_dbg: AtomicU32::new(0),
            p2p_candidates: Mutex::new(Vec::new()),
            p2p_round: AtomicU32::new(0),
            p2p_confirmed: Mutex::new(std::collections::HashSet::new()),
            p2p_side: 0,
            peer_ended: AtomicBool::new(false),
            keyframe_req: AtomicBool::new(false),
            peer_rx_packets: AtomicU64::new(0),
            seen_media_types: AtomicU32::new(0),
            peer_audio_sr: Mutex::new(None),
            p2p_bidirectional: AtomicBool::new(false),
            last_p2p_rx: Mutex::new(None),
            peer_cam_state: AtomicU8::new(0),
            fwd_seq: AtomicU32::new(1),
            p2p_kind_counts: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            relay_media_rx: AtomicU64::new(0),
        })
    }

    pub fn local_port(&self) -> io::Result<u16> {
        Ok(self.sock.local_addr()?.port())
    }

    /// Echo probe 1 vòng tới mọi máy chủ relay: `idx = round + 0x14 * i`.
    fn probe_round(&self, relays: &[SocketAddr], base: u32, counter: u16) {
        for (i, addr) in relays.iter().enumerate() {
            let idx = base.wrapping_add(0x14 * i as u32);
            let probe = build_echo_probe(idx, super::zrtc::PROBE_A, super::zrtc::PROBE_B, counter);
            let _ = self.sock.send_to(&probe, addr);
        }
    }

    /// Probe + packet init `01 7e` → chờ relay trả `02 7e` kèm stream ID.
    ///
    /// Relay trả lời trong ~5 ms nếu packet đúng. Thử lại mỗi vòng timeout
    /// (probe + init lại) cho tới hạn.
    pub fn handshake(
        &mut self,
        relays: &[SocketAddr],
        init: &InitParams<'_>,
        timeout: Duration,
    ) -> io::Result<RelayHandshake> {
        self.handshake_multi(relays, std::slice::from_ref(init), timeout)
    }

    /// Như `handshake` nhưng gửi nhiều biến thể init cùng lúc (mode/chiều uid).
    /// Relay trả -106 cho biến thể sai, OK cho biến thể đúng.
    pub fn handshake_multi(
        &mut self,
        relays: &[SocketAddr],
        inits: &[InitParams<'_>],
        timeout: Duration,
    ) -> io::Result<RelayHandshake> {
        if inits.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "thiếu init"));
        }
        self.call_id = inits[0].call_id;
        let pkts: Vec<Vec<u8>> = inits
            .iter()
            .map(|i| {
                super::zrtc::build_init_packet_with(
                    i.ssrc, i.call_id, i.caller, i.session, i.mode, i.byte18,
                )
            })
            .collect();
        self.handshake_raw_packets(relays, &pkts, inits[0].call_id, timeout)
    }

    /// Handshake với danh sách gói `01 7e` đã dựng sẵn (hỗ trợ cả Group SFU `subCmd=0x04` lẫn 1-1).
    pub fn handshake_raw_packets(
        &mut self,
        relays: &[SocketAddr],
        pkts: &[Vec<u8>],
        call_id: u32,
        timeout: Duration,
    ) -> io::Result<RelayHandshake> {
        if pkts.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "thiếu init"));
        }
        self.call_id = call_id;
        let mut base = 0u32;
        let mut counter = 551u16;
        let mut last_err: Option<i32> = None;
        let send_all = |sock: &UdpSocket, relays: &[SocketAddr], pkts: &[Vec<u8>]| {
            for pkt in pkts {
                for addr in relays {
                    let _ = sock.send_to(pkt, addr);
                    // Chỉ ghi 31 byte header (không bao giờ ghi session ở byte 31..).
                    let hex: String = pkt.iter().take(31).map(|b| format!("{b:02x}")).collect();
                    dbg(&format!("SEND {addr} len={} head={hex}", pkt.len()));
                }
            }
        };
        self.probe_round(relays, base, counter);
        send_all(&self.sock, relays, &pkts);
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 2048];
        while Instant::now() < deadline {
            match self.sock.recv_from(&mut buf) {
                Ok((n, from)) => {
                    let hex: String = buf[..n].iter().map(|b| format!("{b:02x}")).collect();
                    dbg(&format!("RECV {from} {hex}"));
                    match parse_relay_response(&buf[..n]) {
                    Some(RelayReply::Ok(hs)) => {
                        self.stream_id = Some(hs.stream_id);
                        self.own_ssrc = Some(hs.ssrc);
                        self.handshake_ssrc = Some(hs.ssrc);
                        self.peer = hs.peer.as_deref().and_then(parse_peer_addr);
                        self.server = Some(from);
                        return Ok(hs);
                    }
                    Some(RelayReply::Error { code, .. }) => last_err = Some(code),
                    None => {} // echo probe — bỏ qua
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
                    base = base.wrapping_add(1);
                    counter = counter.wrapping_add(1);
                    self.probe_round(relays, base, counter);
                    send_all(&self.sock, relays, &pkts);
                }
                // Một relay trong danh sách có thể trả ICMP port-unreachable (relay đã chết
                // hoặc chặn UDP) → `recv_from` trả `ConnectionRefused`. Không được coi là
                // lỗi chấm dứt: relay khác trong danh sách vẫn có thể trả lời.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::NetworkUnreachable
                            | io::ErrorKind::HostUnreachable
                    ) =>
                {
                    base = base.wrapping_add(1);
                    counter = counter.wrapping_add(1);
                    self.probe_round(relays, base, counter);
                    send_all(&self.sock, relays, &pkts);
                }
                Err(e) => return Err(e),
            }
        }
        let msg = match last_err {
            Some(code) => format!("relay từ chối init (code {code})"),
            None => "relay handshake timeout".to_string(),
        };
        Err(io::Error::new(io::ErrorKind::TimedOut, msg))
    }

    pub fn stream_id(&self) -> Option<[u8; 4]> {
        self.stream_id
    }

    pub fn set_stream_id(&mut self, id: [u8; 4]) {
        self.stream_id = Some(id);
    }

    /// Gửi packet init `01 7e` (kèm session) tới các relay — kích hoạt type 02.
    pub fn send_init(
        &self,
        relays: &[SocketAddr],
        ssrc: u32,
        call_id: u32,
        caller_short: u32,
        session: &str,
        mode: u8,
    ) -> io::Result<()> {
        let pkt = super::zrtc::build_init_packet(ssrc, call_id, caller_short, session, mode);
        for addr in relays {
            self.sock.send_to(&pkt, addr)?;
        }
        Ok(())
    }

    /// Relay server đã trả handshake (địa chỉ để gửi media).
    pub fn set_server(&mut self, addr: SocketAddr) {
        self.server = Some(addr);
    }

    pub fn set_own_ssrc(&mut self, ssrc: u32) {
        self.own_ssrc = Some(ssrc);
    }

    /// Ghi đè SSRC dùng cho stream register (mặc định = `init.ssrc`).
    pub fn set_register_ssrc(&mut self, ssrc: u32) {
        self.handshake_ssrc = Some(ssrc);
    }

    pub fn set_p2p_peer(&self, addr: SocketAddr) {
        *self.p2p_peer.lock().unwrap() = Some(addr);
    }

    pub fn set_p2p_side(&mut self, side: u8) {
        self.p2p_side = side;
    }

    /// Danh sách candidate P2P của đối phương (từ `extendData.p2p`).
    pub fn set_p2p_candidates(&self, addrs: Vec<SocketAddr>) {
        *self.p2p_candidates.lock().unwrap() = addrs;
    }

    /// Gửi 1 vòng hello P2P tới các candidate **chưa trả lời**.
    ///
    /// Cấu trúc gói 15 byte:
    /// `7f 00 <side> <callId LE:4> 01 00 00 00 <round LE:2> 00 <index>`
    /// — `index` là vị trí candidate trong danh sách `p2p` truyền vào.
    ///
    /// Chỉ gửi gói hello 1 lần cho mỗi ứng viên mạng: ngay khi nhận được phản hồi từ địa chỉ
    /// nào thì dừng gửi hello tới địa chỉ đó để chuyển sang đo RTT.
    /// chuyển ngay sang RTT). Bắn hello liên tục làm đối phương kẹt ở vòng
    /// hello/0x02 và **không phát media**.
    pub fn send_p2p_hello_round(&self) -> io::Result<()> {
        let round = self.p2p_round.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u16;
        let mut targets = self.p2p_candidates.lock().unwrap().clone();
        if let Some(peer) = self.p2p_peer() {
            if !targets.contains(&peer) {
                targets.insert(0, peer);
            }
        }
        let confirmed = self.p2p_confirmed.lock().unwrap().clone();
        for (i, addr) in targets.iter().enumerate() {
            if confirmed.contains(addr) {
                continue;
            }
            let mut pkt = vec![0x7f, 0x00, self.p2p_side];
            pkt.extend_from_slice(&self.call_id.to_le_bytes());
            pkt.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
            pkt.extend_from_slice(&round.to_le_bytes());
            pkt.push(0x00);
            pkt.push((i.min(0xff)) as u8);
            let _ = self.sock.send_to(&pkt, addr);
        }
        Ok(())
    }

    /// Còn địa chỉ P2P nào chưa trả lời không (để biết có nên gửi hello nữa).
    pub fn p2p_pending(&self) -> bool {
        let mut targets = self.p2p_candidates.lock().unwrap().clone();
        if let Some(peer) = self.p2p_peer() {
            if !targets.contains(&peer) {
                targets.insert(0, peer);
            }
        }
        let confirmed = self.p2p_confirmed.lock().unwrap();
        targets.iter().any(|a| !confirmed.contains(a))
    }

    pub fn server(&self) -> Option<SocketAddr> {
        self.server
    }

    /// Gửi packet thô tới 1 địa chỉ (keepalive/đăng ký stream).
    pub fn send_raw(&self, pkt: &[u8], to: SocketAddr) -> io::Result<()> {
        self.sock.send_to(pkt, to)?;
        Ok(())
    }

    /// Thông báo "bắt đầu gửi media audio" (type `05`, gửi 3 bản như helper PC
    /// ngay trước gói audio P2P đầu tiên). Thiếu → máy kia không nhận stream.
    pub fn announce_p2p_media(&self) -> io::Result<()> {
        // Chỉ bên gọi đi gửi gói announce (mọi gói `0x05` đều mang `side = 0`).
        if self.p2p_side != 0 {
            return Ok(());
        }
        let Some(peer) = self.p2p_peer() else {
            return Ok(());
        };
        let mut pkt = vec![0x7f, 0x00, self.p2p_side];
        pkt.extend_from_slice(&self.call_id.to_le_bytes());
        pkt.extend_from_slice(&[0x05, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00]);
        for _ in 0..3 {
            let _ = self.sock.send_to(&pkt, peer);
        }
        Ok(())
    }

    /// Ping RTT P2P (type `0x04`, `pkt[9] = 1`) — gửi mỗi ~100 ms tới đối phương.
    /// Khi đối phương nhận được `pkt[9] == 1`, nó đổi `pkt[2] = role` + `pkt[9] = 2` (Pong)
    /// và gửi trả để đo RTT hai chiều (`buildP2pPong`).
    pub fn send_p2p_keepalive(&self, ms: u16) -> io::Result<()> {
        let Some(peer) = self.p2p_peer() else {
            return Ok(());
        };
        let s = ms.to_string();
        let mut pkt = vec![0x7f, 0x00, self.p2p_side];
        pkt.extend_from_slice(&self.call_id.to_le_bytes());
        pkt.extend_from_slice(&[0x04, 0x00, 0x01]);
        pkt.extend_from_slice(&ms.to_le_bytes());
        pkt.extend_from_slice(&[0x00, 0x00]);
        pkt.extend_from_slice(&(s.len() as u32).to_le_bytes());
        pkt.extend_from_slice(s.as_bytes());
        pkt.resize(32, 0);
        self.sock.send_to(&pkt, peer)?;
        Ok(())
    }

    /// Keepalive/echo trong cuộc gọi — helper gửi 3 bản mỗi 2 s tới relay đã chọn.
    pub fn send_keepalive(&self, ms: u32) -> io::Result<()> {
        let server = self
            .server
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "chưa handshake"))?;
        let pkt = super::zrtc::build_keepalive(ms);
        for _ in 0..3 {
            let _ = self.sock.send_to(&pkt, server);
        }
        Ok(())
    }

    /// Đăng ký stream / Ping định kỳ (`cmd=2, subCmd=1`) với relay đã handshake.
    pub fn send_stream_register(&self, session: &str) -> io::Result<()> {
        let server = self
            .server
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "chưa handshake"))?;
        let id = self
            .stream_id
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "chưa có stream_id"))?;
        if id == [0, 0, 0, 0] {
            return Ok(());
        }
        let pkt = super::zrtc::build_stream_register(self.register_ssrc(), &id, session);
        let _ = self.sock.send_to(&pkt, server);
        Ok(())
    }

    /// Ping định kỳ ZRTC của cuộc gọi nhóm (`Zavi` SFU, `cmd=0x33, subCmd=1`).
    pub fn send_group_zavi_ping(
        &self,
        call_id: u32,
        is_host: bool,
        session: &str,
        audio_on: bool,
        unmuted: bool,
        video: bool,
    ) -> io::Result<()> {
        let server = self
            .server
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "chưa handshake"))?;
        let id = self
            .stream_id
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "chưa có stream_id"))?;
        if id == [0, 0, 0, 0] {
            return Ok(());
        }
        let cid = if call_id != 0 { call_id } else { self.call_id };
        let pkt = super::zrtc::build_group_ping_packet_video(
            self.register_ssrc(),
            &id,
            cid,
            is_host,
            session,
            audio_on,
            unmuted,
            video,
        );
        let _ = self.sock.send_to(&pkt, server);
        Ok(())
    }

    /// Gửi gói ZRTC `EndCall` (`cmd=3`) tới relay active khi ngắt cuộc gọi để giải phóng phiên
    /// và giúp relay đẩy `SERVER_REPLY cmd=3` sang đối phương trong ~20 ms.
    pub fn send_end_call(&self, call_id: u32) -> io::Result<()> {
        let Some(server) = self.server else {
            return Ok(());
        };
        let Some(id) = self.stream_id else {
            return Ok(());
        };
        if id == [0, 0, 0, 0] {
            return Ok(());
        }
        let cid = if call_id != 0 { call_id } else { self.call_id };
        let reg_ssrc = self.register_ssrc();
        let pkt = build_end_call_packet(reg_ssrc, &id, cid);
        for _ in 0..3 {
            let _ = self.sock.send_to(&pkt, server);
        }
        if let Some(own) = self.own_ssrc {
            if own != 0 && own != reg_ssrc {
                let own_pkt = build_end_call_packet(own, &id, cid);
                for _ in 0..2 {
                    let _ = self.sock.send_to(&own_pkt, server);
                }
            }
        }
        Ok(())
    }

    /// Gửi `ReqForward sub=7` (bật camera) hoặc `sub=8` (tắt camera) qua relay để đồng bộ
    /// luồng forward video 1-1 trên ZRTC (`vidSetLocalOffCamera`).
    pub fn send_req_forward_camera(&self, cam_on: bool, reason: u32) -> io::Result<()> {
        let Some(server) = self.server else {
            return Ok(());
        };
        let Some(id) = self.stream_id else {
            return Ok(());
        };
        if id == [0, 0, 0, 0] {
            return Ok(());
        }
        let seq = self.fwd_seq.fetch_add(1, Ordering::Relaxed);
        let pkt = build_req_forward_camera(self.register_ssrc(), &id, seq, cam_on, reason);
        for _ in 0..2 {
            let _ = self.sock.send_to(&pkt, server);
        }
        Ok(())
    }

    /// Gửi `ReqForward 0x0d`: danh sách subscription/publish routing của cuộc gọi nhóm.
    /// Thứ tự chuẩn: **self đứng đầu**, sau đó các thành viên khác tăng dần theo UID, mask `0xff`,
    /// gửi mỗi ~1 giây (xem [`super::zrtc::build_group_subscribers_payload`]).
    pub fn send_group_subscribers(
        &self,
        self_uid: u32,
        others: &[u32],
        include_self: bool,
        peer_mask: u8,
    ) -> io::Result<()> {
        let payload = super::zrtc::build_group_subscribers_payload(
            self_uid,
            others,
            include_self,
            peer_mask,
        );
        self.send_req_forward_raw(0x0d, &payload)
    }

    /// Thông báo các lớp chất lượng video publish (`ReqForward cmd=0x20 sub=0x0c`), khớp iPhone.
    pub fn send_group_quality_config(&self, layers: &[(u8, u32, u16, u16)]) -> io::Result<()> {
        let payload = super::zrtc::build_group_quality_payload(layers);
        self.send_req_forward_raw(0x0c, &payload)
    }

    /// Manual video control nhóm (`0x20/0x0a`).
    /// Gọi khi bật/tắt camera, screen share (như native `_sendPacketManualControl`).
    pub fn send_group_video_control(&self, extra: &str) -> io::Result<()> {
        let payload = super::zrtc::build_group_video_control_payload(extra);
        self.send_req_forward_raw(0x0a, &payload)
    }

    /// Đồng hồ tham chiếu nhóm (`0x21/0x0f`).
    /// Gửi khi sync đa peer + định kỳ để receiver tin NTP `ID13`.
    pub fn send_group_reference_clock(&self, a: u32, b: u32, c: u32) -> io::Result<()> {
        let payload = super::zrtc::build_group_reference_clock_payload(a, b, c);
        self.send_req_forward_raw_cmd(0x21, 0x0f, &payload)
    }

    /// Đồng bộ đa peer nhóm (`0x21/0x0e`).
    pub fn send_group_multi_sync(&self, a: u32, b: u32, c: u32) -> io::Result<()> {
        let payload = super::zrtc::build_group_multi_sync_payload(a, b, c);
        self.send_req_forward_raw_cmd(0x21, 0x0e, &payload)
    }

    pub fn send_req_forward_raw(&self, sub_cmd: u8, payload: &[u8]) -> io::Result<()> {
        self.send_req_forward_raw_cmd(0x20, sub_cmd, payload)
    }

    /// Gửi `ReqForward` với `cmd` tuỳ ý (`0x20`/`0x21`).
    pub fn send_req_forward_raw_cmd(&self, cmd: u8, sub_cmd: u8, payload: &[u8]) -> io::Result<()> {
        let Some(server) = self.server else {
            return Ok(());
        };
        let Some(id) = self.stream_id else {
            return Ok(());
        };
        if id == [0, 0, 0, 0] {
            return Ok(());
        }
        let seq = self.fwd_seq.fetch_add(1, Ordering::Relaxed);
        let pkt = build_req_forward_cmd(self.register_ssrc(), &id, seq, cmd, sub_cmd, payload);
        {
            let head: String = pkt
                .iter()
                .take(48)
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join("");
            dbg(&format!(
                "SEND_FWD cmd={cmd:#04x} sub={sub_cmd:#04x} seq={seq} uid={} sid={} len={} payload={} head={head}",
                self.register_ssrc(),
                id.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                payload.len(),
                payload
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            ));
        }
        for _ in 0..2 {
            let _ = self.sock.send_to(&pkt, server);
        }
        Ok(())
    }

    /// Gửi `ReqForward sub=8` (khởi tạo luồng forward 1-1 cho cuộc gọi thoại hoặc tắt cam ban đầu).
    pub fn send_req_forward_init(&self) -> io::Result<()> {
        let Some(server) = self.server else {
            return Ok(());
        };
        let Some(id) = self.stream_id else {
            return Ok(());
        };
        if id == [0, 0, 0, 0] {
            return Ok(());
        }
        let pkt = build_req_forward_init(self.register_ssrc(), &id);
        let _ = self.sock.send_to(&pkt, server);
        Ok(())
    }

    /// Gửi `ReqForward sub=10` mỗi 1 s báo số gói audio nhận được trong giây qua.
    pub fn send_req_forward_status(&self, seq: u32, rx_per_second: u32) -> io::Result<()> {
        let Some(server) = self.server else {
            return Ok(());
        };
        let Some(id) = self.stream_id else {
            return Ok(());
        };
        if id == [0, 0, 0, 0] {
            return Ok(());
        }
        let next_seq = self.fwd_seq.fetch_add(1, Ordering::Relaxed).max(seq);
        self.fwd_seq
            .fetch_max(next_seq.wrapping_add(1), Ordering::Relaxed);
        let pkt = build_req_forward_status(self.register_ssrc(), &id, next_seq, rx_per_second);
        let _ = self.sock.send_to(&pkt, server);
        Ok(())
    }

    /// Gửi 1 gói RTCP compound (plaintext, `srtcp=0`) qua cả Relay (`0x05`/`0x0f`) và P2P (`0x07`/`0x09`).
    pub fn send_rtcp(&self, video: bool, rtcp: &[u8], to: SocketAddr) -> io::Result<()> {
        if rtcp.is_empty() {
            return Ok(());
        }
        if let Some(id) = self.stream_id {
            if id != [0, 0, 0, 0] {
                let relay_type = if video { TYPE_VIDEO_RTCP } else { TYPE_AUDIO_RTCP };
                let _ = self.sock.send_to(&wrap_relay(relay_type, &id, rtcp), to);
            }
        }
        if let Some(peer) = self.p2p_peer() {
            let p2p_type = if video { 0x09 } else { 0x07 };
            let mut out = Vec::with_capacity(super::zrtc::P2P_HEADER + rtcp.len());
            out.extend_from_slice(&[0x7f, 0x00, self.p2p_side]);
            out.extend_from_slice(&self.call_id.to_le_bytes());
            out.push(p2p_type);
            out.push(0x00);
            out.extend_from_slice(rtcp);
            let _ = self.sock.send_to(&out, peer);
        }
        Ok(())
    }

    /// Lấy cờ đối phương đã cúp máy qua ZRTC `SERVER_REPLY cmd=3`.
    pub fn take_peer_ended(&self) -> bool {
        self.peer_ended.swap(false, Ordering::Relaxed)
    }

    /// Lấy cờ đối phương yêu cầu keyframe mới (RTCP PLI/FIR).
    pub fn take_keyframe_request(&self) -> bool {
        self.keyframe_req.swap(false, Ordering::Relaxed)
    }

    /// Lấy cập nhật bật/tắt camera từ đối phương qua ZRTC `ReqForward` (`sub=7` -> `Some(true)`, `sub=8` -> `Some(false)`).
    pub fn take_peer_camera_state(&self) -> Option<bool> {
        match self.peer_cam_state.swap(0, Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    /// Tổng số gói hợp lệ nhận từ đối phương (P2P / RTCP / SRTP media, không tính echo của relay).
    pub fn peer_rx_packets(&self) -> u64 {
        self.peer_rx_packets.load(Ordering::Relaxed)
    }

    /// Thống kê gọn phân loại gói nhận được (P2P 01/02/04/06/07/other + relay media) để chẩn đoán `call.log`.
    pub fn rx_kind_summary(&self) -> String {
        let c = &self.p2p_kind_counts;
        format!(
            "p2p[01={} 02={} 04={} 06={} 07={} oth={}] relay_media={}",
            c[0].load(Ordering::Relaxed),
            c[1].load(Ordering::Relaxed),
            c[2].load(Ordering::Relaxed),
            c[3].load(Ordering::Relaxed),
            c[4].load(Ordering::Relaxed),
            c[5].load(Ordering::Relaxed),
            self.relay_media_rx.load(Ordering::Relaxed),
        )
    }

    /// Lấy `(lsr, dlsr)` từ gói Audio Sender Report gần nhất của đối phương cho RTCP RR/SR block.
    pub fn peer_audio_lsr(&self) -> (u32, u32) {
        let Some((lsr, at)) = *self.peer_audio_sr.lock().unwrap() else {
            return (0, 0);
        };
        let dlsr = ((at.elapsed().as_millis() as u64) * 65_536 / 1000) as u32;
        (lsr, dlsr)
    }

    /// Hỏi STUN để lấy public IP:port của chính socket này (cho p2p candidate type 1).
    pub fn public_endpoint(&self) -> io::Result<SocketAddr> {
        let servers: Vec<SocketAddr> = ("stun.l.google.com", 19302u16)
            .to_socket_addrs()
            .map(|it| it.filter(|s| s.is_ipv4()).collect())
            .unwrap_or_default();
        if servers.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "stun resolve"));
        }
        let txid: [u8; 12] = rand::random();
        let mut req = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xA4, 0x42];
        req.extend_from_slice(&txid);
        self.sock.set_read_timeout(Some(Duration::from_millis(1200)))?;
        let mut buf = [0u8; 1024];
        let restore = || {
            let _ = self.sock.set_read_timeout(Some(Duration::from_millis(200)));
        };
        for srv in servers {
            let _ = self.sock.send_to(&req, srv);
            let deadline = Instant::now() + Duration::from_millis(1200);
            while Instant::now() < deadline {
                match self.sock.recv_from(&mut buf) {
                    Ok((n, _)) if n >= 20
                        && buf[0] == 0x01
                        && buf[1] == 0x01
                        && buf[4..8] == [0x21, 0x12, 0xA4, 0x42]
                        && buf[8..20] == txid =>
                    {
                        let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
                        let end = (20 + len).min(n);
                        let mut pos = 20;
                        while pos + 4 <= end {
                            let at = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
                            let al = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
                            if pos + 4 + al > n {
                                break;
                            }
                            let val = &buf[pos + 4..pos + 4 + al];
                            if (at == 0x0020 || at == 0x0001) && al >= 8 && val[1] == 0x01 {
                                let xor = at == 0x0020;
                                let port = u16::from_be_bytes([val[2], val[3]])
                                    ^ if xor { 0x2112 } else { 0 };
                                let c = [0x21u8, 0x12, 0xA4, 0x42];
                                let ip = Ipv4Addr::new(
                                    val[4] ^ if xor { c[0] } else { 0 },
                                    val[5] ^ if xor { c[1] } else { 0 },
                                    val[6] ^ if xor { c[2] } else { 0 },
                                    val[7] ^ if xor { c[3] } else { 0 },
                                );
                                restore();
                                return Ok(SocketAddr::new(IpAddr::V4(ip), port));
                            }
                            pos += 4 + ((al + 3) & !3);
                        }
                    }
                    Ok(_) => continue,
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut =>
                    {
                        break
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionRefused
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::NetworkUnreachable
                                | io::ErrorKind::HostUnreachable
                        ) => continue,
                    Err(e) => {
                        restore();
                        return Err(e);
                    }
                }
            }
        }
        restore();
        Err(io::Error::new(io::ErrorKind::TimedOut, "stun timeout"))
    }

    pub fn peer(&self) -> Option<SocketAddr> {
        self.peer
    }

    pub fn send_media(&self, stream_type: u8, srtp: &[u8], to: SocketAddr) -> io::Result<usize> {
        let _ = self.send_media_p2p(stream_type, srtp);
        self.send_media_relay(stream_type, srtp, to)
    }

    /// Gửi 1 gói media qua relay (prefix 5 byte + stream id).
    pub fn send_media_relay(
        &self,
        stream_type: u8,
        srtp: &[u8],
        to: SocketAddr,
    ) -> io::Result<usize> {
        let id = self
            .stream_id
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "chưa handshake"))?;
        self.sock.send_to(&wrap_relay(stream_type, &id, srtp), to)
    }

    /// Gửi 1 gói media trực tiếp P2P (prefix 9 byte). Bỏ qua nếu chưa biết peer.
    /// Type P2P khác relay: 0x06 audio, 0x08 video.
    pub fn send_media_p2p(&self, stream_type: u8, srtp: &[u8]) -> io::Result<()> {
        let Some(peer) = self.p2p_peer() else {
            return Ok(());
        };
        let p2p_type = match stream_type {
            super::zrtc::TYPE_AUDIO => 0x06,
            super::zrtc::TYPE_VIDEO => 0x08,
            other => other,
        };
        let mut out = Vec::with_capacity(super::zrtc::P2P_HEADER + srtp.len());
        out.extend_from_slice(&[0x7f, 0x00, self.p2p_side]);
        out.extend_from_slice(&self.call_id.to_le_bytes());
        out.push(p2p_type);
        out.push(0x00);
        out.extend_from_slice(srtp);
        let _ = self.sock.send_to(&out, peer);
        Ok(())
    }

    /// SSRC phải khai trong stream register: **chính là `init.ssrc`** mà relay
    /// phản hồi lại (khi ở vai bên nhận, các gói init/register/media qua relay đều mang UID bên
    /// GỌI khi ta là bên nhận), không phải uid của mình.
    pub fn register_ssrc(&self) -> u32 {
        self.handshake_ssrc.or(self.own_ssrc).unwrap_or(0)
    }

    /// Địa chỉ P2P của đối phương (học từ packet `7f 00 …`).
    pub fn p2p_peer(&self) -> Option<SocketAddr> {
        *self.p2p_peer.lock().unwrap()
    }

    /// Trả về `true` khi đường P2P đã thông hai chiều và còn nhận gói trong 2.5s gần nhất
    /// (hoặc khi chạy chế độ pure-P2P `stream_id == [0,0,0,0]`).
    /// Dùng để chỉ gửi Video trên 1 đường tối ưu nhất thay vì bắn trùng P2P + Relay.
    pub fn has_active_p2p(&self) -> bool {
        if self.p2p_peer().is_none() {
            return false;
        }
        if self.stream_id == Some([0, 0, 0, 0]) {
            return true;
        }
        if !self.p2p_bidirectional.load(Ordering::Relaxed) {
            return false;
        }
        self.last_p2p_rx
            .lock()
            .unwrap()
            .is_some_and(|t| t.elapsed() < Duration::from_millis(2500))
    }

    /// Vị trí của `addr` trong danh sách candidate của mình (0xff nếu không có).
    #[allow(dead_code)]
    fn p2p_index_of(&self, addr: &SocketAddr) -> u8 {
        self.p2p_candidates
            .lock()
            .unwrap()
            .iter()
            .position(|a| a == addr)
            .map(|i| i as u8)
            .unwrap_or(0xff)
    }

    /// Packet báo địa chỉ (type `0x02` trả lời hello, `0x03` xác nhận).
    ///
    /// Cấu trúc gói:
    /// `7f 00 <side> <callId LE:4> <kind> 00 00 00 00 00 00 <index>
    ///  <len LE:4> "<ip>|<port>"` + (`0xff` nếu là bên nhận).
    fn send_p2p_report(&self, to: SocketAddr, kind: u8, seen: SocketAddr, index: u8) {
        let s = format!("{}|{}", seen.ip(), seen.port());
        let mut pkt = vec![0x7f, 0x00, self.p2p_side];
        pkt.extend_from_slice(&self.call_id.to_le_bytes());
        pkt.extend_from_slice(&[kind, 0, 0, 0, 0, 0, 0, index]);
        pkt.extend_from_slice(&(s.len() as u32).to_le_bytes());
        pkt.extend_from_slice(s.as_bytes());
        // Khi đã xác định được chỉ số candidate: gói 38 byte gọn, không gắn byte đuôi.
        // Khi index = 0xff (không biết) thì điện thoại giữ nguyên vòng hello.
        if index == 0xff {
            pkt.push(0xff);
        }
        let _ = self.sock.send_to(&pkt, to);
    }

    /// Trả lời packet điều khiển P2P (`7f 00 <dir> <callId> <kind> …`).
    fn handle_p2p_control(&self, pkt: &[u8], from: SocketAddr) {
        if pkt.len() < 10 {
            return;
        }
        *self.p2p_peer.lock().unwrap() = Some(from);
        let n = self.p2p_dbg.fetch_add(1, Ordering::Relaxed);
        if n < 20 {
            dbg(&format!("P2P {from} type=0x{:02x} len={}", pkt[7], pkt.len()));
        }
        match pkt[7] {
            // BIND (0x01) → trả 0x02 kèm index của gói hello để đối phương dừng vòng bind.
            0x01 if pkt.len() >= 15 => {
                let idx = pkt[14];
                self.send_p2p_report(from, 0x02, from, idx);
            }
            // BIND_PEER (0x02) từ điện thoại khi ta là bên gọi → trả BIND_ANSWER (0x03)
            // sao chép seq+index (byte 9..15) và địa chỉ `ip|port` (không đuôi 0xff).
            0x02 if pkt.len() >= 19 => {
                let s = format!("{}|{}", from.ip(), from.port());
                let mut ans = Vec::with_capacity(19 + s.len());
                ans.extend_from_slice(&[0x7f, 0x00, self.p2p_side]);
                ans.extend_from_slice(&self.call_id.to_le_bytes());
                ans.extend_from_slice(&[0x03, 0x00]);
                ans.extend_from_slice(&pkt[9..15]);
                ans.extend_from_slice(&(s.len() as u32).to_le_bytes());
                ans.extend_from_slice(s.as_bytes());
                let _ = self.sock.send_to(&ans, from);
            }
            // KEEPALIVE Ping (0x04, byte 9 == 1) → đảo side và đặt byte 9 = 2 (Pong) để đối phương đo RTT.
            0x04 if pkt[9] == 0x01 => {
                let mut pong = pkt.to_vec();
                pong[2] = self.p2p_side;
                pong[9] = 0x02;
                let _ = self.sock.send_to(&pong, from);
            }
            // Plaintext RTCP qua P2P (0x07 audio, 0x09 video).
            0x07 => self.on_audio_rtcp(&pkt[super::zrtc::P2P_HEADER..]),
            0x09 => self.on_video_rtcp(&pkt[super::zrtc::P2P_HEADER..]),
            _ => {}
        }
    }

    /// Tách phần RTCP V=2 (`byte >> 6 == 2`, `PT in 200..=207`) sau prefix relay (1 byte `RELAY_IN_HEADER`
    /// chiều relay→client, hoặc 5 byte `RELAY_OUT_HEADER` nếu có kèm `stream_id`).
    fn strip_relay_rtcp(pkt: &[u8]) -> Option<&[u8]> {
        if pkt.len() >= super::zrtc::RELAY_IN_HEADER + 8
            && (pkt[super::zrtc::RELAY_IN_HEADER] >> 6) == 2
            && matches!(pkt[super::zrtc::RELAY_IN_HEADER + 1], 200..=207)
        {
            Some(&pkt[super::zrtc::RELAY_IN_HEADER..])
        } else if pkt.len() >= super::zrtc::RELAY_OUT_HEADER + 8
            && (pkt[super::zrtc::RELAY_OUT_HEADER] >> 6) == 2
            && matches!(pkt[super::zrtc::RELAY_OUT_HEADER + 1], 200..=207)
        {
            Some(&pkt[super::zrtc::RELAY_OUT_HEADER..])
        } else {
            None
        }
    }

    /// Ghi nhận Sender Report (PT 200) từ RTCP audio của đối phương để điền `lsr`/`dlsr`.
    fn on_audio_rtcp(&self, buf: &[u8]) {
        let mut o = 0usize;
        while o + 4 <= buf.len() {
            if (buf[o] >> 6) != 2 {
                return;
            }
            let len = (u16::from_be_bytes([buf[o + 2], buf[o + 3]]) as usize + 1) * 4;
            if o + len > buf.len() {
                return;
            }
            if buf[o + 1] == 200 && len >= 28 {
                let msw = u32::from_be_bytes([buf[o + 8], buf[o + 9], buf[o + 10], buf[o + 11]]);
                let lsw = u32::from_be_bytes([buf[o + 12], buf[o + 13], buf[o + 14], buf[o + 15]]);
                let lsr = ((msw & 0xffff) << 16) | (lsw >> 16);
                *self.peer_audio_sr.lock().unwrap() = Some((lsr, Instant::now()));
            }
            o += len;
        }
    }

    /// Ghi nhận PLI (PT 206 fmt 1) hoặc FIR (PT 206 fmt 4) từ RTCP video của đối phương.
    fn on_video_rtcp(&self, buf: &[u8]) {
        let mut o = 0usize;
        while o + 12 <= buf.len() {
            if (buf[o] >> 6) != 2 {
                return;
            }
            let len = (u16::from_be_bytes([buf[o + 2], buf[o + 3]]) as usize + 1) * 4;
            if o + len > buf.len() {
                return;
            }
            let fmt = buf[o] & 0x1f;
            if buf[o + 1] == 206 && (fmt == 1 || (fmt == 4 && len >= 16)) {
                self.keyframe_req.store(true, Ordering::Relaxed);
            }
            o += len;
        }
    }

    /// Log gói đầu tiên nhận từ mỗi nguồn (chẩn đoán chiều vào).
    fn note_source(&self, from: SocketAddr, pkt: &[u8]) {
        let first = {
            let mut set = self.seen_srcs.lock().unwrap();
            set.len() < 24 && set.insert(from)
        };
        if first {
            let hex: String = pkt.iter().take(20).map(|b| format!("{b:02x}")).collect();
            let kind = if pkt.len() >= 9 && pkt[0] == 0x7f && pkt[1] == 0x00 {
                format!("p2p type=0x{:02x}", pkt[7])
            } else {
                format!("relay prefix=0x{:02x}", pkt[0])
            };
            dbg(&format!("SRC {from} len={} {kind} head={hex}", pkt.len()));
        }
    }

    /// Nhận 1 packet: media relay (1 byte prefix), media P2P (9 byte) hoặc control/RTCP.
    pub fn recv_media<'a>(&self, buf: &'a mut [u8]) -> io::Result<Option<&'a [u8]>> {
        let (n, from) = self.sock.recv_from(buf)?;
        let pkt = &buf[..n];
        self.note_source(from, pkt);
        if n > 9 && pkt[0] == 0x7f && pkt[1] == 0x00 {
            self.peer_rx_packets.fetch_add(1, Ordering::Relaxed);
            let slot = match pkt[7] {
                0x01 => 0,
                0x02 => 1,
                0x04 => 2,
                0x06 => 3,
                0x07 => 4,
                _ => 5,
            };
            self.p2p_kind_counts[slot].fetch_add(1, Ordering::Relaxed);
            // Địa chỉ này đã trả lời → dừng gửi hello tới nó.
            self.p2p_confirmed.lock().unwrap().insert(from);
            if matches!(pkt[7], 0x02 | 0x03 | 0x04 | 0x06 | 0x07 | 0x08 | 0x09) {
                self.p2p_bidirectional.store(true, Ordering::Relaxed);
                *self.last_p2p_rx.lock().unwrap() = Some(Instant::now());
            }
            // Media P2P: type 0x06 (audio) / 0x08 (video), RTP v2 ngay sau prefix 9 byte
            if (pkt[7] == 0x06 || pkt[7] == 0x08) && pkt[9] >> 6 == 2 {
                *self.p2p_peer.lock().unwrap() = Some(from);
                return Ok(Some(&pkt[super::zrtc::P2P_HEADER..]));
            }
            self.handle_p2p_control(pkt, from);
            return Ok(None);
        }
        if pkt.is_empty() {
            return Ok(None);
        }
        if pkt[0] == TYPE_AUDIO_RTCP {
            self.peer_rx_packets.fetch_add(1, Ordering::Relaxed);
            if let Some(rtcp) = Self::strip_relay_rtcp(pkt) {
                self.on_audio_rtcp(rtcp);
            }
            return Ok(None);
        }
        if pkt[0] == TYPE_VIDEO_RTCP {
            self.peer_rx_packets.fetch_add(1, Ordering::Relaxed);
            if let Some(rtcp) = Self::strip_relay_rtcp(pkt) {
                self.on_video_rtcp(rtcp);
            }
            return Ok(None);
        }
        if let Some(fwd) = parse_req_forward(pkt) {
            self.peer_rx_packets.fetch_add(1, Ordering::Relaxed);
            match fwd.sub_cmd {
                REQ_FWD_CAM_ON => {
                    self.peer_cam_state.store(1, Ordering::Relaxed);
                }
                REQ_FWD_CAM_OFF => {
                    self.peer_cam_state.store(2, Ordering::Relaxed);
                }
                REQ_FWD_PING => {
                    if let (Some(srv), Some(id)) = (self.server, self.stream_id) {
                        if id != [0, 0, 0, 0] {
                            let pong = build_req_forward(
                                self.register_ssrc(),
                                &id,
                                fwd.seq,
                                REQ_FWD_PONG,
                                &fwd.payload,
                            );
                            let _ = self.sock.send_to(&pong, srv);
                        }
                    }
                }
                _ => {}
            }
            return Ok(None);
        }
        if pkt[0] == 0x02 {
            if let Some(cid) = parse_server_end_call(pkt) {
                let from_active = self.server == Some(from);
                let has_stream = self.stream_id != Some([0, 0, 0, 0]);
                let match_cid = cid == 0 || self.call_id == 0 || cid == self.call_id;
                if from_active && has_stream && match_cid {
                    self.peer_ended.store(true, Ordering::Relaxed);
                }
            }
            return Ok(None);
        }
        // Bỏ qua echo probe (`01 01 …`).
        if pkt.len() >= 2 && pkt[0] == 0x01 && pkt[1] == 0x01 {
            return Ok(None);
        }
        let media = super::zrtc::unwrap_relay_in(pkt);
        if media.is_some() {
            self.peer_rx_packets.fetch_add(1, Ordering::Relaxed);
            self.relay_media_rx.fetch_add(1, Ordering::Relaxed);
            // Ghi lại loại stream mà SFU dùng cho media vào (0x03/0x04/0x0d/0x0e).
            let bit = 1u32 << (pkt[0].min(31));
            let prev = self.seen_media_types.fetch_or(bit, Ordering::Relaxed);
            if prev & bit == 0 {
                dbg(&format!("relay media type in: {:#04x}", pkt[0]));
            }
        }
        Ok(media)
    }

    /// Nhận nguyên packet (không cắt prefix) — dùng để chẩn đoán.
    pub fn recv_raw(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.sock.recv_from(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn handshake_reply(ssrc: u32, call_id: u32, stream_id: [u8; 4], peer: &str) -> Vec<u8> {
        let mut p = vec![0u8; 35];
        p[0] = 0x02;
        p[1] = 0x7e;
        p[10..14].copy_from_slice(&ssrc.to_le_bytes());
        p[18..21].copy_from_slice(&[0x0b, 0x00, 0x01]);
        p[25..29].copy_from_slice(&call_id.to_le_bytes());
        p[29..33].copy_from_slice(&stream_id);
        p[33..35].copy_from_slice(&(peer.len() as u16).to_le_bytes());
        p.extend_from_slice(peer.as_bytes());
        p
    }

    #[test]
    fn handshake_and_wrap() {
        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let id = [0xe8, 0x8e, 0x70, 0x61];
        let t = thread::spawn(move || {
            let mut buf = [0u8; 256];
            // probe 26 byte rồi tới init 185 byte
            let (n, _from) = relay.recv_from(&mut buf).unwrap();
            assert_eq!(n, 26);
            let (n, from) = relay.recv_from(&mut buf).unwrap();
            assert_eq!(n, 185);
            assert_eq!(&buf[..2], &[0x01, 0x7e]);
            assert_eq!(buf[10..14], 0x1122_3344u32.to_le_bytes());
            relay
                .send_to(&handshake_reply(0x1122_3344, 0x054A_AEA1, id, "203.0.113.7|4200"), from)
                .unwrap();
        });

        let mut client = RelayClient::bind().unwrap();
        let hs = client
            .handshake(
                &[relay_addr],
                &InitParams {
                    ssrc: 0x1122_3344,
                    call_id: 0x054A_AEA1,
                    caller: 0x0AAA_BBBB,
                    session: &"S".repeat(154),
                    mode: 1,
                    byte18: 0x0b,
                },
                Duration::from_millis(800),
            )
            .unwrap();
        assert_eq!(hs.stream_id, id);
        assert_eq!(hs.call_id, 0x054A_AEA1);
        assert_eq!(client.peer(), Some("203.0.113.7:4200".parse().unwrap()));
        t.join().unwrap();
    }

    #[test]
    fn media_wrap() {
        let mut client = RelayClient::bind().unwrap();
        client.stream_id = Some([1, 2, 3, 4]);
        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = relay.local_addr().unwrap();
        client.send_media(super::super::zrtc::TYPE_AUDIO, &[9, 8, 7], addr).unwrap();
        let mut buf = [0u8; 32];
        let (n, _) = relay.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], &[0x03, 1, 2, 3, 4, 9, 8, 7]);
    }

    #[test]
    fn p2p_bind_peer_and_ping_pong_and_server_end_call() {
        let peer_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer_sock.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let peer_addr = peer_sock.local_addr().unwrap();

        let mut client = RelayClient::bind().unwrap();
        client.call_id = 0x1234_5678;
        client.set_p2p_side(0); // caller
        client.set_server(peer_addr);
        let client_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), client.local_port().unwrap());

        // 1. Điện thoại gửi P2P BIND_PEER (0x02) -> client trả BIND_ANSWER (0x03).
        let mut bind_peer = vec![0x7f, 0x00, 0x01];
        bind_peer.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        bind_peer.extend_from_slice(&[0x02, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x02]);
        bind_peer.extend_from_slice(&9u32.to_le_bytes());
        bind_peer.extend_from_slice(b"127.0.0.1");
        peer_sock.send_to(&bind_peer, client_addr).unwrap();

        let mut buf = [0u8; 256];
        assert!(client.recv_media(&mut buf).unwrap().is_none());
        let (_n, _) = peer_sock.recv_from(&mut buf).unwrap();
        assert_eq!(buf[0], 0x7f);
        assert_eq!(buf[2], 0x00);
        assert_eq!(buf[7], 0x03);
        assert_eq!(&buf[9..15], &[0x05, 0x00, 0x00, 0x00, 0x00, 0x02]);

        // 2. Điện thoại gửi P2P KEEPALIVE Ping (0x04, byte 9 == 1) -> client trả Pong (byte 9 == 2).
        let mut ping = vec![0x7f, 0x00, 0x01];
        ping.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        ping.extend_from_slice(&[0x04, 0x00, 0x01, 0x64, 0x00]);
        ping.resize(32, 0);
        peer_sock.send_to(&ping, client_addr).unwrap();
        assert!(client.recv_media(&mut buf).unwrap().is_none());
        let (n, _) = peer_sock.recv_from(&mut buf).unwrap();
        assert_eq!(n, 32);
        assert_eq!(buf[2], 0x00);
        assert_eq!(buf[7], 0x04);
        assert_eq!(buf[9], 0x02);

        // 3. Relay không phải `self.server` gửi SERVER_REPLY cmd=3 -> PHẢI bị bỏ qua (chống rớt cuộc gọi khi đổi relay).
        let stale_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut stale_end = build_end_call_packet(100, &[1, 2, 3, 4], 0x1234_5678);
        stale_end[0] = 0x02;
        stale_sock.send_to(&stale_end, client_addr).unwrap();
        assert!(client.recv_media(&mut buf).unwrap().is_none());
        assert!(!client.take_peer_ended(), "không được nhận EndCall từ relay cũ/lạ");

        // 4. Relay active gửi SERVER_REPLY cmd=3 -> client bật cờ peer_ended.
        client.set_stream_id([1, 2, 3, 4]);
        let mut srv_end = build_end_call_packet(100, &[1, 2, 3, 4], 0x1234_5678);
        srv_end[0] = 0x02;
        peer_sock.send_to(&srv_end, client_addr).unwrap();
        assert!(client.recv_media(&mut buf).unwrap().is_none());
        assert!(client.take_peer_ended());
        assert!(!client.take_peer_ended());

        // 5. Đối phương gửi ReqForward sub=7 (bật cam) / sub=8 (tắt cam) và sub=15 (Forward Ping -> trả sub=16 Pong).
        let mut cam_on_pkt = build_req_forward_camera(200, &[1, 2, 3, 4], 7, true, 0);
        cam_on_pkt[0] = 0x02;
        peer_sock.send_to(&cam_on_pkt, client_addr).unwrap();
        assert!(client.recv_media(&mut buf).unwrap().is_none());
        assert_eq!(client.take_peer_camera_state(), Some(true));
        assert_eq!(client.take_peer_camera_state(), None);

        let cam_off_pkt = build_req_forward_camera(200, &[1, 2, 3, 4], 8, false, 9);
        peer_sock.send_to(&cam_off_pkt, client_addr).unwrap();
        assert!(client.recv_media(&mut buf).unwrap().is_none());
        assert_eq!(client.take_peer_camera_state(), Some(false));

        let fwd_ping = build_req_forward(200, &[1, 2, 3, 4], 42, REQ_FWD_PING, &[1, 2, 3, 4]);
        peer_sock.send_to(&fwd_ping, client_addr).unwrap();
        assert!(client.recv_media(&mut buf).unwrap().is_none());
        let (n, _) = peer_sock.recv_from(&mut buf).unwrap();
        let pong = parse_req_forward(&buf[..n]).expect("phải trả ReqForward Pong");
        assert_eq!(pong.sub_cmd, REQ_FWD_PONG);
        assert_eq!(pong.seq, 42);
        assert_eq!(pong.payload, vec![1, 2, 3, 4]);
    }
}
