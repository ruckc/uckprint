//! Klipper driver: one actor per printer talking to klippy's API server (Unix socket, JSON messages terminated by
//! 0x03; see https://www.klipper3d.org/API_Server.html). Jobs are copied into the directory klippy's
//! `[virtual_sdcard]` reads and started with `SDCARD_PRINT_FILE`; klippy streams them itself. Status comes from an
//! `objects/subscribe` subscription (print_stats, virtual_sdcard, heaters, webhooks).
//!
//! The actor answers the same [`Cmd`]s as the Marlin actor and publishes the same [`Live`] status, so the API and
//! the queue do not care which firmware a printer runs.
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, watch},
    time::Instant,
};
use tracing::{debug, info, warn};

use crate::{
    config::PrinterConfig,
    core::Core,
    gcode,
    model::{JobState, Progress},
    printer::{ActErr, Cmd, Control, HeaterStatus, JobAction, Live, PrinterHandle, Reply_, remaining_estimate},
};

const ETX: u8 = 0x03;

/// Objects uckprint subscribes to (all fields).
/// The case light: `[neopixel case_light]` (or any LED section named case_light) in printer.cfg.
pub const LIGHT_OBJECT: &str = "neopixel case_light";
// Objects a config does not have are left out of the reply, so the case light can be listed unconditionally.
const OBJECTS: [&str; 8] =
    ["webhooks", "print_stats", "virtual_sdcard", "pause_resume", "extruder", "heater_bed", "gcode_move", LIGHT_OBJECT];

fn conflict(code: &'static str, detail: impl Into<String>) -> ActErr {
    ActErr { status: 409, code, detail: detail.into() }
}

