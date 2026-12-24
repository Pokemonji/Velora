use std::time::Instant;

use windows_capture::capture::{
    Context, GraphicsCaptureApiHandler,
};
use windows_capture::encoder::{
    AudioSettingsBuilder, ContainerSettingsBuilder,
    VideoEncoder, VideoSettingsBuilder, VideoSettingsSubType,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::graphics_capture_picker::GraphicsCapturePicker;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings,
    DrawBorderSettings, MinimumUpdateIntervalSettings,
    SecondaryWindowSettings, Settings,
};

struct Capture {
    encoder: Option<VideoEncoder>,
    start: Instant,
    last_report: Instant,
    frames: u64,
}

impl GraphicsCaptureApiHandler for Capture {
    type Flags = (i32, i32);
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let encoder = VideoEncoder::new(
            VideoSettingsBuilder::new(
                ctx.flags.0 as u32,
                ctx.flags.1 as u32,
            )
            .sub_type(VideoSettingsSubType::H264)
            .bitrate(10_000_000)
            .frame_rate(60),
            AudioSettingsBuilder::default().disabled(true),
            ContainerSettingsBuilder::default(),
            "rust_h264.mp4",
        )?;

        println!("Encoder initialized.");

        Ok(Self {
            encoder: Some(encoder),
            start: Instant::now(),
            last_report: Instant::now(),
            frames: 0,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if let Some(encoder) = self.encoder.as_mut() {
            encoder.send_frame(frame)?;
        }

        self.frames += 1;

        let elapsed = self.last_report.elapsed().as_secs_f64();

        if elapsed >= 1.0 {
            println!(
                "Encoding FPS: {:.1}",
                self.frames as f64 / elapsed
            );

            self.frames = 0;
            self.last_report = Instant::now();
        }

        if self.start.elapsed().as_secs() >= 10 {
            if let Some(encoder) = self.encoder.take() {
                encoder.finish()?;
            }

            println!("Recording saved to rust_h264.mp4");
            control.stop();
        }

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        if let Some(encoder) = self.encoder.take() {
            encoder.finish()?;
        }

        Ok(())
    }
}

fn main() {
    println!("Velora Host v0.2.0");

    let item = GraphicsCapturePicker::pick_item()
        .expect("Failed to open capture picker");

    let Some(item) = item else {
        return;
    };

    let size = item.size().expect("Failed to get size");

    let settings = Settings::new(
        item,
        CursorCaptureSettings::Default,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Rgba8,
        size,
    );

    Capture::start(settings)
        .expect("Capture failed");
}

