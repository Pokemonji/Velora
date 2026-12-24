#[path = "../audio_wire.rs"]
mod audio_wire;

#[path = "../controller_wire_udp.rs"]
mod controller_wire;

#[path = "../video_wire_udp.rs"]
mod video_wire;
#[path = "../video_async.rs"]
mod video_async;

#[path = "../encoder/gpu_converter_quality.rs"]
mod gpu_converter;

use gpu_converter::GpuConverter;

use std::cell::RefCell;
use std::sync::{OnceLock, atomic::{AtomicBool, Ordering}};
#[path = "../stream_quality_udp.rs"]
mod stream_quality;
use stream_quality::Quality;
static QUALITY: OnceLock<Quality> = OnceLock::new();
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);


use std::mem::ManuallyDrop;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::*;

type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

// RSP_60FPS_V1: two-second rolling-window CPU stage measurements.
// RSP_QUALITY_V1: frame duration comes from the selected FPS.
const PACING_TOLERANCE_HNS: i64 = 10_000; // 1 ms timing tolerance
struct Perf {
    since: Instant,
    sent_start: u32,
    capture: u64,
    submitted: u64,
    no_credit: u64,
    pool_busy: u64,
    net_busy: u64,
    paced: u64,
    outputs: u64,
    bytes: u64,
    convert: Duration,
    input: Duration,
    output: Duration,
    send: Duration,
    callback: Duration,
    max_callback: Duration,
}
impl Perf {
    fn new(sent_start: u32) -> Self {
        Self {
            since: Instant::now(), sent_start,
            capture: 0, submitted: 0, no_credit: 0, pool_busy: 0, net_busy: 0, paced: 0,
            outputs: 0, bytes: 0, convert: Duration::ZERO,
            input: Duration::ZERO, output: Duration::ZERO, send: Duration::ZERO,
            callback: Duration::ZERO, max_callback: Duration::ZERO,
        }
    }
}
fn avg_ms(total: Duration, n: u64) -> f64 {
    if n == 0 { 0.0 } else { total.as_secs_f64() * 1000.0 / n as f64 }
}

struct Session {
    encoder: IMFTransform,
    activation: IMFActivate,
    events: IMFMediaEventGenerator,
    _manager: IMFDXGIDeviceManager,
    converter: GpuConverter,
    
    video_sender: video_async::AsyncVideoSender,
    credits: u32,
    submitted: u64,
    received: u64,
    bytes: u64,
    capture_size: (u32,u32),
    first_timestamp: i64,
    drained: bool,
    frame_hns: i64,
    next_due: Option<i64>,
    udp_last_refresh:Option<Instant>,
    udp_refresh_pending:bool,
    perf: Perf,
}

