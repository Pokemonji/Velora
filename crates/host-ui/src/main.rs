// Velora Windows host launcher. The streaming engine remains a separate
// managed Rust process, with no shell command interpolation.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use eframe::egui::{self, Color32, RichText};
#[path = "../../host/src/tailnet_socket.rs"]
mod tailnet_socket;
mod secure_pairing;
use secure_pairing::{PairKey,VerifiedPeer};
use std::{
    collections::VecDeque,
    io::{self, BufRead, BufReader, Read, Write},
    net::Ipv4Addr,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex, mpsc::{self, Receiver, SyncSender}},
    thread,
    time::{Duration, Instant},
};

// RSP_PRODUCT_UI_V1: visual style is independent of the streaming engine.
const ACCENT: Color32 = Color32::from_rgb(92, 221, 197);
const BG: Color32 = Color32::from_rgb(14, 20, 29);
const PANEL: Color32 = Color32::from_rgb(23, 32, 45);
const BORDER: Color32 = Color32::from_rgb(49, 63, 78);
const INK: Color32 = Color32::from_rgb(232, 240, 248);
const SECONDARY: Color32 = Color32::from_rgb(160, 174, 189);
const WARN: Color32 = Color32::from_rgb(255, 187, 111);
const MAX_LOGS: usize = 240;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Resolution { Native, P720, P1080, P1440, P2160 }
impl Resolution {
    fn flag(self) -> &'static str {
        match self { Self::Native => "native", Self::P720 => "720p", Self::P1080 => "1080p", Self::P1440 => "1440p", Self::P2160 => "2160p" }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Options {
    phone: String,
    resolution: Resolution,
    fps: u32,
    bitrate: u32,
    audio: bool,
    gamepad: bool,
    desktop: bool,
    udp_video: bool, // RSP_HYBRID_V1
    fast_capture: bool,
    port: u16,
    monitor: usize,
    cursor: bool,
    pcm: bool,
    adaptive: bool,
    duration_minutes: u32,
    lock_on_stop: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self { phone: "".into(), resolution: Resolution::P720,
            fps: 60, bitrate: 4, audio: true, gamepad: true, desktop: false, udp_video: false, fast_capture: true,
            port:47990, monitor:0, cursor:true, pcm:false, adaptive:true, duration_minutes:0, lock_on_stop:false }
    }
}
impl Options {
    fn arguments(&self) -> Result<Vec<String>,String> {
        let ip: Ipv4Addr = self.phone.trim().parse()
            .map_err(|_| "Enter the phone's IPv4 address, not the Windows PC address.".to_owned())?;
        let octets = ip.octets();
        let tailnet = octets[0] == 100 && (64..128).contains(&octets[1]);
        if !tailnet {return Err("Secure mode requires a Tailscale IPv4 address. Plain LAN is disabled.".into());}
        if (self.gamepad || self.desktop) && !tailnet {
            return Err("Controller and keyboard/mouse forwarding require a private Tailscale IPv4 address.".into());
        }
        if !matches!(self.fps,24|30|50|60|90|120) || !(1..=50).contains(&self.bitrate)
            || !(1025..=65533).contains(&self.port) || self.monitor>32 || self.duration_minutes>1440 {
            return Err("Invalid FPS or bitrate.".into());
        }
        if self.desktop && self.monitor != 0 {
            return Err("Keyboard/mouse requires Primary display (absolute pointer coordinates). Select Primary or disable remote desktop input.".into());
        }
        let mut args = vec![format!("{ip}:{}",self.port),"--tcp".into()];
        if self.fast_capture { args.push("--fast-capture".into()); }
        if self.udp_video {
            if !tailnet { return Err("UDP video requires a trusted Tailscale IPv4 address.".into()); }
            args.push("--udp-video".into());
        }
        if self.audio { args.push(if self.pcm {"--audio-pcm"} else {"--audio"}.into()); }
        if self.gamepad { args.push("--gamepad".into()); }
        if self.desktop { args.push("--input".into()); }
        args.extend(["--resolution".into(),self.resolution.flag().into(),
            "--fps".into(),self.fps.to_string(),"--bitrate".into(),self.bitrate.to_string(),
            "--duration".into(),(self.duration_minutes*60).to_string()]);
        Ok(args)
    }
    fn preset(&mut self, resolution: Resolution, fps: u32, bitrate: u32) {
        self.resolution = resolution; self.fps = fps; self.bitrate = bitrate;
    }
}

