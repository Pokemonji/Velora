use std::io;
use std::net::{SocketAddr, UdpSocket};

pub const VIDEO_PORT: u16 = 47990;
pub const AUDIO_PORT: u16 = 47991;
pub const INPUT_PORT: u16 = 47992;
pub const CONTROL_PORT: u16 = 47993;

pub const MAX_PACKET_SIZE: usize = 1200;

pub struct VideoTransport {
    socket: UdpSocket,
    destination: SocketAddr,
}

impl VideoTransport {
    pub fn new(destination: SocketAddr) -> io::Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;

        Ok(Self {
            socket,
            destination,
        })
    }

    pub fn send_packet(&self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_PACKET_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Packet exceeds maximum size",
            ));
        }

        self.socket.send_to(data, self.destination)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_loopback() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();

        receiver.set_read_timeout(Some(
            std::time::Duration::from_secs(2)
        )).unwrap();

        let sender = VideoTransport::new(
            receiver.local_addr().unwrap()
        ).unwrap();

        sender.send_packet(b"Velora").unwrap();

        let mut buffer = [0u8; MAX_PACKET_SIZE];
        let (size, _) = receiver.recv_from(&mut buffer).unwrap();

        assert_eq!(&buffer[..size], b"Velora");
    }
}
