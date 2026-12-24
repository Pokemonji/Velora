use std::{
    sync::{Arc, atomic::{AtomicU64, Ordering}},
    thread,
    time::{Duration, Instant},
};
use windows_capture::{
    capture::{Context, GraphicsCaptureApiHandler},
    dxgi_duplication_api::{DxgiDuplicationApi, DxgiDuplicationFormat, Error as DxgiError},
    frame::Frame,
    graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl},
    monitor::Monitor,
    settings::*,
};

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const WARMUP: Duration = Duration::from_secs(2);
const REPORT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Counts {
    callbacks: AtomicU64,
    unique: AtomicU64,
}
impl Counts {
    fn snapshot(&self) -> (u64, u64) {
        (self.callbacks.load(Ordering::Relaxed), self.unique.load(Ordering::Relaxed))
    }
}

struct WgcBench {
    counts: Arc<Counts>,
    last_timestamp: Option<i64>,
}

impl GraphicsCaptureApiHandler for WgcBench {
    type Flags = Arc<Counts>;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Res<Self> {
        Ok(Self { counts: ctx.flags, last_timestamp: None })
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame<'_>, _: InternalCaptureControl) -> Res<()> {
        // GPU texture acquisition and timestamp only; never map or copy pixels.
        if frame.width() != 0 && frame.height() != 0 {
            let timestamp = frame.timestamp()?.Duration;
            self.counts.callbacks.fetch_add(1, Ordering::Relaxed);
            if self.last_timestamp != Some(timestamp) {
                self.counts.unique.fetch_add(1, Ordering::Relaxed);
                self.last_timestamp = Some(timestamp);
            }
        }
        Ok(())
    }
}

