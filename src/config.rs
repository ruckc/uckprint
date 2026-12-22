//! Static configuration (TOML). Printers and cameras are defined here; runtime state lives in SQLite.
use std::{collections::HashSet, path::PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    /// Largest accepted G-code upload in MiB.
    #[serde(default = "default_max_upload_mb")]
    pub max_upload_mb: u64,
    /// Number of events kept for `Last-Event-ID` replay.
    #[serde(default = "default_event_buffer")]
    pub event_buffer: usize,
    #[serde(default)]
    pub printers: Vec<PrinterConfig>,
    #[serde(default)]
    pub cameras: Vec<CameraConfig>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
pub struct Volume {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrinterConfig {
    pub id: String,
    /// A disabled printer is ignored entirely (its port is never opened). Used during cutover from OctoPrint.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Start released (port closed, left to OctoPrint) until `uckprint printer claim <id>`. Only applies while no
    /// claim/release has been recorded in the database.
    #[serde(default)]
    pub start_released: bool,
    pub name: String,
    #[serde(default)]
    pub model: Option<String>,
    /// Serial device (e.g. `/dev/ttyACM0`, or a stable `/dev/serial/by-id/...` path), or `sim` for the built-in
    /// simulated Marlin printer.
    pub port: String,
    #[serde(default = "default_baud")]
    pub baud: u32,
    pub build_volume: Volume,
    #[serde(default)]
    pub nozzles: Vec<String>,
    /// Values of the slicer header `; printer_model = ...` that are accepted for this printer.
    /// Empty: no check.
    #[serde(default)]
    pub sliced_for: Vec<String>,
    /// Extrusion moves may exceed the build volume by this much (mm) before an upload is rejected.
    #[serde(default = "default_bounds_tolerance")]
    pub bounds_tolerance_mm: f64,
    /// Sent after connecting (after M110/M115).
    #[serde(default)]
    pub connect_gcode: Vec<String>,
    /// Sent when a print is paused (after the in-flight line completes).
    #[serde(default)]
    pub pause_gcode: Vec<String>,
    /// Sent before streaming continues after a pause.
    #[serde(default)]
    pub resume_gcode: Vec<String>,
    /// Sent when a running print is cancelled.
    #[serde(default = "default_cancel_gcode")]
    pub cancel_gcode: Vec<String>,
    /// Seconds without any reply while waiting for `ok` before the line is considered lost.
    #[serde(default = "default_comm_timeout")]
    pub comm_timeout_s: u64,
    /// Simulator only: milliseconds per acknowledged line.
    #[serde(default)]
    pub sim_line_delay_ms: u64,
    /// Simulator only: reject every Nth line with a checksum error (exercises resends).
    #[serde(default)]
    pub sim_resend_every: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CameraSource {
    /// An MJPEG HTTP stream (e.g. ustreamer or mjpg-streamer `?action=stream`).
    MjpegUrl { url: String },
    /// A synthetic test pattern (for development and integration tests).
    Test,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub printer: Option<String>,
    pub source: CameraSource,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default = "default_max_fps")]
    pub max_fps: f64,
    #[serde(default)]
    pub rotation: u16,
    #[serde(default)]
    pub flip_h: bool,
    #[serde(default)]
    pub flip_v: bool,
}

fn yes() -> bool {
    true
}
fn default_listen() -> String {
    "0.0.0.0:8080".into()
}
fn default_data_dir() -> PathBuf {
    "/data".into()
}
fn default_max_upload_mb() -> u64 {
    512
}
fn default_event_buffer() -> usize {
    10_000
}
fn default_baud() -> u32 {
    115_200
}
fn default_bounds_tolerance() -> f64 {
    1.0
}
fn default_comm_timeout() -> u64 {
    30
}
fn default_max_fps() -> f64 {
    15.0
}
fn default_cancel_gcode() -> Vec<String> {
    ["M104 S0", "M140 S0", "M107", "G91", "G1 Z10 F600", "G90", "M84"].map(String::from).to_vec()
}

impl Config {
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg.without_disabled())
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        let mut ids = HashSet::new();
        for p in &self.printers {
            if !valid_id(&p.id) {
                bail!("printer id {:?} must match ^[a-z0-9][a-z0-9-]{{0,31}}$", p.id);
            }
            if !ids.insert(p.id.clone()) {
                bail!("duplicate printer id {:?}", p.id);
            }
        }
        let mut cams = HashSet::new();
        for c in &self.cameras {
            if !valid_id(&c.id) {
                bail!("camera id {:?} must match ^[a-z0-9][a-z0-9-]{{0,31}}$", c.id);
            }
            if !cams.insert(c.id.clone()) {
                bail!("duplicate camera id {:?}", c.id);
            }
            if let Some(p) = &c.printer
                && !ids.contains(p)
            {
                bail!("camera {:?} refers to unknown printer {:?}", c.id, p);
            }
            if ![0, 90, 180, 270].contains(&c.rotation) {
                bail!("camera {:?}: rotation must be 0, 90, 180 or 270", c.id);
            }
        }
        Ok(())
    }

    /// Remove disabled printers; cameras attached to them are kept but unlinked.
    pub fn without_disabled(mut self) -> Self {
        let off: Vec<String> = self.printers.iter().filter(|p| !p.enabled).map(|p| p.id.clone()).collect();
        self.printers.retain(|p| p.enabled);
        for c in &mut self.cameras {
            if c.printer.as_ref().is_some_and(|p| off.contains(p)) {
                c.printer = None;
            }
        }
        self
    }

    pub fn printer(&self, id: &str) -> Option<&PrinterConfig> {
        self.printers.iter().find(|p| p.id == id)
    }
}

pub fn valid_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example() {
        let cfg: Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.printers.len(), 2);
        assert_eq!(cfg.printers[0].id, "ender5");
        assert_eq!(cfg.cameras[0].printer.as_deref(), Some("ender5"));
    }

    #[test]
    fn ids() {
        assert!(valid_id("ender5"));
        assert!(valid_id("a350"));
        assert!(!valid_id("Ender5"));
        assert!(!valid_id("-x"));
        assert!(!valid_id(""));
    }
}
