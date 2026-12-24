#[path = "../encoder/gpu_converter.rs"]
mod gpu_converter;

use gpu_converter::GpuConverter;

use std::cell::RefCell;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::mem::ManuallyDrop;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::*;

type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Session {
    encoder: IMFTransform,
    activation: IMFActivate,
    events: IMFMediaEventGenerator,
    _manager: IMFDXGIDeviceManager,
    converter: GpuConverter,
    file: BufWriter<File>,
    socket: UdpSocket,
    credits: u32,
    submitted: u64,
    received: u64,
    bytes: u64,
    start: Instant,
    first_timestamp: i64,
    drained: bool,
}

impl Session {
    fn new(frame: &Frame<'_>) -> AppResult<Self> {
        unsafe {
            let width = frame.width();
            let height = frame.height();

            println!("Initializing {}x{} desktop encoder", width, height);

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
                    output.SetUINT32(&MF_MT_AVG_BITRATE, 10_000_000)?;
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
                file: BufWriter::new(File::create("desktop_native_fixed.h264")?),
                socket: UdpSocket::bind("127.0.0.1:0")?,
                credits: 0,
                submitted: 0,
                received: 0,
                bytes: 0,
                start: Instant::now(),
                first_timestamp: frame.timestamp()?.Duration,
                drained: false,
            })
        }
    }

    fn process_output(&mut self) -> AppResult<()> {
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

                self.file.write_all(&data)?;

                for packet in data.chunks(1200) {
                    self.socket.send_to(
                        packet,
                        "127.0.0.1:47990",
                    )?;
                }

                self.received += 1;
                self.bytes += data.len() as u64;

                if self.received % 60 == 0 {
                    println!(
                        "Encoded: {} | Average FPS: {:.1}",
                        self.received,
                        self.received as f64 /
                            self.start.elapsed().as_secs_f64()
                    );
                }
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
        self.poll_events()?;

        if self.credits == 0 {
            return Ok(());
        }

        unsafe {
            if self.submitted == 240 {
    frame.save_as_image(
        "capture_reference.png",
        windows_capture::encoder::ImageFormat::Png,
    )?;
}

let nv12 = self.converter.convert(frame.as_raw_texture())?;

            let buffer = MFCreateDXGISurfaceBuffer(
                &ID3D11Texture2D::IID,
                &nv12,
                0,
                false,
            )?;

            let sample = MFCreateSample()?;

            sample.AddBuffer(&buffer)?;

            sample.SetSampleTime(
                frame.timestamp()?.Duration - self.first_timestamp
            )?;

            sample.SetSampleDuration(10_000_000 / 60)?;

            self.encoder.ProcessInput(0, &sample, 0)?;

            self.credits -= 1;
            self.submitted += 1;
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

        self.file.flush()?;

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
        println!("Saved desktop_native_fixed.h264");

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

            if slot.is_none() {
                *slot = Some(Session::new(frame)?);
            }

            let session = slot.as_mut().unwrap();

            session.submit(frame)?;

            if session.start.elapsed() >= Duration::from_secs(15) {
                slot.take().unwrap().finish()?;
                control.stop();
            }

            Ok(())
        })
    }

    fn on_closed(&mut self) -> AppResult<()> {
        SESSION.with(|slot| {
            if let Some(session) = slot.borrow_mut().take() {
                session.finish()?;
            }

            Ok(())
        })
    }
}

fn main() -> AppResult<()> {
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    }

    println!("Velora native streaming prototype");

    let monitor = Monitor::primary()?;

    let settings = Settings::new(
        monitor,
        CursorCaptureSettings::Default,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::ReportOnly,
        ColorFormat::Rgba8,
        (),
    );

    let result = Capture::start(settings);

    unsafe {
        MFShutdown()?;
    }

    result.expect("Desktop streaming failed");

    Ok(())
}

