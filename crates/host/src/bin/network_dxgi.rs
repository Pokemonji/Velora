#[path = "../audio_wire.rs"]
mod audio_wire;

#[path = "../controller_wire.rs"]
mod controller_wire;

#[path = "../video_wire.rs"]
mod video_wire;

#[path = "../encoder/gpu_converter_dxgi.rs"]
mod gpu_converter;

use gpu_converter::GpuConverter;




use std::mem::ManuallyDrop;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

use windows_capture::dxgi_duplication_api::{DxgiDuplicationApi, DxgiDuplicationFormat, Error as DxgiError};


use windows_capture::monitor::Monitor;


type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

// RSP_60FPS_V1: two-second rolling-window CPU stage measurements.
const FRAME_HNS: i64 = 10_000_000 / 60;
const PACING_TOLERANCE_HNS: i64 = 10_000; // 1 ms timing tolerance
struct Perf {
    since: Instant,
    sent_start: u32,
    capture: u64,
    submitted: u64,
    no_credit: u64,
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
            capture: 0, submitted: 0, no_credit: 0, paced: 0,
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
    
    video_sender: video_wire::VideoSender,
    credits: u32,
    submitted: u64,
    received: u64,
    bytes: u64,
    start: Instant,
    first_timestamp: i64,
    drained: bool,
    fast_capture: bool,
    next_due: Option<i64>,
    perf: Perf,
}

impl Session {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        first_timestamp: i64,
    ) -> AppResult<Self> {
        unsafe {
            println!("Initializing {}x{} DXGI desktop encoder", width, height);

            if let Ok(mt) = context.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let mut token = 0u32;
            let mut manager = None;

            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;

            let manager = manager.expect("Missing DXGI manager");

            manager.ResetDevice(device, token)?;

            let converter = GpuConverter::new(
                device,
                context,
                width,
                height,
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
                    let bitrate = if std::env::args().any(|arg| arg == "--tcp") {
                        4_000_000
                    } else {
                        10_000_000
                    };
                    output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                    output.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?;
                    output.SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        ((width as u64) << 32) | height as u64,
                    )?;
                    output.SetUINT64(&MF_MT_FRAME_RATE, (60u64 << 32) | 1)?;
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
                    input.SetUINT64(&MF_MT_FRAME_RATE, (60u64 << 32) | 1)?;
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
                video_sender: video_wire::VideoSender::new(
    std::env::args().nth(1)
        .ok_or("Usage: network_stream <phone IPv4:47990>")?
        .parse::<SocketAddr>()?,
    width, height,
)?,
                credits: 0,
                submitted: 0,
                received: 0,
                bytes: 0,
                start: Instant::now(),
                first_timestamp,
                drained: false,
                fast_capture: true,
                next_due: None,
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
            "PERF {:.1}s | capture {:.1} fps | submit {:.1} fps | MFT out {:.1} fps | sent {:.1} fps | no-credit {} | paced {} | {:.2} Mbps",
            seconds, p.capture as f64 / seconds, p.submitted as f64 / seconds,
            p.outputs as f64 / seconds, pictures as f64 / seconds,
            p.no_credit, p.paced, p.bytes as f64 * 8.0 / seconds / 1_000_000.0);
        println!(
            "TIMING ms avg | convert CPU {:.2} | MFT input {:.2} | MFT output+send {:.2} | wire send {:.2} | callback {:.2} | callback max {:.2} | pending samples {}",
            avg_ms(p.convert, p.submitted), avg_ms(p.input, p.submitted),
            avg_ms(p.output, p.outputs), avg_ms(p.send, p.outputs),
            avg_ms(p.callback, p.capture), p.max_callback.as_secs_f64() * 1000.0,
            self.submitted.saturating_sub(self.received));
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
                self.video_sender.send_frame(&data, pts_us)?;
                self.perf.send += send_started.elapsed();
                self.perf.output += output_started.elapsed();
                self.perf.outputs += 1;
                self.perf.bytes += data.len() as u64;

                self.received += 1;
                self.bytes += data.len() as u64;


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

    fn submit(&mut self, texture: &ID3D11Texture2D, capture_time: i64) -> AppResult<()> {
        let callback_started = Instant::now();
        self.perf.capture += 1;
        let result = self.submit_inner(texture, capture_time);
        let elapsed = callback_started.elapsed();
        self.perf.callback += elapsed;
        self.perf.max_callback = self.perf.max_callback.max(elapsed);
        self.report_perf();
        result
    }

    fn submit_inner(&mut self, texture: &ID3D11Texture2D, capture_time: i64) -> AppResult<()> {
        // Always drain encoder output, even if this capture callback is not submitted.
        self.poll_events()?;


        if self.fast_capture {
            if let Some(next) = self.next_due {
                if capture_time < next.saturating_sub(PACING_TOLERANCE_HNS) {
                    self.perf.paced += 1;
                    return Ok(());
                }
            }
        }
        if self.credits == 0 {
            self.perf.no_credit += 1;
            return Ok(());
        }

        unsafe {
                let convert_started = Instant::now();
            let nv12 = self.converter.convert(texture)?;
            self.perf.convert += convert_started.elapsed();
            let input_started = Instant::now();

            let buffer = MFCreateDXGISurfaceBuffer(
                &ID3D11Texture2D::IID,
                &nv12,
                0,
                false,
            )?;

            let sample = MFCreateSample()?;

            sample.AddBuffer(&buffer)?;

            sample.SetSampleTime(
                capture_time - self.first_timestamp
            )?;

            sample.SetSampleDuration(10_000_000 / 60)?;

            self.encoder.ProcessInput(0, &sample, 0)?;
            self.perf.input += input_started.elapsed();
            self.credits -= 1;
            self.submitted += 1;
            self.perf.submitted += 1;
            if self.fast_capture {
                // Advance on the intended cadence, not on jittery callback spacing.
                self.next_due = Some(match self.next_due {
                    Some(due) if capture_time <= due.saturating_add(FRAME_HNS) =>
                        due.saturating_add(FRAME_HNS),
                    _ => capture_time.saturating_add(FRAME_HNS),
                });
            }
        }

        self.poll_events()?;

        Ok(())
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

        println!("Submitted: {}", self.submitted);
        println!("Encoded: {}", self.received);
        println!("Bytes: {}", self.bytes);
        println!("Drain completed: {}", self.drained);
        Ok(())
    }
}

