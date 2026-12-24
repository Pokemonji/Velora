// RSP_NV12_POOL_V1: bounded NV12 surface pool with Media Foundation lifetime tracking.
use std::mem::ManuallyDrop;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use windows_core::{implement, Interface, IUnknown, Ref, Result};
use windows::Win32::Foundation::{E_NOTIMPL, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;

const POOL_SIZE: usize = 8;

#[implement(IMFAsyncCallback)]
struct SlotReleased {
    busy: Arc<AtomicBool>,
}

impl IMFAsyncCallback_Impl for SlotReleased_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> Result<()> {
        // Use the default MF work queue.
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, _: Ref<'_, IMFAsyncResult>) -> Result<()> {
        // MF invokes this when all external references to the tracked sample
        // have been released. No GPU or COM calls on this callback thread.
        self.busy.store(false, Ordering::Release);
        Ok(())
    }
}

struct Slot {
    texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
    busy: Arc<AtomicBool>,
    callback: IMFAsyncCallback,
}
pub struct GpuConverter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    slots: Vec<Slot>,
}

impl GpuConverter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input_width: u32,
        input_height: u32,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        unsafe {
            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
                InputWidth: input_width,
                InputHeight: input_height,
                OutputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };

            let enumerator = video_device.CreateVideoProcessorEnumerator(&desc)?;
            let rgba = enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_R8G8B8A8_UNORM)?;
            let nv12 = enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12)?;
            println!("RGBA support flags: {rgba}; NV12 support flags: {nv12}");
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE
            );

            if (input_width,input_height) != (width,height) {
                let src = RECT { left: 0, top: 0, right: input_width as i32, bottom: input_height as i32 };
                let dst = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
                video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src));
                video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst));
                video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst));
                println!("GPU scaling: {input_width}x{input_height} -> {width}x{height}");
            }

            let texture_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC::default();
            output_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;

            let mut slots = Vec::with_capacity(POOL_SIZE);
            for _ in 0..POOL_SIZE {
                let mut texture = None;
                device.CreateTexture2D(&texture_desc, None, Some(&mut texture))?;
                let texture = texture.expect("NV12 texture missing");
                let mut view = None;
                video_device.CreateVideoProcessorOutputView(
                    &texture, &enumerator, &output_desc, Some(&mut view)
                )?;
                let busy = Arc::new(AtomicBool::new(false));
                let callback: IMFAsyncCallback = SlotReleased { busy: busy.clone() }.into();
                slots.push(Slot {
                    texture,
                    view: view.expect("Output view missing"),
                    busy,
                    callback,
                });
            }
            println!("NV12 pool initialized: {POOL_SIZE} reusable textures/output views; automatic processing disabled.");
            Ok(Self { video_device, video_context, enumerator, processor, slots })
        }
    }

    pub fn in_use(&self) -> usize {
        self.slots.iter().filter(|s| s.busy.load(Ordering::Acquire)).count()
    }

    pub fn convert_sample(&self, input: &ID3D11Texture2D) -> Result<Option<IMFSample>> {
        let Some(slot) = self.slots.iter().find(|s|
            s.busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
        ) else {
            // Never grow the pool or wait on the capture thread.
            return Ok(None);
        };

        let result = unsafe { self.convert_into(slot, input) };
        if result.is_err() {
            // SetAllocator is the last fallible operation in convert_into;
            // on failure no callback is installed and the slot is ours.
            slot.busy.store(false, Ordering::Release);
        }
        result.map(Some)
    }

    unsafe fn convert_into(&self, slot: &Slot, input: &ID3D11Texture2D) -> Result<IMFSample> {
        unsafe {
            let mut input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC::default();
            input_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
            let mut input_view = None;
            self.video_device.CreateVideoProcessorInputView(
                input, &self.enumerator, &input_desc, Some(&mut input_view)
            )?;

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM::default();
            stream.Enable = true.into();
            stream.pInputSurface = ManuallyDrop::new(input_view);
            let result = self.video_context.VideoProcessorBlt(
                &self.processor, &slot.view, 0, std::slice::from_ref(&stream)
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;

            // New tracked sample per submission, but no new NV12 texture or
            // output view. The sample owns the DXGI buffer through encoding.
            let tracked = MFCreateTrackedSample()?;
            let sample: IMFSample = tracked.cast()?;
            let buffer = MFCreateDXGISurfaceBuffer(
                &ID3D11Texture2D::IID, &slot.texture, 0, false
            )?;
            sample.AddBuffer(&buffer)?;
            // This is deliberately last: a successful call transfers release
            // responsibility to the MF callback, including on ProcessInput errors.
            tracked.SetAllocator(&slot.callback, None::<&IUnknown>)?;
            Ok(sample)
        }
    }
}