fn bench_wgc(seconds: u64) -> Res<()> {
    let monitor = Monitor::primary()?;
    println!("WGC monitor: {} ({}x{})", monitor.name()?, monitor.width()?, monitor.height()?);
    let counts = Arc::new(Counts::default());
    let minimum = if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
        MinimumUpdateIntervalSettings::Custom(Duration::from_millis(1))
    } else {
        MinimumUpdateIntervalSettings::Default
    };
    let cursor = if GraphicsCaptureApi::is_cursor_settings_supported().unwrap_or(false) {
        CursorCaptureSettings::WithoutCursor
    } else {
        CursorCaptureSettings::Default
    };
    let dirty = if GraphicsCaptureApi::is_dirty_region_supported().unwrap_or(false) {
        DirtyRegionSettings::ReportOnly
    } else {
        DirtyRegionSettings::Default
    };
    let settings = Settings::new(monitor, cursor, DrawBorderSettings::Default,
        SecondaryWindowSettings::Default, minimum, dirty, ColorFormat::Rgba8, counts.clone());
    let control = WgcBench::start_free_threaded(settings)
        .map_err(|e| format!("WGC start failed: {e:?}"))?;
    println!("WGC warmup: {} seconds", WARMUP.as_secs());
    thread::sleep(WARMUP);
    let start = Instant::now();
    let baseline = counts.snapshot();
    let mut last = start;
    let mut prev = baseline;
    while start.elapsed() < Duration::from_secs(seconds) {
        if control.is_finished() {
            control.wait().map_err(|e| format!("WGC stopped: {e:?}"))?;
            return Err("WGC stopped before the benchmark completed.".into());
        }
        thread::sleep(Duration::from_millis(100));
        let elapsed = last.elapsed();
        if elapsed >= REPORT {
            let now = counts.snapshot();
            println!("WGC | callbacks {:.1} fps | distinct timestamps {:.1} fps",
                (now.0-prev.0) as f64 / elapsed.as_secs_f64(),
                (now.1-prev.1) as f64 / elapsed.as_secs_f64());
            prev = now;
            last = Instant::now();
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let end = counts.snapshot();
    control.stop().map_err(|e| format!("WGC stop failed: {e:?}"))?;
    println!("RESULT WGC | {:.1}s | callbacks {:.2} fps | distinct timestamps {:.2} fps",
        elapsed, (end.0-baseline.0) as f64 / elapsed, (end.1-baseline.1) as f64 / elapsed);
    Ok(())
}

#[derive(Default, Clone, Copy)]
struct DxgiCounts {
    total: u64,
    presents: u64,
    pointer_only: u64,
    timeouts: u64,
    merged: u64,
}
impl DxgiCounts {
    fn delta(self, prev: Self) -> Self {
        Self {
            total: self.total-prev.total, presents: self.presents-prev.presents,
            pointer_only: self.pointer_only-prev.pointer_only,
            timeouts: self.timeouts-prev.timeouts, merged: self.merged-prev.merged,
        }
    }
    fn report(self, name: &str, elapsed: f64) {
        println!("{name} | {:.1}s | acquired {:.2} fps | desktop updates {:.2} fps | pointer/empty {} | timeouts {} | merged updates {}",
            elapsed, self.total as f64/elapsed, self.presents as f64/elapsed,
            self.pointer_only, self.timeouts, self.merged);
    }
}

fn dxgi_frame(dup: &mut DxgiDuplicationApi, n: &mut DxgiCounts) -> Res<()> {
    match dup.acquire_next_frame(50) {
        Ok(frame) => {
            let info = frame.frame_info();
            n.total += 1;
            // LastPresentTime=0 means no fresh desktop image (often mouse-only).
            if info.LastPresentTime != 0 {
                n.presents += 1;
                n.merged += u64::from(info.AccumulatedFrames.saturating_sub(1));
            } else {
                n.pointer_only += 1;
            }
            // Dropping this borrowed frame allows the next acquisition.
        }
        Err(DxgiError::Timeout) => n.timeouts += 1,
        Err(DxgiError::AccessLost) => return Err(
            "DXGI lost access, often because of a display mode/desktop change. Retry with a windowed video.".into()),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn bench_dxgi(seconds: u64) -> Res<()> {
    let monitor = Monitor::primary()?;
    println!("DXGI monitor: {}", monitor.name()?);
    let mut dup = DxgiDuplicationApi::new_options(monitor, &[DxgiDuplicationFormat::Rgba8])?;
    let (n, d) = dup.refresh_rate();
    println!("DXGI output: {}x{} | format {:?} | reported refresh {}/{} Hz",
        dup.width(), dup.height(), dup.format(), n, d);
    if n > 0 && d > 0 {
        println!("Display refresh: {:.2} Hz", n as f64/d as f64);
    }
    println!("DXGI warmup: {} seconds", WARMUP.as_secs());
    let warmup_start = Instant::now();
    let mut warmup_counts = DxgiCounts::default();
    while warmup_start.elapsed() < WARMUP {
        dxgi_frame(&mut dup, &mut warmup_counts)?;
    }
    let start = Instant::now();
    let mut last = start;
    let mut counts = DxgiCounts::default();
    let mut prev = counts;
    while start.elapsed() < Duration::from_secs(seconds) {
        dxgi_frame(&mut dup, &mut counts)?;
        let elapsed = last.elapsed();
        if elapsed >= REPORT {
            counts.delta(prev).report("DXGI", elapsed.as_secs_f64());
            last = Instant::now();
            prev = counts;
        }
    }
    counts.report("RESULT DXGI", start.elapsed().as_secs_f64());
    Ok(())
}

fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("both");
    let seconds = args.get(2).map(|s| s.parse::<u64>()).transpose()?.unwrap_or(15);
    if !matches!(mode, "wgc" | "dxgi" | "both") || !(3..=120).contains(&seconds) {
        return Err("Usage: capture_bench [wgc|dxgi|both] [3..120 seconds]".into());
    }
    println!("Capture-only benchmark; no encoding, pixel readback, recording, or network.");
    println!("Keep the same continuously moving scene on the primary display for both tests.");
    if mode == "both" || mode == "wgc" {
        bench_wgc(seconds)?;
    }
    if mode == "both" || mode == "dxgi" {
        if mode == "both" {
            thread::sleep(Duration::from_secs(1));
        }
        bench_dxgi(seconds)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dxgi_delta_counts_interval_only() {
        let a = DxgiCounts { total: 10, presents: 8, pointer_only: 2, timeouts: 3, merged: 1 };
        let b = DxgiCounts { total: 18, presents: 15, pointer_only: 3, timeouts: 5, merged: 4 };
        let d = b.delta(a);
        assert_eq!((d.total,d.presents,d.pointer_only,d.timeouts,d.merged),(8,7,1,2,3));
    }
}
