// Fixed-size RKI1 control records. Enabled only for explicitly authorized
// TCP sessions over a private Tailscale IPv4 address.
use std::{collections::BTreeSet, io, mem::size_of};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

const SIZE: usize = 24;

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Key(u16, bool), Relative(i32, i32), Absolute(i32, i32),
    Button(u8, bool), Wheel(i32), Release, Text(u16),
}
fn allowed_vk(v: u16) -> bool {
    matches!(v, 0x08 | 0x09 | 0x0D | 0x13 | 0x14 | 0x1B | 0x20..=0x28 |
        0x2D | 0x2E | 0x30..=0x39 | 0x41..=0x5A | 0x5B..=0x5D |
        0x60..=0x6F | 0x70..=0x7B | 0x90 | 0x91 | 0xA0..=0xA5 |
        0xBA..=0xC0 | 0xDB..=0xDE | 0xE2)
}
fn parse(p: &[u8; SIZE]) -> Option<Command> {
    if &p[..4] != b"RKI1" || p[20..24] != [0,0,0,0] { return None; }
    let word = |offset: usize| i32::from_be_bytes(p[offset..offset+4].try_into().unwrap());
    let (kind, a, b, c) = (word(4), word(8), word(12), word(16));
    if c != 0 { return None; }
    match kind {
        1 if (0..=255).contains(&a) && allowed_vk(a as u16) && (0..=1).contains(&b) => Some(Command::Key(a as u16, b == 1)),
        2 if (-4096..=4096).contains(&a) && (-4096..=4096).contains(&b) => Some(Command::Relative(a,b)),
        3 if (0..=65535).contains(&a) && (0..=65535).contains(&b) => Some(Command::Absolute(a,b)),
        4 if matches!(a,1|2|4) && (0..=1).contains(&b) => Some(Command::Button(a as u8,b==1)),
        5 if (-1200..=1200).contains(&a) && b==0 => Some(Command::Wheel(a)),
        6 if a==0 && b==0 => Some(Command::Release),
        7 if (0x20..=0xffff).contains(&a) && b==0 => Some(Command::Text(a as u16)),
        _ => None,
    }
}
fn inject(inputs: &[INPUT]) -> io::Result<()> {
    let count = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if count == inputs.len() as u32 { Ok(()) }
    else { Err(io::Error::other("Windows rejected SendInput (possibly elevated/secure desktop)")) }
}
fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT {
        wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0,
    } } }
}
fn mouse(x: i32, y: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT {
        dx: x, dy: y, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0,
    } } }
}
fn key_event(vk: u16, down: bool) -> INPUT {
    let mut flags = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
    if matches!(vk,0x21..=0x28 | 0x2D | 0x2E | 0x5B..=0x5D | 0x6F | 0xA3 | 0xA5) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    keyboard(vk, 0, flags)
}
fn button_event(button: u8, down: bool) -> INPUT {
    let flag = match (button,down) {
        (1,true) => MOUSEEVENTF_LEFTDOWN, (1,false) => MOUSEEVENTF_LEFTUP,
        (2,true) => MOUSEEVENTF_RIGHTDOWN, (2,false) => MOUSEEVENTF_RIGHTUP,
        (4,true) => MOUSEEVENTF_MIDDLEDOWN, _ => MOUSEEVENTF_MIDDLEUP,
    };
    mouse(0,0,0,flag)
}
#[derive(Default)]
pub struct DesktopInput {
    keys: BTreeSet<u16>,
    buttons: u8,
}
impl DesktopInput {
    pub fn apply(&mut self, packet: &[u8; SIZE]) -> io::Result<()> {
        let command = parse(packet).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid RKI1 input"))?;
        match command {
            Command::Key(vk, down) => {
                if !down && !self.keys.contains(&vk) { return Ok(()); }
                inject(&[key_event(vk,down)])?;
                if down { self.keys.insert(vk); } else { self.keys.remove(&vk); }
            }
            Command::Relative(dx,dy) => inject(&[mouse(dx,dy,0,MOUSEEVENTF_MOVE)])?,
            Command::Absolute(x,y) => inject(&[mouse(x,y,0,MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE)])?,
            Command::Button(button,down) => {
                if (self.buttons & button != 0) == down { return Ok(()); }
                inject(&[button_event(button,down)])?;
                if down { self.buttons |= button; } else { self.buttons &= !button; }
            }
            Command::Wheel(delta) => inject(&[mouse(0,0,delta as u32,MOUSEEVENTF_WHEEL)])?,
            Command::Release => self.release_all(),
            Command::Text(ch) => {
                let pair = [keyboard(0,ch,KEYEVENTF_UNICODE),keyboard(0,ch,KEYEVENTF_UNICODE | KEYEVENTF_KEYUP)];
                if let Err(error) = inject(&pair) {
                    let _ = inject(&[pair[1]]);
                    return Err(error);
                }
            }
        }
        Ok(())
    }
    pub fn release_all(&mut self) {
        self.keys.retain(|vk| inject(&[key_event(*vk,false)]).is_err());
        for button in [1,2,4] {
            if self.buttons & button != 0 && inject(&[button_event(button,false)]).is_ok() {
                self.buttons &= !button;
            }
        }
    }
}
impl Drop for DesktopInput {
    fn drop(&mut self) { self.release_all(); }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn pkt(kind:i32,a:i32,b:i32) -> [u8;SIZE] {
        let mut p=[0;SIZE];p[..4].copy_from_slice(b"RKI1");
        p[4..8].copy_from_slice(&kind.to_be_bytes());
        p[8..12].copy_from_slice(&a.to_be_bytes());
        p[12..16].copy_from_slice(&b.to_be_bytes());p
    }
    #[test]
    fn accepts_bounded_records() {
        assert_eq!(parse(&pkt(1,0x41,1)),Some(Command::Key(0x41,true)));
        assert_eq!(parse(&pkt(2,-40,50)),Some(Command::Relative(-40,50)));
        assert_eq!(parse(&pkt(3,65535,0)),Some(Command::Absolute(65535,0)));
        assert_eq!(parse(&pkt(6,0,0)),Some(Command::Release));
        assert_eq!(parse(&pkt(1,0xff,1)),None);
        assert_eq!(parse(&pkt(2,5000,0)),None);
        assert_eq!(parse(&pkt(4,8,1)),None);
        assert_eq!(parse(&pkt(3,-1,0)),None);
    }
}