#[derive(Debug, Clone, PartialEq)]
enum Pending {
    Info,
    Subscribe,
    Start(String),
    Action(&'static str),
    Console,
    Objects,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// SDCARD_PRINT_FILE sent, not yet confirmed.
    Starting,
    Printing,
    Pausing,
    Paused,
    /// RESUME sent; the job is reported printing again.
    Resuming,
    Cancelling,
}

struct KJob {
    id: String,
    file: PathBuf,
    file_name: String,
    phase: Phase,
    /// print_stats reported this file printing at least once (older terminal states are ignored until then).
    seen_printing: bool,
    /// Furthest file position and progress reported for this job (klippy resets them when a print ends).
    max_pos: u64,
    max_progress: f64,
    estimate: Option<u64>,
    /// Byte offsets of `;LAYER_CHANGE` lines and the `;Z:` that follows each.
    layers: Vec<(u64, Option<f64>)>,
    cancel: Option<(String, Option<String>)>,
    /// Filament swaps reached so far, and in the file.
    swaps: u32,
    swap_total: Option<u32>,
}

/// Console line printed by the `FILAMENT_SWAP` macro (`RESPOND PREFIX=uckprint MSG="filament_swap <color>"`) just
/// before it pauses.
pub const SWAP_MARKER: &str = "uckprint filament_swap";

/// Merged klippy status (only the fields uckprint uses).
#[derive(Debug, Default)]
struct Status {
    webhooks_state: String,
    webhooks_message: String,
    print_state: String,
    print_filename: String,
    print_message: String,
    print_duration: f64,
    current_layer: Option<u32>,
    progress: f64,
    file_position: u64,
    z: Option<f64>,
    light: Option<[f64; 3]>,
    extruder: (f64, f64),
    bed: (f64, f64),
}

impl Status {
    fn merge(&mut self, s: &Value) {
        let str_of = |v: &Value| v.as_str().map(String::from);
        if let Some(w) = s.get("webhooks") {
            if let Some(v) = str_of(&w["state"]) {
                self.webhooks_state = v;
            }
            if let Some(v) = str_of(&w["state_message"]) {
                self.webhooks_message = v;
            }
        }
        if let Some(p) = s.get("print_stats") {
            if let Some(v) = str_of(&p["state"]) {
                self.print_state = v;
            }
            if let Some(v) = str_of(&p["filename"]) {
                self.print_filename = v;
            }
            if let Some(v) = str_of(&p["message"]) {
                self.print_message = v;
            }
            if let Some(v) = p["print_duration"].as_f64() {
                self.print_duration = v;
            }
            if let Some(v) = p["info"]["current_layer"].as_u64() {
                self.current_layer = Some(v as u32);
            }
        }
        if let Some(v) = s.get("virtual_sdcard") {
            if let Some(x) = v["progress"].as_f64() {
                self.progress = x;
            }
            if let Some(x) = v["file_position"].as_u64() {
                self.file_position = x;
            }
        }
        if let Some(c) = s.get(LIGHT_OBJECT).and_then(|l| l["color_data"].get(0)).and_then(Value::as_array) {
            let ch = |i: usize| c.get(i).and_then(Value::as_f64).unwrap_or(0.0);
            self.light = Some([ch(0), ch(1), ch(2)]);
        }
        if let Some(z) = s.get("gcode_move").and_then(|g| g["gcode_position"].get(2)).and_then(Value::as_f64) {
            self.z = Some(z);
        }
        for (key, slot) in [("extruder", &mut self.extruder), ("heater_bed", &mut self.bed)] {
            if let Some(h) = s.get(key) {
                if let Some(t) = h["temperature"].as_f64() {
                    slot.0 = t;
                }
                if let Some(t) = h["target"].as_f64() {
                    slot.1 = t;
                }
            }
        }
    }
}

struct KConn {
    w: Box<dyn AsyncWrite + Send + Sync + Unpin>,
    epoch: u64,
    subscribed: bool,
    last_info: Instant,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for KConn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

pub struct KActor {
    core: Arc<Core>,
    cfg: PrinterConfig,
    gcode_dir: PathBuf,
    tx: mpsc::Sender<Cmd>,
    rx: mpsc::Receiver<Cmd>,
    live: Live,
    live_tx: watch::Sender<Live>,
    conn: Option<KConn>,
    epoch: u64,
    want_connected: bool,
    next_connect: Instant,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    status: Status,
    job: Option<KJob>,
    last_status_event: Instant,
    last_kick: Instant,
    last_owner_check: Option<Instant>,
    /// A `FILAMENT_SWAP` marker seen on the console (its colour), waiting for print_stats to report the pause.
    swap_note: Option<Option<String>>,
}

pub fn spawn(core: Arc<Core>, cfg: PrinterConfig) -> PrinterHandle {
    let (tx, rx) = mpsc::channel(256);
    let live = Live {
        connection: "disconnected",
        state: "offline",
        error: None,
        heaters: BTreeMap::new(),
        firmware_name: None,
        capabilities: BTreeMap::new(),
        current_job: None,
        progress: None,
        toolhead: None,
        door_open: None,
        light: None,
        filament_swap: None,
    };
    let (live_tx, live_rx) = watch::channel(live.clone());
    let gcode_dir = cfg.gcode_dir(&core.cfg.data_dir);
    let actor = KActor {
        core,
        cfg,
        gcode_dir,
        tx: tx.clone(),
        rx,
        live,
        live_tx,
        conn: None,
        epoch: 0,
        want_connected: true,
        next_connect: Instant::now(),
        next_id: 1,
        pending: HashMap::new(),
        status: Status::default(),
        job: None,
        last_status_event: Instant::now(),
        last_kick: Instant::now(),
        last_owner_check: None,
        swap_note: None,
    };
    tokio::spawn(actor.run());
    PrinterHandle { tx, live: live_rx }
}

type Io = (Box<dyn AsyncRead + Send + Sync + Unpin>, Box<dyn AsyncWrite + Send + Sync + Unpin>);

impl KActor {
    async fn run(mut self) {
        if let Err(e) = std::fs::create_dir_all(&self.gcode_dir) {
            warn!(printer = %self.cfg.id, "cannot create {}: {e}", self.gcode_dir.display());
        }
        self.remove_stale_files();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            self.publish_live();
            tokio::select! {
                cmd = self.rx.recv() => match cmd {
                    Some(c) => self.handle(c).await,
                    None => return,
                },
                _ = tick.tick() => self.on_tick().await,
            }
        }
    }

