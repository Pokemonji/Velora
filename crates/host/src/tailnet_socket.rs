// Velora: pin managed sockets to the verified WireGuard/Tailscale interface.
// No packet or codec changes. Standalone legacy diagnostics keep their old behavior.
use socket2::{Domain, Protocol, Socket, Type};
use std::{io, net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket}, time::Duration};
#[derive(Clone, Copy, Debug)]
pub struct Binding { pub local: Ipv4Addr, pub index: u32 }
pub fn tailnet(ip: Ipv4Addr) -> bool {
    let o=ip.octets(); o[0]==100 && (64..128).contains(&o[1])
}
fn invalid() -> io::Error { io::Error::new(io::ErrorKind::PermissionDenied,"Invalid verified Tailscale binding") }
impl Binding {
    pub fn validate(self) -> io::Result<Self> {
        if !tailnet(self.local) || self.index==0 {Err(invalid())} else {Ok(self)}
    }
    fn socket(self,ty:Type,proto:Protocol)->io::Result<Socket> {
        self.validate()?;
        let s=Socket::new(Domain::IPV4,ty,Some(proto))?;
        pin_interface(&s,self.index)?;
        s.bind(&SocketAddr::from((self.local,0)).into())?;
        Ok(s)
    }
    pub fn connect(self,target:&SocketAddr,timeout:Duration)->io::Result<TcpStream> {
        if !matches!(target.ip(),std::net::IpAddr::V4(v) if tailnet(v)) {return Err(invalid())}
        let s=self.socket(Type::STREAM,Protocol::TCP)?;
        s.connect_timeout(&(*target).into(),timeout)?;
        let stream:TcpStream=s.into();
        if stream.local_addr()?.ip()!=std::net::IpAddr::V4(self.local) {return Err(invalid())}
        Ok(stream)
    }
    pub fn udp(self)->io::Result<UdpSocket> {Ok(self.socket(Type::DGRAM,Protocol::UDP)?.into())}
}
#[cfg(windows)]
fn pin_interface(s:&Socket,index:u32)->io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    #[link(name="Ws2_32")]
    unsafe extern "system" {
        fn setsockopt(s:usize,level:i32,optname:i32,optval:*const u8,optlen:i32)->i32;
        fn WSAGetLastError()->i32;
    }
    const IPPROTO_IP:i32=0;
    const IP_UNICAST_IF:i32=31;
    let value=index.to_be_bytes();
    // Winsock copies exactly four bytes containing the interface index in network order.
    if unsafe{setsockopt(s.as_raw_socket() as usize,IPPROTO_IP,IP_UNICAST_IF,value.as_ptr(),4)}!=0 {
        Err(io::Error::from_raw_os_error(unsafe{WSAGetLastError()}))
    } else {Ok(())}
}
#[cfg(not(windows))]
fn pin_interface(_: &Socket,_:u32)->io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported,"Windows Tailscale adapter binding required"))
}
pub fn from_env()->io::Result<Option<Binding>> {
    match (std::env::var("RSP_TAILNET_SOURCE"),std::env::var("RSP_TAILNET_IFINDEX")) {
        (Ok(local),Ok(index))=>Ok(Some(Binding{local:local.parse().map_err(|_|invalid())?,
            index:index.parse().map_err(|_|invalid())?}.validate()?)),
        (Err(std::env::VarError::NotPresent),Err(std::env::VarError::NotPresent))=>{
            if std::env::var_os("RSP_MANAGED_STDIN").is_some(){Err(invalid())}else{Ok(None)}
        },
        _=>Err(invalid())
    }
}
pub fn tcp_connect(target:&SocketAddr,timeout:Duration)->io::Result<TcpStream> {
    if let Some(b)=from_env()? {b.connect(target,timeout)} else {TcpStream::connect_timeout(target,timeout)}
}
pub fn udp_bind()->io::Result<UdpSocket> {
    if let Some(b)=from_env()? {b.udp()} else {UdpSocket::bind("0.0.0.0:0")}
}