// RSP_STABILITY_V3: capability exchange is read-only; only the local host UI starts the engine.
#[derive(Clone,Debug)]
struct Plan { options: Options, width: u32, height: u32, display_hz:u32, codec:String, reason:String, retry:bool, peer:VerifiedPeer }
fn capture_bounds(resolution:Resolution,w:u32,h:u32)->Option<(u32,u32)> {
    if w<2 || h<2 {return None}
    let (mw,mh)=match resolution {
        Resolution::Native => {if w>4096||h>2160{return None}(w,h)},
        Resolution::P720=>(1280,720), Resolution::P1080=>(1920,1080),
        Resolution::P1440=>(2560,1440), Resolution::P2160=>(3840,2160)
    };
    let (w,h,mw,mh)=(w as u64,h as u64,mw as u64,mh as u64);
    let (ow,oh)=if w<=mw && h<=mh {(w,h)} else if w*mh>=h*mw {(mw,h*mw/w)} else {(w*mh/h,mh)};
    let size=((ow as u32)&!1,(oh as u32)&!1);
    (size.0>=2&&size.1>=2).then_some(size)
}
fn quality_candidates(request:&Options,w:u32,h:u32,hz:u32)->Vec<(Options,u32,u32)> {
    let cap=match request.resolution {Resolution::Native|Resolution::P2160=>2160,Resolution::P1440=>1440,Resolution::P1080=>1080,Resolution::P720=>720};
    let mut res=vec![request.resolution];
    for (n,r) in [(2160,Resolution::P2160),(1440,Resolution::P1440),(1080,Resolution::P1080),(720,Resolution::P720)] {
        if n<=cap&&!res.contains(&r){res.push(r)}
    }
    let mut out=Vec::new();
    let hz_limit=if hz>=24 {hz.saturating_add(1)}else{60};
    for fps in [120,90,60,50,30,24] {
        if fps>request.fps||fps>hz_limit {continue}
        for r in &res {
            let Some((ow,oh))=capture_bounds(*r,w,h)else{continue};
            let mut o=request.clone();o.resolution=*r;o.fps=fps;
            if !out.iter().any(|(v,x,y):&(Options,u32,u32)|v.fps==fps&&*x==ow&&*y==oh) {out.push((o,ow,oh));}
        }
    }
    out
}
fn probe_client(options:&Options,request:&str,peer:&VerifiedPeer,key:&PairKey)->Result<String,String> {
    use std::net::SocketAddr;
    let ip:Ipv4Addr=options.phone.trim().parse().map_err(|_|"Invalid Android address")?;
    let port=options.port.checked_add(2).ok_or("Probe port overflow")?;
    let mut stream=peer.binding.connect(&SocketAddr::from((ip,port)),Duration::from_millis(1000))
        .map_err(|e|format!("Cannot reach Android capability port {port}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_millis(1200))).map_err(|e|e.to_string())?;
    stream.set_write_timeout(Some(Duration::from_millis(800))).map_err(|e|e.to_string())?;
    secure_pairing::authenticate_client(&mut stream,key).map_err(|e|format!("Secure pairing failed: {e}"))?;
    writeln!(stream,"RSP3 {request}").map_err(|e|e.to_string())?;
    // Limit both the reply length and the total read time. No credentials or input data.
    let deadline=Instant::now()+Duration::from_millis(1500);
    let mut bytes=Vec::new();let mut byte=[0u8;1];
    loop {
        if bytes.len()>=240 || Instant::now()>=deadline {return Err("Invalid capability response".into())}
        let n=stream.read(&mut byte).map_err(|e|e.to_string())?;
        if n==0||byte[0]==b'\n'{break}
        bytes.push(byte[0]);
    }
    let reply=String::from_utf8(bytes).map_err(|_|"Invalid capability response")?;
    if !reply.starts_with("RSP3 "){return Err("Expected paired V5 Android client; install the updated APK".into())}
    Ok(reply.trim().to_owned())
}
fn capture_info(options:&Options)->Result<(u32,u32,u32),String> {
    let exe=std::env::current_exe().map_err(|e|e.to_string())?.with_file_name(if options.udp_video{"network_udp.exe"}else{"network_managed.exe"});
    let mut command=Command::new(exe);
    command.arg("--describe-capture").env("RSP_CAPTURE_MONITOR",options.monitor.to_string());
    #[cfg(windows)] {use std::os::windows::process::CommandExt;command.creation_flags(0x08000000);}
    let out=command.output().map_err(|e|format!("Cannot query capture engine: {e}"))?;
    let stdout=String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines(){
        if let Some(values)=line.strip_prefix("CAPTURE "){
            let nums=values.split_whitespace().map(str::parse::<u32>).collect::<Result<Vec<_>,_>>().map_err(|_|"Bad capture information")?;
            if nums.len()==3&&nums[0]>=2&&nums[1]>=2{return Ok((nums[0],nums[1],nums[2]))}
        }
    }
    Err(format!("Capture query failed. Select a valid monitor and rebuild both streaming engines. {}",String::from_utf8_lossy(&out.stderr)))
}
fn prepare_plan(request:Options,retry:bool,failed_connected:bool,new_key:Option<PairKey>)->Result<Plan,String> {
    request.arguments()?;
    let ip:Ipv4Addr=request.phone.trim().parse().map_err(|_|"Invalid Android address")?;
    let peer=secure_pairing::verify_peer(ip)?;
    let key=if let Some(k)=new_key{k}else{secure_pairing::load(ip,&peer.id)?};
    // The phone opens the video listener first. Recovery only occurs after a
    // local Start and when the phone explicitly asks for retry, or a failed
    // pre-connection engine left the original listener open.
    let until=Instant::now()+Duration::from_secs(if retry&&failed_connected {4}else{8});
    loop {
        let reply=probe_client(&request,"STATUS",&peer,&key);
        if let Ok(ref status)=reply {
            if status=="RSP3 READY" || status=="RSP3 RETRY_READY" {
                if !retry || status=="RSP3 RETRY_READY" || !failed_connected {break}
                return Err("NO_RETRY: Stream ended; Android did not request another session.".into());
            }
            if status=="RSP3 STOPPED" || status=="RSP3 FAILED"{
                return Err(if retry{"NO_RETRY: Android stopped receiving.".into()}else{"Android stopped receiving. Start the receiver again.".into()});
            }
        }
        if Instant::now()>=until{
            return Err(if retry&&failed_connected {"NO_RETRY: Stream ended; no recovery requested by Android.".into()}else{format!("Android is not ready. Open the paired Android client, match the video port and tap Start receiving. {}",reply.err().unwrap_or_default())})
        }
        thread::sleep(Duration::from_millis(220));
    }
    let mut desired=request.clone();
    if retry {
        desired.udp_video=false;desired.adaptive=true;
    }
    let (w,h,hz)=capture_info(&desired)?;
    for (o,ow,oh) in quality_candidates(&desired,w,h,hz) {
        // Preserve the user's bitrate when supported; try lower rates before
        // lowering resolution. Avoid repeatedly testing duplicate values.
        let mut last=0;
        for rate in [o.bitrate,o.bitrate.min(20),o.bitrate.min(10),o.bitrate.min(4),1] {
            if rate==last {continue} last=rate;
            let mut applied=o.clone();applied.bitrate=rate;
            let reply=probe_client(&applied,&format!("CHECK {ow} {oh} {} {}",applied.fps,rate),&peer,&key)?;
            if let Some(codec)=reply.strip_prefix("RSP3 YES ") {
                let reason=if retry{"Recovery: TCP at negotiated requested quality".into()}else{
                    format!("Requested {} / {} FPS / {} Mbps; negotiated actual size and rate",request.resolution.flag(),request.fps,request.bitrate)
                };
                if new_key.is_some(){secure_pairing::save(ip,&peer.id,&key)?;}
                return Ok(Plan{options:applied,width:ow,height:oh,display_hz:hz,codec:codec.chars().take(90).collect(),reason,retry,peer})
            }
            if reply!="RSP3 NO"{return Err(format!("Unexpected Android capability response: {reply}"))}
        }
    }
    Err("No supported H.264 size/rate found. Try Automatic/HW decoder and 720p30.".into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Profile { name: String, options: Options }
fn profile_path() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    base.join("Velora").join("host-devices-v2.tsv")
}
fn encode_profile(p: &Profile) -> String {
    let o=&p.options;
    format!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",p.name,o.phone,o.resolution.flag(),
        o.fps,o.bitrate,u8::from(o.audio),u8::from(o.gamepad),u8::from(o.desktop),
        u8::from(o.udp_video),u8::from(o.fast_capture),o.port,o.monitor,u8::from(o.cursor),
        u8::from(o.pcm),u8::from(o.adaptive),o.duration_minutes,u8::from(o.lock_on_stop))
}
fn decode_profile(line: &str) -> Option<Profile> {
    let parts: Vec<_>=line.split('\t').collect();
    if !matches!(parts.len(),10|17) || parts[0].is_empty() || parts[0].chars().count()>64 { return None; }
    let b=|v: &str| match v {"1"=>Some(true),"0"=>Some(false),_=>None};
    let options=Options {
        phone:parts[1].to_owned(),
        resolution:match parts[2] {"720p"=>Resolution::P720,"1080p"=>Resolution::P1080,"1440p"=>Resolution::P1440,"2160p"=>Resolution::P2160,"native"=>Resolution::Native,_=>return None},
        fps:parts[3].parse().ok()?,bitrate:parts[4].parse().ok()?,
        audio:b(parts[5])?,gamepad:b(parts[6])?,desktop:b(parts[7])?,
        udp_video:b(parts[8])?,fast_capture:b(parts[9])?,
        port:if parts.len()==17 {parts[10].parse().ok()?} else {47990},
        monitor:if parts.len()==17 {parts[11].parse().ok()?} else {0},
        cursor:if parts.len()==17 {b(parts[12])?} else {true},
        pcm:if parts.len()==17 {b(parts[13])?} else {false},
        adaptive:if parts.len()==17 {b(parts[14])?} else {true},
        duration_minutes:if parts.len()==17 {parts[15].parse().ok()?} else {0},
        lock_on_stop:if parts.len()==17 {b(parts[16])?} else {false},
    };
    options.arguments().ok()?;
    Some(Profile{name:parts[0].to_owned(),options})
}
fn load_profiles() -> Vec<Profile> {
    std::fs::read_to_string(profile_path()).or_else(|_|std::fs::read_to_string(profile_path().with_file_name("host-devices-v1.tsv"))).ok().map(|data| data.lines()
        .take(32).filter_map(decode_profile).collect()).unwrap_or_default()
}
fn write_profiles(profiles:&[Profile]) -> io::Result<()> {
    let path=profile_path();
    if let Some(dir)=path.parent(){std::fs::create_dir_all(dir)?;}
    let text=profiles.iter().map(encode_profile).collect::<Vec<_>>().join("\n");
    std::fs::write(path,text)
}
fn host_prefs_path()->std::path::PathBuf {profile_path().with_file_name("host-settings-v2.tsv")}
fn load_host_prefs()->(bool,String) {
    let default=std::env::var("COMPUTERNAME").unwrap_or_else(|_|"Windows PC".into());
    let Ok(data)=std::fs::read_to_string(host_prefs_path()) else {return (true,default)};
    let Some((enabled,name))=data.trim_end().split_once('\t') else{return (true,default)};
    (enabled!="0",if name.is_empty(){default}else{name.chars().take(64).collect()})
}
fn save_host_prefs(enabled:bool,name:&str)->io::Result<()> {
    let path=host_prefs_path();
    if let Some(dir)=path.parent(){std::fs::create_dir_all(dir)?;}
    let safe:String=name.chars().filter(|c|!c.is_control()).take(64).collect();
    std::fs::write(path,format!("{}\t{}",u8::from(enabled),safe))
}
fn lock_local_desktop(){
    #[cfg(windows)]
    {
        #[link(name="user32")]
        unsafe extern "system" { fn LockWorkStation()->i32; }
        let _=unsafe{LockWorkStation()};
    }
}
fn enumerate_displays()->Result<Vec<String>,String> {
    let exe=std::env::current_exe().map_err(|e|e.to_string())?.with_file_name("network_udp.exe");
    let mut command=Command::new(exe);
    command.arg("--list-monitors");
    #[cfg(windows)]
    {use std::os::windows::process::CommandExt;command.creation_flags(0x08000000);}
    let output=command.output().map_err(|e|e.to_string())?;
    if !output.status.success(){return Err(String::from_utf8_lossy(&output.stderr).to_string());}
    Ok(String::from_utf8_lossy(&output.stdout).lines().filter(|l|l.starts_with("DISPLAY ")).map(str::to_owned).collect())
}
#[derive(Clone,Copy,PartialEq,Eq)]
enum Page { Session, Devices, Quality, Activity }
#[derive(Clone,Copy,PartialEq,Eq)]
enum SettingsPage { Host, Video, Network, Audio, Input, Hotkeys, Advanced }
impl Page {
    fn label(self)->&'static str {match self {Self::Session=>"Session",Self::Devices=>"Devices",Self::Quality=>"Settings",Self::Activity=>"Diagnostics"}}
}
fn card(ui:&mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new().fill(PANEL).stroke(egui::Stroke::new(1.0_f32,BORDER))
        .corner_radius(12).inner_margin(18).show(ui,|ui| {
            ui.set_min_width(ui.available_width());
            contents(ui);
        });
}
fn metric(ui:&mut egui::Ui, name:&str,value:&str,detail:&str) {
    card(ui,|ui| {
        ui.label(RichText::new(name).color(SECONDARY).size(12.0));
        ui.add_space(3.0);
        ui.label(RichText::new(value).color(INK).size(26.0).strong());
        ui.label(RichText::new(detail).color(SECONDARY).small());
    });
}

struct LogLine { message: String, error: bool }
fn pump<R: Read + Send + 'static>(reader: R, tx: SyncSender<LogLine>, error: bool, log: Arc<Mutex<std::fs::File>>) {
    thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            match reader.read_until(b'\n', &mut bytes) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let message = String::from_utf8_lossy(&bytes).trim_end().to_string();
                    if !message.is_empty() {
                        // Debug output may be dropped if UI falls behind; never
                        // block the streaming worker on the GUI's log queue.
                        if let Ok(mut file) = log.lock() { let _ = writeln!(file,"{message}"); }
                        let _ = tx.try_send(LogLine { message, error });
                    }
                }
            }
        }
    });
}

