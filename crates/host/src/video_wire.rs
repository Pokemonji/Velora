#[path = "tailnet_socket.rs"]
mod tailnet_socket;
use std::{io, io::Write, net::{SocketAddr, UdpSocket, TcpStream}, time::Duration};

use crate::controller_wire::ControllerReader;
use crate::audio_wire::AudioSender;

enum VideoOutput {
    Udp(UdpSocket),
    Tcp(TcpStream),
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
            let stream = tailnet_socket::tcp_connect(&target, Duration::from_secs(10))?;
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
            VideoOutput::Tcp(stream)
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
