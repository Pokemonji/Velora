// Experimental BGRA converter copied from the existing GPU video processor.
use std::mem::ManuallyDrop;

use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

pub struct GpuConverter {
    device: ID3D11Device,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    width: u32,
    height: u32,
}

impl GpuConverter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        unsafe {
            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;

            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat:
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,

                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },

                InputWidth: width,
                InputHeight: height,

                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },

                OutputWidth: width,
                OutputHeight: height,

                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };

            let enumerator =
                video_device.CreateVideoProcessorEnumerator(&desc)?;

            let rgba = enumerator.CheckVideoProcessorFormat(
                DXGI_FORMAT_B8G8R8A8_UNORM
            )?;

            let nv12 = enumerator.CheckVideoProcessorFormat(
                DXGI_FORMAT_NV12
            )?;

            println!("BGRA support flags: {}", rgba);
            println!("NV12 support flags: {}", nv12);

            let processor =
                video_device.CreateVideoProcessor(&enumerator, 0)?;

            video_context.VideoProcessorSetStreamAutoProcessingMode(
    &processor, 0, false
);

video_context.VideoProcessorSetStreamFrameFormat(
    &processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE
);

println!("GPU video processor initialized. Automatic processing disabled.");

            Ok(Self {
                device: device.clone(),
                video_device,
                video_context,
                enumerator,
                processor,
                width,
                height,
            })
        }
    }

    pub fn convert(
        &self,
        input: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.width,
                Height: self.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,

                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },

                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };

            let mut output = None;

            self.device.CreateTexture2D(
                &desc,
                None,
                Some(&mut output),
            )?;

            let output = output.expect("NV12 texture missing");

            let mut input_desc =
                D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC::default();

            input_desc.ViewDimension =
                D3D11_VPIV_DIMENSION_TEXTURE2D;

            let mut input_view = None;

            self.video_device.CreateVideoProcessorInputView(
                input,
                &self.enumerator,
                &input_desc,
                Some(&mut input_view),
            )?;

            let mut output_desc =
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC::default();

            output_desc.ViewDimension =
                D3D11_VPOV_DIMENSION_TEXTURE2D;

            let mut output_view = None;

            self.video_device.CreateVideoProcessorOutputView(
                &output,
                &self.enumerator,
                &output_desc,
                Some(&mut output_view),
            )?;

            let output_view =
                output_view.expect("Output view missing");

            let mut stream =
                D3D11_VIDEO_PROCESSOR_STREAM::default();

            stream.Enable = true.into();
            stream.pInputSurface = ManuallyDrop::new(input_view);

            let result = self.video_context.VideoProcessorBlt(
                &self.processor,
                &output_view,
                0,
                std::slice::from_ref(&stream),
            );

            ManuallyDrop::drop(&mut stream.pInputSurface);

            result?;

            Ok(output)
        }
    }
}
