#[path = "tailnet_socket.rs"]
mod tailnet_socket;
use std::{io, io::Write, net::{SocketAddr, UdpSocket, TcpStream}, time::Duration};

use crate::controller_wire::ControllerReader;
use crate::audio_wire::AudioSender;

enum VideoOutput {
    Udp(UdpSocket),
    Tcp(TcpStream),
    Hybrid(AdaptiveUdp),
}

const HEADER: usize = 32;
const PACKET: usize = 1200;
const PAYLOAD: usize = PACKET - HEADER;
const MAX_FRAME: usize = 4 * 1024 * 1024;

fn annex_b_nals(bytes: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut pos = 0;
    while pos + 3 <= bytes.len() {
        let prefix = if bytes[pos..].starts_with(&[0, 0, 0, 1]) { 4 }
            else if bytes[pos..].starts_with(&[0, 0, 1]) { 3 } else { 0 };
        if prefix != 0 {
            starts.push((pos, pos + prefix));
            pos += prefix;
        } else { pos += 1; }
    }
    starts.iter().enumerate().filter_map(|(i, &(_, start))| {
        let end = starts.get(i + 1).map(|x| x.0).unwrap_or(bytes.len());
        (start < end).then_some(&bytes[start..end])
    }).collect()
}

fn parameter_set(nal: &[u8]) -> Vec<u8> {
    let mut data = vec![0, 0, 0, 1];
    data.extend_from_slice(nal);
    data
}

pub struct VideoSender {
    output: VideoOutput,
    _controller_reader: Option<ControllerReader>,
    // RSP_AUDIO_V1: independently managed optional audio worker.
    _audio_sender: Option<AudioSender>,
    target: SocketAddr,
    sequence: u32,
    // RSP_STARTUP_V1: elapsed from the connected video sender's construction.
    startup: std::time::Instant,
    first_idr_reported: bool,
    // RSP_60FPS_V1: reuse a single output allocation for complete TCP pictures.
    tcp_batch: Vec<u8>,
    width: u16,
    height: u16,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

impl VideoSender {
    pub fn new(target: SocketAddr, width: u32, height: u32) -> io::Result<Self> {
        let permitted = match target.ip() {
            std::net::IpAddr::V4(ip) => {
                let o = ip.octets();
                ip.is_loopback() || ip.is_private() ||
                    (o[0] == 100 && (64..128).contains(&o[1]))
            }
            _ => false,
        };
        if !permitted || target.port() == 0 || width == 0 || height == 0 ||
            width > 4096 || height > 2160 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "Use the phone's private LAN or Tailscale IPv4 address and a supported resolution"));
        }
        let gamepad = std::env::args().any(|arg| arg == "--gamepad");
        let tcp = std::env::args().any(|arg| arg == "--tcp");
        let hybrid = std::env::args().any(|arg| arg == "--udp-video");
        if hybrid {
            let allowed = match target.ip() {
                std::net::IpAddr::V4(ip) => { let o = ip.octets(); o[0] == 100 && (64..128).contains(&o[1]) }
                _ => false,
            };
            if !tcp || !allowed {
                return Err(io::Error::new(io::ErrorKind::InvalidInput,
                    "--udp-video requires --tcp and a trusted Tailscale IPv4 peer"));
            }
        }
        let audio_pcm = std::env::args().any(|arg| arg == "--audio-pcm");
        let audio_enabled = audio_pcm || std::env::args().any(|arg| arg == "--audio");
        if audio_enabled && !tcp {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Audio currently requires --tcp"));
        }
        if gamepad {
            let tailnet_ip = match target.ip() {
                std::net::IpAddr::V4(ip) => {
                    let o = ip.octets();
                    o[0] == 100 && (64..128).contains(&o[1])
                }
                _ => false,
            };
            if !tcp || !tailnet_ip {
                return Err(io::Error::new(io::ErrorKind::InvalidInput,
                    "--gamepad requires --tcp and your phone's private Tailscale IPv4"));
            }
        }
        let mut controller_reader = None;
        let mut audio_sender = None;
        let output = if tcp {
            let mut stream = tailnet_socket::tcp_connect(&target, Duration::from_secs(10))?;
            stream.set_nodelay(true)?;
            stream.set_write_timeout(Some(Duration::from_secs(5)))?;
            println!("TCP connected to {target}");
            controller_reader = Some(ControllerReader::start(&stream, gamepad)?);
            if audio_enabled {
                // Audio initialization happens off-thread and is never required for video.
                match AudioSender::start(target, audio_pcm) {
                    Ok(worker) => audio_sender = Some(worker),
                    Err(e) => eprintln!("Cannot start audio: {e}; continuing video."),
                }
            }
            if hybrid {
                // Android binds UDP before opening its TCP listener. The zero
                // length record is reserved for transport negotiation.
                let udp = tailnet_socket::udp_bind()?;
                udp.connect(target)?;
                udp.set_nonblocking(true)?;
                let port = udp.local_addr()?.port().to_be_bytes();
                let mut hello = [0u8; 8];
                hello[2..6].copy_from_slice(b"RSPU");
                hello[6..8].copy_from_slice(&port);
                stream.write_all(&hello)?;
                if rs2_enabled() {
                    println!("UDP video enabled: RS2 FEC 8+2 | V4 {} | TCP input/audio retained.", hybrid_tx_options().name);
                } else {
                    println!("UDP video enabled: XOR FEC 8:1; 1200-byte datagrams; TX mode: {}; TCP input/audio retained.", hybrid_tx_options().name);
                }
                VideoOutput::Hybrid(AdaptiveUdp::new(udp)?)
            } else {
                VideoOutput::Tcp(stream)
            }
        } else {
            println!("UDP destination: {target}");
            VideoOutput::Udp(tailnet_socket::udp_bind()?)
        };
        Ok(Self {
            output,
            _controller_reader: controller_reader,
            _audio_sender: audio_sender,
            target, sequence: 0, width: width as u16, height: height as u16,
            startup: std::time::Instant::now(), first_idr_reported: false,
            tcp_batch: Vec::new(),
            sps: Vec::new(), pps: Vec::new(),
        })
    }

    pub fn pictures_sent(&self) -> u32 { self.sequence }

    pub fn send_frame(&mut self, data: &[u8], pts_us: u64) -> io::Result<()> {
        let nals = annex_b_nals(data);
        let mut has_picture = false;
        let mut idr = false;
        let mut has_sps = false;
        let mut has_pps = false;
        for nal in nals {
            match nal[0] & 31 {
                1..=4 => has_picture = true,
                5 => { has_picture = true; idr = true; }
                7 => { self.sps = parameter_set(nal); has_sps = true; }
                8 => { self.pps = parameter_set(nal); has_pps = true; }
                _ => {}
            }
        }
        // Codec configuration-only buffers are cached for the next IDR.
        if !has_picture { return Ok(()); }
        // A joining or recovering decoder gets SPS/PPS at every IDR.
        let mut prefixed = Vec::new();
        let payload = if idr && (!has_sps || !has_pps) {
            if !has_sps { prefixed.extend_from_slice(&self.sps); }
            if !has_pps { prefixed.extend_from_slice(&self.pps); }
            prefixed.extend_from_slice(data);
            &prefixed[..]
        } else { data };
        if payload.len() > MAX_FRAME {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "H264 frame exceeds size limit"));
        }
        let count = payload.len().div_ceil(PAYLOAD);
        let seq = self.sequence;
        let first_picture = seq == 0;
        let first_idr = idr && !self.first_idr_reported;
        let send_start = std::time::Instant::now();
        if first_picture || first_idr {
            println!("Startup: picture seq={} IDR={} SPS={} PPS={} bytes={} at {} ms",
                seq, idr, !self.sps.is_empty(), !self.pps.is_empty(),
                payload.len(), self.startup.elapsed().as_millis());
        }
        self.sequence = self.sequence.wrapping_add(1);
        let mut packet = [0u8; PACKET];
        packet[0..4].copy_from_slice(b"RSP1");
        packet[4..8].copy_from_slice(&seq.to_be_bytes());
        packet[8..16].copy_from_slice(&pts_us.to_be_bytes());
        packet[18..20].copy_from_slice(&(count as u16).to_be_bytes());
        packet[20..24].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        packet[24..26].copy_from_slice(&self.width.to_be_bytes());
        packet[26..28].copy_from_slice(&self.height.to_be_bytes());
        packet[28] = u8::from(idr);
        if let VideoOutput::Hybrid(socket) = &mut self.output {
            socket.send_picture(payload, &packet)?;
        } else {
        if matches!(&self.output, VideoOutput::Tcp(_)) {
            self.tcp_batch.clear();
            self.tcp_batch.reserve(payload.len() + count * (HEADER + 2));
        }
        for (index, chunk) in payload.chunks(PAYLOAD).enumerate() {
            packet[16..18].copy_from_slice(&(index as u16).to_be_bytes());
            packet[HEADER..HEADER + chunk.len()].copy_from_slice(chunk);
            let length = HEADER + chunk.len();
            match &mut self.output {
                VideoOutput::Udp(socket) => {
                    socket.send_to(&packet[..length], self.target)?;
                }
                VideoOutput::Hybrid(_) => unreachable!("hybrid UDP handled above"),
                VideoOutput::Tcp(_) => {
                    // The same individual records, concatenated into one TCP write.
                    self.tcp_batch.extend_from_slice(&(length as u16).to_be_bytes());
                    self.tcp_batch.extend_from_slice(&packet[..length]);
                }
            }
        }
        if let VideoOutput::Tcp(stream) = &mut self.output {
            stream.write_all(&self.tcp_batch)?;
        }
        }
        if first_picture || first_idr {
            println!("Startup: picture seq={} sent in {} ms at {} ms",
                seq, send_start.elapsed().as_millis(), self.startup.elapsed().as_millis());
        }
        if first_idr { self.first_idr_reported = true; }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tcp_batch_preserves_existing_record_framing() {
        use std::io::Read;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = listener.local_addr().unwrap();
        let tcp = TcpStream::connect(target).unwrap();
        let (mut reader, _) = listener.accept().unwrap();
        reader.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut sender = VideoSender {
            output: VideoOutput::Tcp(tcp),
            _controller_reader: None,
            _audio_sender: None,
            target, sequence: 0, width: 1920, height: 1080,
            startup: std::time::Instant::now(), first_idr_reported: false,
            tcp_batch: Vec::new(), sps: Vec::new(), pps: Vec::new(),
        };
        let config = [0,0,0,1,0x67,9,0,0,0,1,0x68,8];
        sender.send_frame(&config, 0).unwrap();
        let mut idr = vec![0,0,0,1,0x65];
        idr.resize(2500, 42);
        sender.send_frame(&idr, 1234).unwrap();
        let mut joined = Vec::new();
        for index in 0..3u16 {
            let mut size = [0u8;2];
            reader.read_exact(&mut size).unwrap();
            let len = u16::from_be_bytes(size) as usize;
            assert!((HEADER..=PACKET).contains(&len));
            let mut packet = vec![0u8;len];
            reader.read_exact(&mut packet).unwrap();
            assert_eq!(&packet[..4], b"RSP1");
            assert_eq!(&packet[8..16], &1234u64.to_be_bytes());
            assert_eq!(&packet[16..18], &index.to_be_bytes());
            assert_eq!(packet[28], 1);
            joined.extend_from_slice(&packet[HEADER..]);
        }
        assert_eq!(&joined[..12], &config);
        assert_eq!(&joined[12..], &idr);
        assert_eq!(sender.pictures_sent(), 1);
    }

    #[test]
    fn annex_b_handles_three_and_four_byte_start_codes() {
        assert_eq!(annex_b_nals(&[0,0,0,1,0x67,3,0,0,1,0x68,4]),
            vec![&[0x67,3][..], &[0x68,4][..]]);
    }
    #[test]
    fn frame_packetization_and_parameter_sets() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        let mut sender = VideoSender::new(receiver.local_addr().unwrap(), 1920,1080).unwrap();
        sender.send_frame(&[0,0,0,1,0x67,9,0,0,0,1,0x68,8], 0).unwrap();
        let mut idr = vec![0,0,0,1,0x65];
        idr.resize(2500, 42);
        sender.send_frame(&idr, 1234).unwrap();
        let mut joined = Vec::new();
        for index in 0..3u16 {
            let mut packet = [0u8; PACKET];
            let (size, _) = receiver.recv_from(&mut packet).unwrap();
            assert_eq!(&packet[0..4], b"RSP1");
            assert_eq!(&packet[8..16], &1234u64.to_be_bytes());
            assert_eq!(&packet[16..18], &index.to_be_bytes());
            assert_eq!(packet[28], 1);
            joined.extend_from_slice(&packet[HEADER..size]);
        }
        assert_eq!(&joined[..12], &[0,0,0,1,0x67,9,0,0,0,1,0x68,8]);
        assert_eq!(&joined[12..], &idr);
    }
}