struct Running {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<LogLine>,
    started: Instant,
    stopping: bool,
    connected: bool,
    log_path: std::path::PathBuf,
    plan: Plan,
}
impl Running {
    fn launch(plan: Plan) -> Result<Self,String> {
        let options=&plan.options;
        let args = options.arguments()?;
        let exe = std::env::current_exe()
            .map_err(|e| e.to_string())?.with_file_name(if options.udp_video {"network_udp.exe"} else {"network_managed.exe"});
        if !exe.is_file() {
            return Err(format!("Streaming engine missing: {}. Re-run the host UI build script.",exe.display()));
        }
        let log_dir = exe.parent().ok_or("Invalid engine path")?.join("stream-logs");
        std::fs::create_dir_all(&log_dir).map_err(|e| format!("Cannot create log folder: {e}"))?;
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default().as_millis();
        let log_path = log_dir.join(format!("stream-{}-{stamp}.txt", std::process::id()));
        let log = Arc::new(Mutex::new(std::fs::OpenOptions::new().create_new(true).write(true)
            .open(&log_path).map_err(|e| format!("Cannot create log: {e}"))?));
        if let Ok(mut file)=log.lock(){
            let _=writeln!(file,"SECURE: paired Tailscale peer {} via adapter {} ({})",plan.peer.name,plan.peer.binding.index,plan.peer.binding.local);
            let _=writeln!(file,"RSP3 PLAN {}x{} {} FPS {} Mbps {} | Display {} Hz | decoder capability {} | {}",plan.width,plan.height,options.fps,options.bitrate,if options.udp_video{"UDP"}else{"TCP"},plan.display_hz,plan.codec,plan.reason);
        }
        let mut command = Command::new(&exe);
        command.args(args)
            .env("RSP_MANAGED_STDIN","1")
            .env("RSP_TAILNET_SOURCE",plan.peer.binding.local.to_string())
            .env("RSP_TAILNET_IFINDEX",plan.peer.binding.index.to_string())
            .env("RSP_CAPTURE_MONITOR",options.monitor.to_string())
            .env("RSP_CAPTURE_CURSOR",if options.cursor {"1"} else {"0"})
            .env("RSP_ADAPTIVE",if options.adaptive {"1"} else {"0"})
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|e| format!("Could not start stream: {e}"))?;
        let stdin = child.stdin.take();
        let (tx,rx) = mpsc::sync_channel(512);
        if let Some(out) = child.stdout.take() { pump(out,tx.clone(),false,log.clone()); }
        if let Some(err) = child.stderr.take() { pump(err,tx,true,log); }
        Ok(Self { child,stdin,rx,started:Instant::now(),stopping:false,connected:false,log_path,plan })
    }
    fn request_stop(&mut self) -> io::Result<()> {
        self.stopping = true;
        // Either a line or closing the pipe asks the managed host to stop.
        if let Some(mut pipe) = self.stdin.take() {
            pipe.write_all(b"stop\n")?;
            pipe.flush()?;
        }
        Ok(())
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        // If the launcher closes unexpectedly, EOF still signals the engine.
        let _ = self.request_stop();
    }
}

