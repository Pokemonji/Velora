#[path = "../encoder/gpu_converter.rs"]
mod gpu_converter;

use gpu_converter::GpuConverter;

use windows::core::Result;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Dxgi::Common::*;

fn main() -> Result<()> {
    unsafe {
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

        let device = device.unwrap();
        let context = context.unwrap();

        let converter = GpuConverter::new(
            &device, &context, 1920, 1080
        )?;

        let desc = D3D11_TEXTURE2D_DESC {
            Width: 1920,
            Height: 1080,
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

        let mut texture = None;

        device.CreateTexture2D(
            &desc,
            None,
            Some(&mut texture),
        )?;

        let texture = texture.unwrap();

        println!("RGBA texture created.");

        let nv12 = converter.convert(&texture)?;

        let mut output_desc = D3D11_TEXTURE2D_DESC::default();

        nv12.GetDesc(&mut output_desc);

        println!(
            "Output: {}x{}, format {:?}",
            output_desc.Width,
            output_desc.Height,
            output_desc.Format
        );

        println!("SUCCESS: GPU RGBA to NV12 conversion submitted.");

        Ok(())
    }
}