// RSP_HYBRID_V1: XOR parity, one repair per group of up to eight fragments.
const FEC_GROUP: usize = 8;

fn fec_packet(payload: &[u8], header: &[u8], group_start: usize) -> ([u8; PACKET], usize) {
    let start = group_start * PAYLOAD;
    let size = (payload.len() - start).min(PAYLOAD);
    let mut parity = [0u8; PACKET];
    parity[..HEADER].copy_from_slice(&header[..HEADER]);
    parity[..4].copy_from_slice(b"RSPF");
    parity[16..18].copy_from_slice(&(group_start as u16).to_be_bytes());
    for part in payload[start..].chunks(PAYLOAD).take(FEC_GROUP) {
        for (dst, src) in parity[HEADER..].iter_mut().zip(part) {
            *dst ^= *src;
        }
    }
    (parity, HEADER + size)
}

fn udp_datagram(socket: &UdpSocket, data: &[u8]) -> io::Result<()> {
    match socket.send(data) {
        Ok(n) if n == data.len() => Ok(()),
        Ok(_) => Err(io::Error::other("Partial UDP datagram")),
        // A congested socket drops a packet, not an unlimited amount of time.
        // Receiver FEC and the keyframe recovery path handle the missing data.
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            use std::sync::atomic::{AtomicU64, Ordering};
            static DROPS: AtomicU64 = AtomicU64::new(0);
            let dropped = DROPS.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped.is_power_of_two() { eprintln!("UDP local socket drops: {dropped}"); }
            Ok(())
        },
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[test]
fn parity_repairs_missing_fragment() {
    let data: Vec<u8> = (0..PAYLOAD*2+19).map(|i| (i%251) as u8).collect();
    let (p,n) = fec_packet(&data, &[0; HEADER], 0);
    assert_eq!(n, PACKET);
    assert_eq!(&p[..4], b"RSPF");
    let mut repaired = p[HEADER..].to_vec();
    for chunk in data[PAYLOAD..].chunks(PAYLOAD) {
        for (d,s) in repaired.iter_mut().zip(chunk) { *d ^= *s; }
    }
    assert_eq!(&repaired[..], &data[..PAYLOAD]);
}


// RSP_UDP_BURST_V2: compatible with the existing RSP1/RSPF Android assembler.
// FEC bytes, group boundaries, headers and total datagram count are unchanged.
// Original algorithm: stripe emission across independent XOR groups and
// limit deliberate sender-side pacing to a small per-picture time budget.
#[derive(Clone, Copy)]
struct HybridTxOptions {
    name: &'static str,
    stripe: bool,
    pace: bool,
}

fn hybrid_tx_options() -> HybridTxOptions {
    use std::sync::OnceLock;
    static OPTIONS: OnceLock<HybridTxOptions> = OnceLock::new();
    *OPTIONS.get_or_init(|| {
        let value = std::env::var("RSP_UDP_MODE")
            .unwrap_or_else(|_| "balanced".to_owned())
            .trim()
            .to_ascii_lowercase();
        match value.as_str() {
            "legacy" => HybridTxOptions { name: "legacy", stripe: false, pace: false },
            "stripe" => HybridTxOptions { name: "stripe", stripe: true, pace: false },
            "pace" => HybridTxOptions { name: "pace", stripe: false, pace: true },
            "balanced" => HybridTxOptions { name: "balanced", stripe: true, pace: true },
            _ => {
                eprintln!("Unknown RSP_UDP_MODE; using balanced");
                HybridTxOptions { name: "balanced", stripe: true, pace: true }
            }
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HybridSlot {
    Data(usize),
    Parity(usize), // first fragment index of the existing eight-fragment group
}

// The receiver already accepts fragment indices in any order. No allocation
// is required to schedule them: emit the same set in either layout.
fn visit_udp_slots(
    count: usize,
    stripe: bool,
    mut visit: impl FnMut(HybridSlot) -> io::Result<()>,
) -> io::Result<()> {
    let groups = count.div_ceil(FEC_GROUP);
    if stripe && groups > 1 {
        // For a long access unit, a short burst of lost packets is spread
        // across independent parity groups instead of exhausting one group.
        // Parity for a group is never sent before its own last data packet.
        for offset in 0..FEC_GROUP {
            for group in 0..groups {
                let index = group * FEC_GROUP + offset;
                if index < count {
                    visit(HybridSlot::Data(index))?;
                }
            }
        }
        for group in 0..groups {
            visit(HybridSlot::Parity(group * FEC_GROUP))?;
        }
    } else {
        // Exact previous wire order (also used for single-group frames).
        for group in 0..groups {
            let first = group * FEC_GROUP;
            for index in first..count.min(first + FEC_GROUP) {
                visit(HybridSlot::Data(index))?;
            }
            visit(HybridSlot::Parity(first))?;
        }
    }
    Ok(())
}

const HYBRID_PACE_BATCH: usize = 3;
const HYBRID_PACE_SMALL_PACKET_COUNT: usize = 12;
const HYBRID_PACE_GAP_US: u64 = 250;
const HYBRID_PACE_MAX_US: u64 = 4_000;

// Absolute offsets from starting this picture, never a cumulative sleep.
// Ordinary small frames go immediately. Even if Windows deschedules the
// worker, this function will not add a catch-up delay afterward.
fn udp_pace_target_us(position: usize, total: usize, enabled: bool) -> u64 {
    if !enabled || total <= HYBRID_PACE_SMALL_PACKET_COUNT || position >= total {
        return 0;
    }
    let gaps = (total - 1) / HYBRID_PACE_BATCH;
    if gaps == 0 {
        return 0;
    }
    let budget = (gaps as u64).saturating_mul(HYBRID_PACE_GAP_US).min(HYBRID_PACE_MAX_US);
    budget * (position / HYBRID_PACE_BATCH) as u64 / gaps as u64
}

// Only runs on the existing async video TX worker, not on capture/encoder.
// A short spin avoids Windows coarse sleep granularity. The absolute pacing
// deadline is capped at four milliseconds per picture; scheduling or actual
// socket processing can still take longer.
fn send_hybrid_picture(
    socket: &UdpSocket,
    payload: &[u8],
    header: &[u8; PACKET],
) -> io::Result<()> {
    use std::time::{Duration, Instant};

    if rs2_enabled() {
        return send_rs2_picture(socket, payload, header);
    }
    let mode = hybrid_tx_options();
    let count = payload.len().div_ceil(PAYLOAD);
    if count == 0 {
        return Ok(());
    }
    let total = count + count.div_ceil(FEC_GROUP);
    let started = Instant::now();
    let mut position = 0usize;
    let mut wait_us = 0u64;
    let mut packet = *header;

    visit_udp_slots(count, mode.stripe, |slot| {
        let target = Duration::from_micros(udp_pace_target_us(position, total, mode.pace));
        if !target.is_zero() && started.elapsed() < target {
            let waited_from = Instant::now();
            while started.elapsed() < target {
                std::hint::spin_loop();
            }
            wait_us = wait_us.saturating_add(waited_from.elapsed().as_micros() as u64);
        }

        match slot {
            HybridSlot::Data(index) => {
                let start = index * PAYLOAD;
                let end = payload.len().min(start + PAYLOAD);
                let chunk = &payload[start..end];
                packet[16..18].copy_from_slice(&(index as u16).to_be_bytes());
                packet[HEADER..HEADER + chunk.len()].copy_from_slice(chunk);
                udp_datagram(socket, &packet[..HEADER + chunk.len()])?;
            }
            HybridSlot::Parity(group_start) => {
                let (parity, n) = fec_packet(payload, header, group_start);
                udp_datagram(socket, &parity[..n])?;
            }
        }
        position += 1;
        Ok(())
    })?;
    debug_assert_eq!(position, total);

    // Do not change the prior WouldBlock/drop semantics or count attempts
    // as acknowledgements. The independent local socket drop log remains.
    if mode.name != "legacy" {
        report_hybrid_window(
            mode, header[28] != 0, payload.len(), total, count > FEC_GROUP,
            wait_us, started.elapsed().as_micros() as u64,
        );
    }
    Ok(())
}

struct HybridTxWindow {
    start: std::time::Instant,
    pictures: u64,
    idrs: u64,
    striped: u64,
    pace_waited: u64,
    attempts: u64,
    max_packets: usize,
    max_bytes: usize,
    max_wait_us: u64,
    max_send_us: u64,
}

impl HybridTxWindow {
    fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            pictures: 0, idrs: 0, striped: 0, pace_waited: 0, attempts: 0,
            max_packets: 0, max_bytes: 0, max_wait_us: 0, max_send_us: 0,
        }
    }
}

fn report_hybrid_window(
    mode: HybridTxOptions,
    idr: bool,
    bytes: usize,
    datagrams: usize,
    multiple_groups: bool,
    wait_us: u64,
    send_us: u64,
) {
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;
    static WINDOW: OnceLock<Mutex<HybridTxWindow>> = OnceLock::new();
    let mutex = WINDOW.get_or_init(|| Mutex::new(HybridTxWindow::new()));
    let mut w = mutex.lock().unwrap_or_else(|e| e.into_inner());
    w.pictures += 1;
    if idr { w.idrs += 1; }
    if mode.stripe && multiple_groups { w.striped += 1; }
    if wait_us > 0 { w.pace_waited += 1; }
    w.attempts += datagrams as u64;
    w.max_packets = w.max_packets.max(datagrams);
    w.max_bytes = w.max_bytes.max(bytes);
    w.max_wait_us = w.max_wait_us.max(wait_us);
    w.max_send_us = w.max_send_us.max(send_us);
    if w.start.elapsed() >= Duration::from_secs(2) {
        println!(
            "UDP TX V4 | mode {} | pictures {} | IDR {} | striped {} | paced {} | datagram attempts {} | peak packets/picture {} | peak picture {} KiB | pace wait max {:.2} ms | send max {:.2} ms",
            mode.name, w.pictures, w.idrs, w.striped, w.pace_waited, w.attempts,
            w.max_packets, w.max_bytes.div_ceil(1024),
            w.max_wait_us as f64 / 1000.0, w.max_send_us as f64 / 1000.0,
        );
        *w = HybridTxWindow::new();
    }
}

#[cfg(test)]
mod udp_burst_v2_tests {
    use super::*;

    fn schedule(count: usize, stripe: bool) -> Vec<HybridSlot> {
        let mut slots = Vec::new();
        visit_udp_slots(count, stripe, |slot| {
            slots.push(slot);
            Ok(())
        }).unwrap();
        slots
    }

    #[test]
    fn schedule_preserves_every_fragment_and_parity_group() {
        for count in (1..=128).chain([MAX_FRAME.div_ceil(PAYLOAD)]) {
            let groups = count.div_ceil(FEC_GROUP);
            for stripe in [false, true] {
                let slots = schedule(count, stripe);
                assert_eq!(slots.len(), count + groups);
                let mut seen = vec![false; count];
                let mut parities = vec![false; groups];
                for slot in slots {
                    match slot {
                        HybridSlot::Data(index) => {
                            assert!(index < count && !seen[index]);
                            seen[index] = true;
                        }
                        HybridSlot::Parity(first) => {
                            assert_eq!(first % FEC_GROUP, 0);
                            assert!(first < count && !parities[first/FEC_GROUP]);
                            assert!(seen[first..count.min(first + FEC_GROUP)].iter().all(|&v| v));
                            parities[first/FEC_GROUP] = true;
                        }
                    }
                }
                assert!(seen.iter().all(|&v| v) && parities.iter().all(|&v| v));
            }
        }
    }

    #[test]
    fn legacy_schedule_matches_existing_order() {
        let mut expected: Vec<_> = (0..8).map(HybridSlot::Data).collect();
        expected.push(HybridSlot::Parity(0));
        expected.push(HybridSlot::Data(8));
        expected.push(HybridSlot::Parity(8));
        assert_eq!(schedule(9, false), expected);
    }

    // In-memory decoder for the SAME XOR groups. It exercises real fec_packet
    // output and checks reconstructed bytes against the original AU, including
    // a short last fragment. No Android, GPU or socket required.
    fn recover(
        payload: &[u8],
        stripe: bool,
        drop_start: usize,
        drop_len: usize,
    ) -> Option<Vec<u8>> {
        let count = payload.len().div_ceil(PAYLOAD);
        let groups = count.div_ceil(FEC_GROUP);
        let mut data: Vec<Option<Vec<u8>>> = vec![None; count];
        let mut parity: Vec<Option<Vec<u8>>> = vec![None; groups];

        for (position, slot) in schedule(count, stripe).into_iter().enumerate() {
            if (drop_start..drop_start + drop_len).contains(&position) { continue; }
            match slot {
                HybridSlot::Data(index) => {
                    let start = index * PAYLOAD;
                    data[index] = Some(payload[start..payload.len().min(start + PAYLOAD)].to_vec());
                }
                HybridSlot::Parity(first) => {
                    let (p, n) = fec_packet(payload, &[0; HEADER], first);
                    assert_eq!(&p[..4], b"RSPF");
                    assert_eq!(u16::from_be_bytes([p[16],p[17]]) as usize, first);
                    parity[first/FEC_GROUP] = Some(p[HEADER..n].to_vec());
                }
            }
        }
        for (g, parity_packet) in parity.into_iter().enumerate() {
            let first = g * FEC_GROUP;
            let end = count.min(first + FEC_GROUP);
            let missing: Vec<_> = (first..end).filter(|&i| data[i].is_none()).collect();
            if missing.len() > 1 { return None; }
            if let Some(&index) = missing.first() {
                let mut repaired = parity_packet?;
                for part in data[first..end].iter().flatten() {
                    for (dst, src) in repaired.iter_mut().zip(part) { *dst ^= *src; }
                }
                repaired.truncate((payload.len() - index * PAYLOAD).min(PAYLOAD));
                data[index] = Some(repaired);
            }
        }
        let mut out = Vec::with_capacity(payload.len());
        for part in data {
            let part = part?;
            out.extend_from_slice(&part);
        }
        Some(out)
    }

    #[test]
    fn unchanged_xor_repairs_every_single_packet_loss_in_both_orders() {
        for count in [1usize, 2, 7, 8, 9, 17, 24] {
            let payload: Vec<u8> = (0..count * PAYLOAD - 17).map(|i| (i % 251) as u8).collect();
            for stripe in [false, true] {
                let total = schedule(count, stripe).len();
                for lost in 0..total {
                    assert_eq!(recover(&payload, stripe, lost, 1).as_deref(), Some(payload.as_slice()));
                }
            }
        }
    }

    #[test]
    fn striped_three_group_picture_repairs_any_three_consecutive_losses() {
        let payload: Vec<u8> = (0..24 * PAYLOAD - 17).map(|i| (i % 251) as u8).collect();
        let total = schedule(24, true).len();
        // The old ordering loses three data fragments from the same group.
        assert!(recover(&payload, false, 0, 3).is_none());
        // Three fully populated groups cycle through each other on the wire.
        for start in 0..=total-3 {
            assert_eq!(recover(&payload, true, start, 3).as_deref(), Some(payload.as_slice()));
        }
    }

    #[test]
    fn pacing_is_monotonic_capped_and_skips_small_pictures() {
        for total in 1..=512 {
            let mut previous = 0;
            for i in 0..total {
                assert_eq!(udp_pace_target_us(i, total, false), 0);
                let target = udp_pace_target_us(i, total, true);
                assert!(target >= previous && target <= HYBRID_PACE_MAX_US);
                if total <= HYBRID_PACE_SMALL_PACKET_COUNT {
                    assert_eq!(target, 0);
                }
                if i % HYBRID_PACE_BATCH != 0 {
                    assert_eq!(target, previous);
                }
                previous = target;
            }
        }
        assert_eq!(udp_pace_target_us(0, 100, true), 0);
        assert_eq!(udp_pace_target_us(99, 100, true), HYBRID_PACE_MAX_US);
    }
}


// RSP_RS2_V1: systematic two-parity Reed-Solomon erasure code over GF(256).
// P is the existing RSPF XOR packet; Q is RSPQ with coefficient i+1.
// Polynomial 0x11d. Fragment order, size, headers, and TCP hello stay intact.
// Older Android receivers safely ignore RSPQ. No extra parity for singleton
// groups (the existing XOR packet already duplicates that one fragment).
fn rs2_enabled() -> bool {
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        match std::env::var("RSP_FEC_MODE")
            .unwrap_or_else(|_| "rs2".to_owned()).trim().to_ascii_lowercase().as_str() {
            "rs2" => true,
            "xor" => false,
            _ => {
                eprintln!("Unknown RSP_FEC_MODE; using XOR");
                false
            }
        }
    })
}

const fn rs2_mul(mut a: u8, mut b: u8) -> u8 {
    let mut out = 0u8;
    while b != 0 {
        if b & 1 != 0 { out ^= a; }
        let carry = a & 0x80 != 0;
        a <<= 1;
        if carry { a ^= 0x1d; }
        b >>= 1;
    }
    out
}

const fn rs2_make_table() -> [[u8; 256]; FEC_GROUP] {
    let mut table = [[0u8; 256]; FEC_GROUP];
    let mut i = 0;
    while i < FEC_GROUP {
        let mut j = 0;
        while j < 256 {
            table[i][j] = rs2_mul((i + 1) as u8, j as u8);
            j += 1;
        }
        i += 1;
    }
    table
}
const RS2_TABLE: [[u8; 256]; FEC_GROUP] = rs2_make_table();

fn rs2_q_packet(payload: &[u8], header: &[u8], group_start: usize) -> ([u8; PACKET], usize) {
    let start = group_start * PAYLOAD;
    let size = (payload.len() - start).min(PAYLOAD);
    let mut q = [0u8; PACKET];
    q[..HEADER].copy_from_slice(&header[..HEADER]);
    q[..4].copy_from_slice(b"RSPQ");
    q[16..18].copy_from_slice(&(group_start as u16).to_be_bytes());
    for (offset, part) in payload[start..].chunks(PAYLOAD).take(FEC_GROUP).enumerate() {
        let row = &RS2_TABLE[offset];
        for (dst, src) in q[HEADER..].iter_mut().zip(part) {
            *dst ^= row[*src as usize];
        }
    }
    (q, HEADER + size)
}

// RSP_UDP_V4: original bounded packet scheduler. Interleave up to four
// independent RS2 groups, retaining exactly the existing on-wire fragments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rs2Slot { Data(usize), P(usize), Q(usize) }
fn visit_rs2_slots(count:usize, stripe:bool, mut visit:impl FnMut(Rs2Slot)->io::Result<()>)->io::Result<()> {
    let groups=count.div_ceil(FEC_GROUP);
    let depth=if stripe{4}else{1};
    for base in (0..groups).step_by(depth) {
        let end=(base+depth).min(groups);
        for offset in 0..FEC_GROUP {
            for group in base..end {
                let i=group*FEC_GROUP+offset;
                if i<count {visit(Rs2Slot::Data(i))?;}
            }
        }
        // Separate parity passes so a short loss burst cannot consume both
        // repair shards for the same group when there are other groups.
        for group in base..end {visit(Rs2Slot::P(group*FEC_GROUP))?;}
        for group in base..end {
            if count-group*FEC_GROUP>=2 {visit(Rs2Slot::Q(group*FEC_GROUP))?;}
        }
    }
    Ok(())
}
fn rs2_total(count:usize)->usize {
    if count==0 {return 0}
    let groups=count.div_ceil(FEC_GROUP);
    count+2*groups-usize::from(count%FEC_GROUP==1)
}
fn rs2_pace_us(position:usize,total:usize,fps:u32,configured_bps:u32,enabled:bool)->u64 {
    if !enabled||total<=8||position>=total{return 0}
    // Use a faster-than-average burst rate, not the stream's average rate.
    // Large IDRs cannot monopolize the live TX worker for a whole frame.
    let batch=4usize;
    let groups=(total-1)/batch;
    let rate=(u64::from(configured_bps)*4).clamp(24_000_000,160_000_000);
    let wire_us=(total as u64)*PACKET as u64*8*1_000_000/rate;
    let cap=(420_000/u64::from(fps.clamp(24,120))).min(8_000);
    let budget=wire_us.min(cap);
    budget*(position/batch) as u64/groups as u64
}
fn selected_fps()->u32 {
    static FPS:std::sync::OnceLock<u32>=std::sync::OnceLock::new();
    *FPS.get_or_init(||{
        let args:Vec<_>=std::env::args().collect();
        args.windows(2).find(|w|w[0]=="--fps").and_then(|w|w[1].parse().ok()).unwrap_or(60)
    })
}
fn send_rs2_picture(socket:&UdpSocket,payload:&[u8],header:&[u8;PACKET])->io::Result<()> {
    send_rs2_with_mode(socket,payload,header,hybrid_tx_options())
}
fn send_rs2_with_mode(socket:&UdpSocket,payload:&[u8],header:&[u8;PACKET],mode:HybridTxOptions)->io::Result<()> {
    use std::time::{Duration,Instant};
    let count=payload.len().div_ceil(PAYLOAD);
    if count==0{return Ok(())}
    let total=rs2_total(count);
    let started=Instant::now();
    let mut packet=*header;
    let mut position=0usize;
    let mut waited_us=0u64;
    let bps=ADAPTIVE_MAX.load(AOrd::Relaxed);
    let fps=selected_fps();
    visit_rs2_slots(count,mode.stripe,|slot|{
        let due=Duration::from_micros(rs2_pace_us(position,total,fps,bps,mode.pace));
        if started.elapsed()<due {
            let from=Instant::now();
            while started.elapsed()<due {
                // Avoid millisecond-scale Windows timer quantization.
                // Yield for long waits; spin only near the absolute deadline.
                if due.saturating_sub(started.elapsed())>Duration::from_micros(500) {
                    std::thread::yield_now();
                } else {std::hint::spin_loop();}
            }
            waited_us=waited_us.saturating_add(from.elapsed().as_micros() as u64);
        }
        match slot {
            Rs2Slot::Data(i)=>{
                let start=i*PAYLOAD;
                let bytes=&payload[start..payload.len().min(start+PAYLOAD)];
                packet[16..18].copy_from_slice(&(i as u16).to_be_bytes());
                packet[HEADER..HEADER+bytes.len()].copy_from_slice(bytes);
                udp_datagram(socket,&packet[..HEADER+bytes.len()])?;
            }
            Rs2Slot::P(i)=>{let (p,n)=fec_packet(payload,header,i);udp_datagram(socket,&p[..n])?;}
            Rs2Slot::Q(i)=>{let (q,n)=rs2_q_packet(payload,header,i);udp_datagram(socket,&q[..n])?;}
        }
        position+=1;
        Ok(())
    })?;
    debug_assert_eq!(position,total);
    report_hybrid_window(mode,header[28]!=0,payload.len(),total,count>FEC_GROUP,
        waited_us,started.elapsed().as_micros() as u64);
    Ok(())
}

#[cfg(test)]
mod rs2_wire_tests {
    use super::*;

    fn div(a: u8, b: u8) -> u8 {
        assert_ne!(b, 0);
        (0..=255u8).find(|x| rs2_mul(b, *x) == a).unwrap()
    }

    #[test]
    fn rs2_gf_known_answers_and_inverse() {
        assert_eq!(rs2_mul(2, 0x80), 0x1d);
        assert_eq!(rs2_mul(3, 0x80), 0x9d);
        for a in 1..=255u8 {
            assert_eq!(rs2_mul(a, div(1, a)), 1);
        }
    }

    #[test]
    fn rs2_two_erasure_recovery_on_actual_parity_bytes() {
        let header = [0u8; HEADER];
        for count in 2..=FEC_GROUP {
            let data: Vec<u8> = (0..count*PAYLOAD-19).map(|x| ((x*13+7)%251) as u8).collect();
            let (p, np) = fec_packet(&data, &header, 0);
            let (q, nq) = rs2_q_packet(&data, &header, 0);
            assert_eq!(np, PACKET);
            assert_eq!(nq, PACKET);
            assert_eq!(&q[..4], b"RSPQ");
            for a in 0..count {
                for b in a+1..count {
                    let ca = (a+1) as u8;
                    let cb = (b+1) as u8;
                    let inverse = div(1,ca^cb);
                    for j in 0..PAYLOAD {
                        let original = |i:usize| data.get(i*PAYLOAD+j).copied().unwrap_or(0);
                        let mut px = p[HEADER+j];
                        let mut qx = q[HEADER+j];
                        for i in 0..count {
                            if i == a || i == b {continue;}
                            px ^= original(i);
                            qx ^= rs2_mul((i+1) as u8, original(i));
                        }
                        let x = rs2_mul(inverse, qx ^ rs2_mul(cb,px));
                        let y = px ^ x;
                        assert_eq!(x, original(a));
                        assert_eq!(y, original(b));
                    }
                }
            }
        }
    }

    #[test]
    fn rs2_udp_keeps_order_and_singleton_group_has_no_extra_packet() {
        use std::time::Duration;
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.connect(receiver.local_addr().unwrap()).unwrap();
        let payload = vec![42u8; 8*PAYLOAD+41];
        let mut header = [0u8; PACKET];
        header[..4].copy_from_slice(b"RSP1");
        header[18..20].copy_from_slice(&9u16.to_be_bytes());
        header[20..24].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        send_rs2_with_mode(&sender,&payload,&header,HybridTxOptions{name:"legacy",stripe:false,pace:false}).unwrap();
        let mut expected: Vec<(&[u8;4],usize,usize)> = (0..8).map(|i| (b"RSP1",i,PACKET)).collect();
        expected.extend([(b"RSPF",0,PACKET),(b"RSPQ",0,PACKET),
                         (b"RSP1",8,HEADER+41),(b"RSPF",8,HEADER+41)]);
        let mut buf = [0u8; PACKET];
        for (magic, i, size) in expected {
            let (n, _) = receiver.recv_from(&mut buf).unwrap();
            assert_eq!(n,size);
            assert_eq!(&buf[..4],magic);
            assert_eq!(u16::from_be_bytes([buf[16],buf[17]]) as usize,i);
        }
        receiver.set_nonblocking(true).unwrap();
        assert_eq!(receiver.recv_from(&mut buf).unwrap_err().kind(),io::ErrorKind::WouldBlock);
    }
}

// RSP_ADAPTIVE_V1: original feedback-driven transport, using the existing
// connected Tailscale UDP socket and backwards-compatible video datagrams.
use std::sync::{Arc as AdArc, Mutex as AdMutex};
use std::sync::atomic::{AtomicBool as AdaptiveBool, AtomicU32, Ordering as AOrd};
use std::time::{Duration as ADuration, Instant as AInstant};
use std::collections::VecDeque as AdDeque;
use std::thread::{self as ad_thread, JoinHandle as AdJoinHandle};

const CACHE_BYTES: usize = 2 * 1024 * 1024;
const CACHE_AGE: ADuration = ADuration::from_millis(120);
const RTX_PERIOD: ADuration = ADuration::from_millis(100);
const RTX_MAX_PACKET_COUNT: usize = 32;
static ADAPTIVE_PERCENT: AtomicU32 = AtomicU32::new(100);
static ADAPTIVE_MAX: AtomicU32 = AtomicU32::new(4_000_000);

pub fn adaptive_bitrate(max: u32) -> u32 {
    ADAPTIVE_MAX.store(max, AOrd::Relaxed);
    ((u64::from(max) * u64::from(ADAPTIVE_PERCENT.load(AOrd::Relaxed)) / 100)
        .max(u64::from(max.min(1_000_000)))) as u32
}

fn adaptive_enabled() -> bool {
    !matches!(std::env::var("RSP_ADAPTIVE").as_deref(), Ok("0"))
}

#[derive(Debug)]
struct RateControl {
    percent: u32,
    baseline_ms: u32,
    clean: u32,
    bad:u32,
    delay_ewma:u32,
    last_seq: Option<u32>,
}
impl RateControl {
    fn new() -> Self { Self { percent:100, baseline_ms:0, clean:0,bad:0,delay_ewma:0,last_seq:None } }
    fn report(&mut self, seq: u32, complete: u32, expired: u32, rtt: u32, queue: u32) -> bool {
        if complete > 1000 || expired > 1000 || rtt > 1000 || queue > 64 { return false; }
        if self.last_seq.is_some_and(|last| seq == last || seq.wrapping_sub(last) >= 0x8000_0000) {
            return false;
        }
        self.last_seq = Some(seq);
        if rtt>0 {
            // Slow baseline rise accommodates route changes without treating
            // one historical minimum as a permanent congestion threshold.
            self.baseline_ms=if self.baseline_ms==0{rtt}else{rtt.min(self.baseline_ms.saturating_add(1))};
            self.delay_ewma=if self.delay_ewma==0{rtt}else{(self.delay_ewma*3+rtt+2)/4};
        }
        let old=self.percent;
        let total=complete+expired;
        if total<4 {
            // Idle or very short windows carry insufficient evidence.
            self.clean=0;self.bad=0;
            return false;
        }
        let loss=expired*100/total;
        let inflated=rtt>0&&self.delay_ewma>self.baseline_ms.saturating_add(25);
        let severe=expired>=3&&loss>=15;
        // A single delayed ping is not proof the video is congested.
        let bad=loss>=4||queue>=4||(inflated&&expired>0);
        // Severe loss reacts immediately; mild pressure must persist.
        if severe {
            self.percent=(self.percent*85/100).max(30);
            self.bad=0;self.clean=0;
        } else if bad {
            self.clean=0;self.bad+=1;
            if self.bad>=2 {
                self.percent=(self.percent*92/100).max(30);
                self.bad=0;
            }
        } else if expired==0&&queue<=1&&!inflated {
            self.bad=0;self.clean+=1;
            if self.clean>=4 {
                self.percent=(self.percent+5).min(100);
                self.clean=0;
            }
        } else {self.bad=0;self.clean=0;}
        self.percent != old
    }
}

struct CachedPicture {
    id: u32,
    born: AInstant,
    header: [u8; PACKET],
    data: Vec<u8>,
}
struct AdaptiveState {
    cache: AdDeque<CachedPicture>,
    bytes: usize,
    budget_begin: AInstant,
    budget_used: usize,
    repairs: u64,
    requests: u64,
    rate: RateControl,
    last_report: AInstant,
    last_accepted_report: Option<AInstant>,
}
impl AdaptiveState {
    fn new(now: AInstant) -> Self {
        Self { cache:AdDeque::new(), bytes:0, budget_begin:now, budget_used:0,
            repairs:0, requests:0, rate:RateControl::new(), last_report:now, last_accepted_report:None }
    }
    fn prune(&mut self, now: AInstant) {
        while self.cache.front().is_some_and(|p| now.saturating_duration_since(p.born) > CACHE_AGE) {
            self.bytes -= self.cache.pop_front().unwrap().data.len();
        }
    }
    fn cache(&mut self, now: AInstant, data: &[u8], header: &[u8; PACKET]) {
        self.prune(now);
        if data.is_empty() || data.len() > CACHE_BYTES { return; }
        while self.bytes + data.len() > CACHE_BYTES || self.cache.len() >= 12 {
            self.bytes -= self.cache.pop_front().unwrap().data.len();
        }
        let id = u32::from_be_bytes(header[4..8].try_into().unwrap());
        self.bytes += data.len();
        self.cache.push_back(CachedPicture { id, born: now, header:*header, data:data.to_vec() });
    }
    fn repair(&mut self, now: AInstant, id: u32, indices: &[u16]) -> Vec<Vec<u8>> {
        self.prune(now);
        if now.saturating_duration_since(self.budget_begin) >= RTX_PERIOD {
            self.budget_begin = now;
            self.budget_used = 0;
        }
        // Up to ~20% of the selected encoder bandwidth; cap bursts and
        // never let a feedback packet ask for an unbounded resend.
        let cap = ADAPTIVE_MAX.load(AOrd::Relaxed) as usize * self.rate.percent as usize / 100;
        let budget = (cap / 400).clamp(PACKET * 2, PACKET * 20);
        let Some(p) = self.cache.iter().find(|p| p.id == id) else { return Vec::new(); };
        let count = p.data.len().div_ceil(PAYLOAD);
        let mut out = Vec::new();
        let mut added = Vec::new();
        for &raw in indices.iter().take(RTX_MAX_PACKET_COUNT) {
            let i = if raw == u16::MAX { 0 } else {usize::from(raw)};
            if i >= count || added.contains(&i) { continue; }
            let start = i * PAYLOAD;
            let chunk = &p.data[start..p.data.len().min(start + PAYLOAD)];
            let n = HEADER + chunk.len();
            if self.budget_used + n > budget { break; }
            let mut packet = p.header[..HEADER].to_vec();
            packet[16..18].copy_from_slice(&(i as u16).to_be_bytes());
            packet.extend_from_slice(chunk);
            self.budget_used += n;
            added.push(i);
            out.push(packet);
        }
        self.requests += 1;
        self.repairs += out.len() as u64;
        out
    }
}

fn adaptive_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(data[offset..offset+4].try_into().unwrap())
}