impl Session {
    fn new(frame: &Frame<'_>) -> AppResult<Self> {
        unsafe {
            let quality = QUALITY.get().expect("quality initialized in main");
            let capture_size = (frame.width(), frame.height());
            let (width, height) = quality.output_size(capture_size.0, capture_size.1)?;

            println!("Capture {}x{} -> encode {}x{} | {} FPS target | {} Mbps target",
                capture_size.0, capture_size.1, width, height, quality.fps, quality.bitrate / 1_000_000);

            let device = frame.device();

            if let Ok(mt) = frame.device_context().cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let mut token = 0u32;
            let mut manager = None;

            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;

            let manager = manager.expect("Missing DXGI manager");

            manager.ResetDevice(device, token)?;

            let converter = GpuConverter::new(
                device,
                frame.device_context(),
                capture_size.0, capture_size.1,
                width, height, quality.fps,
            )?;

            let filter = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };

            let mut entries = std::ptr::null_mut();
            let mut count = 0u32;

            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&filter),
                &mut entries,
                &mut count,
            )?;

            let mut candidates = Vec::new();

            for i in 0..count as usize {
                if let Some(entry) = (&mut *entries.add(i)).take() {
                    candidates.push(entry);
                }
            }

            if !entries.is_null() {
                CoTaskMemFree(Some(entries.cast()));
            }

            let mut selected = None;

            for activation in candidates {
                let result = (|| -> windows::core::Result<IMFTransform> {
                    let encoder = activation.ActivateObject::<IMFTransform>()?;

                    let attrs = encoder.GetAttributes()?;

                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;

                    encoder.ProcessMessage(
                        MFT_MESSAGE_SET_D3D_MANAGER,
                        manager.as_raw() as usize,
                    )?;

                    let output = MFCreateMediaType()?;

                    output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                    output.SetUINT32(&MF_MT_AVG_BITRATE, quality.bitrate)?;
                    output.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?;
                    output.SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        ((width as u64) << 32) | height as u64,
                    )?;
                    output.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(quality.fps) << 32) | 1)?;
                    output.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;

                    encoder.SetOutputType(0, &output, 0)?;

                    let input = MFCreateMediaType()?;

                    input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                    input.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?;
                    input.SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        ((width as u64) << 32) | height as u64,
                    )?;
                    input.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(quality.fps) << 32) | 1)?;
                    input.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;

                    encoder.SetInputType(0, &input, 0)?;

                    Ok(encoder)
                })();

                match result {
                    Ok(encoder) => {
                        selected = Some((encoder, activation));
                        break;
                    }
                    Err(e) => {
                        println!("Skipping incompatible encoder: {:?}", e);
                        let _ = activation.ShutdownObject();
                    }
                }
            }

            let (encoder, activation) =
                selected.ok_or("No compatible hardware encoder")?;

            let events: IMFMediaEventGenerator = encoder.cast()?;

            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            println!("Native desktop encoder started.");

            Ok(Self {
                encoder,
                activation,
                events,
                _manager: manager,
                converter,
                video_sender: video_async::AsyncVideoSender::new(
    std::env::args().nth(1)
        .ok_or("Usage: network_udp <phone IPv4:47990>")?
        .parse::<SocketAddr>()?,
    width, height,
)?,
                credits: 0,
                submitted: 0,
                received: 0,
                bytes: 0,
                capture_size,
                first_timestamp: frame.timestamp()?.Duration,
                drained: false,
                frame_hns: quality.frame_hns(),
                next_due: None,
                udp_last_refresh:None,
                udp_refresh_pending:false,
                perf: Perf::new(0),
            })
        }
    }

    fn report_perf(&mut self) {
        let seconds = self.perf.since.elapsed().as_secs_f64();
        if seconds < 2.0 { return; }
        let sent = self.video_sender.pictures_sent();
        let p = &self.perf;
        let pictures = sent.wrapping_sub(p.sent_start);
        println!(
            "PERF {:.1}s | capture {:.1} fps | submit {:.1} fps | MFT out {:.1} fps | sent {:.1} fps | no-credit {} | pool-busy {} | net-busy {} | paced {} | {:.2} encoded Mbps",
            seconds, p.capture as f64 / seconds, p.submitted as f64 / seconds,
            p.outputs as f64 / seconds, pictures as f64 / seconds,
            p.no_credit, p.pool_busy, p.net_busy, p.paced, p.bytes as f64 * 8.0 / seconds / 1_000_000.0);
        println!(
            "TIMING ms avg | convert CPU {:.2} | MFT input {:.2} | MFT output+enqueue {:.2} | enqueue {:.2} | callback {:.2} | callback max {:.2} | pending samples {}",
            avg_ms(p.convert, p.submitted), avg_ms(p.input, p.submitted),
            avg_ms(p.output, p.outputs), avg_ms(p.send, p.outputs),
            avg_ms(p.callback, p.capture), p.max_callback.as_secs_f64() * 1000.0,
            self.submitted.saturating_sub(self.received));
        println!("NV12 pool: {}/8 surfaces in use", self.converter.in_use());
        if std::env::args().any(|a|a=="--udp-video") {
            let target=video_wire::adaptive_bitrate(QUALITY.get().unwrap().bitrate);
            let actual=p.bytes as f64*8.0/seconds;
            println!("V4 rate | actual {:.2} Mbps | target {:.2} Mbps | ratio {:.2}",
                actual/1_000_000.0,target as f64/1_000_000.0,actual/target.max(1) as f64);
        }
        self.video_sender.report();
        self.perf = Perf::new(sent);
    }

    fn process_output(&mut self) -> AppResult<()> {
        let output_started = Instant::now();
        unsafe {
            let info = self.encoder.GetOutputStreamInfo(0)?;

            let flags = (
                MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 |
                MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0
            ) as u32;

            let sample = if info.dwFlags & flags != 0 {
                None
            } else {
                let sample = MFCreateSample()?;
                let buffer = MFCreateMemoryBuffer(info.cbSize)?;
                sample.AddBuffer(&buffer)?;
                Some(sample)
            };

            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];

            let mut status = 0u32;

            let result = self.encoder.ProcessOutput(
                0, &mut output, &mut status
            );

            let sample = ManuallyDrop::take(&mut output[0].pSample);
            drop(ManuallyDrop::take(&mut output[0].pEvents));

            if let Err(e) = result {
                if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                    let ty = self.encoder.GetOutputAvailableType(0, 0)?;
                    self.encoder.SetOutputType(0, &ty, 0)?;
                    return Ok(());
                }

                return Err(e.into());
            }

            if let Some(sample) = sample {
                let buffer = sample.ConvertToContiguousBuffer()?;

                let mut ptr = std::ptr::null_mut();
                let mut length = 0u32;

                buffer.Lock(&mut ptr, None, Some(&mut length))?;

                let data = std::slice::from_raw_parts(
                    ptr, length as usize
                ).to_vec();

                buffer.Unlock()?;

                let pts_us = (sample.GetSampleTime().unwrap_or(0).max(0) / 10) as u64;
                let send_started = Instant::now();
                let data_len = data.len();
                self.video_sender.send_frame(data, pts_us)?;
                self.perf.send += send_started.elapsed();
                self.perf.output += output_started.elapsed();
                self.perf.outputs += 1;
                self.perf.bytes += data_len as u64;

                self.received += 1;
                self.bytes += data_len as u64;


            }

            Ok(())
        }
    }

    fn poll_events(&mut self) -> AppResult<()> {
        unsafe {
            loop {
                let event = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event) => event,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(e) => return Err(e.into()),
                };

                event.GetStatus()?.ok()?;

                let kind = event.GetType()?;

                if kind == METransformNeedInput.0 as u32 {
                    self.credits += 1;
                } else if kind == METransformHaveOutput.0 as u32 {
                    self.process_output()?;
                } else if kind == METransformDrainComplete.0 as u32 {
                    self.drained = true;
                }
            }

            Ok(())
        }
    }

    fn submit(&mut self, frame: &mut Frame<'_>) -> AppResult<()> {
        let callback_started = Instant::now();
        self.perf.capture += 1;
        let result = self.submit_inner(frame);
        let elapsed = callback_started.elapsed();
        self.perf.callback += elapsed;
        self.perf.max_callback = self.perf.max_callback.max(elapsed);
        self.report_perf();
        result
    }

    fn submit_inner(&mut self, frame: &mut Frame<'_>) -> AppResult<()> {
        if (frame.width(), frame.height()) != self.capture_size {
            return Err("Display resolution changed. Restart streaming to renegotiate the encoder.".into());
        }
        // Always drain encoder output, even if this capture callback is not submitted.
        self.poll_events()?;
        let capture_time = frame.timestamp()?.Duration;

        if let Some(next) = self.next_due {
            if capture_time < next.saturating_sub(PACING_TOLERANCE_HNS) {
                self.perf.paced += 1;
                return Ok(());
            }
        }
        // Backpressure is applied BEFORE encoding. All accepted compressed
        // pictures remain in sequence and are sent by the worker.
        if !self.video_sender.can_submit(self.submitted.saturating_sub(self.received))? {
            self.perf.net_busy += 1;
            return Ok(());
        }
        if self.credits == 0 {
            self.perf.no_credit += 1;
            return Ok(());
        }

        unsafe {
                let convert_started = Instant::now();
            let sample = self.converter.convert_sample(frame.as_raw_texture())?;
            self.perf.convert += convert_started.elapsed();
            let Some(sample) = sample else {
                self.perf.pool_busy += 1;
                return Ok(());
            };
            let input_started = Instant::now();

            sample.SetSampleTime(
                capture_time - self.first_timestamp
            )?;

            sample.SetSampleDuration(self.frame_hns)?;

            // RSP_UDP_V4: coalesce repeated recovery requests. Forcing
            // IDRs on every loss report magnifies bursts and congestion.
            if std::env::args().any(|a|a=="--udp-video") {
                self.udp_refresh_pending |= controller_wire::take_keyframe_request();
                let due=self.udp_last_refresh.map_or(Duration::MAX,|t|t.elapsed());
                let requested=self.udp_refresh_pending;
                if due>=Duration::from_secs(2)||(requested&&due>=Duration::from_millis(350)) {
                    self.udp_last_refresh=Some(Instant::now());
                    self.udp_refresh_pending=false;
                    static WARNED:AtomicBool=AtomicBool::new(false);
                    let value=windows::Win32::System::Variant::VARIANT::from(1u32);
                    let result=self.encoder.cast::<ICodecAPI>().and_then(|codec|
                        codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame,&value));
                    if let Err(e)=result {
                        if !WARNED.swap(true,Ordering::AcqRel){
                            eprintln!("Hardware encoder did not accept keyframe requests: {e}");
                        }
                    } else if requested {
                        println!("UDP recovery: keyframe requested (V4 coalesced)");
                    }
                }
            }
            // RSP_ADAPTIVE_V1: apply feedback-driven mean bitrate on the
            // existing MFT-owning thread, never from the socket worker.
            if std::env::args().any(|a| a == "--udp-video") {
                use std::sync::atomic::{AtomicBool as RateBool, AtomicU32 as RateU32, Ordering as RateOrd};
                static APPLIED: RateU32 = RateU32::new(0);
                static UNSUPPORTED: RateBool = RateBool::new(false);
                let max = QUALITY.get().unwrap().bitrate;
                let target = video_wire::adaptive_bitrate(max);
                let previous = APPLIED.load(RateOrd::Relaxed);
                let effective = if previous == 0 { max } else { previous };
                if target != effective && !UNSUPPORTED.load(RateOrd::Relaxed) {
                    let value = windows::Win32::System::Variant::VARIANT::from(target);
                    let result = self.encoder.cast::<ICodecAPI>().and_then(|codec|
                        codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &value));
                    match result {
                        Ok(()) => {
                            APPLIED.store(target, RateOrd::Relaxed);
                            println!("ADAPT MFT bitrate applied: {:.2} Mbps", target as f64 / 1_000_000.0);
                        }
                        Err(e) => {
                            UNSUPPORTED.store(true, RateOrd::Relaxed);
                            eprintln!("ADAPT MFT bitrate rejected; continuing at previous settings: {e}");
                        }
                    }
                }
            }
            self.encoder.ProcessInput(0, &sample, 0)?;
            // Relinquish our reference immediately; MF tracks the encoder's
            // references and returns the corresponding texture to the pool.
            drop(sample);
            self.perf.input += input_started.elapsed();
            self.credits -= 1;
            self.submitted += 1;
            self.perf.submitted += 1;
            // Cap accepted raw pictures at the requested cadence.
            self.next_due = Some(match self.next_due {
                Some(due) if capture_time <= due.saturating_add(self.frame_hns) =>
                    due.saturating_add(self.frame_hns),
                _ => capture_time.saturating_add(self.frame_hns),
            });
        }

        self.poll_events()?;

        Ok(())
    }

    fn abort(self) {
        // Peer is gone, or submission failed. Do not drain into a closed socket.
        unsafe {
            let _ = self.encoder.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activation.ShutdownObject();
        }
        // Dropping the video sender closes the controller/audio workers.
    }

    fn finish(mut self) -> AppResult<()> {
        unsafe {
            self.encoder.ProcessMessage(
                MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0
            )?;

            self.encoder.ProcessMessage(
                MFT_MESSAGE_COMMAND_DRAIN, 0
            )?;
        }

        let deadline = Instant::now() + Duration::from_secs(5);

        while !self.drained && Instant::now() < deadline {
            self.poll_events()?;
            std::thread::sleep(Duration::from_millis(1));
        }

        

        unsafe {
            self.encoder.ProcessMessage(
                MFT_MESSAGE_NOTIFY_END_STREAMING, 0
            )?;

            let _ = self.activation.ShutdownObject();
        }

        self.video_sender.finish()?;
        self.video_sender.report();
        println!("Submitted: {}", self.submitted);
        println!("Encoded: {}", self.received);
        println!("Bytes: {}", self.bytes);
        println!("Drain completed: {}", self.drained);
        Ok(())
    }
}

