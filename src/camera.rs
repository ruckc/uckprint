//! Camera relay. Each camera pulls its source (an MJPEG HTTP stream, e.g. ustreamer) only while someone is watching,
//! keeps the latest frame, and fans it out to snapshot and stream clients.
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use tokio::{sync::watch, time::Instant};
use tracing::{debug, warn};

use crate::config::{CameraConfig, CameraSource};

const TEST_FRAME: &[u8] = include_bytes!("../assets/test-frame.jpg");
/// Stop pulling the source this long after the last viewer left.
const IDLE_STOP: Duration = Duration::from_secs(30);
const MAX_FRAME: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct Frame {
    pub data: Bytes,
    pub at: DateTime<Utc>,
    pub received: Instant,
}

pub struct Camera {
    pub cfg: CameraConfig,
    frame: watch::Sender<Option<Frame>>,
    last_demand: Mutex<Instant>,
    running: AtomicBool,
    pub available: AtomicBool,
}

impl Camera {
    pub fn new(cfg: CameraConfig) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            frame: watch::channel(None).0,
            last_demand: Mutex::new(Instant::now()),
            running: AtomicBool::new(false),
            available: AtomicBool::new(true),
        })
    }

    pub fn touch(&self) {
        *self.last_demand.lock().unwrap() = Instant::now();
    }

    /// Start pulling (if needed) and subscribe to frames. Viewers must `touch()` while they watch.
    pub fn subscribe(self: &Arc<Self>) -> watch::Receiver<Option<Frame>> {
        self.touch();
        if !self.running.swap(true, Ordering::SeqCst) {
            let me = self.clone();
            tokio::spawn(async move { me.pull().await });
        }
        self.frame.subscribe()
    }

    /// A frame no older than 2 s, waiting up to 5 s for one.
    pub async fn snapshot(self: &Arc<Self>) -> Option<Frame> {
        let mut rx = self.subscribe();
        let fresh = |f: &Option<Frame>| f.as_ref().is_some_and(|f| f.received.elapsed() < Duration::from_secs(2));
        if fresh(&rx.borrow()) {
            return rx.borrow().clone();
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), rx.wait_for(fresh)).await;
        let f = rx.borrow().clone();
        f.filter(|f| f.received.elapsed() < Duration::from_secs(2))
    }

    fn idle(&self) -> bool {
        self.last_demand.lock().unwrap().elapsed() > IDLE_STOP
    }

    fn publish(&self, data: Bytes) {
        self.available.store(true, Ordering::Relaxed);
        self.frame.send_replace(Some(Frame { data, at: Utc::now(), received: Instant::now() }));
    }

    async fn pull(self: Arc<Self>) {
        debug!(camera = %self.cfg.id, "camera source started");
        while !self.idle() {
            let r = match &self.cfg.source {
                CameraSource::Test => self.pull_test().await,
                CameraSource::MjpegUrl { url } => self.pull_mjpeg(url).await,
            };
            if let Err(e) = r {
                warn!(camera = %self.cfg.id, "camera source error: {e}");
                self.available.store(false, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
        self.running.store(false, Ordering::SeqCst);
        self.frame.send_replace(None);
        debug!(camera = %self.cfg.id, "camera source stopped (no viewers)");
        // A viewer may have subscribed between the idle check and clearing `running`.
        if !self.idle() && !self.running.swap(true, Ordering::SeqCst) {
            Box::pin(self.pull()).await;
        }
    }

    async fn pull_test(&self) -> anyhow::Result<()> {
        let period = Duration::from_secs_f64(1.0 / self.cfg.max_fps.clamp(0.2, 30.0));
        while !self.idle() {
            self.publish(Bytes::from_static(TEST_FRAME));
            tokio::time::sleep(period).await;
        }
        Ok(())
    }

    async fn pull_mjpeg(&self, url: &str) -> anyhow::Result<()> {
        let client = reqwest::Client::builder().connect_timeout(Duration::from_secs(5)).build()?;
        let resp = client.get(url).send().await?.error_for_status()?;
        let mut body = resp.bytes_stream();
        let mut buf = BytesMut::new();
        loop {
            if self.idle() {
                return Ok(());
            }
            let chunk = match tokio::time::timeout(Duration::from_secs(10), body.next()).await {
                Ok(Some(c)) => c?,
                Ok(None) => anyhow::bail!("stream ended"),
                Err(_) => anyhow::bail!("no data for 10 s"),
            };
            buf.extend_from_slice(&chunk);
            while let Some(frame) = take_jpeg(&mut buf) {
                self.publish(frame);
            }
            if buf.len() > MAX_FRAME {
                buf.clear();
            }
        }
    }
}

/// Extract the first complete JPEG (SOI..EOI) from `buf`, dropping what precedes it.
pub fn take_jpeg(buf: &mut BytesMut) -> Option<Bytes> {
    let soi = buf.windows(2).position(|w| w == [0xFF, 0xD8])?;
    let eoi = buf[soi + 2..].windows(2).position(|w| w == [0xFF, 0xD9])? + soi + 2;
    let _ = buf.split_to(soi);
    let frame = buf.split_to(eoi - soi + 2).freeze();
    Some(frame)
}

/// One part of a `multipart/x-mixed-replace; boundary=frame` response.
pub fn mjpeg_part(f: &Frame) -> Bytes {
    let mut out = BytesMut::with_capacity(f.data.len() + 128);
    out.extend_from_slice(
        format!(
            "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nX-Frame-Time: {}\r\n\r\n",
            f.data.len(),
            f.at.to_rfc3339()
        )
        .as_bytes(),
    );
    out.extend_from_slice(&f.data);
    out.extend_from_slice(b"\r\n");
    out.freeze()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_frames() {
        let mut b = BytesMut::new();
        b.extend_from_slice(b"--x\r\nContent-Type: image/jpeg\r\n\r\n\xFF\xD8abc\xFF\xD9\r\n--x\r\n\r\n\xFF\xD8de");
        assert_eq!(&take_jpeg(&mut b).unwrap()[..], b"\xFF\xD8abc\xFF\xD9");
        assert!(take_jpeg(&mut b).is_none());
        b.extend_from_slice(b"f\xFF\xD9");
        assert_eq!(&take_jpeg(&mut b).unwrap()[..], b"\xFF\xD8def\xFF\xD9");
    }

    #[test]
    fn test_frame_is_jpeg() {
        assert_eq!(&TEST_FRAME[..2], &[0xFF, 0xD8]);
        assert_eq!(&TEST_FRAME[TEST_FRAME.len() - 2..], &[0xFF, 0xD9]);
    }
}
