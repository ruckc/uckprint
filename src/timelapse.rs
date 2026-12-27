//! Layer-parked timelapse. A job whose G-code calls `TIMELAPSE_FRAME` (a Klipper macro that parks the head out of
//! the camera's view) gets one frame per call: the macro prints `uckprint timelapse_frame` on the console, and the
//! recorder saves the first camera frame received after it. Frames live in `<data_dir>/timelapse/<job id>/`.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use bytes::{Bytes, BytesMut};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info, warn};

use crate::{camera::Camera, core::Core, model::Job};

/// Console line printed by the TIMELAPSE_FRAME macro (`RESPOND PREFIX=uckprint MSG=timelapse_frame`).
pub const MARKER: &str = "uckprint timelapse_frame";
/// The capability a Klipper printer reports when its config defines the macro.
pub const CAPABILITY: &str = "timelapse_macro";
/// Delay from the marker to a usable frame: the camera's own latency (ustreamer: about 100-200 ms).
const SETTLE: Duration = Duration::from_millis(150);
/// Give up on a frame after this long (the macro's dwell is shorter, so a late frame may show the head moving).
const FRAME_TIMEOUT: Duration = Duration::from_millis(1500);
/// Frames of jobs that ended longer ago than this are removed.
const KEEP: Duration = Duration::from_secs(14 * 24 * 3600);

pub fn dir(data_dir: &Path, job_id: &str) -> PathBuf {
    data_dir.join("timelapse").join(job_id)
}

/// Frame files of a job, in order (1-based frame n is `frames[n-1]`).
pub fn frames(data_dir: &Path, job_id: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir(data_dir, job_id))
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "jpg")).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// Camera that films `printer`, if any.
pub fn camera_for<'a>(cameras: &'a BTreeMap<String, Arc<Camera>>, printer: &str) -> Option<&'a Arc<Camera>> {
    cameras.values().find(|c| c.cfg.printer.as_deref() == Some(printer))
}

pub fn is_timelapse(job: &Job) -> bool {
    job.metadata.timelapse_frames.is_some_and(|n| n > 0)
}

pub fn spawn(core: Arc<Core>, cameras: Arc<BTreeMap<String, Arc<Camera>>>) {
    tokio::spawn(run(core, cameras));
}

async fn run(core: Arc<Core>, cameras: Arc<BTreeMap<String, Arc<Camera>>>) {
    let (_, mut rx) = core.events.subscribe(None);
    let mut warm = tokio::time::interval(Duration::from_secs(5));
    let mut prune = tokio::time::interval(Duration::from_secs(3600));
    // Serialises frame numbering.
    let save = Arc::new(tokio::sync::Mutex::new(()));
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Ok(ev) => {
                    if ev.kind != "printer.console" {
                        continue;
                    }
                    let (Some(printer), Some(line)) = (ev.printer.as_deref(), ev.data["line"].as_str()) else { continue };
                    if line.trim() == MARKER {
                        // Look the job up now, while it is still running; the frame comes later.
                        let job = core.db.running_jobs().ok().and_then(|v| v.into_iter().find(|j| j.printer == printer));
                        let (core, cameras, save) = (core.clone(), cameras.clone(), save.clone());
                        let printer = printer.to_string();
                        tokio::spawn(async move { capture(&core, &cameras, &printer, job, &save).await });
                    }
                }
                Err(RecvError::Lagged(n)) => warn!("timelapse recorder missed {n} events"),
                Err(RecvError::Closed) => return,
            },
            _ = warm.tick() => keep_warm(&core, &cameras),
            _ = prune.tick() => {
                let c = core.clone();
                let _ = tokio::task::spawn_blocking(move || prune_old(&c)).await;
            }
        }
    }
}

/// Keep the camera of a printer running a timelapse job streaming, so a frame is ready the moment the head parks.
fn keep_warm(core: &Core, cameras: &BTreeMap<String, Arc<Camera>>) {
    let Ok(running) = core.db.running_jobs() else { return };
    for j in running.iter().filter(|j| is_timelapse(j)) {
        if let Some(cam) = camera_for(cameras, &j.printer) {
            let _ = cam.subscribe();
        }
    }
}