struct HostApp {
    options: Options,
    running: Option<Running>,
    logs: VecDeque<LogLine>,
    error: Option<String>,
    last_exit: Option<String>,
    fps: String,
    mbps: String,
    exit_after_stop: bool,
    log_path: Option<std::path::PathBuf>,
    page: Page,
    profiles: Vec<Profile>,
    device_name: String,
    selected: Option<usize>,
    capture_fps: String,
    rtt: String,
    expired: String,
    notice: Option<String>,
    settings_page: SettingsPage,
    hosting_enabled: bool,
    host_name: String,
    display_list: Vec<String>,
    scan: Option<Receiver<Result<Vec<String>,String>>>,
    pending: Option<Receiver<Result<Plan,String>>>,
    active_plan: Option<Plan>,
    pairing_input: String,
}
impl Default for HostApp {
    fn default() -> Self {
        let profiles=load_profiles();
        let (options,device_name,selected)=profiles.first()
            .map(|p|(p.options.clone(),p.name.clone(),Some(0)))
            .unwrap_or_else(||(Options::default(),"Android phone".into(),None));
        Self { options, running:None, logs:VecDeque::new(),
            error:None,last_exit:None,fps:"—".into(),mbps:"—".into(),exit_after_stop:false,log_path:None,
            page:Page::Session,profiles,device_name,selected,
            capture_fps:"—".into(),rtt:"—".into(),expired:"—".into(),notice:None,
            settings_page:SettingsPage::Host, hosting_enabled:load_host_prefs().0,
            host_name:load_host_prefs().1,display_list:Vec::new(),scan:None,pending:None,active_plan:None,pairing_input:String::new() }
    }
}
impl HostApp {
    fn busy(&self)->bool {self.running.is_some() || self.pending.is_some()}
    fn schedule(&mut self,request:Options,retry:bool,failed_connected:bool,key:Option<PairKey>){
        let(tx,rx)=mpsc::sync_channel(1);
        self.pending=Some(rx);
        thread::spawn(move||{let _=tx.send(prepare_plan(request,retry,failed_connected,key));});
    }
    fn start(&mut self) {
        if !self.hosting_enabled || self.busy(){return;}
        self.error=None;self.last_exit=None;self.active_plan=None;
        self.fps="—".into();self.mbps="—".into();self.capture_fps="—".into();self.rtt="—".into();self.expired="—".into();
        self.logs.clear();
        self.notice=Some("Checking Windows display and Android decoder capabilities…".into());
        let key=if self.pairing_input.trim().is_empty(){None}else{
            match secure_pairing::parse_key(&self.pairing_input){Ok(k)=>Some(k),Err(e)=>{self.error=Some(e);return;}}
        };
        self.schedule(self.options.clone(),false,false,key);
    }
    fn stop(&mut self) {
        if self.pending.take().is_some(){self.notice=Some("Connection check cancelled.".into());}
        if let Some(running) = self.running.as_mut() {
            if let Err(e) = running.request_stop() {
                self.error = Some(format!("Stop pipe closed: {e}. Waiting for engine exit."));
            }
        }
    }
    fn push_log(&mut self, line: LogLine) {
        if line.message.starts_with("PERF ") {
            for part in line.message.split(" | ") {
                if let Some(v) = part.strip_prefix("sent ").and_then(|v|v.strip_suffix(" fps")) {
                    self.fps=v.to_owned();
                }
                if let Some(v)=part.strip_suffix(" encoded Mbps") { self.mbps=v.to_owned(); }
                if let Some(v)=part.strip_prefix("capture ").and_then(|v|v.strip_suffix(" fps")) { self.capture_fps=v.to_owned(); }
            }
        }
        if line.message.starts_with("ADAPT |") {
            for part in line.message.split(" | ") {
                if let Some(v)=part.strip_prefix("RTT ").and_then(|v|v.strip_suffix(" ms")) { self.rtt=v.to_owned(); }
                if let Some(v)=part.strip_prefix("lost ") { self.expired=v.to_owned(); }
            }
        }
        if self.logs.len() >= MAX_LOGS { self.logs.pop_front(); }
        self.logs.push_back(line);
    }
    fn poll(&mut self) {
        let pending=self.pending.as_ref().map(|rx|rx.try_recv());
        match pending {
            Some(Ok(result))=>{
                self.pending=None;
                match result {
                    Ok(plan)=>{
                        self.pairing_input.clear();
                        self.notice=Some(format!("{}: {}x{} @ {} FPS, {} Mbps, {}",plan.reason,plan.width,plan.height,plan.options.fps,plan.options.bitrate,plan.codec));
                        let record=plan.clone();
                        match Running::launch(plan) {
                            Ok(run)=>{self.log_path=Some(run.log_path.clone());self.running=Some(run);self.active_plan=Some(record);}
                            Err(e)=>self.error=Some(e)
                        }
                    }
                    Err(e)=>if let Some(message)=e.strip_prefix("NO_RETRY: "){self.notice=Some(message.to_owned());}else{self.error=Some(e)},
                }
            }
            Some(Err(mpsc::TryRecvError::Disconnected))=>{self.pending=None;self.error=Some("Capability check worker ended unexpectedly".into());}
            _=>{}
        }
        let mut collected = Vec::new();
        let mut ended = None;
        if let Some(running) = self.running.as_mut() {
            for line in running.rx.try_iter().take(512) {
                if line.message.starts_with("TCP connected") { running.connected=true; }
                collected.push(line);
            }
            match running.child.try_wait() {
                Ok(Some(status)) => {
                    ended=Some((status.success(),if status.success() {"Stream stopped.".into()}
                        else {format!("Engine exited: {status}. Check the log below.")}));
                }
                Ok(None) => {}
                Err(e) => self.error=Some(format!("Waiting for engine: {e}")),
            }
        }
        for line in collected { self.push_log(line); }
        if let Some(rx)=&self.scan {
            if let Ok(result)=rx.try_recv(){match result{Ok(list)=>self.display_list=list,Err(e)=>self.error=Some(e)};self.scan=None;}
        }
        if let Some((success,status))=ended {
            // Drain any final buffered lines that have already arrived.
            if let Some(running)=self.running.take() {
                for line in running.rx.try_iter() { self.push_log(line); }
                // The phone must request retry after a connected session.
                // Do not retry normal host stop, duration expiry, or an explicitly cancelled run.
                if !running.stopping && !running.plan.retry && !self.exit_after_stop
                    && (!success || running.connected) && !running.plan.options.lock_on_stop {
                    self.notice=Some("Checking whether Android requested recovery…".into());
                    // A normal disconnect closes its probe; do not launch anything.
                    self.schedule(running.plan.options.clone(),true,running.connected,None);
                } else if running.connected && running.plan.options.lock_on_stop { lock_local_desktop(); }
            }
            self.last_exit=Some(status);
        }
    }
    fn persist_profiles(&mut self) {
        match write_profiles(&self.profiles) {
            Ok(()) => self.notice=Some("Device profiles saved.".into()),
            Err(e) => self.error=Some(format!("Cannot save profiles: {e}"))
        }
    }
    fn choose_profile(&mut self,index:usize) {
        if self.busy(){return;}
        if let Some(p)=self.profiles.get(index).cloned() {
            self.device_name=p.name;
            self.options=p.options;
            self.pairing_input.clear();
            self.profiles.swap(0,index);
            self.selected=Some(0);
            self.persist_profiles();
        }
    }
    fn save_profile(&mut self) {
        self.error=None;
        let name=self.device_name.trim().to_owned();
        if name.is_empty() || name.chars().count()>64 || name.chars().any(char::is_control) {
            self.error=Some("Enter a device name (1–64 printable characters).".into());return;
        }
        if let Err(e)=self.options.arguments(){self.error=Some(e);return;}
        self.options.phone=self.options.phone.trim().to_owned();
        let index=self.selected.or_else(||self.profiles.iter().position(|p|p.name.eq_ignore_ascii_case(&name)));
        let profile=Profile{name:name.clone(),options:self.options.clone()};
        if let Some(index)=index { self.profiles.remove(index); }
        else if self.profiles.len()>=32{self.error=Some("Maximum of 32 saved devices.".into());return;}
        self.profiles.insert(0,profile);
        self.device_name=name;
        self.selected=Some(0);
        self.persist_profiles();
    }
    fn state(&self)->(&'static str,Color32) {
        if self.pending.is_some(){return ("Checking client",WARN)}
        match self.running.as_ref() {
            Some(r) if r.stopping=>("Stopping",WARN),
            Some(r) if r.connected=>("Connected",ACCENT),
            Some(_)=>("Connecting",WARN),
            None=>("Ready",SECONDARY),
        }
    }
    fn session(&mut self,ui:&mut egui::Ui) {
        let idle=!self.busy();
        card(ui,|ui| {
            let (state,color)=self.state();
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{} · Current session",self.host_name)).color(SECONDARY));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
                    ui.label(RichText::new(format!("● {state}")).strong().color(color));
                });
            });
            ui.add_space(10.0);
            ui.heading(RichText::new(&self.device_name).size(26.0).strong());
            ui.label(RichText::new(format!("{}  ·  {}",self.options.phone,if self.options.udp_video {"UDP + FEC"} else {"TCP"})).color(SECONDARY));
            ui.add_space(14.0);
            ui.horizontal_wrapped(|ui|{
                ui.label(format!("Requested: {} / {} FPS / {} Mbps",self.options.resolution.flag(),self.options.fps,self.options.bitrate));
                if let Some(plan)=self.active_plan.as_ref(){
                    ui.label(RichText::new(format!("Applied: {}x{} / {} FPS / {} Mbps / {} • display {} Hz",plan.width,plan.height,plan.options.fps,plan.options.bitrate,if plan.options.udp_video{"UDP"}else{"TCP"},plan.display_hz)).color(ACCENT));
                }
                if let Some(r)=&self.running{
                    let n=r.started.elapsed().as_secs();
                    ui.label(RichText::new(format!("{:02}:{:02}",n/60,n%60)).color(SECONDARY));
                }
            });
            if idle {
                ui.label(RichText::new("Security · Tailscale WireGuard + application pairing").color(ACCENT));
                ui.horizontal_wrapped(|ui|{
                    ui.add(egui::TextEdit::singleline(&mut self.pairing_input).password(true)
                        .hint_text("Pairing key (blank = saved key)").desired_width(260.0));
                    if ui.button("Forget pairing").clicked(){
                        self.pairing_input.clear();
                        match self.options.phone.trim().parse::<Ipv4Addr>().map_err(|_|"Invalid phone address".to_owned())
                            .and_then(secure_pairing::forget){
                            Ok(())=>self.notice=Some("Saved pairing removed. Enter a new Android key.".into()),
                            Err(e)=>self.error=Some(e)
                        }
                    }
                });
                ui.label(RichText::new("First connection: tap Pair with Windows on Android, then paste its key above. Keys are saved with Windows DPAPI after authentication.").small().color(SECONDARY));
            }
            if let Some(plan)=self.active_plan.as_ref(){
                ui.label(RichText::new(format!("{} peer: {} • Tailscale adapter {}",if self.running.is_some(){"Verified"}else{"Last verified"},plan.peer.name,plan.peer.binding.index)).color(ACCENT));
            }
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui|{
                let start=egui::Button::new(RichText::new("Start stream").strong().color(BG)).fill(ACCENT).min_size(egui::vec2(145.0,42.0));
                if ui.add_enabled(idle && self.hosting_enabled,start).clicked(){self.start();}
                let can_stop=self.pending.is_some() || self.running.as_ref().is_some_and(|r|!r.stopping);
                if ui.add_enabled(can_stop,egui::Button::new("Stop stream").min_size(egui::vec2(120.0,42.0))).clicked(){self.stop();}
                if ui.add_enabled(idle,egui::Button::new("Change device").min_size(egui::vec2(120.0,42.0))).clicked(){self.page=Page::Devices;}
            });
            if idle {ui.label(RichText::new("Open Velora on Android and tap Start receiving first.").small().color(SECONDARY));}
        });
        ui.add_space(15.0);
        ui.label(RichText::new("Live performance").size(17.0).strong());
        ui.columns(2,|columns|{
            metric(&mut columns[0],"Capture",&format!("{} FPS",self.capture_fps),"Windows capture");
            metric(&mut columns[1],"Sent",&format!("{} FPS",self.fps),"Encoded pictures transmitted");
        });
        ui.add_space(8.0);
        ui.columns(2,|columns|{
            metric(&mut columns[0],"Video bitrate",&format!("{} Mbps",self.mbps),"Encoded stream");
            metric(&mut columns[1],"Round-trip time",&format!("{} ms",self.rtt),"UDP feedback only");
        });
        if self.expired!="—" {ui.label(RichText::new(format!("Expired frames in last feedback report: {}",self.expired)).color(SECONDARY));}
        if idle && self.last_exit.is_some(){ui.label(RichText::new("Metrics above are from the last session.").small().color(SECONDARY));}
    }
    fn devices(&mut self,ui:&mut egui::Ui) {
        let idle=!self.busy();
        ui.add_enabled_ui(idle,|ui|{
            card(ui,|ui|{
                ui.horizontal(|ui|{
                    ui.label(RichText::new("Saved Android devices").size(18.0).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
                        if ui.button("+ Add device").clicked(){
                            self.selected=None;self.device_name="".into();
                            self.options=Options::default();self.options.phone.clear();
                        }
                    });
                });
                if self.profiles.is_empty(){ui.label(RichText::new("Save a device below to reuse its address and settings.").color(SECONDARY));}
                let mut chosen=None;
                for (index,p) in self.profiles.iter().enumerate(){
                    ui.add_space(5.0);
                    ui.horizontal(|ui|{
                        if ui.selectable_label(self.selected==Some(index),RichText::new(&p.name).strong()).clicked(){chosen=Some(index);}
                        ui.label(RichText::new(&p.options.phone).color(SECONDARY));
                    });
                }
                if let Some(index)=chosen{self.choose_profile(index);}
            });
            ui.add_space(12.0);
            card(ui,|ui|{
                ui.label(RichText::new("Device configuration").size(17.0).strong());
                ui.label("Device name");
                ui.add(egui::TextEdit::singleline(&mut self.device_name).desired_width(f32::INFINITY).char_limit(64).hint_text("e.g. Living room phone"));
                ui.label("Android IPv4 address");
                ui.add(egui::TextEdit::singleline(&mut self.options.phone).desired_width(f32::INFINITY).char_limit(45).hint_text("100.x.x.x (Tailscale)"));
                ui.label(RichText::new("Receiver port is configured in Network. Input and hybrid UDP require a trusted Tailscale device.").small().color(SECONDARY));
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui|{
                    if ui.button("Save profile").clicked(){self.save_profile();}
                    if ui.add_enabled(self.selected.is_some(),egui::Button::new("Remove saved device")).clicked(){
                        if let Some(index)=self.selected.take(){self.profiles.remove(index);self.persist_profiles();}
                    }
                    if ui.button("Go to stream settings").clicked(){self.page=Page::Quality;}
                });
            });
        });
        if !idle {ui.label(RichText::new("Stop the active stream before changing devices.").color(WARN));}
    }
    fn settings(&mut self,ui:&mut egui::Ui) {
        let idle=!self.busy();
        ui.horizontal_wrapped(|ui| {
            for (page,name) in [(SettingsPage::Host,"Host"),(SettingsPage::Video,"Video"),(SettingsPage::Network,"Network"),
                (SettingsPage::Audio,"Audio"),(SettingsPage::Input,"Input"),(SettingsPage::Hotkeys,"Hotkeys"),(SettingsPage::Advanced,"Advanced")] {
                ui.selectable_value(&mut self.settings_page,page,name);
            }
        });
        ui.add_space(12.0);
        ui.add_enabled_ui(idle,|ui|{
            card(ui,|ui|match self.settings_page {
                SettingsPage::Host=>{
                    ui.heading("Hosting");
                    let changed=ui.checkbox(&mut self.hosting_enabled,"Enable hosting from this launcher").changed();
                    ui.label("Computer name");
                    let name_changed=ui.add(egui::TextEdit::singleline(&mut self.host_name).char_limit(64).desired_width(f32::INFINITY)).changed();
                    if changed || name_changed {if let Err(e)=save_host_prefs(self.hosting_enabled,&self.host_name){self.error=Some(e.to_string());}}
                    ui.separator();
                    ui.label("Capture display");
                    egui::ComboBox::from_id_salt("monitor_choice").selected_text(if self.options.monitor==0 {"Primary display".into()} else {format!("Display {}",self.options.monitor)})
                        .show_ui(ui,|ui|{
                            ui.selectable_value(&mut self.options.monitor,0,"Primary display");
                            for line in &self.display_list {
                                if let Some(index)=line.split_whitespace().nth(1).and_then(|v|v.parse::<usize>().ok()){
                                    ui.selectable_value(&mut self.options.monitor,index,line);
                                }
                            }
                        });
                    if ui.add_enabled(self.scan.is_none(),egui::Button::new("Refresh display list")).clicked(){
                        let(tx,rx)=mpsc::sync_channel(1);self.scan=Some(rx);thread::spawn(move||{let _=tx.send(enumerate_displays());});
                    }
                    if self.options.monitor!=0 {ui.colored_label(WARN,"Alternate displays are view/controller only. Keyboard/mouse uses primary-display coordinates.");self.options.desktop=false;}
                    ui.checkbox(&mut self.options.cursor,"Show Windows cursor in stream");
                    ui.add(egui::Slider::new(&mut self.options.duration_minutes,0..=1440).text("Session time limit (minutes; 0 = unlimited)"));
                    ui.checkbox(&mut self.options.lock_on_stop,"Lock Windows when a connected stream ends");
                }
                SettingsPage::Video=>{
                    ui.heading("Video quality");
                    ui.horizontal_wrapped(|ui|{
                        for (name,res,fps,bps) in [("Data saver",Resolution::P720,30,2),("Gaming",Resolution::P720,60,4),("High quality",Resolution::P1080,60,8),("1440p",Resolution::P1440,60,15),("4K",Resolution::P2160,60,30)] {
                            if ui.selectable_label(self.options.resolution==res && self.options.fps==fps && self.options.bitrate==bps,name).clicked(){self.options.preset(res,fps,bps);}
                        }
                    });
                    ui.add_space(10.0);
                    egui::ComboBox::from_id_salt("resolution").selected_text(self.options.resolution.flag()).show_ui(ui,|ui|{
                        for (res,name) in [(Resolution::Native,"Native"),(Resolution::P720,"720p"),(Resolution::P1080,"1080p"),(Resolution::P1440,"1440p / 2K"),(Resolution::P2160,"2160p / 4K")] {ui.selectable_value(&mut self.options.resolution,res,name);}
                    });
                    ui.label(RichText::new("Maximum stream size. V3 checks the display and phone before launch; applied settings are shown in Session.").small().color(SECONDARY));
                    ui.horizontal_wrapped(|ui|{ui.label("FPS cap");for fps in [24,30,50,60,90,120]{ui.radio_value(&mut self.options.fps,fps,format!("{fps}"));}});
                    if self.options.fps>60 || matches!(self.options.resolution,Resolution::P1440|Resolution::P2160) {
                        ui.colored_label(WARN,"Experimental high-throughput mode. Requires sufficient display refresh, GPU encode and Android decode support.");
                    }
                    ui.add(egui::Slider::new(&mut self.options.bitrate,1..=50).text("Target bitrate").suffix(" Mbps"));
                    ui.checkbox(&mut self.options.fast_capture,"Request fast desktop capture");
                    ui.label("Encoder: hardware H.264 (Media Foundation).");
                }
                SettingsPage::Network=>{
                    ui.heading("Network");
                    ui.radio_value(&mut self.options.udp_video,true,"Hybrid UDP + FEC (Tailscale)");
                    ui.radio_value(&mut self.options.udp_video,false,"Reliable TCP video");
                    ui.add_enabled_ui(self.options.udp_video,|ui|{ui.checkbox(&mut self.options.adaptive,"Automatically reduce UDP bitrate when congested");});
                    ui.horizontal(|ui|{ui.label("Android video/control port");ui.add(egui::DragValue::new(&mut self.options.port).range(1025..=65533));});
                    ui.label(format!("Audio port: {}. Set matching video port on Android; capability port = video + 2.",u32::from(self.options.port)+1));
                    ui.label(RichText::new("Verified Tailscale only. Both transports use the pinned VPN adapter; no plaintext LAN fallback.").small().color(SECONDARY));
                }
                SettingsPage::Audio=>{
                    ui.heading("Audio");
                    ui.checkbox(&mut self.options.audio,"Forward Windows playback audio");
                    ui.add_enabled_ui(self.options.audio,|ui|{
                        ui.radio_value(&mut self.options.pcm,false,"Opus (compressed, recommended)");
                        ui.radio_value(&mut self.options.pcm,true,"PCM (uncompressed, ~1.54 Mbps)");
                    });
                    ui.label("Capture source: default Windows playback device. Switch the device in Windows sound settings before connecting.");
                }
                SettingsPage::Input=>{
                    ui.heading("Remote input permissions");
                    ui.checkbox(&mut self.options.gamepad,"Allow virtual Xbox 360 controller");
                    ui.add_enabled_ui(self.options.monitor==0,|ui|{ui.checkbox(&mut self.options.desktop,"Allow keyboard and mouse");});
                    ui.label(RichText::new("Permissions only apply to a trusted Tailscale IPv4 address. Controller mappings, touch mode and sensitivity are configured on Android.").color(SECONDARY));
                }
                SettingsPage::Hotkeys=>{
                    ui.heading("Host shortcuts");
                    ui.label("Ctrl+Shift+D — stop stream (while the host window is focused)");
                    ui.label("Android shortcuts and input detach are configured in the Android Hotkeys page.");
                }
                SettingsPage::Advanced=>{
                    ui.heading("Engine capabilities");
                    ui.label("Windows Graphics Capture • D3D11 NV12 conversion • H.264 • Opus / PCM • TCP / UDP+FEC");
                    ui.separator();
                    ui.label("Not available in this engine yet");
                    for line in ["HEVC / AV1, 10-bit and 4:4:4", "Virtual displays, physical-screen privacy and simultaneous monitors", "Approved-app-only streaming and multi-guest hosting", "Per-app echo cancellation, microphone passthrough and virtual USB", "Unattended access / cloud accounts"] {ui.label(RichText::new(line).color(SECONDARY));}
                }
            });
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui|{
                if ui.button("Save to device profile").clicked(){self.save_profile();}
                if ui.button("Reset device settings").clicked(){let phone=self.options.phone.clone();self.options=Options::default();self.options.phone=phone;}
                if ui.button("Back to session").clicked(){self.page=Page::Session;}
            });
        });
        if !idle{ui.label(RichText::new("Changes apply to the next session; stop streaming first.").color(WARN));}
    }
    fn diagnostics(&mut self,ui:&mut egui::Ui) {
        card(ui,|ui|{
            ui.horizontal_wrapped(|ui|{
                if ui.button("Clear display").clicked(){self.logs.clear();}
                if ui.add_enabled(self.log_path.is_some(),egui::Button::new("Copy full log")).clicked(){
                    if let Some(path)=&self.log_path{
                        match std::fs::read_to_string(path){
                            Ok(data)=>{ui.ctx().copy_text(data);self.notice=Some("Full log copied.".into());},
                            Err(e)=>self.error=Some(format!("Cannot read log: {e}")),
                        }
                    }
                }
                if ui.add_enabled(self.log_path.is_some(),egui::Button::new("Copy log path")).clicked(){
                    if let Some(path)=&self.log_path{ui.ctx().copy_text(path.display().to_string());}
                }
                if ui.add_enabled(self.log_path.is_some(),egui::Button::new("Open log folder")).clicked(){
                    if let Some(dir)=self.log_path.as_ref().and_then(|p|p.parent()){
                        #[cfg(windows)]
                        if let Err(e)=Command::new("explorer.exe").arg(dir).spawn(){self.error=Some(e.to_string());}
                        #[cfg(not(windows))]
                        let _=dir;
                    }
                }
            });
            if let Some(path)=&self.log_path {ui.label(RichText::new(path.display().to_string()).small().color(SECONDARY));}
            ui.separator();
            egui::ScrollArea::vertical().stick_to_bottom(true).max_height(450.0).show(ui,|ui|{
                if self.logs.is_empty(){ui.label(RichText::new("Session logs will appear here.").color(SECONDARY));}
                for line in &self.logs{ui.label(RichText::new(&line.message).monospace().small().color(if line.error{WARN}else{INK}));}
            });
        });
    }
}