thread_local! {
    static SESSION: RefCell<Option<Session>> =
        const { RefCell::new(None) };
}

struct Capture;

impl GraphicsCaptureApiHandler for Capture {
    type Flags = ();
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(_: Context<Self::Flags>) -> AppResult<Self> {
        Ok(Self)
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame<'_>,
        control: InternalCaptureControl,
    ) -> AppResult<()> {
        SESSION.with(|slot| {
            let mut slot = slot.borrow_mut();

            if STOP_REQUESTED.load(Ordering::Acquire) || controller_wire::peer_disconnected() {
                let result = if let Some(session) = slot.take() {
                    if controller_wire::peer_disconnected() {
                        session.abort();
                        Ok(())
                    } else {
                        session.finish()
                    }
                } else { Ok(()) };
                control.stop();
                return result;
            }
            if slot.is_none() {
                *slot = Some(Session::new(frame)?);
            }
            let result = slot.as_mut().unwrap().submit(frame);
            if result.is_err() {
                if let Some(session) = slot.take() { session.abort(); }
                control.stop();
            }

            result
        })
    }

    fn on_closed(&mut self) -> AppResult<()> {
        SESSION.with(|slot| {
            if let Some(session) = slot.borrow_mut().take() {
                if controller_wire::peer_disconnected() { session.abort(); }
                else { session.finish()?; }
            }

            Ok(())
        })
    }
}

