use windows::core::Result;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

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

        println!("Hardware H.264 encoders found: {}", count);

        if !encoders.is_null() {
            for i in 0..count as usize {
                let encoder = &mut *encoders.add(i);

                if let Some(activation) = encoder.take() {
                    let mut name = windows::core::PWSTR::null();
                    let mut length = 0u32;

                    if activation.GetAllocatedString(
                        &MFT_FRIENDLY_NAME_Attribute,
                        &mut name,
                        &mut length,
                    ).is_ok() {
                        println!("Encoder {}: {}", i + 1, name.to_string()?);
                        CoTaskMemFree(Some(name.0.cast()));

match activation.ActivateObject::<IMFTransform>() {
    Ok(transform) => {
        println!("  Activation: successful");

        if let Ok(attrs) = transform.GetAttributes() {
            let d3d = attrs.GetUINT32(&MF_SA_D3D11_AWARE);
            let asynchronous = attrs.GetUINT32(&MF_TRANSFORM_ASYNC);

            println!("  D3D11 aware: {:?}", d3d);
            println!("  Asynchronous: {:?}", asynchronous);
        }

        drop(transform);
        let _ = activation.ShutdownObject();
    }
    Err(e) => {
        println!("  Activation failed: {:?}", e);
    }
}
                    }
                }
            }

            CoTaskMemFree(Some(encoders.cast()));
        }

        MFShutdown()?;
        CoUninitialize();
    }

    Ok(())
}