impl eframe::App for HostApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll();
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL.plus(egui::Modifiers::SHIFT),egui::Key::D)){self.stop();}
        // Keep the window alive until the managed worker has shut down.
        if ctx.input(|i|i.viewport().close_requested()) && self.busy() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.exit_after_stop = true;
            self.stop();
        }
        if self.exit_after_stop && !self.busy() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        egui::SidePanel::left("navigation").exact_width(190.0).resizable(false)
            .frame(egui::Frame::new().fill(PANEL).inner_margin(14)).show(ctx,|ui|{
                ui.add_space(9.0);
                ui.label(RichText::new("Velora").size(23.0).strong().color(ACCENT));
                ui.label(RichText::new("Windows host").small().color(SECONDARY));
                ui.add_space(24.0);
                for page in [Page::Session,Page::Devices,Page::Quality,Page::Activity] {
                    let selected=self.page==page;
                    let button=egui::Button::new(RichText::new(page.label()).color(if selected{ACCENT}else{INK}).size(15.0))
                        .fill(if selected{Color32::from_rgb(28,59,64)}else{PANEL})
                        .min_size(egui::vec2(ui.available_width(),44.0));
                    if ui.add(button).clicked(){self.page=page;}
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min),|ui|{
                    ui.label(RichText::new("Secure Tailscale").small().color(SECONDARY));
                    let (state,color)=self.state();
                    ui.label(RichText::new(format!("● {state}")).color(color).strong());
                });
            });
        egui::CentralPanel::default().frame(egui::Frame::new().fill(BG).inner_margin(24)).show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false,false]).show(ui,|ui|{
                ui.heading(RichText::new(self.page.label()).size(28.0).strong());
                ui.add_space(15.0);
                if let Some(error)=&self.error {ui.colored_label(WARN,error);ui.add_space(8.0);}
                if let Some(notice)=&self.notice {ui.colored_label(ACCENT,notice);}
                if let Some(exit)=&self.last_exit {if self.running.is_none(){ui.label(RichText::new(exit).color(SECONDARY));}}
                match self.page{
                    Page::Session=>self.session(ui),
                    Page::Devices=>self.devices(ui),
                    Page::Quality=>self.settings(ui),
                    Page::Activity=>self.diagnostics(ui),
                }
            });
        });
        if self.busy() || self.scan.is_some() { ctx.request_repaint_after(Duration::from_millis(150)); }
    }
}