// RSP_SETTINGS_V2_CAPTURE
fn main() -> AppResult<()> {
    // RSP_STABILITY_V3: report the same capture source used by the stream.
    if std::env::args().any(|a| a=="--describe-capture") {
        let index:usize=std::env::var("RSP_CAPTURE_MONITOR").unwrap_or_else(|_|"0".into()).parse()?;
        if index>32 {return Err("Invalid capture monitor index".into());}
        let monitor=if index==0{Monitor::primary()?}else{Monitor::from_index(index)?};
        println!("CAPTURE {} {} {}",monitor.width()?,monitor.height()?,monitor.refresh_rate().unwrap_or(0));
        return Ok(());
    }
    if std::env::args().any(|a| a=="--list-monitors") {
        for (index,monitor) in Monitor::enumerate()?.iter().enumerate() {
            let name=monitor.name().unwrap_or_else(|_|"Display".into()).replace(['\r','\n']," ");
            println!("DISPLAY {} | {} | {}x{} | {} Hz",index+1,name,
                monitor.width().unwrap_or(0),monitor.height().unwrap_or(0),monitor.refresh_rate().unwrap_or(0));
        }
        return Ok(());
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "--help") {
        println!("Usage: network_udp <phone IPv4:47990> --tcp [--gamepad] [--audio] [--input] [--fast-capture] [--resolution native|720p|1080p|1440p|2160p] [--fps 24|30|50|60|90|120] [--bitrate 1-50] [--duration seconds]");
        println!("Bitrate is Mbps; duration defaults to unlimited (0 = unlimited).");
        return Ok(());
    }
    let quality = Quality::parse(&args[1..])?;
    QUALITY.set(quality).map_err(|_| "Stream quality was already set")?;
    let target = &args[0];
    let peer: SocketAddr = target.parse()?;
    if std::env::args().any(|a| a == "--input") {
        let tailnet = match peer.ip() {
            std::net::IpAddr::V4(ip) => { let o = ip.octets(); o[0] == 100 && (64..128).contains(&o[1]) }
            _ => false,
        };
        if !tailnet || !std::env::args().any(|a| a == "--tcp") {
            return Err("--input requires --tcp and the phone's private Tailscale IPv4 address".into());
        }
    }
    println!("Streaming desktop to {target} | {} | {} FPS | {} Mbps",
        quality.label(), quality.fps, quality.bitrate / 1_000_000);
    println!("Duration: {}. Press Ctrl+C to stop.",
        quality.duration.map(|d| format!("{} seconds",d.as_secs())).unwrap_or_else(||"unlimited".into()));
    if std::env::var_os("RSP_MANAGED_STDIN").is_some() {
        std::thread::Builder::new().name("host-ui-stop".into()).spawn(|| {
            let mut line = String::new();
            // A local pipe message or launcher EOF requests a clean stop.
            let _ = std::io::stdin().read_line(&mut line);
            STOP_REQUESTED.store(true, Ordering::Release);
        })?;
    } else {
        ctrlc::set_handler(|| { STOP_REQUESTED.store(true, Ordering::Release); })?;
    }

    println!("Velora quality host | WGC pooled NV12 + async video TX");

    let monitor_index:usize=std::env::var("RSP_CAPTURE_MONITOR").unwrap_or_else(|_|"0".into()).parse()?;
    if monitor_index>32 {return Err("Invalid capture monitor index".into());}
    if monitor_index!=0 && std::env::args().any(|a|a=="--input"){
        return Err("Desktop input currently requires primary display".into());
    }
    let monitor=if monitor_index==0{Monitor::primary()?}else{Monitor::from_index(monitor_index)?};

    let fast = std::env::args().any(|arg| arg == "--fast-capture");
    let min_interval = if fast && GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
        println!("Fast capture requested: minimum 1 ms; submissions capped at {} FPS.", quality.fps);
        MinimumUpdateIntervalSettings::Custom(Duration::from_millis(1))
    } else {
        if fast { println!("Custom capture interval unavailable; using Windows default."); }
        MinimumUpdateIntervalSettings::Default
    };
    let settings = Settings::new(
        monitor,
        if std::env::var("RSP_CAPTURE_CURSOR").as_deref()==Ok("0"){CursorCaptureSettings::WithoutCursor}else{CursorCaptureSettings::Default},
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        min_interval,
        DirtyRegionSettings::ReportOnly,
        ColorFormat::Rgba8,
        (),
    );

    unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)?; }
    let result: AppResult<()> = (|| {
        let capture = Capture::start_free_threaded(settings)
            .map_err(|e| std::io::Error::other(format!("Capture start failed: {e:?}")))?;
        let started = Instant::now();
        while !capture.is_finished() {
            if STOP_REQUESTED.load(Ordering::Acquire) ||
                controller_wire::peer_disconnected() ||
                quality.duration.is_some_and(|d| started.elapsed() >= d) {
                STOP_REQUESTED.store(true, Ordering::Release);
                println!("Stopping stream...");
                // Give the capture callback an opportunity to release the
                // session on its own thread. If the desktop is completely
                // idle, stop the capture thread directly after a short grace.
                let grace = Instant::now() + Duration::from_millis(750);
                while !capture.is_finished() && Instant::now() < grace {
                    std::thread::sleep(Duration::from_millis(25));
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let outcome = if capture.is_finished() { capture.wait() } else { capture.stop() };
        outcome.map_err(|e| std::io::Error::other(format!("Capture ended: {e:?}")))?;
        Ok(())
    })();
    let shutdown = unsafe { MFShutdown() };
    result?;
    shutdown?;
    println!("Stream stopped.");
    Ok(())
}
