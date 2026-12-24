use std::{
    io::{self, Read},
    net::{Shutdown, TcpStream},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use vigem_client::{Client, TargetId, Xbox360Wired, XButtons, XGamepad};

#[path = "desktop_input.rs"]
mod desktop_input;
use desktop_input::DesktopInput;

const SIZE: usize = 24;
static PEER_DISCONNECTED: AtomicBool = AtomicBool::new(false);
static KEYFRAME_REQUESTED: AtomicBool = AtomicBool::new(false);
pub fn take_keyframe_request() -> bool { KEYFRAME_REQUESTED.swap(false, Ordering::AcqRel) }
pub fn peer_disconnected() -> bool { PEER_DISCONNECTED.load(Ordering::Acquire) }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pad {
    connected: bool,
    buttons: u16,
    lt: u8,
    rt: u8,
    lx: i16,
    ly: i16,
    rx: i16,
    ry: i16,
}

fn parse(data: &[u8; SIZE]) -> Option<(u32, Pad)> {
    if &data[..4] != b"RCP1" || data[20] > 1 || data[21..24] != [0, 0, 0] {
        return None;
    }
    let seq = u32::from_be_bytes(data[4..8].try_into().ok()?);
    let buttons = u16::from_be_bytes(data[8..10].try_into().ok()?);
    if buttons & !0xf7ff != 0 { return None; }
    let connected = data[20] == 1;
    let pad = if connected {
        Pad {
            connected,
            buttons,
            lt: data[10],
            rt: data[11],
            lx: i16::from_be_bytes(data[12..14].try_into().ok()?),
            ly: i16::from_be_bytes(data[14..16].try_into().ok()?),
            rx: i16::from_be_bytes(data[16..18].try_into().ok()?),
            ry: i16::from_be_bytes(data[18..20].try_into().ok()?),
        }
    } else { Pad::default() };
    Some((seq, pad))
}

fn gamepad(p: Pad) -> XGamepad {
    XGamepad {
        buttons: XButtons { raw: p.buttons },
        left_trigger: p.lt,
        right_trigger: p.rt,
        thumb_lx: p.lx,
        thumb_ly: p.ly,
        thumb_rx: p.rx,
        thumb_ry: p.ry,
    }
}

pub struct ControllerReader {
    stop: Arc<AtomicBool>,
    socket: TcpStream,
    thread: Option<JoinHandle<()>>,
}

impl ControllerReader {
    pub fn start(stream: &TcpStream, inject: bool) -> io::Result<Self> {
        let desktop = std::env::args().any(|a| a == "--input");
        if desktop {
            let tailnet = match stream.peer_addr()?.ip() {
                std::net::IpAddr::V4(ip) => { let o = ip.octets(); o[0] == 100 && (64..128).contains(&o[1]) }
                _ => false,
            };
            if !tailnet {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Desktop input requires a Tailscale IPv4 peer"));
            }
        }
        let keeper = stream.try_clone()?;
        let mut reader = stream.try_clone()?;
        reader.set_read_timeout(Some(Duration::from_millis(100)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        PEER_DISCONNECTED.store(false, Ordering::Release);
        let thread = thread::Builder::new().name("controller-input".into())
            .spawn(move || {
                input_loop(&mut reader, &signal, inject, desktop);
                // TCP input EOF is also a video-session disconnect signal.
                PEER_DISCONNECTED.store(true, Ordering::Release);
            })?;
        Ok(Self { stop, socket: keeper, thread: Some(thread) })
    }
}
impl Drop for ControllerReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.socket.shutdown(Shutdown::Both);
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}

fn input_loop(stream: &mut TcpStream, stop: &AtomicBool, inject: bool, desktop_enabled: bool) {
    let mut desktop = DesktopInput::default();
    let mut desktop_allowed = desktop_enabled;
    let verbose = std::env::args().any(|a| a == "--input-debug");
    let hybrid = std::env::args().any(|a| a == "--udp-video");
    let mut last_key_request = Instant::now() - Duration::from_secs(1);
    println!("Keyboard/mouse: {}", if desktop_enabled { "enabled for this peer" } else { "disabled (use --input)" });
    let mut injection_allowed = inject;
    let mut virtual_pad: Option<Xbox360Wired<Client>> = None;
    let mut previous = Pad::default();
    let mut last_sequence: Option<u32> = None;
    let mut last_valid = Instant::now();
    let mut last_log = Instant::now() - Duration::from_secs(1);
    let mut packet = [0u8; SIZE];
    let mut offset = 0;
    println!("Controller input channel: {}", if inject { "virtual Xbox enabled" } else { "logging only" });

    while !stop.load(Ordering::Acquire) {
        match stream.read(&mut packet[offset..]) {
            Ok(0) => break,
            Ok(n) => offset += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock ||
                      e.kind() == io::ErrorKind::TimedOut => {}
            Err(e) => {
                if !stop.load(Ordering::Acquire) { println!("Controller disconnected: {e}"); }
                break;
            }
        }
        if last_valid.elapsed() > Duration::from_millis(500) {
            desktop.release_all();
        }
        if last_valid.elapsed() > Duration::from_millis(500) && previous != Pad::default() {
            if let Some(target) = virtual_pad.as_mut() { let _ = target.update(&XGamepad::default()); }
            previous = Pad::default();
            println!("Controller timeout: released all inputs.");
        }
        if offset != SIZE { continue; }
        offset = 0;
        if &packet[..4] == b"RKU1" {
            if hybrid && packet[4..].iter().all(|&b| b == 0) &&
                last_key_request.elapsed() >= Duration::from_millis(250) {
                KEYFRAME_REQUESTED.store(true, Ordering::Release);
                last_key_request = Instant::now();
            }
            continue;
        }
        if &packet[..4] == b"RKI1" {
            // Pad packets are the heartbeat. Ignore desktop input until the
            // connection has supplied a valid, recent heartbeat.
            if desktop_allowed && last_sequence.is_some() && last_valid.elapsed() <= Duration::from_millis(500) {
                if let Err(e) = desktop.apply(&packet) {
                    eprintln!("Keyboard/mouse input disabled: {e}");
                    desktop.release_all();
                    desktop_allowed = false;
                }
            }
            continue;
        }
        let Some((sequence, current)) = parse(&packet) else {
            println!("Invalid controller packet; input disabled.");
            break;
        };
        if let Some(prior) = last_sequence {
            let delta = sequence.wrapping_sub(prior);
            if delta == 0 || delta >= (1 << 31) { continue; }
        }
        last_sequence = Some(sequence);
        last_valid = Instant::now();

        // RSP_HOTPLUG_V1: attach once per explicitly enabled gamepad session.
        // The physical device can disconnect without changing Windows' controller slot.
        if injection_allowed && virtual_pad.is_none() {
            let result = (|| {
                let client = Client::connect()?;
                let mut target = Xbox360Wired::new(client, TargetId::XBOX360_WIRED);
                target.plugin()?;
                target.wait_ready()?;
                Ok::<_, vigem_client::Error>(target)
            })();
            match result {
                Ok(target) => {
                    println!("Virtual Xbox 360 controller attached.");
                    virtual_pad = Some(target);
                }
                Err(e) => {
                    injection_allowed = false;
                    println!("ViGEmBus unavailable: {e:?}. Continuing input logging only.");
                }
            }
        }

        // A disconnected physical pad parses to a neutral Pad. Keep the virtual
        // target alive until the actual network session ends.
        if let Some(target) = virtual_pad.as_mut().filter(|_| current != previous) {
            if let Err(e) = target.update(&gamepad(current)) {
                println!("Virtual controller update failed: {e:?}");
                injection_allowed = false;
                virtual_pad = None;
            }
        }
        if current.connected != previous.connected {
            println!("Physical controller {}.", if current.connected { "connected" } else { "disconnected; inputs neutral" });
        }

        if verbose && current != previous && (current.buttons != previous.buttons ||
            current.connected != previous.connected ||
            last_log.elapsed() >= Duration::from_millis(100)) {
            println!("Pad: connected={} buttons=0x{:04X} LT={} RT={} LX={} LY={} RX={} RY={}",
                current.connected, current.buttons, current.lt, current.rt,
                current.lx, current.ly, current.rx, current.ry);
            last_log = Instant::now();
        }
        previous = current;
    }

    if let Some(mut target) = virtual_pad.take() {
        let _ = target.update(&XGamepad::default());
        let _ = target.unplug();
    }
    desktop.release_all();
    println!("Controller session ended; input release requested.");
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_connected_and_neutral() {
        let mut bytes = [0u8; SIZE];
        bytes[..4].copy_from_slice(b"RCP1");
        bytes[4..8].copy_from_slice(&7u32.to_be_bytes());
        bytes[8..10].copy_from_slice(&0x1000u16.to_be_bytes());
        bytes[10] = 255;
        bytes[12..14].copy_from_slice(&(-32768i16).to_be_bytes());
        bytes[20] = 1;
        let (seq, pad) = parse(&bytes).unwrap();
        assert_eq!(seq,7);
        assert!(pad.connected);
        assert_eq!(pad.buttons,0x1000);
        assert_eq!(pad.lt,255);
        assert_eq!(pad.lx,-32768);
        bytes[20] = 0;
        assert_eq!(parse(&bytes).unwrap().1,Pad::default());
        bytes[21] = 1;
        assert!(parse(&bytes).is_none());
    }
}
