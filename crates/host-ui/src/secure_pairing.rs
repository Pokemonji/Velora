// Authentication is separate from encryption: WireGuard (Tailscale) encrypts
// the entire session. Fresh, role-separated HMAC challenges require an app key.
use crate::tailnet_socket::{Binding,tailnet};
use ring::{hmac,rand::{SecureRandom,SystemRandom}};
use std::{io::{self,Read,Write},net::{Ipv4Addr,TcpStream},path::PathBuf,process::Command};
const MAGIC:&[u8;4]=b"RSP5";
const PHONE:&[u8]=b"Velora-v5/phone";
const HOST:&[u8]=b"Velora-v5/host";
pub type PairKey=[u8;16];
pub fn parse_key(s:&str)->Result<PairKey,String>{
    let clean:String=s.chars().filter(|c|!c.is_ascii_whitespace()&&*c!='-').collect();
    if clean.len()!=32 || !clean.bytes().all(|b|b.is_ascii_hexdigit()){return Err("Pairing key must contain 32 hexadecimal characters.".into())}
    let mut k=[0;16];for (i,v) in k.iter_mut().enumerate(){*v=u8::from_str_radix(&clean[i*2..i*2+2],16).map_err(|_|"Invalid pairing key")?;}
    Ok(k)
}
pub fn hex(k:&PairKey)->String{k.iter().map(|b|format!("{b:02x}")).collect()}
fn transcript(role:&[u8],a:&[u8;32],b:&[u8;32])->Vec<u8>{
    [role,MAGIC,a,b].concat()
}
fn auth_error()->io::Error{io::Error::new(io::ErrorKind::PermissionDenied,"Pairing authentication failed; check the pairing key on both devices.")}
pub fn authenticate_client(stream:&mut TcpStream,key:&PairKey)->io::Result<()> {
    let mut a=[0;32];SystemRandom::new().fill(&mut a).map_err(|_|auth_error())?;
    let mut hello=[0;36];hello[..4].copy_from_slice(MAGIC);hello[4..].copy_from_slice(&a);
    stream.write_all(&hello)?;
    let mut response=[0;64];stream.read_exact(&mut response)?;
    let b:[u8;32]=response[..32].try_into().unwrap();
    let k=hmac::Key::new(hmac::HMAC_SHA256,key);
    hmac::verify(&k,&transcript(PHONE,&a,&b),&response[32..]).map_err(|_|auth_error())?;
    let tag=hmac::sign(&k,&transcript(HOST,&a,&b));
    stream.write_all(tag.as_ref())?;
    let mut accepted=[0;1];stream.read_exact(&mut accepted)?;
    if accepted!=[1]{return Err(auth_error())}
    Ok(())
}
#[derive(Clone,Debug)]
pub struct VerifiedPeer{pub binding:Binding,pub id:String,pub name:String}
fn parse_status(data:&[u8],peer:Ipv4Addr)->Result<(Vec<Ipv4Addr>,String,String),String>{
    if !tailnet(peer){return Err("Secure mode requires the Android Tailscale IPv4 address (100.64/10).".into())}
    let v:serde_json::Value=serde_json::from_slice(data).map_err(|_|"Cannot parse Tailscale status")?;
    if v["BackendState"].as_str()!=Some("Running"){return Err("Tailscale is not running; connect it first.".into())}
    let own=v["Self"]["TailscaleIPs"].as_array().ok_or("Tailscale has no local IP")?.iter()
        .filter_map(|v|v.as_str()?.parse::<Ipv4Addr>().ok()).filter(|v|tailnet(*v)).collect::<Vec<_>>();
    let peers=v["Peer"].as_object().ok_or("No Tailscale peers are available")?;
    let text=peer.to_string();
    let matches:Vec<_>=peers.values().filter(|v|v["TailscaleIPs"].as_array().is_some_and(|ips|
        ips.iter().any(|ip|ip.as_str()==Some(text.as_str())))).collect();
    if matches.len()!=1||own.contains(&peer)||own.is_empty(){return Err("Address is not a distinct verified Tailscale peer.".into())}
    let found=matches[0];
    let id=found["ID"].as_str().filter(|s|!s.is_empty()&&s.len()<=128&&!s.chars().any(char::is_control)).ok_or("Peer has no stable Tailscale ID")?.to_owned();
    let name=found["DNSName"].as_str().or_else(||found["HostName"].as_str()).unwrap_or("Tailscale peer")
        .chars().filter(|c|!c.is_control()).take(100).collect();
    Ok((own,id,name))
}
fn quiet(c:&mut Command)->&mut Command{
    #[cfg(windows)] {use std::os::windows::process::CommandExt;c.creation_flags(0x0800_0000);}
    c
}
pub fn verify_peer(peer:Ipv4Addr)->Result<VerifiedPeer,String>{
    let installed=std::env::var_os("ProgramFiles").map(PathBuf::from).map(|p|p.join("Tailscale").join("tailscale.exe"));
    let exe=installed.filter(|p|p.is_file()).unwrap_or_else(||PathBuf::from("tailscale.exe"));
    let output=quiet(Command::new(exe).args(["status","--json"])).output().map_err(|_|"Cannot run Tailscale. Install it and connect both devices.")?;
    if !output.status.success(){return Err("Tailscale status failed; reconnect Tailscale.".into())}
    let (ips,id,name)=parse_status(&output.stdout,peer)?;
    // Find-NetRoute yields a NetIPAddress and NetRoute. Match the chosen
    // source to the authenticated local node address and pin its adapter.
    let ps=std::env::var_os("SystemRoot").map(PathBuf::from).ok_or("SystemRoot missing")?
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let output=quiet(Command::new(ps).args(["-NoProfile","-NonInteractive","-Command",
        "$ErrorActionPreference='Stop'; $r=@(Find-NetRoute -RemoteIPAddress $env:RSP_ROUTE_PEER); $a=@($r|Where-Object {$_.PSObject.Properties['IPAddress'] -and $_.IPAddress}); if($a.Count -ne 1){throw 'No unique IPv4 source'}; [Console]::WriteLine(('{0}|{1}|{2}' -f $a[0].IPAddress,$a[0].InterfaceIndex,$a[0].InterfaceAlias))"])
        .env("RSP_ROUTE_PEER",peer.to_string())).output().map_err(|_|"Unable to verify Windows route")?;
    if !output.status.success(){return Err("Windows could not resolve a secure route to the phone.".into())}
    let src=String::from_utf8_lossy(&output.stdout);
    let p:Vec<_>=src.trim().split('|').collect();
    if p.len()!=3{return Err("Invalid Windows route response".into())}
    let local:Ipv4Addr=p[0].parse().map_err(|_|"Invalid route source")?;
    let index:u32=p[1].parse().map_err(|_|"Invalid adapter index")?;
    if !ips.contains(&local)||!p[2].to_ascii_lowercase().starts_with("tailscale")||index==0{
        return Err("Route does not use the local Tailscale adapter. Plain LAN fallback is blocked.".into())
    }
    Ok(VerifiedPeer{binding:Binding{local,index},id,name})
}
fn path(ip:Ipv4Addr)->Result<PathBuf,String>{
    if !tailnet(ip){return Err("Use a Tailscale IPv4".into())}
    let local=std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA not available")?;
    Ok(PathBuf::from(local).join("Velora").join("paired-v5").join(format!("{ip}.dpapi")))
}
#[cfg(windows)]
fn dpapi(bytes:&[u8],protect:bool)->io::Result<Vec<u8>>{
    #[repr(C)] struct Blob{len:u32,data:*mut u8}
    #[link(name="Crypt32")] unsafe extern "system" {
        fn CryptProtectData(input:*const Blob,description:*const u16,entropy:*const Blob,reserved:*const std::ffi::c_void,prompt:*const std::ffi::c_void,flags:u32,out:*mut Blob)->i32;
        fn CryptUnprotectData(input:*const Blob,description:*mut *mut u16,entropy:*const Blob,reserved:*const std::ffi::c_void,prompt:*const std::ffi::c_void,flags:u32,out:*mut Blob)->i32;
    }
    #[link(name="Kernel32")] unsafe extern "system" {fn LocalFree(h:*mut std::ffi::c_void)->*mut std::ffi::c_void;}
    let input=Blob{len:bytes.len().try_into().map_err(|_|io::Error::other("Pairing data too large"))?,data:bytes.as_ptr() as *mut u8};
    let mut out=Blob{len:0,data:std::ptr::null_mut()};
    let ok=unsafe{if protect{CryptProtectData(&input,std::ptr::null(),std::ptr::null(),std::ptr::null(),std::ptr::null(),1,&mut out)}
        else{CryptUnprotectData(&input,std::ptr::null_mut(),std::ptr::null(),std::ptr::null(),std::ptr::null(),1,&mut out)}};
    if ok==0{return Err(io::Error::last_os_error())}
    if out.data.is_null()||out.len>4096{if !out.data.is_null(){unsafe{LocalFree(out.data.cast())};}return Err(io::Error::other("Invalid DPAPI output"))}
    let result=unsafe{std::slice::from_raw_parts(out.data,out.len as usize)}.to_vec();
    unsafe{std::ptr::write_bytes(out.data,0,out.len as usize);LocalFree(out.data.cast());}
    Ok(result)
}
#[cfg(not(windows))]
fn dpapi(_: &[u8],_:bool)->io::Result<Vec<u8>>{Err(io::Error::other("Windows DPAPI required"))}
pub fn load(ip:Ipv4Addr,id:&str)->Result<PairKey,String>{
    let data=std::fs::read(path(ip)?).map_err(|_|"No saved pairing. Open Android → Pair with Windows and paste the displayed key.")?;
    if data.len()>4096{return Err("Invalid pairing file".into())}
    let plain=dpapi(&data,false).map_err(|_|"Cannot unlock pairing key; pair again")?;
    let text=std::str::from_utf8(&plain).map_err(|_|"Invalid pairing data")?;
    let (saved,code)=text.split_once('\n').ok_or("Invalid pairing data")?;
    if saved!=id{return Err("Phone identity changed. Verify it and enter a new pairing key.".into())}
    parse_key(code)
}
pub fn save(ip:Ipv4Addr,id:&str,key:&PairKey)->Result<(),String>{
    let path=path(ip)?;
    let data=dpapi(format!("{id}\n{}",hex(key)).as_bytes(),true).map_err(|e|format!("Cannot protect pairing key: {e}"))?;
    std::fs::create_dir_all(path.parent().ok_or("Missing pairing directory")?).map_err(|e|e.to_string())?;
    std::fs::write(path,data).map_err(|e|format!("Cannot save protected pairing: {e}"))
}
pub fn forget(ip:Ipv4Addr)->Result<(),String>{
    match std::fs::remove_file(path(ip)?){Ok(())=>Ok(()),Err(e) if e.kind()==io::ErrorKind::NotFound=>Ok(()),Err(e)=>Err(e.to_string())}
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]fn pair_key_roundtrip(){let k=[3;16];assert_eq!(parse_key(&hex(&k)).unwrap(),k);assert!(parse_key("1234").is_err());}
    #[test]fn roles_and_challenges_differ(){let k=hmac::Key::new(hmac::HMAC_SHA256,&[1;16]);let a=[2;32];let b=[3;32];let tag=hmac::sign(&k,&transcript(PHONE,&a,&b));assert!(hmac::verify(&k,&transcript(HOST,&a,&b),tag.as_ref()).is_err());assert!(hmac::verify(&k,&transcript(PHONE,&a,&[4;32]),tag.as_ref()).is_err());}
    #[test]fn peer_validation(){let json=br#"{"BackendState":"Running","Self":{"TailscaleIPs":["100.100.1.2"]},"Peer":{"pub":{"ID":"node1","DNSName":"phone","TailscaleIPs":["100.100.1.3"]}}}"#;
        let (ips,id,_)=parse_status(json,"100.100.1.3".parse().unwrap()).unwrap();assert_eq!(ips,vec!["100.100.1.2".parse::<Ipv4Addr>().unwrap()]);assert_eq!(id,"node1");assert!(parse_status(json,"100.100.1.4".parse().unwrap()).is_err());assert!(parse_status(json,"192.168.0.2".parse().unwrap()).is_err());}
}