    /// Job copies left by an earlier run (uckprint restarted mid-print).
    fn remove_stale_files(&self) {
        if let Ok(rd) = std::fs::read_dir(&self.gcode_dir) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with("uckprint-") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    fn publish_live(&mut self) {
        if *self.live_tx.borrow() != self.live {
            let old = self.live_tx.borrow().clone();
            if old.connection != self.live.connection || old.state != self.live.state || old.error != self.live.error {
                self.core.events.publish(
                    "printer.state",
                    Some(&self.cfg.id),
                    json!({
                        "from": old.state, "to": self.live.state,
                        "connection": self.live.connection, "error": self.live.error,
                    }),
                );
            }
            self.live_tx.send_replace(self.live.clone());
        }
    }

    // ---- connection ---------------------------------------------------------------------------

    async fn open(&self) -> std::io::Result<Io> {
        let sock = self.cfg.klipper_socket.clone().unwrap_or_default();
        if sock == "sim" {
            let opts = crate::klipper_sim::SimOptions {
                gcode_dir: self.gcode_dir.clone(),
                line_delay: Duration::from_millis(self.cfg.sim_line_delay_ms),
            };
            let (r, w) = tokio::io::split(crate::klipper_sim::spawn(opts));
            return Ok((Box::new(r), Box::new(w)));
        }
        let s = tokio::net::UnixStream::connect(&sock).await?;
        let (r, w) = s.into_split();
        Ok((Box::new(r), Box::new(w)))
    }

    async fn connect(&mut self) {
        self.live.connection = "connecting";
        self.publish_live();
        match self.open().await {
            Ok((r, w)) => {
                self.epoch += 1;
                let epoch = self.epoch;
                let tx = self.tx.clone();
                let reader = tokio::spawn(async move {
                    let mut r = BufReader::new(r);
                    let mut buf = Vec::new();
                    loop {
                        buf.clear();
                        match r.read_until(ETX, &mut buf).await {
                            Ok(0) => {
                                let _ = tx.send(Cmd::Closed(epoch, "klippy closed the API socket".into())).await;
                                return;
                            }
                            Ok(_) => {
                                if buf.last() == Some(&ETX) {
                                    buf.pop();
                                }
                                let s = String::from_utf8_lossy(&buf).into_owned();
                                if !s.trim().is_empty() && tx.send(Cmd::Line(epoch, s)).await.is_err() {
                                    return;
                                }
                            }
                            Err(e) => {
                                let _ = tx.send(Cmd::Closed(epoch, e.to_string())).await;
                                return;
                            }
                        }
                    }
                });
                self.conn = Some(KConn { w, epoch, subscribed: false, last_info: Instant::now(), reader });
                self.pending.clear();
                self.status = Status::default();
                self.live.error = None;
                info!(printer = %self.cfg.id, socket = %self.cfg.endpoint(), "connected to klippy");
                self.request("info", json!({"client_info": {"program": "uckprint"}}), Pending::Info).await;
            }
            Err(e) => {
                self.live.connection = "error";
                self.live.state = "offline";
                self.live.error = Some(format!("cannot reach klippy at {}: {e}", self.cfg.endpoint()));
                self.next_connect = Instant::now() + Duration::from_secs(5);
                debug!(printer = %self.cfg.id, "klippy connect failed: {e}");
            }
        }
    }

    fn conn_lost(&mut self, why: &str) {
        if self.conn.take().is_none() {
            return;
        }
        warn!(printer = %self.cfg.id, "klippy connection lost: {why}");
        self.fail_job(&format!("connection to Klipper lost: {why}"));
        self.live.connection = "error";
        self.live.state = "offline";
        self.live.error = Some(why.to_string());
        self.live.heaters.clear();
        self.next_connect = Instant::now() + Duration::from_secs(5);
    }

    async fn request(&mut self, method: &str, params: Value, what: Pending) {
        let Some(c) = self.conn.as_mut() else { return };
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = serde_json::to_vec(&json!({"id": id, "method": method, "params": params})).unwrap();
        msg.push(ETX);
        if let Err(e) = c.w.write_all(&msg).await.and(c.w.flush().await) {
            self.conn_lost(&format!("write failed: {e}"));
            return;
        }
        self.pending.insert(id, what);
    }

    async fn script(&mut self, lines: &[String], what: Pending) {
        let script = lines.iter().filter_map(|l| gcode::command_of(l)).collect::<Vec<_>>().join("\n");
        if !script.is_empty() {
            self.request("gcode/script", json!({ "script": script }), what).await;
        }
    }

    fn ready(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| c.subscribed) && self.status.webhooks_state == "ready"
    }

    // ---- receiving ----------------------------------------------------------------------------

