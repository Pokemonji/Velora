// RSP_ASYNC_VIDEO_V1: bounded, ordered video output away from capture/MFT.
use crate::video_wire::VideoSender;
use std::{
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicUsize, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

// Includes the currently-writing frame and, at admission, encoder inputs
// that have not yet produced an output. The channel itself has extra room
// for exceptional codec configuration outputs.
const MAX_OUTSTANDING: usize = 4;
const CHANNEL_CAPACITY: usize = 8;

struct Picture {
    data: Vec<u8>,
    pts_us: u64,
    queued_at: Instant,
}

#[derive(Default)]
struct Window {
    writes: u64,
    total_us: u64,
    max_us: u64,
    max_wait_us: u64,
}
#[derive(Default)]
struct Shared {
    pending: AtomicUsize,
    pictures_sent: AtomicU32,
    window: Mutex<Window>,
    error: Mutex<Option<String>>,
}

pub struct AsyncVideoSender {
    tx: Option<SyncSender<Picture>>,
    worker: Option<JoinHandle<io::Result<()>>>,
    shared: Arc<Shared>,
}

impl AsyncVideoSender {
    pub fn new(target: SocketAddr, width: u32, height: u32) -> io::Result<Self> {
        // Retain existing connection setup, allowlist, controller and audio.
        // Once connected, the worker exclusively owns the wire sender.
        let mut wire = VideoSender::new(target, width, height)?;
        let result = Self::start_worker(move |data, pts| {
            wire.send_frame(data, pts)?;
            Ok(wire.pictures_sent())
        })?;
        println!("Async video TX enabled: max {MAX_OUTSTANDING} outstanding frames, ordered H.264 delivery.");
        Ok(result)
    }

    fn start_worker<F>(mut send: F) -> io::Result<Self>
    where
        F: FnMut(&[u8], u64) -> io::Result<u32> + Send + 'static,
    {
        let (tx, rx) = mpsc::sync_channel::<Picture>(CHANNEL_CAPACITY);
        let shared = Arc::new(Shared::default());
        let state = shared.clone();
        let worker = thread::Builder::new().name("velora-video-tx".into()).spawn(move || {
            while let Ok(picture) = rx.recv() {
                let wait_us = picture.queued_at.elapsed().as_micros().min(u64::MAX as u128) as u64;
                let started = Instant::now();
                let result = send(&picture.data, picture.pts_us);
                let us = started.elapsed().as_micros().min(u64::MAX as u128) as u64;

                // Never hold these mutexes across socket writes.
                {
                    let mut w = state.window.lock().unwrap_or_else(|e| e.into_inner());
                    w.writes += 1;
                    w.total_us = w.total_us.saturating_add(us);
                    w.max_us = w.max_us.max(us);
                    w.max_wait_us = w.max_wait_us.max(wait_us);
                }
                match result {
                    Ok(sent) => {
                        state.pictures_sent.store(sent, Ordering::Release);
                        state.pending.fetch_sub(1, Ordering::AcqRel);
                    }
                    Err(e) => {
                        *state.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(e.to_string());
                        state.pending.fetch_sub(1, Ordering::AcqRel);
                        eprintln!("Video TX stopped: {e}");
                        return Err(e);
                    }
                }
            }
            Ok(())
        })?;
        Ok(Self { tx: Some(tx), worker: Some(worker), shared })
    }

    pub fn check_health(&self) -> io::Result<()> {
        if let Some(message) = self.shared.error.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, message));
        }
        if self.worker.as_ref().is_some_and(|w| w.is_finished()) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "Video writer exited"));
        }
        Ok(())
    }

    pub fn can_submit(&self, encoder_pending: u64) -> io::Result<bool> {
        self.check_health()?;
        let pending = self.shared.pending.load(Ordering::Acquire) as u64;
        Ok(pending.saturating_add(encoder_pending) < MAX_OUTSTANDING as u64)
    }

    pub fn send_frame(&self, data: Vec<u8>, pts_us: u64) -> io::Result<()> {
        self.check_health()?;
        let tx = self.tx.as_ref().ok_or_else(||
            io::Error::new(io::ErrorKind::BrokenPipe, "Video writer closed"))?;
        self.shared.pending.fetch_add(1, Ordering::AcqRel);
        let item = Picture { data, pts_us, queued_at: Instant::now() };
        match tx.try_send(item) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.shared.pending.fetch_sub(1, Ordering::AcqRel);
                // Never silently drop encoded pictures: their dependencies
                // might be required by later pictures. The raw-frame gate
                // normally prevents this; unexpected overflow stops cleanly.
                let (kind, msg) = match e {
                    TrySendError::Full(_) => (io::ErrorKind::WouldBlock, "Encoded TX queue overflow; restart stream"),
                    TrySendError::Disconnected(_) => (io::ErrorKind::BrokenPipe, "Video writer disconnected"),
                };
                Err(io::Error::new(kind, msg))
            }
        }
    }

    pub fn pictures_sent(&self) -> u32 {
        self.shared.pictures_sent.load(Ordering::Acquire)
    }

    pub fn report(&self) {
        let w = {
            let mut window = self.shared.window.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *window)
        };
        let avg = if w.writes == 0 { 0.0 } else { w.total_us as f64 / w.writes as f64 / 1000.0 };
        println!("TX | pending {} | writes {} | write avg {:.2} ms | write max {:.2} ms | queue wait max {:.2} ms",
            self.shared.pending.load(Ordering::Acquire), w.writes, avg,
            w.max_us as f64 / 1000.0, w.max_wait_us as f64 / 1000.0);
    }

    pub fn finish(&mut self) -> io::Result<()> {
        // Close producer and drain the bounded FIFO. Socket write timeout
        // remains the same as the existing video sender.
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| io::Error::other("Video writer panicked"))??;
        }
        Ok(())
    }
}
impl Drop for AsyncVideoSender {
    fn drop(&mut self) { let _ = self.finish(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blocked_writer_bounds_admission_and_keeps_order() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (seen_tx, seen_rx) = mpsc::channel();
        let mut sent = 0u32;
        let mut writer = AsyncVideoSender::start_worker(move |data, pts| {
            if sent == 0 {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
            }
            seen_tx.send((data[0], pts)).unwrap();
            sent += 1;
            Ok(sent)
        }).unwrap();
        assert!(writer.can_submit(0).unwrap());
        writer.send_frame(vec![0], 0).unwrap();
        entered_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        // One write in progress + three queued. No additional raw input
        // should enter the encoder; existing pictures remain in order.
        for n in 1..MAX_OUTSTANDING {
            assert!(writer.can_submit(0).unwrap());
            writer.send_frame(vec![n as u8], n as u64).unwrap();
        }
        assert!(!writer.can_submit(0).unwrap());
        release_tx.send(()).unwrap();
        writer.finish().unwrap();
        assert_eq!(writer.pictures_sent(), MAX_OUTSTANDING as u32);
        for n in 0..MAX_OUTSTANDING {
            assert_eq!(seen_rx.recv().unwrap(), (n as u8, n as u64));
        }
    }
}
