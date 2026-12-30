//! API data types (match docs/openapi.yaml).
use serde::{Deserialize, Serialize};

/// What is mounted on the printer's carriage.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Tool {
    /// 3D printing (filament extrusion).
    #[default]
    Fdm,
    Laser,
    Cnc,
}

impl Tool {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fdm => "fdm",
            Self::Laser => "laser",
            Self::Cnc => "cnc",
        }
    }
    /// Laser and CNC heads are switched off with M5.
    pub fn uses_spindle(self) -> bool {
        self != Self::Fdm
    }
}

/// The toolhead the firmware reports (Snapmaker `M1006`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Toolhead {
    /// None when the firmware reports a head uckprint does not know.
    pub tool: Option<Tool>,
    /// The firmware's name for it, e.g. `10W LASER`.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub laser_w: Option<f64>,
    /// Laser/spindle output reported on (last query).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_on: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus_height_mm: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Requirements {
    #[serde(default)]
    pub tool: Tool,
    /// Required for `fdm`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub nozzle: String,
    /// Required for `fdm`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filament: String,
    /// Laser only: the module power the G-code was generated for (e.g. 1.6, 10, 20, 40). Checked against the
    /// detected toolhead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub laser_w: Option<f64>,
    /// CNC only: the cutter the G-code was made for. The readiness declaration must name the same bit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit: Option<Bit>,
    /// One part of a multi-file job (e.g. roughing, then finishing after a bit change). Parts start in order on one
    /// printer, with no other job in between.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<Sequence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bed_temp_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nozzle_temp_c: Option<f64>,
}

/// A CNC cutter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Bit {
    /// `flat`, `ball`, `v`, ... (compared case-insensitively).
    #[serde(rename = "type")]
    pub kind: String,
    pub diameter_mm: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flutes: Option<u32>,
    /// V bits: included angle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub angle_deg: Option<f64>,
}

impl Bit {
    pub fn same(&self, o: &Bit) -> bool {
        self.kind.trim().eq_ignore_ascii_case(o.kind.trim()) && (self.diameter_mm - o.diameter_mm).abs() < 0.01
    }
}