    async fn on_message(&mut self, text: &str) {
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            debug!(printer = %self.cfg.id, "unparseable message from klippy: {text}");
            return;
        };
        if let Some(line) = v.get("params").and_then(|p| p.get("response")).and_then(Value::as_str) {
            if let Some(rest) = line.trim().strip_prefix(SWAP_MARKER) {
                let c = rest.trim();
                self.swap_note = Some((!c.is_empty() && c != "none").then(|| c.to_string()));
            }
            self.core.events.publish("printer.console", Some(&self.cfg.id), json!({ "line": line }));
            return;
        }
        if let Some(st) = v.get("params").and_then(|p| p.get("status")) {
            self.status.merge(st);
            self.after_status().await;
            return;
        }
        let Some(id) = v.get("id").and_then(Value::as_u64) else { return };
        let Some(what) = self.pending.remove(&id) else { return };
        let err = v.get("error").map(|e| e["message"].as_str().unwrap_or("error").to_string());
        let result = v.get("result").cloned().unwrap_or(Value::Null);
        match what {
            Pending::Info => {
                if let Some(c) = self.conn.as_mut() {
                    c.last_info = Instant::now();
                }
                if let Some(ver) = result["software_version"].as_str() {
                    self.live.firmware_name = Some(format!("Klipper {ver}"));
                }
                let state = result["state"].as_str().unwrap_or("").to_string();
                self.status.webhooks_state = state.clone();
                self.status.webhooks_message = result["state_message"].as_str().unwrap_or("").to_string();
                if state == "ready" && !self.conn.as_ref().is_some_and(|c| c.subscribed) {
                    let objects: serde_json::Map<String, Value> =
                        OBJECTS.iter().map(|o| (o.to_string(), Value::Null)).collect();
                    let params = json!({"objects": objects, "response_template": {"uckprint": "status"}});
                    self.request("objects/subscribe", params, Pending::Subscribe).await;
                }
                self.after_status().await;
            }
            Pending::Subscribe => {
                if let Some(e) = err {
                    warn!(printer = %self.cfg.id, "objects/subscribe failed: {e}");
                    return;
                }
                if let Some(c) = self.conn.as_mut() {
                    c.subscribed = true;
                }
                if let Some(st) = result.get("status") {
                    self.status.merge(st);
                }
                info!(printer = %self.cfg.id, firmware = ?self.live.firmware_name, "klipper ready");
                let params = json!({"response_template": {"uckprint": "output"}});
                self.request("gcode/subscribe_output", params, Pending::Console).await;
                self.request("objects/list", json!({}), Pending::Objects).await;
                self.after_status().await;
            }
            Pending::Start(job_id) => match err {
                None => {
                    if let Some(j) = self.job.as_mut().filter(|j| j.id == job_id && j.phase == Phase::Starting) {
                        j.phase = Phase::Printing;
                        let _ = self.core.transition(&job_id, None, JobState::Printing, None, None);
                        info!(printer = %self.cfg.id, job = %job_id, "print started");
                    }
                }
                Some(e) => self.end_job(JobState::Failed, Some(&format!("Klipper refused the print: {e}")), None, None),
            },
            Pending::Action(what) => {
                if let Some(e) = err {
                    warn!(printer = %self.cfg.id, "{what} failed: {e}");
                    self.live.error = Some(format!("{what} failed: {e}"));
                }
            }
            Pending::Console => {
                if let Some(e) = err {
                    debug!(printer = %self.cfg.id, "console command failed: {e}");
                }
            }
            Pending::Objects => {
                let has = result["objects"].as_array().is_some_and(|v| {
                    v.iter().filter_map(Value::as_str).any(|o| o.eq_ignore_ascii_case("gcode_macro TIMELAPSE_FRAME"))
                });
                self.live.capabilities.insert(crate::timelapse::CAPABILITY.into(), has);
                let light = result["objects"]
                    .as_array()
                    .is_some_and(|v| v.iter().filter_map(Value::as_str).any(|o| o == LIGHT_OBJECT));
                self.live.capabilities.insert("light".into(), light);
                for (cap, obj) in
                    [("filament_swap_macro", "gcode_macro FILAMENT_SWAP"), ("m600_macro", "gcode_macro M600")]
                {
                    let has = result["objects"]
                        .as_array()
                        .is_some_and(|v| v.iter().filter_map(Value::as_str).any(|o| o.eq_ignore_ascii_case(obj)));
                    self.live.capabilities.insert(cap.into(), has);
                }
            }
        }
    }

