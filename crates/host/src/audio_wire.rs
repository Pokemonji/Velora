#[path = "tailnet_socket.rs"]
mod tailnet_socket;
use rusty_opus::{Application, OpusEncoder};
use std::{
    collections::VecDeque,
    error::Error,
    io::{self, Write},
    net::{SocketAddr, TcpStream},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const FRAME: usize = 960; // 20 ms
const SAMPLES: usize = FRAME * CHANNELS;
const RAW_BYTES: usize = SAMPLES * 4;
const PCM_BYTES: usize = SAMPLES * 2;
const MAX_PAYLOAD: usize = 4096;

type AudioResult<T> = Result<T, Box<dyn Error>>;

pub struct AudioSender {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AudioSender {
    // target is already validated by the video sender; audio is video port + 1.
    pub fn start(mut target: SocketAddr, pcm: bool) -> io::Result<Self> {
        let port = target.port().checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Audio port out of range"))?;
        target.set_port(port);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let worker = thread::Builder::new().name("velora-audio".into()).spawn(move || {
            if let Err(e) = stream_audio(target, pcm, flag.as_ref()) {
                if !flag.load(Ordering::Relaxed) {
                    eprintln!("Audio stopped: {e}. Video and controller remain independent.");
                }
            }
        })?;
        Ok(Self { stop, worker: Some(worker) })
    }
}

impl Drop for AudioSender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

// RSA1, codec (1=Opus, 2=PCM16LE), channels, frame samples, sample rate.
fn hello(pcm: bool) -> [u8; 12] {
    let mut h = [0; 12];
    h[..4].copy_from_slice(b"RSA1");
    h[4] = if pcm { 2 } else { 1 };
    h[5] = CHANNELS as u8;
    h[6..8].copy_from_slice(&(FRAME as u16).to_be_bytes());
    h[8..12].copy_from_slice(&RATE.to_be_bytes());
    h
}

// One complete record per write: sequence (u32 BE), length (u16 BE), payload.
fn record(seq: u32, data: &[u8], dst: &mut Vec<u8>) -> io::Result<()> {
    if data.is_empty() || data.len() > MAX_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Bad audio packet size"));
    }
    dst.clear();
    dst.extend_from_slice(&seq.to_be_bytes());
    dst.extend_from_slice(&(data.len() as u16).to_be_bytes());
    dst.extend_from_slice(data);
    Ok(())
}

fn clean_sample(raw: [u8; 4]) -> f32 {
    let value = f32::from_le_bytes(raw);
    if value.is_finite() { value.clamp(-1.0, 1.0) } else { 0.0 }
}

fn pcm16(samples: &[f32], dst: &mut [u8]) {
    for (sample, out) in samples.iter().zip(dst.chunks_exact_mut(2)) {
        let s = if sample.is_finite() { *sample } else { 0.0 };
        let s = (s.clamp(-1.0, 1.0) * 32768.0).round() as i16;
        out.copy_from_slice(&s.to_le_bytes());
    }
}

struct ComScope;
impl Drop for ComScope {
    fn drop(&mut self) { unsafe { wasapi::deinitialize(); } }
}

fn connect(target: SocketAddr, stop: &AtomicBool) -> io::Result<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Audio session stopped"));
        }
        match tailnet_socket::tcp_connect(&target, Duration::from_millis(400)) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn stream_audio(target: SocketAddr, pcm: bool, stop: &AtomicBool) -> AudioResult<()> {
    let mut socket = connect(target, stop)?;
    socket.set_nodelay(true)?;
    socket.set_write_timeout(Some(Duration::from_millis(500)))?;
    if stop.load(Ordering::Relaxed) { return Ok(()); }

    // Initialize COM on the same dedicated worker that owns the WASAPI objects.
    wasapi::initialize_mta().ok()?;
    let _com = ComScope;
    let enumerator = DeviceEnumerator::new()?;
    let device = enumerator.get_default_device(Direction::Render)?;
    println!("Audio output: {}", device.get_friendlyname()?);
    let mut client = device.get_iaudioclient()?;
    let wave = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, CHANNELS, None);
    let mode = StreamMode::PollingShared {
        autoconvert: true,
        buffer_duration_hns: 1_000_000, // 100 ms endpoint capacity; poll every 4 ms.
    };
    // Render endpoint + capture direction = WASAPI loopback, not microphone.
    client.initialize_client(&wave, Direction::Capture, mode, None)?;
    let capture = client.get_audiocaptureclient()?;
    let mut encoder = if pcm {
        None
    } else {
        let mut encoder = OpusEncoder::new(RATE as i32, CHANNELS, Application::RestrictedLowDelay)
            .map_err(|e| format!("Opus init: {e:?}"))?;
        encoder.bitrate_bps = 128_000;
        encoder.complexity = 3;
        Some(encoder)
    };

    socket.write_all(&hello(pcm))?;
    client.start_stream()?;
    println!("Audio connected to {target}: 48 kHz stereo {} (20 ms frames)",
        if pcm { "PCM16" } else { "Opus 128 kb/s target" });

    let result: AudioResult<()> = (|| {
        let mut queue = VecDeque::with_capacity(RAW_BYTES * 5);
        let mut samples = [0f32; SAMPLES];
        let mut pcm_data = [0u8; PCM_BYTES];
        let mut opus_data = [0u8; 1500];
        let mut framed = Vec::with_capacity(6 + MAX_PAYLOAD);
        let mut seq = 0u32;
        let mut dropped = 0u64;
        let mut last_log = Instant::now();

        while !stop.load(Ordering::Relaxed) {
            // Drain available capture packets without waiting for audio during silence.
            for _ in 0..32 {
                if stop.load(Ordering::Relaxed) || capture.get_next_packet_size()?.unwrap_or(0) == 0 {
                    break;
                }
                capture.read_from_device_to_deque(&mut queue)?;
                // Bound the captured backlog; drop whole old 20 ms chunks.
                while queue.len() > RAW_BYTES * 4 {
                    drop(queue.drain(..RAW_BYTES));
                    dropped += 1;
                }
            }
            while queue.len() >= RAW_BYTES && !stop.load(Ordering::Relaxed) {
                for sample in &mut samples {
                    let bytes = [
                        queue.pop_front().unwrap(),
                        queue.pop_front().unwrap(),
                        queue.pop_front().unwrap(),
                        queue.pop_front().unwrap(),
                    ];
                    *sample = clean_sample(bytes);
                }
                let payload: &[u8] = if let Some(encoder) = &mut encoder {
                    let n = encoder.encode(&samples, FRAME, &mut opus_data)
                        .map_err(|e| format!("Opus encode: {e:?}"))?;
                    &opus_data[..n]
                } else {
                    pcm16(&samples, &mut pcm_data);
                    &pcm_data
                };
                record(seq, payload, &mut framed)?;
                socket.write_all(&framed)?;
                seq = seq.wrapping_add(1);
                if seq == 1 {
                    println!("Audio: first packet sent ({} bytes)", payload.len());
                }
            }
            if last_log.elapsed() >= Duration::from_secs(5) {
                println!("Audio: packets sent={seq} dropped capture chunks={dropped}");
                last_log = Instant::now();
            }
            thread::sleep(Duration::from_millis(4));
        }
        Ok(())
    })();
    let _ = client.stop_stream();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn audio_framing_matches_client() {
        assert_eq!(hello(false), [82,83,65,49,1,2,3,192,0,0,187,128]);
        assert_eq!(hello(true)[4], 2);
        let mut bytes = Vec::new();
        record(7, &[12,34,56], &mut bytes).unwrap();
        assert_eq!(bytes, [0,0,0,7,0,3,12,34,56]);
        assert!(record(8,&[],&mut bytes).is_err());
        assert!(record(8,&[0; MAX_PAYLOAD+1],&mut bytes).is_err());
    }
    #[test]
    fn pcm_conversion_clips_and_handles_silence() {
        let mut out = [0u8;8];
        pcm16(&[-1.0,0.0,1.0,f32::NAN], &mut out);
        assert_eq!(out,[0,128,0,0,255,127,0,0]);
    }
    #[test]
    fn opus_20ms_stereo_round_trip() {
        let mut enc = OpusEncoder::new(RATE as i32, CHANNELS, Application::RestrictedLowDelay).unwrap();
        enc.bitrate_bps = 128_000;
        let mut packet = [0u8;1500];
        let pcm: Vec<f32> = (0..FRAME).flat_map(|n| {
            let s = (n as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.2;
            [s,s]
        }).collect();
        let n = enc.encode(&pcm, FRAME, &mut packet).unwrap();
        assert!((1..=1500).contains(&n));
        let mut dec = rusty_opus::OpusDecoder::new(RATE as i32,CHANNELS).unwrap();
        let mut out = [0f32;SAMPLES];
        assert_eq!(dec.decode(&packet[..n],FRAME,&mut out).unwrap(),FRAME);
    }
}
