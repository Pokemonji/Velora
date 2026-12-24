// RSP_QUALITY_V1: CLI-configured stream quality, no wire-format changes.
use std::io;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution { Native, P720, P1080, P1440, P2160 }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quality {
    pub resolution: Resolution,
    pub fps: u32,
    pub bitrate: u32,
    pub duration: Option<Duration>,
}
fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
impl Quality {
    pub fn parse(args: &[String]) -> io::Result<Self> {
        let tcp = args.iter().any(|a| a == "--tcp");
        let mut q = Self {
            resolution: Resolution::Native, fps: 60,
            bitrate: if tcp {4_000_000} else {10_000_000},
            duration: None,
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--resolution" => {
                    q.resolution = match args.next().map(String::as_str) {
                        Some("native") => Resolution::Native,
                        Some("720p") => Resolution::P720,
                        Some("1080p") => Resolution::P1080,
                        Some("1440p") => Resolution::P1440,
                        Some("2160p") => Resolution::P2160,
                        _ => return Err(invalid("--resolution must be native, 720p, 1080p, 1440p or 2160p")),
                    };
                }
                "--fps" => {
                    q.fps = args.next().and_then(|s| s.parse().ok()).filter(|n| matches!(*n,24|30|50|60|90|120))
                        .ok_or_else(|| invalid("--fps must be 24,30,50,60,90 or 120"))?;
                }
                "--bitrate" => {
                    let mbps: u32 = args.next().and_then(|s| s.parse().ok())
                        .filter(|n| (1..=50).contains(n))
                        .ok_or_else(|| invalid("--bitrate must be an integer from 1 to 50 (Mbps)"))?;
                    q.bitrate = mbps * 1_000_000;
                }
                "--duration" => {
                    let seconds: u64 = args.next().and_then(|s| s.parse().ok())
                        .filter(|n| *n <= 86_400).ok_or_else(|| invalid("--duration must be 0 to 86400 seconds"))?;
                    q.duration = (seconds != 0).then(|| Duration::from_secs(seconds));
                }
                "--tcp" | "--gamepad" | "--audio" | "--audio-pcm" |
                "--fast-capture" | "--input" | "--input-debug" | "--udp-video" => {}
                other => return Err(invalid(format!("Unknown option: {other}"))),
            }
        }
        Ok(q)
    }
    pub fn output_size(&self, w: u32, h: u32) -> io::Result<(u32,u32)> {
        if w < 2 || h < 2 { return Err(invalid("Invalid capture dimensions")); }
        let (max_w,max_h) = match self.resolution {
            Resolution::Native => {
                if w > 4096 || h > 2160 {
                    return Err(invalid("Native size exceeds current protocol; select 720p or 1080p"));
                }
                (w,h)
            }
            Resolution::P720 => (1280,720),
            Resolution::P1080 => (1920,1080),
            Resolution::P1440 => (2560,1440),
            Resolution::P2160 => (3840,2160),
        };
        // Fit inside the chosen bounds without enlarging the source.
        let (w,h) = (u64::from(w),u64::from(h));
        let (mw,mh) = (u64::from(max_w),u64::from(max_h));
        let (ow,oh) = if w <= mw && h <= mh {
            (w,h)
        } else if w*mh >= h*mw {
            (mw,h*mw/w)
        } else {
            (w*mh/h,mh)
        };
        // NV12 requires even dimensions.
        let (ow,oh) = ((ow as u32)&!1, (oh as u32)&!1);
        if ow < 2 || oh < 2 { return Err(invalid("Scaled dimensions are invalid")); }
        Ok((ow,oh))
    }
    pub fn frame_hns(&self) -> i64 { 10_000_000 / i64::from(self.fps) }
    pub fn label(&self) -> &'static str {
        match self.resolution { Resolution::Native => "native", Resolution::P720 => "720p", Resolution::P1080 => "1080p", Resolution::P1440 => "1440p", Resolution::P2160 => "2160p" }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(values: &[&str]) -> Vec<String> { values.iter().map(|v|v.to_string()).collect() }
    #[test]
    fn parse_defaults_and_selected_quality() {
        let default = Quality::parse(&args(&["--tcp"])).unwrap();
        assert_eq!(default.fps,60);
        assert_eq!(default.bitrate,4_000_000);
        assert_eq!(default.duration,None);
        assert_eq!(default.output_size(1920,1080).unwrap(),(1920,1080));
        let q = Quality::parse(&args(&["--tcp","--resolution","720p","--fps","30","--bitrate","3","--duration","60"])).unwrap();
        assert_eq!(q.output_size(1920,1080).unwrap(),(1280,720));
        assert_eq!(q.fps,30);
        assert_eq!(q.bitrate,3_000_000);
        assert_eq!(q.duration,Some(Duration::from_secs(60)));
        assert_eq!(q.frame_hns(),333333);
        assert_eq!(q.output_size(1024,576).unwrap(),(1024,576));
        assert_eq!(q.output_size(1920,1200).unwrap(),(1152,720));
        assert_eq!(q.output_size(1921,1081).unwrap().0 % 2,0);
    }
    #[test]
    fn expanded_sizes_and_rates() {
        let q=Quality::parse(&args(&["--resolution","2160p","--fps","120","--bitrate","40"])).unwrap();
        assert_eq!(q.output_size(3840,2160).unwrap(),(3840,2160));
        assert_eq!(q.output_size(1920,1080).unwrap(),(1920,1080));
        assert_eq!(q.bitrate,40_000_000);
        assert_eq!(q.frame_hns(),83333);
        let q=Quality::parse(&args(&["--resolution","1440p"])).unwrap();
        assert_eq!(q.output_size(3840,2160).unwrap(),(2560,1440));
    }
    #[test]
    fn rejects_invalid_arguments() {
        for values in [&["--fps","0"][..],&["--bitrate","51"],&["--resolution","4k"],&["--duration","-1"],&["--fps"],&["--fpps","60"]] {
            assert!(Quality::parse(&args(values)).is_err());
        }
        assert_eq!(Quality::parse(&args(&["--duration","0"])).unwrap().duration,None);
    }
}