    /// React to a status change: connection state, heaters and the running job.
    async fn after_status(&mut self) {
        let s = &self.status;
        if self.conn.is_none() {
            return;
        }
        let ready = self.ready();
        match s.webhooks_state.as_str() {
            "ready" if ready => {
                self.live.connection = "connected";
                self.live.error = None;
            }
            "shutdown" | "error" => {
                self.live.connection = "connected";
                self.live.state = "error";
                self.live.error = Some(format!("Klipper {}: {}", s.webhooks_state, s.webhooks_message.trim()));
                // The MCU has switched every heater off, and klippy stops updating its heater status: the last values
                // (e.g. still at temperature, with targets) would look live. Report none until klippy is ready again.
                self.live.heaters.clear();
            }
            _ => {
                self.live.connection = "connecting";
                self.live.state = "offline";
                if !s.webhooks_message.is_empty() {
                    self.live.error = Some(s.webhooks_message.trim().to_string());
                }
            }
        }
        if ready && s.webhooks_state == "ready" {
            self.live.heaters.insert("tool0".into(), HeaterStatus { actual: s.extruder.0, target: Some(s.extruder.1) });
            self.live.heaters.insert("bed".into(), HeaterStatus { actual: s.bed.0, target: Some(s.bed.1) });
            self.live.light = s.light;
        }
        if matches!(s.webhooks_state.as_str(), "shutdown" | "error") {
            let msg = format!("Klipper {}: {}", s.webhooks_state, s.webhooks_message.trim());
            self.fail_job(&msg);
            return;
        }
        if !ready {
            return;
        }
        self.follow_print_stats();
        self.live.state = match self.job.as_ref().map(|j| j.phase) {
            None if matches!(self.status.print_state.as_str(), "printing" | "paused") => "busy",
            None => "idle",
            Some(Phase::Starting | Phase::Printing | Phase::Resuming) => "printing",
            Some(Phase::Pausing) => "pausing",
            Some(Phase::Paused) => "paused",
            Some(Phase::Cancelling) => "cancelling",
        };
    }

