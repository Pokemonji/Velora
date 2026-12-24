#[path = "../encoder/gpu_converter.rs"]
mod gpu_converter;

use gpu_converter::GpuConverter;
use windows::Win32::Graphics::Dxgi::Common::*;

use windows::core::Result;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

unsafe fn configure_encoder(
    encoder: &IMFTransform,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
) -> Result<()> {
    unsafe {
        let attrs = encoder.GetAttributes()?;

        attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;

        let mut device = None;
let mut context = None;

D3D11CreateDevice(
    None::<&IDXGIAdapter>,
    D3D_DRIVER_TYPE_HARDWARE,
    HMODULE::default(),
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT |
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    None,
    D3D11_SDK_VERSION,
    Some(&mut device),
    None,
    Some(&mut context),
)?;

let device = device.expect("No D3D11 device");

println!("Direct3D 11 device created.");

let mut token = 0u32;
let mut manager = None;

MFCreateDXGIDeviceManager(&mut token, &mut manager)?;

let manager = manager.expect("No DXGI device manager");

manager.ResetDevice(&device, token)?;

println!("DXGI device manager initialized.");

use windows::core::Interface;

encoder.ProcessMessage(
    MFT_MESSAGE_SET_D3D_MANAGER,
    manager.as_raw() as usize,
)?;

println!("GPU device attached to encoder.");

let output = MFCreateMediaType()?;

        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        output.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?;

        output.SetUINT64(
            &MF_MT_FRAME_SIZE,
            ((width as u64) << 32) | height as u64,
        )?;

        output.SetUINT64(
            &MF_MT_FRAME_RATE,
            ((fps as u64) << 32) | 1,
        )?;

        output.SetUINT64(
            &MF_MT_PIXEL_ASPECT_RATIO,
            (1u64 << 32) | 1,
        )?;

        encoder.SetOutputType(0, &output, 0)?;

        println!("H.264 output configured.");

        let input = MFCreateMediaType()?;

        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        input.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?;

        input.SetUINT64(
            &MF_MT_FRAME_SIZE,
            ((width as u64) << 32) | height as u64,
        )?;

        input.SetUINT64(
            &MF_MT_FRAME_RATE,
            ((fps as u64) << 32) | 1,
        )?;

        input.SetUINT64(
            &MF_MT_PIXEL_ASPECT_RATIO,
            (1u64 << 32) | 1,
        )?;

        encoder.SetInputType(0, &input, 0)?;

        println!("NV12 input configured.");

let context = context.expect("No D3D11 context");

encode_test(encoder, &device, &context)?;

drop(manager);

        Ok(())
    }
}