async fn capture(
    core: &Core,
    cameras: &BTreeMap<String, Arc<Camera>>,
    printer: &str,
    job: Option<Job>,
    save: &tokio::sync::Mutex<()>,
) {
    let marked = tokio::time::Instant::now();
    let Some(job) = job else {
        debug!(printer, "timelapse marker with no running job");
        return;
    };
    let Some(cam) = camera_for(cameras, printer) else {
        debug!(printer, "timelapse marker but no camera films this printer");
        return;
    };
    let mut rx = cam.subscribe();
    let after = marked + SETTLE;
    let ok = |f: &Option<crate::camera::Frame>| f.as_ref().is_some_and(|f| f.received >= after);
    let frame = match tokio::time::timeout(FRAME_TIMEOUT, rx.wait_for(ok)).await {
        Ok(Ok(f)) => f.clone(),
        _ => None,
    };
    let Some(frame) = frame else {
        warn!(printer, job = %job.id, "timelapse: no camera frame within {FRAME_TIMEOUT:?}");
        return;
    };
    let _guard = save.lock().await;
    let d = dir(&core.cfg.data_dir, &job.id);
    let n = frames(&core.cfg.data_dir, &job.id).len() as u32 + 1;
    let path = d.join(format!("{n:05}.jpg"));
    let data = frame.data.clone();
    let r = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&d)?;
        std::fs::write(&path, &data)
    })
    .await;
    match r {
        Ok(Ok(())) => {
            if n == 1 {
                info!(printer, job = %job.id, "timelapse started");
            }
            core.events.publish(
                "job.timelapse_frame",
                Some(printer),
                json!({"job_id": job.id, "n": n, "frame_at": frame.at.to_rfc3339()}),
            );
        }
        Ok(Err(e)) => warn!(printer, job = %job.id, "timelapse: cannot save frame {n}: {e}"),
        Err(e) => warn!(printer, job = %job.id, "timelapse: cannot save frame {n}: {e}"),
    }
}

/// Remove frames of jobs that no longer exist, and of jobs that ended more than `KEEP` ago.
fn prune_old(core: &Core) {
    let Ok(rd) = std::fs::read_dir(core.cfg.data_dir.join("timelapse")) else { return };
    let cutoff = SystemTime::now() - KEEP;
    for e in rd.flatten() {
        let id = e.file_name().to_string_lossy().into_owned();
        let job = core.db.job(&id).ok().flatten();
        let stale = match &job {
            None => true,
            Some(j) if j.state.is_running() => false,
            Some(_) => e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff),
        };
        if stale {
            debug!(job = %id, "removing old timelapse frames");
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// A ustar header block for a regular file.
fn tar_header(name: &str, size: u64, mtime: u64) -> [u8; 512] {
    let mut h = [0u8; 512];
    let put = |h: &mut [u8; 512], off: usize, len: usize, s: &str| {
        let b = s.as_bytes();
        h[off..off + b.len().min(len)].copy_from_slice(&b[..b.len().min(len)]);
    };
    put(&mut h, 0, 100, name);
    put(&mut h, 100, 8, "0000644\0");
    put(&mut h, 108, 8, "0000000\0");
    put(&mut h, 116, 8, "0000000\0");
    put(&mut h, 124, 12, &format!("{size:011o}\0"));
    put(&mut h, 136, 12, &format!("{mtime:011o}\0"));
    h[148..156].copy_from_slice(b"        ");
    h[156] = b'0';
    put(&mut h, 257, 8, "ustar\x0000");
    let sum: u32 = h.iter().map(|&b| b as u32).sum();
    put(&mut h, 148, 8, &format!("{sum:06o}\0 "));
    h
}

/// One tar member (header, data, padding) for a frame file.
pub fn tar_member(name: &str, data: &[u8], mtime: u64) -> Bytes {
    let mut out = BytesMut::with_capacity(512 + data.len() + 512);
    out.extend_from_slice(&tar_header(name, data.len() as u64, mtime));
    out.extend_from_slice(data);
    let pad = (512 - data.len() % 512) % 512;
    out.extend_from_slice(&vec![0u8; pad]);
    out.freeze()
}

/// The two zero blocks that end a tar archive.
pub fn tar_end() -> Bytes {
    Bytes::from(vec![0u8; 1024])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tar_header_checksum() {
        let h = tar_header("00001.jpg", 1234, 0);
        let stored = std::str::from_utf8(&h[148..154]).unwrap();
        let mut c = h;
        c[148..156].copy_from_slice(b"        ");
        let sum: u32 = c.iter().map(|&b| b as u32).sum();
        assert_eq!(u32::from_str_radix(stored, 8).unwrap(), sum);
        assert_eq!(&h[257..263], b"ustar\0");
        let m = tar_member("a.jpg", &[1, 2, 3], 0);
        assert_eq!(m.len(), 1024);
    }
}