fn parse_nack(data: &[u8]) -> Option<(u32, Vec<u16>)> {
    if data.len() < 10 || &data[..4] != b"RSPN" || (data.len()-8)%2 != 0 ||
        (data.len()-8)/2 > RTX_MAX_PACKET_COUNT {return None;}
    let id = adaptive_u32(data, 4);
    let indices = data[8..].chunks_exact(2)
        .map(|x| u16::from_be_bytes([x[0],x[1]])).collect();
    Some((id, indices))
}

struct AdaptiveUdp {
    socket: UdpSocket,
    state: AdArc<AdMutex<AdaptiveState>>,
    active: AdArc<AdaptiveBool>,
    stop: AdArc<AdaptiveBool>,
    worker: Option<AdJoinHandle<()>>,
}
impl AdaptiveUdp {
    fn new(socket: UdpSocket) -> io::Result<Self> {
        Self::with_enabled(socket, adaptive_enabled())
    }
    fn with_enabled(socket: UdpSocket, enabled: bool) -> io::Result<Self> {
        ADAPTIVE_PERCENT.store(100, AOrd::Relaxed);
        let state = AdArc::new(AdMutex::new(AdaptiveState::new(AInstant::now())));
        let active = AdArc::new(AdaptiveBool::new(false));
        let stop = AdArc::new(AdaptiveBool::new(false));
        let worker = {
            let rx = socket.try_clone()?;
            let (s, a, quit) = (state.clone(), active.clone(), stop.clone());
            Some(ad_thread::Builder::new().name("rsp-adaptive-feedback".into()).spawn(move || {
                let mut data = [0u8; PACKET];
                while !quit.load(AOrd::Relaxed) {
                    match rx.recv(&mut data) {
                        Ok(n) => {
                            let msg = &data[..n];
                            let now = AInstant::now();
                            if n == 12 && &msg[..4] == b"RSPP" {
                                let mut echo = [0u8;12];
                                echo.copy_from_slice(msg);
                                echo[..4].copy_from_slice(b"RSPT");
                                if !a.swap(true, AOrd::Relaxed) {
                                    println!("Adaptive UDP: receiver feedback connected");
                                }
                                let _ = rx.send(&echo);
                            } else if a.load(AOrd::Relaxed) && n == 24 && &msg[..4] == b"RSPR" {
                                let mut x = s.lock().unwrap();
                                if x.last_accepted_report.is_some_and(|t| now.saturating_duration_since(t) < ADuration::from_millis(250)) {
                                    continue;
                                }
                                x.last_accepted_report = Some(now);
                                let changed = enabled && x.rate.report(adaptive_u32(msg,4), adaptive_u32(msg,8),
                                    adaptive_u32(msg,12),adaptive_u32(msg,16),adaptive_u32(msg,20));
                                ADAPTIVE_PERCENT.store(x.rate.percent,AOrd::Relaxed);
                                if changed || now.saturating_duration_since(x.last_report) >= ADuration::from_secs(2) {
                                    println!("ADAPT | RTT {} ms | complete {} | lost {} | queue {} | rate {}% | NACK {} | RTX {}",
                                        adaptive_u32(msg,16), adaptive_u32(msg,8),adaptive_u32(msg,12),
                                        adaptive_u32(msg,20), x.rate.percent,x.requests,x.repairs);
                                    x.last_report = now;
                                }
                            } else if a.load(AOrd::Relaxed) {
                                if let Some((id, indices)) = parse_nack(msg) {
                                    let packets = s.lock().unwrap().repair(now,id,&indices);
                                    for packet in packets { let _ = rx.send(&packet); }
                                }
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            ad_thread::sleep(ADuration::from_millis(1));
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => ad_thread::sleep(ADuration::from_millis(5)),
                    }
                }
            })?)
        };
        Ok(Self { socket, state, active, stop, worker })
    }
    fn send_picture(&self, data: &[u8], header: &[u8;PACKET]) -> io::Result<()> {
        if self.active.load(AOrd::Relaxed) {
            self.state.lock().unwrap().cache(AInstant::now(),data,header);
        }
        // Maintain known-good legacy packet ordering and RS2/XOR fallback.
        send_hybrid_picture(&self.socket,data,header)
    }
}
impl Drop for AdaptiveUdp {
    fn drop(&mut self) {
        self.stop.store(true,AOrd::Relaxed);
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

#[cfg(test)]
mod adaptive_tests {
    use super::*;
    #[test]
    fn rate_decreases_and_recovers_but_ignores_duplicates_and_idle() {
        let mut r=RateControl::new();
        assert!(!r.report(1,30,0,8,0));
        assert!(r.report(2,25,5,70,2));
        let reduced=r.percent;
        assert!(reduced<100);
        assert!(!r.report(2,0,40,200,5));
        for i in 3..7{assert!(!r.report(i,0,0,90,0));}
        assert_eq!(r.percent,reduced);
        for i in 7..30{r.report(i,30,0,8,0);}
        assert!(r.percent>reduced);
        for i in 30..60{r.report(i,20,10,90,6);}
        assert_eq!(r.percent,30);
    }
    #[test]
    fn v4_does_not_punish_single_loss_or_ping_spike() {
        let mut r=RateControl::new();
        r.report(1,30,0,8,0);
        for i in 2..8 {r.report(i,30,0,100,0);}
        assert_eq!(r.percent,100);
        assert!(!r.report(8,29,2,10,0));
        assert!(r.report(9,29,2,10,0));
        assert_eq!(r.percent,92);
    }
    #[test]
    fn nack_parse_is_bounded_and_repair_preserves_header_and_payload() {
        let mut n = b"RSPN".to_vec();
        n.extend_from_slice(&12u32.to_be_bytes());
        n.extend_from_slice(&1u16.to_be_bytes());
        n.extend_from_slice(&u16::MAX.to_be_bytes());
        assert_eq!(parse_nack(&n),Some((12,vec![1,u16::MAX])));
        assert!(parse_nack(&n[..9]).is_none());
        let now = AInstant::now();
        let mut state = AdaptiveState::new(now);
        let mut header = [0;PACKET];
        header[..4].copy_from_slice(b"RSP1");
        header[4..8].copy_from_slice(&12u32.to_be_bytes());
        let p = vec![42u8;PAYLOAD+9];
        state.cache(now,&p,&header);
        let repaired = state.repair(now,12,&[1,1,u16::MAX,99]);
        assert_eq!(repaired.len(),2);
        assert_eq!(&repaired[0][16..18],&1u16.to_be_bytes());
        assert_eq!(&repaired[0][HEADER..], &p[PAYLOAD..]);
        assert_eq!(&repaired[1][HEADER..],&p[..PAYLOAD]);
        assert!(state.repair(now+ADuration::from_millis(121),12,&[0]).is_empty());
    }
    #[test]
    fn cache_memory_and_repair_budget_are_bounded() {
        let now = AInstant::now();
        let mut state = AdaptiveState::new(now);
        let p = vec![0;300_000];
        let mut header = [0;PACKET];
        for id in 0..30u32 {
            header[4..8].copy_from_slice(&id.to_be_bytes());
            state.cache(now,&p,&header);
            assert!(state.bytes <= CACHE_BYTES);
            assert!(state.cache.len() <= 12);
        }
        let indexes: Vec<u16> = (0..32).collect();
        let packets = state.repair(now,29,&indexes);
        assert!(packets.len() <= 20);
        assert!(state.repair(now,29,&indexes).is_empty());
    }
    #[test]
    fn connected_udp_probe_and_selective_retransmit() {
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_read_timeout(Some(ADuration::from_secs(1))).unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.connect(socket.local_addr().unwrap()).unwrap();
        socket.connect(client.local_addr().unwrap()).unwrap();
        socket.set_nonblocking(true).unwrap();
        let sender = AdaptiveUdp::with_enabled(socket,true).unwrap();
        let mut buf = [0u8;PACKET];
        client.send(b"RSPP12345678").unwrap();
        let n = client.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n],b"RSPT12345678");
        let mut header = [0u8;PACKET];
        header[..4].copy_from_slice(b"RSP1");
        header[4..8].copy_from_slice(&7u32.to_be_bytes());
        let payload = vec![87u8;PAYLOAD+3];
        sender.send_picture(&payload,&header).unwrap();
        for _ in 0..if rs2_enabled() {4} else {3} {
            client.recv(&mut buf).unwrap();
        }
        let mut req = b"RSPN".to_vec();
        req.extend_from_slice(&7u32.to_be_bytes());
        req.extend_from_slice(&1u16.to_be_bytes());
        client.send(&req).unwrap();
        let n = client.recv(&mut buf).unwrap();
        assert_eq!(&buf[..4],b"RSP1");
        assert_eq!(&buf[16..18],&1u16.to_be_bytes());
        assert_eq!(&buf[HEADER..n],&[87;3]);
    }

}


// V4 scheduling checks: every packet exactly once, bounded pacing and
// tolerance of consecutive datagram erasures in a 4-group stripe.
#[cfg(test)]
mod v4_tests {
    use super::*;
    fn schedule(n:usize,stripe:bool)->Vec<Rs2Slot>{
        let mut slots=Vec::new();
        visit_rs2_slots(n,stripe,|s|{slots.push(s);Ok(())}).unwrap();
        slots
    }
    #[test]
    fn schedule_covers_all_shards_and_preserves_legacy_order(){
        for n in 0..130{
            let old=schedule(n,false);
            let new=schedule(n,true);
            assert_eq!(old.len(),rs2_total(n));
            assert_eq!(old.len(),new.len());
            for item in old{assert_eq!(new.iter().filter(|v|**v==item).count(),1);}
        }
        assert_eq!(schedule(3,false),vec![Rs2Slot::Data(0),Rs2Slot::Data(1),Rs2Slot::Data(2),Rs2Slot::P(0),Rs2Slot::Q(0)]);
    }
    #[test]
    fn stripe_spreads_bursts(){
        let s=schedule(32,true);
        for burst in s.windows(7) {
            for g in 0..4 {
                let lost=burst.iter().filter(|x| match **x {
                    Rs2Slot::Data(i)|Rs2Slot::P(i)|Rs2Slot::Q(i)=>i/FEC_GROUP==g
                }).count();
                assert!(lost<=2,"{burst:?}");
            }
        }
    }
    #[test]
    fn pacing_is_monotonic_and_respects_frame_budget(){
        for fps in [24,30,60,90,120]{
            for n in [1,8,9,32,100,200,4096] {
                let mut last=0;
                for i in 0..n{
                    let due=rs2_pace_us(i,n,fps,4_000_000,true);
                    assert!(due>=last && due<=8000 && due<=420_000/u64::from(fps));
                    assert_eq!(rs2_pace_us(i,n,fps,4_000_000,false),0);
                    last=due;
                }
                if n>8{assert!(last>0);}
            }
        }
    }
    #[test]
    fn real_udp_striped_order_matches_scheduler() {
        let socket=UdpSocket::bind("127.0.0.1:0").unwrap();
        let client=UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        socket.connect(client.local_addr().unwrap()).unwrap();
        let n=25;
        let data=vec![83u8;n*PAYLOAD-23];
        let mut header=[0u8;PACKET];
        header[..4].copy_from_slice(b"RSP1");
        send_rs2_with_mode(&socket,&data,&header,HybridTxOptions{name:"balanced",stripe:true,pace:true}).unwrap();
        let mut bytes=[0u8;PACKET];
        for slot in schedule(n,true) {
            let len=client.recv(&mut bytes).unwrap();
            let i=u16::from_be_bytes(bytes[16..18].try_into().unwrap()) as usize;
            match slot {
                Rs2Slot::Data(x)=>{assert_eq!(&bytes[..4],b"RSP1");assert_eq!(i,x);assert_eq!(&bytes[HEADER..len],&data[x*PAYLOAD..data.len().min((x+1)*PAYLOAD)]);}
                Rs2Slot::P(x)=>{let (p,n)=fec_packet(&data,&header,x);assert_eq!(&bytes[..len],&p[..n]);}
                Rs2Slot::Q(x)=>{let (q,n)=rs2_q_packet(&data,&header,x);assert_eq!(&bytes[..len],&q[..n]);}
            }
        }
    }
}