    /// Drive the running job from print_stats (also catches pauses, resumes and cancels done on the printer).
    /// While a PAUSE/RESUME/CANCEL_PRINT of ours is on its way, the old state is ignored.
    fn follow_print_stats(&mut self) {
        enum Next {
            Paused(Option<&'static str>),
            Printing(Option<&'static str>),
            End(JobState, Option<String>, Option<String>, Option<String>),
        }
        let Some(j) = self.job.as_mut() else { return };
        let state = self.status.print_state.as_str();
        if self.status.print_filename == j.file_name && matches!(state, "printing" | "paused") {
            j.seen_printing = true;
        }
        if j.seen_printing && self.status.print_filename == j.file_name {
            j.max_pos = j.max_pos.max(self.status.file_position);
            j.max_progress = j.max_progress.max(self.status.progress);
        }
        if !j.seen_printing || j.phase == Phase::Starting {
            return;
        }
        let next = match (state, j.phase) {
            ("paused", Phase::Printing) => Next::Paused(Some("printer")),
            ("paused", Phase::Pausing) => Next::Paused(None),
            ("printing", Phase::Paused) => Next::Printing(Some("printer")),
            ("printing", Phase::Resuming) => Next::Printing(None),
            ("complete", _) => Next::End(JobState::Completed, None, None, None),
            ("cancelled" | "standby", _) => {
                let (by, reason) =
                    j.cancel.clone().unwrap_or(("printer".into(), Some("cancelled on the printer".into())));
                Next::End(JobState::Cancelled, None, Some(by), reason)
            }
            ("error", _) => {
                let msg = format!("Klipper reported an error: {}", self.status.print_message);
                Next::End(JobState::Failed, Some(msg), None, None)
            }
            _ => return,
        };
        let id = j.id.clone();
        match next {
            Next::Paused(by) => {
                j.phase = Phase::Paused;
                // A pause from the printer right after the FILAMENT_SWAP marker is that swap.
                let swap = match (by, self.swap_note.take()) {
                    (Some(_), Some(color)) => {
                        j.swaps += 1;
                        Some(crate::model::FilamentSwap { color, index: j.swaps, count: j.swap_total })
                    }
                    _ => None,
                };
                let p = self.progress();
                let _ = self.core.db.set_progress(&id, &p);
                self.live.progress = Some(p);
                let reason = swap.as_ref().map(crate::printer::swap_reason);
                let _ = self.core.transition(&id, None, JobState::Paused, by, reason.as_deref());
                if let Some(s) = &swap {
                    self.core.events.publish(
                        "job.filament_swap",
                        Some(&self.cfg.id),
                        json!({ "job_id": id, "filament_swap": s }),
                    );
                }
                self.live.filament_swap = swap;
            }
            Next::Printing(by) => {
                j.phase = Phase::Printing;
                self.live.filament_swap = None;
                if by.is_some() {
                    let _ = self.core.transition(&id, None, JobState::Printing, by, None);
                }
            }
            Next::End(to, err, by, reason) => self.end_job(to, err.as_deref(), by.as_deref(), reason.as_deref()),
        }
    }

    fn progress(&self) -> Progress {
        let s = &self.status;
        let Some(j) = self.job.as_ref() else { return Progress::default() };
        let (pct, elapsed) = if j.seen_printing {
            (s.progress.max(j.max_progress).clamp(0.0, 1.0), s.print_duration as u64)
        } else {
            (0.0, 0)
        };
        let pos = if j.seen_printing { s.file_position.max(j.max_pos) } else { 0 };
        let passed = j.layers.partition_point(|(off, _)| *off <= pos);
        let layer = s.current_layer.or((passed > 0).then_some(passed as u32));
        let z = if passed > 0 { j.layers[passed - 1].1.or(s.z) } else { s.z };
        Progress {
            percent: (pct * 10000.0).round() / 100.0,
            bytes_sent: pos,
            elapsed_s: elapsed,
            remaining_s: remaining_estimate(pct, elapsed, j.estimate),
            layer,
            z_mm: z,
        }
    }

    // ---- timers -------------------------------------------------------------------------------

    fn check_owner(&mut self, now: Instant) {
        if self.last_owner_check.is_some_and(|t| now.duration_since(t) < Duration::from_secs(1)) {
            return;
        }
        self.last_owner_check = Some(now);
        let released = self.core.is_released(&self.cfg.id);
        if released && self.live.connection != "released" {
            if self.job.is_some() {
                return;
            }
            info!(printer = %self.cfg.id, "released: disconnecting from klippy");
            self.conn = None;
            self.live.connection = "released";
            self.live.state = "offline";
            self.live.error = None;
            self.live.heaters.clear();
        } else if !released && self.live.connection == "released" {
            self.live.connection = "disconnected";
            self.want_connected = true;
            self.next_connect = now;
        }
    }

    async fn on_tick(&mut self) {
        let now = Instant::now();
        self.check_owner(now);
        if self.live.connection == "released" {
            return;
        }
        if self.conn.is_none() {
            if self.want_connected && now >= self.next_connect {
                self.connect().await;
            }
            return;
        }
        // Until klippy is ready (e.g. the printer is off and the MCU is unreachable), ask again every 2 s.
        let waiting = self
            .conn
            .as_ref()
            .is_some_and(|c| !c.subscribed && now.duration_since(c.last_info) > Duration::from_secs(2));
        if waiting && !self.pending.values().any(|p| *p == Pending::Info) {
            if let Some(c) = self.conn.as_mut() {
                c.last_info = now;
            }
            self.request("info", json!({}), Pending::Info).await;
        }
        self.live.progress = self.job.as_ref().map(|_| self.progress());
        let every = if self.job.is_some() { 2 } else { 30 };
        if now.duration_since(self.last_status_event) >= Duration::from_secs(every) {
            self.last_status_event = now;
            let progress = self.live.progress.clone();
            if let Some(j) = self.job.as_ref().filter(|j| j.seen_printing)
                && let Some(p) = &progress
            {
                let _ = self.core.db.set_progress(&j.id, p);
                self.core.events.publish("job.progress", Some(&self.cfg.id), json!({"job_id": j.id, "progress": p}));
            }
            self.core.events.publish(
                "printer.status",
                Some(&self.cfg.id),
                json!({
                    "state": self.live.state, "connection": self.live.connection, "heaters": self.live.heaters,
                    "current_job": self.live.current_job, "progress": progress,
                }),
            );
        }
        if now.duration_since(self.last_kick) >= Duration::from_secs(5) {
            self.try_start().await;
        }
    }

    // ---- jobs ---------------------------------------------------------------------------------

    async fn try_start(&mut self) {
        self.last_kick = Instant::now();
        if !self.ready() || self.job.is_some() || self.live.state != "idle" {
            return;
        }
        let core = self.core.clone();
        let pid = self.cfg.id.clone();
        let live = self.live.clone();
        let Some(job) = core.claim_next(&pid, |paused| live.gate(paused)) else { return };
        if crate::timelapse::is_timelapse(&job)
            && self.live.capabilities.get(crate::timelapse::CAPABILITY) != Some(&true)
        {
            core.fail_start(
                &job.id,
                "the G-code calls TIMELAPSE_FRAME, but this printer's Klipper config has no such macro",
            );
            return;
        }
        let src = core.data_path(&job.file_path);
        let file_name = format!("uckprint-{}.gcode", job.id);
        let dest = self.gcode_dir.join(&file_name);
        let d = dest.clone();
        let copied = tokio::task::spawn_blocking(move || copy_and_index(&src, &d)).await;
        let layers = match copied {
            Ok(Ok(l)) => l,
            Ok(Err(e)) => {
                core.fail_start(&job.id, &format!("cannot copy the G-code for Klipper: {e}"));
                return;
            }
            Err(e) => {
                core.fail_start(&job.id, &format!("cannot copy the G-code for Klipper: {e}"));
                return;
            }
        };
        self.live.state = "printing";
        self.live.current_job = Some(job.id.clone());
        self.job = Some(KJob {
            id: job.id.clone(),
            file: dest,
            file_name: file_name.clone(),
            phase: Phase::Starting,
            seen_printing: false,
            max_pos: 0,
            max_progress: 0.0,
            estimate: job.metadata.estimated_time_s,
            layers,
            cancel: None,
            swaps: 0,
            swap_total: job.metadata.filament_swaps,
        });
        self.script(&[format!("SDCARD_PRINT_FILE FILENAME=\"{file_name}\"")], Pending::Start(job.id.clone())).await;
    }

    fn end_job(&mut self, to: JobState, error: Option<&str>, by: Option<&str>, reason: Option<&str>) {
        let mut progress = self.progress();
        if to == JobState::Completed
            && let Some(j) = self.job.as_ref()
        {
            // The last status update may predate the end of the file.
            progress.bytes_sent = std::fs::metadata(&j.file).map(|m| m.len()).unwrap_or(progress.bytes_sent);
            if !j.layers.is_empty() {
                progress.layer = Some(j.layers.len() as u32);
                progress.z_mm = j.layers.last().and_then(|l| l.1).or(progress.z_mm);
            }
        }
        let Some(j) = self.job.take() else { return };
        let _ = std::fs::remove_file(&j.file);
        self.core.finish_job(&self.cfg.id, &j.id, progress, to, error, by, reason);
        info!(printer = %self.cfg.id, job = %j.id, "print {}", to.as_str());
        self.live.current_job = None;
        self.live.filament_swap = None;
        self.swap_note = None;
        self.live.progress = None;
        if self.live.connection == "connected" && self.live.state != "error" {
            self.live.state = "idle";
        }
    }

    fn fail_job(&mut self, why: &str) {
        if self.job.is_some() {
            self.end_job(JobState::Failed, Some(why), None, None);
        }
    }

    async fn job_action(
        &mut self,
        job_id: &str,
        action: JobAction,
        actor: &str,
        reason: Option<&str>,
    ) -> Result<(), ActErr> {
        let Some(j) = self.job.as_mut().filter(|j| j.id == job_id) else {
            return Err(conflict("conflict", "the job is not running on this printer"));
        };
        let core = self.core.clone();
        let (lines, what): (Vec<String>, &'static str) = match (action, j.phase) {
            (JobAction::Pause, Phase::Printing) => {
                j.phase = Phase::Pausing;
                let _ = core.transition(job_id, None, JobState::Pausing, Some(actor), reason);
                (std::iter::once("PAUSE".to_string()).chain(self.cfg.pause_gcode.iter().cloned()).collect(), "PAUSE")
            }
            (JobAction::Resume, Phase::Paused | Phase::Pausing) => {
                j.phase = Phase::Resuming;
                let _ = core.transition(job_id, None, JobState::Printing, Some(actor), reason);
                (self.cfg.resume_gcode.iter().cloned().chain(std::iter::once("RESUME".to_string())).collect(), "RESUME")
            }
            (
                JobAction::Cancel,
                Phase::Starting | Phase::Printing | Phase::Pausing | Phase::Paused | Phase::Resuming,
            ) => {
                j.phase = Phase::Cancelling;
                j.cancel = Some((actor.to_string(), reason.map(String::from)));
                let _ = core.transition(job_id, None, JobState::Cancelling, Some(actor), reason);
                (
                    std::iter::once("CANCEL_PRINT".to_string()).chain(self.cfg.cancel_gcode.iter().cloned()).collect(),
                    "CANCEL_PRINT",
                )
            }
            (a, p) => return Err(conflict("conflict", format!("cannot {a:?} while {p:?}").to_lowercase())),
        };
        self.script(&lines, Pending::Action(what)).await;
        self.after_status().await;
        Ok(())
    }

    // ---- commands -----------------------------------------------------------------------------

    fn require_ready(&self, allow_printing: bool) -> Result<(), ActErr> {
        if !self.ready() {
            return Err(conflict("printer_offline", "Klipper is not ready"));
        }
        if !allow_printing && self.job.is_some() {
            return Err(conflict("printer_busy", "the printer is printing"));
        }
        Ok(())
    }

    async fn reply(&mut self, reply: Reply_, r: Result<Vec<String>, ActErr>) {
        match r {
            Ok(lines) => {
                self.script(&lines, Pending::Console).await;
                let _ = reply.send(Ok(()));
            }
            Err(e) => {
                let _ = reply.send(Err(e));
            }
        }
    }

    async fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Line(epoch, text) => {
                if self.conn.as_ref().is_some_and(|c| c.epoch == epoch) {
                    self.on_message(&text).await;
                }
            }
            Cmd::Closed(epoch, why) => {
                if self.conn.as_ref().is_some_and(|c| c.epoch == epoch) {
                    self.conn_lost(&why);
                }
            }
            Cmd::Kick => self.try_start().await,
            Cmd::Connect => {
                if self.live.connection == "released" {
                    return;
                }
                self.want_connected = true;
                self.next_connect = Instant::now();
                // After an emergency stop or MCU error klippy stays shut down until FIRMWARE_RESTART.
                if matches!(self.status.webhooks_state.as_str(), "shutdown" | "error") {
                    info!(printer = %self.cfg.id, "FIRMWARE_RESTART");
                    if let Some(c) = self.conn.as_mut() {
                        c.subscribed = false;
                    }
                    self.request("gcode/firmware_restart", json!({}), Pending::Action("FIRMWARE_RESTART")).await;
                }
            }
            Cmd::Disconnect(reply) => {
                if self.job.is_some() {
                    let _ = reply.send(Err(conflict("printer_busy", "cancel the running job first")));
                    return;
                }
                self.want_connected = false;
                self.conn = None;
                self.live.connection = "disconnected";
                self.live.state = "offline";
                self.live.heaters.clear();
                let _ = reply.send(Ok(()));
            }
            Cmd::Gcode { lines, while_printing, reply } => {
                if lines.iter().any(|l| gcode::command_of(l).is_some_and(|c| c.eq_ignore_ascii_case("M112"))) {
                    self.emergency_stop("gcode console").await;
                    let _ = reply.send(Ok(()));
                    return;
                }
                let r = self.require_ready(while_printing).map(|_| lines);
                self.reply(reply, r).await;
            }
            Cmd::Control { control, reply } => {
                // While a job is paused (e.g. at a filament swap), extruding to load and purge is allowed.
                let paused = self.job.as_ref().is_some_and(|j| j.phase == Phase::Paused);
                let allowed =
                    control.allowed_while_printing() || (paused && matches!(control, Control::Extrude { .. }));
                let r = self.require_ready(allowed).map(|_| match control {
                    Control::Cooldown => vec!["TURN_OFF_HEATERS".into()],
                    Control::Light { r, g, b } => {
                        let c = |v: f64| v.clamp(0.0, 1.0);
                        vec![format!("SET_LED LED=case_light RED={:.3} GREEN={:.3} BLUE={:.3}", c(r), c(g), c(b))]
                    }
                    c => c.gcode(),
                });
                self.reply(reply, r).await;
            }
            Cmd::JobAction { job_id, action, actor, reason, reply } => {
                let r = self.job_action(&job_id, action, &actor, reason.as_deref()).await;
                let _ = reply.send(r);
            }
            Cmd::EmergencyStop { actor } => self.emergency_stop(&actor).await,
        }
    }