fn run_dxgi() -> AppResult<()> {
    let monitor = Monitor::primary()?;
    let mut dup = DxgiDuplicationApi::new_options(monitor, &[DxgiDuplicationFormat::Bgra8])?;
    let width = dup.width();
    let height = dup.height();
    let (refresh_n, refresh_d) = dup.refresh_rate();
    println!("DXGI capture: {}x{} {:?} | refresh {}/{} Hz | 60 FPS paced",
        width, height, dup.format(), refresh_n, refresh_d);
    if dup.format() != DxgiDuplicationFormat::Bgra8 {
        return Err("Unexpected capture format. Experimental converter expects BGRA8.".into());
    }

    // Desktop Duplication can provide pointer-only updates. They are not new
    // desktop pictures; do not waste video encoding on them. Separate cursor
    // composition is intentionally not implemented in this first DXGI backend.
    let epoch = Instant::now();
    let mut session: Option<Session> = None;
    let mut pointer_only = 0u64;
    let mut timeouts = 0u64;
    let mut merged = 0u64;
    let mut last_report = Instant::now();

    let result: AppResult<()> = (|| {
        loop {
            if let Some(s) = session.as_ref() {
                if s.start.elapsed() >= Duration::from_secs(180) { break; }
            } else if epoch.elapsed() > Duration::from_secs(20) {
                return Err("No new desktop image in 20 seconds; play a video or move a window.".into());
            }

            match dup.acquire_next_frame(5) {
                Ok(frame) => {
                    let info = frame.frame_info();
                    if info.LastPresentTime != 0 {
                        merged += u64::from(info.AccumulatedFrames.saturating_sub(1));
                        if frame.format() != DxgiDuplicationFormat::Bgra8 ||
                            frame.width() != width || frame.height() != height {
                            return Err("DXGI capture format or resolution changed. Restart the stream.".into());
                        }
                        let capture_time = (epoch.elapsed().as_nanos()/100)
                            .min(i64::MAX as u128) as i64;
                        if session.is_none() {
                            session = Some(Session::new(
                                frame.device(), frame.device_context(),
                                frame.width(), frame.height(), capture_time,
                            )?);
                        }
                        // Process the GPU surface while this acquisition is still held.
                        session.as_mut().unwrap().submit(frame.texture(), capture_time)?;
                    } else {
                        pointer_only += 1;
                        if let Some(s) = session.as_mut() {
                            s.poll_events()?;
                            s.report_perf();
                        }
                    }
                    // Frame's borrow ends here. The next acquire releases the
                    // previous DXGI frame through the capture library.
                }
                Err(DxgiError::Timeout) => {
                    timeouts += 1;
                    // Unlike the WGC callback, this loop drains the asynchronous
                    // encoder even if the desktop becomes static.
                    if let Some(s) = session.as_mut() {
                        s.poll_events()?;
                        s.report_perf();
                    }
                }
                Err(DxgiError::AccessLost) => {
                    return Err("DXGI lost the desktop (display mode change or desktop switch). Restart with the game already open, or use network_stream (WGC).".into());
                }
                Err(e) => return Err(e.into()),
            }
            if last_report.elapsed() >= Duration::from_secs(2) {
                println!("DXGI | pointer-only={} | idle acquisition timeouts={} | merged desktop updates={}",
                    pointer_only, timeouts, merged);
                pointer_only = 0;
                timeouts = 0;
                merged = 0;
                last_report = Instant::now();
            }
        }
        Ok(())
    })();

    if let Some(s) = session.take() {
        if result.is_ok() {
            s.finish()?;
        } else {
            // No drain/network writes after a failed session.
            unsafe {
                let _ = s.encoder.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = s.encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
                let _ = s.activation.ShutdownObject();
            }
        }
    }
    result
}

fn main() -> AppResult<()> {
    let target = std::env::args().nth(1)
        .ok_or("Usage: network_dxgi <phone IPv4:47990> --tcp [--gamepad] [--audio]")?;
    let _: SocketAddr = target.parse()?;
    println!("Velora experimental DXGI host. Streaming to {target} for up to 180 seconds.");
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()?; }

    let result: AppResult<()> = (|| {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)?; }
        let captured = run_dxgi();
        let shutdown = unsafe { MFShutdown() };
        captured?;
        shutdown?;
        Ok(())
    })();
    unsafe { CoUninitialize(); }
    result
}