fn main() -> eframe::Result {
    let viewport=egui::ViewportBuilder::default()
        .with_inner_size([1060.0,740.0]).with_min_inner_size([840.0,610.0]);
    let native=eframe::NativeOptions { viewport,..Default::default() };
    eframe::run_native("Velora Host",native,Box::new(|cc| {
        let mut visuals=egui::Visuals::dark();
        visuals.panel_fill=BG;visuals.window_fill=PANEL;
        visuals.override_text_color=Some(INK);
        visuals.widgets.inactive.bg_fill=Color32::from_rgb(33,45,58);
        visuals.widgets.hovered.bg_fill=Color32::from_rgb(43,60,73);
        visuals.selection.bg_fill=Color32::from_rgb(38,78,82);
        cc.egui_ctx.set_visuals(visuals);
        cc.egui_ctx.style_mut(|style|{
            style.spacing.item_spacing=egui::vec2(9.0,9.0);
            style.spacing.button_padding=egui::vec2(13.0,8.0);
            style.spacing.interact_size.y=31.0;
        });
        Ok(Box::new(HostApp::default()))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn includes_selected_quality_and_opt_in() {
        let mut opts=Options::default();
        opts.phone = Ipv4Addr::new(100, 64, 0, 1).to_string(); // Synthetic peer for argument validation only
        assert!(!opts.arguments().unwrap().iter().any(|a| a == "--input"));
        opts.desktop=true;
        let args=opts.arguments().unwrap();
        assert!(args.contains(&"--input".to_owned()));
        assert!(args.windows(2).any(|w| w[0]=="--resolution" && w[1]=="720p"));
        assert!(args.windows(2).any(|w| w[0]=="--fps" && w[1]=="60"));
    }
    #[test]
    fn profile_roundtrip_preserves_options() {
        let mut o=Options::default();
        o.phone = Ipv4Addr::new(100, 64, 0, 1).to_string(); // Synthetic peer for argument validation only
        o.udp_video=true;o.desktop=true;o.fast_capture=false;o.preset(Resolution::P2160,90,30);o.port=48000;o.pcm=true;o.duration_minutes=5;o.adaptive=false;o.cursor=false;
        let p=Profile{name:"My Android".into(),options:o};
        assert_eq!(decode_profile(&encode_profile(&p)),Some(p.clone()));
        assert!(decode_profile("broken").is_none());
        let legacy=encode_profile(&p).split('\t').take(10).collect::<Vec<_>>().join("\t");
        let migrated=decode_profile(&legacy).unwrap();
        assert_eq!(migrated.options.port,47990);
        let mut alternate=p.options.clone();alternate.monitor=1;
        assert!(alternate.arguments().is_err());
        alternate.desktop=false;
        assert!(alternate.arguments().is_ok());
    }
    #[test]
    fn negotiates_refresh_and_no_upscale() {
        let mut o=Options::default();o.preset(Resolution::P2160,120,50);
        let c=quality_candidates(&o,1920,1080,60);
        assert_eq!(c[0].0.fps,60);assert_eq!((c[0].1,c[0].2),(1920,1080));
        assert!(c.iter().all(|v|v.0.fps<=60));
        o.preset(Resolution::P2160,120,50);
        let c=quality_candidates(&o,3840,2160,120);
        assert_eq!((c[0].1,c[0].2),(3840,2160));
        assert_eq!(c[0].0.fps,120);
        assert!(c.iter().any(|v|(v.1,v.2)==(1280,720)));
    }
    #[test]
    fn enforces_video_port_boundaries() {
        let mut opts=Options::default();
        opts.phone = Ipv4Addr::new(100, 64, 0, 1).to_string(); // Synthetic peer for argument validation only
        // The video port is the base of a three-port block: audio uses port + 1
        // and the capability probe uses port + 2, so the highest base is 65535 - 2.
        for (port,accepted) in [(1024,false),(1025,true),(65533,true),(65534,false)] {
            opts.port=port;
            assert_eq!(opts.arguments().is_ok(),accepted,"video port {port}");
        }
    }
    #[test]
    fn rejects_missing_public_and_lan_addresses() {
        let mut opts=Options::default();
        assert!(opts.phone.is_empty());
        assert!(opts.arguments().is_err());
        opts.phone="8.8.8.8".into();
        assert!(opts.arguments().is_err());
        opts.phone="192.168.1.10".into();
        assert!(opts.arguments().is_err());
        opts.gamepad=false;
        assert!(opts.arguments().is_err());
        opts.desktop=true;
        assert!(opts.arguments().is_err());
    }
}