    async fn emergency_stop(&mut self, actor: &str) {
        warn!(printer = %self.cfg.id, "emergency stop");
        self.request("emergency_stop", json!({}), Pending::Action("emergency_stop")).await;
        // klippy is shut down from here on (its status update may not have arrived yet).
        self.status.webhooks_state = "shutdown".into();
        self.status.webhooks_message = "emergency stop".into();
        if self.job.is_some() {
            self.end_job(JobState::Failed, Some("emergency stop"), Some(actor), Some("emergency stop"));
        }
        self.live.state = "error";
        self.live.error = Some("emergency stop: connect to restart the firmware (FIRMWARE_RESTART)".into());
    }
}

/// Copy a job's G-code for klippy and record where each layer starts.
fn copy_and_index(src: &std::path::Path, dest: &std::path::Path) -> std::io::Result<Vec<(u64, Option<f64>)>> {
    use std::io::{BufRead, Write};
    let mut r = std::io::BufReader::with_capacity(256 * 1024, std::fs::File::open(src)?);
    let tmp = dest.with_extension("part");
    let mut w = std::io::BufWriter::with_capacity(256 * 1024, std::fs::File::create(&tmp)?);
    let mut layers: Vec<(u64, Option<f64>)> = Vec::new();
    let mut offset = 0u64;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = r.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        let t = String::from_utf8_lossy(&line);
        let t = t.trim();
        if t == ";LAYER_CHANGE" {
            layers.push((offset, None));
        } else if let Some(z) = t.strip_prefix(";Z:")
            && let Some(last) = layers.last_mut()
            && last.1.is_none()
        {
            last.1 = z.trim().parse().ok();
        }
        w.write_all(&line)?;
        offset += n as u64;
    }
    w.flush()?;
    drop(w);
    std::fs::rename(&tmp, dest)?;
    Ok(layers)
}