/// Position of a job within a multi-file job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Sequence {
    /// Shared by every part (any string chosen by the client, e.g. its own job id).
    pub group: String,
    /// 0-based.
    pub index: u32,
    pub count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// CNC job details from the CAM side, kept for display (`stock_mm.z` also bounds the cut depth).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CncInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spindle_rpm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stock_mm: Option<Stock>,
    /// Where the work origin is on the stock, e.g. `stock-top-front-left`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub material: Option<String>,
    /// Anything else the client sent.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Stock {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Source {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl Source {
    pub fn source_ref(&self) -> Option<String> {
        match (&self.system, &self.reference) {
            (Some(s), Some(r)) => Some(format!("{s}:{r}")),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GcodeMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_time_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filament_used_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filament_used_g: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_z_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slicer: Option<String>,
    /// `; printer_model = ...` from the header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sliced_for: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nozzle_diameter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filament_type: Option<String>,
    /// `; tool: laser` (uckslice laser/CNC header).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Laser/CNC: extent of moves made while the laser or spindle is on, `[x_min, y_min, x_max, y_max]` in the
    /// job's own coordinates (relative to the work origin set on the machine).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_bounds_mm: Option<[f64; 4]>,
    /// CNC: `[deepest Z cut, highest Z]` over all moves, in the job's coordinates (Z0 = the work origin). The highest
    /// Z is the job's clearance height: uckprint lifts there on pause and cancel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_bounds_z_mm: Option<[f64; 2]>,
    /// CNC job details sent by the client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cnc: Option<CncInfo>,
    /// Number of `TIMELAPSE_FRAME` commands: a layer-parked timelapse job. Always taken from the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timelapse_frames: Option<u32>,
    /// Filament swaps in the file (`FILAMENT_SWAP` or `M600` commands). Always taken from the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filament_swaps: Option<u32>,
}

impl GcodeMetadata {
    /// Fill fields missing in `self` from `other`.
    pub fn or(mut self, other: GcodeMetadata) -> Self {
        macro_rules! fill {
            ($($f:ident),*) => { $( if self.$f.is_none() { self.$f = other.$f; } )* };
        }
        fill!(
            estimated_time_s,
            filament_used_mm,
            filament_used_g,
            layer_count,
            max_z_mm,
            slicer,
            sliced_for,
            nozzle_diameter,
            filament_type,
            tool,
            work_bounds_mm,
            work_bounds_z_mm,
            cnc
        );
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Progress {
    pub percent: f64,
    pub bytes_sent: u64,
    pub elapsed_s: u64,
    pub remaining_s: Option<u64>,
    pub layer: Option<u32>,
    pub z_mm: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileInfo {
    pub name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub has_thumbnail: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Held,
    Queued,
    Starting,
    Printing,
    Pausing,
    Paused,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Queued => "queued",
            Self::Starting => "starting",
            Self::Printing => "printing",
            Self::Pausing => "pausing",
            Self::Paused => "paused",
            Self::Cancelling => "cancelling",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(s.to_string())).ok()
    }
    pub fn is_pending(self) -> bool {
        matches!(self, Self::Held | Self::Queued)
    }
    pub fn is_running(self) -> bool {
        matches!(self, Self::Starting | Self::Printing | Self::Pausing | Self::Paused | Self::Cancelling)
    }
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
    pub const ACTIVE: [JobState; 7] =
        [Self::Held, Self::Queued, Self::Starting, Self::Printing, Self::Pausing, Self::Paused, Self::Cancelling];
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    pub at: String,
    pub from: Option<String>,
    pub to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Job {
    pub id: String,
    pub printer: String,
    pub name: String,
    pub state: JobState,
    pub position: Option<i64>,
    pub blocked_reason: Option<String>,
    pub requirements: Requirements,
    pub source: Source,
    pub metadata: GcodeMetadata,
    pub file: FileInfo,
    pub progress: Progress,
    pub error: Option<String>,
    pub ended_by: Option<String>,
    pub end_reason: Option<String>,
    pub reprint_of: Option<String>,
    pub has_preview: bool,
    pub created_by: String,
    pub created_at: String,
    pub updated_at: String,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<HistoryEntry>>,
    /// Internal: relative paths under the data dir.
    #[serde(skip)]
    pub file_path: String,
    #[serde(skip)]
    pub preview_path: Option<String>,
    #[serde(skip)]
    pub hold: bool,
    /// Timelapse jobs (`metadata.timelapse_frames`): frames captured so far. Null for other jobs.
    pub timelapse: Option<TimelapseInfo>,
    /// Set while the job is paused at a filament swap in its G-code; null otherwise.
    pub filament_swap: Option<FilamentSwap>,
}

/// A pause for a filament change requested by the job's own G-code (`FILAMENT_SWAP COLOR=...` or `M600`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FilamentSwap {
    /// The `COLOR` given to `FILAMENT_SWAP`; null for `M600`.
    pub color: Option<String>,
    /// 1-based number of this swap within the job.
    pub index: u32,
    /// Swaps in the file (`metadata.filament_swaps`).
    pub count: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TimelapseInfo {
    pub frames: u32,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Readiness {
    pub state: String,
    /// Declared mounted tool; None means fdm (or not declared).
    #[serde(default)]
    pub tool: Option<Tool>,
    pub filament: Option<String>,
    pub nozzle: Option<String>,
    /// CNC: the declared bit.
    #[serde(default)]
    pub bit: Option<Bit>,
    pub reason: Option<String>,
    pub confirmed_by: Option<String>,
    pub confirmed_at: Option<String>,
    pub updated_at: String,
}

impl Readiness {
    pub fn unknown() -> Self {
        Readiness {
            state: "needs_reset".into(),
            tool: None,
            filament: None,
            nozzle: None,
            bit: None,
            reason: Some("never confirmed".into()),
            confirmed_by: None,
            confirmed_at: None,
            updated_at: crate::now(),
        }
    }
    pub fn is_ready(&self) -> bool {
        self.state == "ready"
    }
}