unsafe fn encode_test(encoder: &IMFTransform, device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<()> {
    use windows::core::Interface;
    use std::io::Write;
    use std::mem::ManuallyDrop;
    use std::time::{Instant, Duration};

    unsafe {
        let events: IMFMediaEventGenerator = encoder.cast()?;

        encoder.ProcessMessage(
            MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0
        )?;

        encoder.ProcessMessage(
            MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0
        )?;

        let width = 1920usize;
        let height = 1080usize;
        let converter = GpuConverter::new(
    device, context, width as u32, height as u32
)?;

let texture_desc = D3D11_TEXTURE2D_DESC {
    Width: width as u32,
    Height: height as u32,
    MipLevels: 1,
    ArraySize: 1,
    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
    SampleDesc: DXGI_SAMPLE_DESC {
        Count: 1,
        Quality: 0,
    },
    Usage: D3D11_USAGE_DEFAULT,
    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
    CPUAccessFlags: 0,
    MiscFlags: 0,
};

let mut rgba = None;

device.CreateTexture2D(
    &texture_desc, None, Some(&mut rgba)
)?;

let rgba = rgba.expect("RGBA texture missing");

let mut render_view = None;

device.CreateRenderTargetView(
    &rgba, None, Some(&mut render_view)
)?;

let render_view = render_view.unwrap();

        let mut submitted = 0u32;
        let mut received = 0u32;
        let mut bytes_written = 0usize;
        let mut draining = false;

        let mut file = std::fs::File::create("gpu_encoded.h264")
            .expect("Cannot create output file");

        let start = Instant::now();

        println!("Starting native encoding test...");

        loop {
            if start.elapsed() > Duration::from_secs(30) {
                println!("Encoding test timed out.");
                break;
            }

            let event = match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                Ok(event) => event,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(e) => return Err(e),
            };

            event.GetStatus()?.ok()?;

            let kind = event.GetType()?;

            if kind == METransformNeedInput.0 as u32 {
                if draining {
                    continue;
                }

                let phase = submitted as f32 / 120.0;

context.ClearRenderTargetView(
    &render_view,
    &[phase, 0.3, 1.0 - phase, 1.0],
);

let nv12 = converter.convert(&rgba)?;

let buffer = MFCreateDXGISurfaceBuffer(
    &ID3D11Texture2D::IID,
    &nv12,
    0,
    false,
)?;

                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;

                let timestamp = submitted as i64 * 10_000_000 / 60;
                let next = (submitted as i64 + 1) * 10_000_000 / 60;

                sample.SetSampleTime(timestamp)?;
                sample.SetSampleDuration(next - timestamp)?;

                encoder.ProcessInput(0, &sample, 0)?;

                submitted += 1;

                if submitted == 120 {
                    encoder.ProcessMessage(
                        MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0
                    )?;

                    encoder.ProcessMessage(
                        MFT_MESSAGE_COMMAND_DRAIN, 0
                    )?;

                    draining = true;
                }

            } else if kind == METransformHaveOutput.0 as u32 {
                let info = encoder.GetOutputStreamInfo(0)?;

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

                let result = encoder.ProcessOutput(
                    0, &mut output, &mut status
                );

                let sample = ManuallyDrop::take(&mut output[0].pSample);
                let output_events = ManuallyDrop::take(
                    &mut output[0].pEvents
                );

                drop(output_events);

                if let Err(e) = result {
                    if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                        println!("Output format changed.");

                        let media_type =
                            encoder.GetOutputAvailableType(0, 0)?;

                        encoder.SetOutputType(0, &media_type, 0)?;

                        continue;
                    }

                    return Err(e);
                }

                if let Some(sample) = sample {
                    let buffer = sample.ConvertToContiguousBuffer()?;

                    let mut ptr = std::ptr::null_mut();
                    let mut length = 0u32;

                    buffer.Lock(&mut ptr, None, Some(&mut length))?;

                    let data = std::slice::from_raw_parts(
                        ptr, length as usize
                    );

                    let written = file.write_all(data);

                    buffer.Unlock()?;

                    written.expect("Failed to write encoded data");

                    bytes_written += length as usize;
                    received += 1;

                    if received % 30 == 0 {
                        println!("Encoded {} frames", received);
                    }
                }

            } else if kind == METransformDrainComplete.0 as u32 {
                println!("Encoder drain complete.");
                break;
            }
        }

        encoder.ProcessMessage(
            MFT_MESSAGE_NOTIFY_END_STREAMING, 0
        )?;

        println!("Submitted frames: {}", submitted);
        println!("Output samples: {}", received);
        println!("Encoded bytes: {}", bytes_written);
        println!("Elapsed: {:.2}s", start.elapsed().as_secs_f64());
        println!("Saved native_test.h264");

        Ok(())
    }
}

fn main() -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;

        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let mut encoders = std::ptr::null_mut();
        let mut count = 0u32;

        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            &mut encoders,
            &mut count,
        )?;

        let mut configured = false;

        for i in 0..count as usize {
            let entry = &mut *encoders.add(i);

            if let Some(activation) = entry.take() {
                if !configured {
                    println!("Trying encoder {}...", i + 1);

                    match activation.ActivateObject::<IMFTransform>() {
                        Ok(encoder) => {
                            match configure_encoder(
                                &encoder, 1920, 1080, 60, 10_000_000,
                            ) {
                                Ok(()) => {
                                    println!("Native encoder configured!");
                                     configured = true;
                                }
                                Err(e) => {
                                    println!("Configuration failed: {:?}", e);
                                }
                            }

                            drop(encoder);
                            let _ = activation.ShutdownObject();
                        }
                        Err(e) => {
                            println!("Activation failed: {:?}", e);
                        }
                    }
                }
            }
        }

        if !encoders.is_null() {
            CoTaskMemFree(Some(encoders.cast()));
        }

        MFShutdown()?;
        CoUninitialize();

        if configured {
            println!("SUCCESS: Native H.264 encoder ready.");
        } else {
            println!("FAILED: No compatible encoder configured.");
        }
    }

    Ok(())
}



