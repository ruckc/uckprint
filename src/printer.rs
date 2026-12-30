//! One actor task per printer: owns the serial connection, streams G-code (ping-pong, numbered lines with
//! checksums and resends), tracks temperatures and starts queued jobs when the start gate allows.
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use serde::Serialize;
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot, watch},
    time::Instant,
};
use tracing::{debug, info, warn};

use crate::{
    config::PrinterConfig,
    core::Core,
    gcode,
    marlin::{self, Reply},
    model::{JobState, Progress, Tool, Toolhead},
    queue::Gate,
    sim,
};

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HeaterStatus {
    pub actual: f64,
    pub target: Option<f64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Live {
    pub connection: &'static str,
    pub state: &'static str,
    pub error: Option<String>,
    pub heaters: BTreeMap<String, HeaterStatus>,
    pub firmware_name: Option<String>,
    pub capabilities: BTreeMap<String, bool>,
    pub current_job: Option<String>,
    /// Live progress of the running job (fresher than the stored copy).
    pub progress: Option<Progress>,
    /// Toolhead reported by the firmware (`detect_toolhead`).
    pub toolhead: Option<Toolhead>,
    /// Enclosure door state (`enclosure`); None until known.
    pub door_open: Option<bool>,
    /// Case light colour `[r, g, b]` (0.0-1.0), when the printer has one (Klipper `case_light`).
    pub light: Option<[f64; 3]>,
    /// The running job is paused at a filament swap from its G-code.
    pub filament_swap: Option<crate::model::FilamentSwap>,
}

impl Live {
    pub fn gate(&self, queue_paused: bool) -> Gate {
        Gate {
            online: self.connection == "connected",
            busy: self.current_job.is_some() || self.state != "idle",
            queue_paused,
            detected_tool: self.toolhead.as_ref().and_then(|t| t.tool),
            detected_laser_w: self.toolhead.as_ref().and_then(|t| t.laser_w),
            door_open: self.door_open == Some(true),
        }
    }
}

#[derive(Debug)]
pub struct ActErr {
    pub status: u16,
    pub code: &'static str,
    pub detail: String,
}

fn conflict(code: &'static str, detail: impl Into<String>) -> ActErr {
    ActErr { status: 409, code, detail: detail.into() }
}

pub type Reply_ = oneshot::Sender<Result<(), ActErr>>;

#[derive(Debug)]
pub enum Control {
    Home(Vec<char>),
    SetTemperature {
        heater: String,
        target: f64,
    },
    Cooldown,
    /// Relative jog in mm at `speed` mm/s.
    Move {
        x: Option<f64>,
        y: Option<f64>,
        z: Option<f64>,
        speed: f64,
    },
    /// Extrude (positive) or retract (negative) `length` mm at `speed` mm/s.
    Extrude {
        length: f64,
        speed: f64,
    },
    /// Part-cooling fan, 0.0 to 1.0.
    Fan(f64),
    MotorsOff,
    /// Case light colour, each channel 0.0 to 1.0 (all 0: off). Klipper: the `case_light` LED; Marlin: M150.
    Light {
        r: f64,
        g: f64,
        b: f64,
    },
    /// CNC: make the current position the work origin on these axes (`G92`).
    SetWorkOrigin(Vec<char>),
}

impl Control {
    /// Adjustments that are safe during a print (temperatures, fan); motion is refused then.
    pub fn allowed_while_printing(&self) -> bool {
        matches!(self, Control::SetTemperature { .. } | Control::Cooldown | Control::Fan(_) | Control::Light { .. })
    }

    /// The G-code for controls that are the same on Marlin and Klipper (all but cooldown).
    pub fn gcode(&self) -> Vec<String> {
        let f = |mm_s: f64| (mm_s * 60.0).round();
        match self {
            Control::Home(axes) => {
                let a: String = axes.iter().map(|a| format!(" {}", a.to_ascii_uppercase())).collect();
                vec![format!("G28{a}")]
            }
            Control::SetTemperature { heater, target } => {
                let code = if heater == "bed" { "M140" } else { "M104" };
                vec![format!("{code} S{target}")]
            }
            Control::Cooldown => vec!["M104 S0".into(), "M140 S0".into()],
            Control::Move { x, y, z, speed } => {
                let mut g = String::from("G1");
                for (axis, d) in [('X', x), ('Y', y), ('Z', z)] {
                    if let Some(d) = d {
                        g += &format!(" {axis}{d}");
                    }
                }
                g += &format!(" F{}", f(*speed));
                vec!["G91".into(), g, "G90".into()]
            }
            Control::Extrude { length, speed } => {
                vec!["M83".into(), format!("G1 E{length} F{}", f(*speed))]
            }
            Control::Fan(s) if *s <= 0.0 => vec!["M107".into()],
            Control::Fan(s) => vec![format!("M106 S{}", (s.min(1.0) * 255.0).round())],
            Control::MotorsOff => vec!["M84".into()],
            Control::Light { r, g, b } => {
                let c = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round();
                vec![format!("M150 R{} U{} B{}", c(*r), c(*g), c(*b))]
            }
            Control::SetWorkOrigin(axes) => {
                let a: String = axes.iter().map(|a| format!(" {}0", a.to_ascii_uppercase())).collect();
                vec![format!("G92{a}")]
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JobAction {
    Pause,
    Resume,
    Cancel,
}

pub enum Cmd {
    Kick,
    Connect,
    Disconnect(Reply_),
    Gcode { lines: Vec<String>, while_printing: bool, reply: Reply_ },
    Control { control: Control, reply: Reply_ },
    JobAction { job_id: String, action: JobAction, actor: String, reason: Option<String>, reply: Reply_ },
    EmergencyStop { actor: String },
    Line(u64, String),
    Closed(u64, String),
}

#[derive(Clone)]
pub struct PrinterHandle {
    pub tx: mpsc::Sender<Cmd>,
    pub live: watch::Receiver<Live>,
}

impl PrinterHandle {
    pub fn kick(&self) {
        let _ = self.tx.try_send(Cmd::Kick);
    }

    pub async fn call(&self, f: impl FnOnce(Reply_) -> Cmd) -> Result<(), ActErr> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(f(tx)).await.map_err(|_| ActErr {
            status: 500,
            code: "internal",
            detail: "printer task stopped".into(),
        })?;
        rx.await.map_err(|_| ActErr { status: 500, code: "internal", detail: "printer task stopped".into() })?
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Phase {
    Booting,
    Handshake,
    Ready,
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Kind {
    Job,
    Other,
    Handshake,
}

struct Conn {
    w: Box<dyn AsyncWrite + Send + Sync + Unpin>,
    epoch: u64,
    phase: Phase,
    opened: Instant,
    hs_step: u8,
    hs_attempts: u32,
    next_n: u64,
    history: VecDeque<(u64, String)>,
    inflight: Option<Kind>,
    resend_from: Option<u64>,
    prio: VecDeque<String>,
    last_rx: Instant,
    timeouts: u32,
    autoreport: bool,
    last_poll: Instant,
    last_door_poll: Instant,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum RunPhase {
    Printing,
    Pausing,
    Paused,
    Cancelling,
}

struct Running {
    id: String,
    lines: tokio::io::Lines<BufReader<tokio::fs::File>>,
    bytes: u64,
    total: u64,
    started: Instant,
    paused_since: Option<Instant>,
    paused_total: Duration,
    phase: RunPhase,
    eof: bool,
    layer: Option<u32>,
    z: Option<f64>,
    estimate: Option<u64>,
    last_saved: (Instant, f64),
    cancel: Option<(String, Option<String>)>,
    tool: Tool,
    /// Last `M3`/`M4` sent (repeated on resume); None after `M5`.
    spindle: Option<String>,
    /// CNC: where the job's own G-code has put the tool.
    motion: crate::cnc::Motion,
    /// CNC: the job's highest Z (`metadata.work_bounds_z_mm`), where pause and cancel lift to.
    clearance_z: Option<f64>,
    /// Filament swaps reached so far, and in the file.
    swaps: u32,
    swap_total: Option<u32>,
}

/// History reason for a pause at a filament swap.
pub fn swap_reason(s: &crate::model::FilamentSwap) -> String {
    match &s.color {
        Some(c) => format!("filament swap: {c}"),
        None => "filament swap".into(),
    }
}

impl Running {
    fn elapsed(&self) -> Duration {
        let paused = self.paused_total + self.paused_since.map(|p| p.elapsed()).unwrap_or_default();
        self.started.elapsed().saturating_sub(paused)
    }

    fn progress(&self) -> Progress {
        let pct = if self.total == 0 { 0.0 } else { (self.bytes as f64 / self.total as f64 * 100.0).min(100.0) };
        let elapsed = self.elapsed().as_secs();
        Progress {
            percent: (pct * 100.0).round() / 100.0,
            bytes_sent: self.bytes,
            elapsed_s: elapsed,
            remaining_s: remaining_estimate(pct / 100.0, elapsed, self.estimate),
            layer: self.layer,
            z_mm: self.z,
        }
    }
}

pub struct Actor {
    core: Arc<Core>,
    cfg: PrinterConfig,
    tx: mpsc::Sender<Cmd>,
    rx: mpsc::Receiver<Cmd>,
    live: Live,
    live_tx: watch::Sender<Live>,
    conn: Option<Conn>,
    epoch: u64,
    want_connected: bool,
    next_connect: Instant,
    job: Option<Running>,
    last_status_event: Instant,
    last_kick: Instant,
    last_owner_check: Option<Instant>,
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
    let actor = Actor {
        core,
        cfg,
        tx: tx.clone(),
        rx,
        live,
        live_tx,
        conn: None,
        epoch: 0,
        want_connected: true,
        next_connect: Instant::now(),
        job: None,
        last_status_event: Instant::now(),
        last_kick: Instant::now(),
        last_owner_check: None,
    };
    tokio::spawn(actor.run());
    PrinterHandle { tx, live: live_rx }
}

type Io = (Box<dyn AsyncRead + Send + Sync + Unpin>, Box<dyn AsyncWrite + Send + Sync + Unpin>);

impl Actor {
    async fn run(mut self) {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            if let Err(e) = self.pump().await {
                self.conn_lost(&format!("write failed: {e}"));
            }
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
        if self.cfg.port == "sim" {
            let opts = sim::SimOptions {
                line_delay: Duration::from_millis(self.cfg.sim_line_delay_ms),
                resend_every: self.cfg.sim_resend_every,
                drop_line: self.cfg.sim_drop_line,
                toolhead: self.cfg.sim_toolhead.clone(),
                enclosure_open: self.cfg.sim_enclosure.as_deref().map(|d| d == "open"),
                ..Default::default()
            };
            let (r, w) = tokio::io::split(sim::spawn(opts));
            return Ok((Box::new(r), Box::new(w)));
        }
        use tokio_serial::SerialPortBuilderExt;
        let port = tokio_serial::new(&self.cfg.port, self.cfg.baud)
            .timeout(Duration::from_secs(5))
            .open_native_async()
            .map_err(std::io::Error::other)?;
        let (r, w) = tokio::io::split(port);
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
                        match r.read_until(b'\n', &mut buf).await {
                            Ok(0) => {
                                let _ = tx.send(Cmd::Closed(epoch, "port closed".into())).await;
                                return;
                            }
                            Ok(_) => {
                                let s = String::from_utf8_lossy(&buf).trim().to_string();
                                if !s.is_empty() && tx.send(Cmd::Line(epoch, s)).await.is_err() {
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
                let now = Instant::now();
                self.conn = Some(Conn {
                    w,
                    epoch,
                    phase: Phase::Booting,
                    opened: now,
                    hs_step: 0,
                    hs_attempts: 0,
                    next_n: 1,
                    history: VecDeque::new(),
                    inflight: None,
                    resend_from: None,
                    prio: VecDeque::new(),
                    last_rx: now,
                    timeouts: 0,
                    autoreport: false,
                    last_poll: now,
                    last_door_poll: now,
                    reader,
                });
                self.live.error = None;
                info!(printer = %self.cfg.id, port = %self.cfg.port, "serial port opened");
            }
            Err(e) => {
                self.live.connection = "error";
                self.live.state = "offline";
                let msg = format!("cannot open {}: {e}", self.cfg.port);
                // Once per distinct failure (it retries every 10 s), so a missing port shows in the log.
                if self.live.error.as_deref() != Some(msg.as_str()) {
                    warn!(printer = %self.cfg.id, "{msg}; retrying every 10 s");
                }
                self.live.error = Some(msg);
                self.next_connect = Instant::now() + Duration::from_secs(10);
            }
        }
    }

    fn conn_lost(&mut self, why: &str) {
        if self.conn.take().is_none() {
            return;
        }
        warn!(printer = %self.cfg.id, "connection lost: {why}");
        self.fail_job(&format!("connection to the printer lost: {why}"));
        self.live.connection = "error";
        self.live.state = "offline";
        self.live.error = Some(why.to_string());
        self.live.heaters.clear();
        self.live.toolhead = None;
        self.live.door_open = None;
        self.next_connect = Instant::now() + Duration::from_secs(10);
    }

    async fn write_numbered(&mut self, cmd: &str, kind: Kind) -> std::io::Result<()> {
        let c = self.conn.as_mut().expect("connected");
        let n = c.next_n;
        c.next_n += 1;
        c.history.push_back((n, cmd.to_string()));
        while c.history.len() > 512 {
            c.history.pop_front();
        }
        let line = marlin::numbered(n, cmd);
        c.w.write_all(line.as_bytes()).await?;
        c.w.write_all(b"\n").await?;
        c.w.flush().await?;
        c.inflight = Some(kind);
        Ok(())
    }

    // ---- sending ------------------------------------------------------------------------------

    async fn pump(&mut self) -> std::io::Result<()> {
        loop {
            let Some(c) = self.conn.as_mut() else { return Ok(()) };
            if c.inflight.is_some() || c.phase == Phase::Booting {
                return Ok(());
            }
            if c.phase == Phase::Handshake {
                match c.hs_step {
                    0 => {
                        // M110 must itself be line 0.
                        c.next_n = 0;
                        c.history.clear();
                        c.resend_from = None;
                        c.hs_step = 1;
                        self.write_numbered("M110 N0", Kind::Handshake).await?;
                    }
                    2 => {
                        c.hs_step = 3;
                        self.write_numbered("M115", Kind::Handshake).await?;
                    }
                    _ => {}
                }
                return Ok(());
            }
            // resend requested by the firmware
            if let Some(n) = c.resend_from {
                let line = c.history.iter().find(|(k, _)| *k == n).map(|x| x.1.clone());
                match line {
                    Some(cmd) => {
                        c.resend_from = (n + 1 < c.next_n).then_some(n + 1);
                        let wire = marlin::numbered(n, &cmd);
                        c.w.write_all(wire.as_bytes()).await?;
                        c.w.write_all(b"\n").await?;
                        c.w.flush().await?;
                        c.inflight = Some(Kind::Other);
                        return Ok(());
                    }
                    None => {
                        warn!(printer = %self.cfg.id, "firmware asked to resend line {n}, which is no longer known");
                        c.resend_from = None;
                    }
                }
            }
            if let Some(cmd) = c.prio.pop_front() {
                return self.write_numbered(&cmd, Kind::Other).await;
            }
            let Some(j) = self.job.as_mut() else { return Ok(()) };
            match j.phase {
                RunPhase::Paused => return Ok(()),
                RunPhase::Pausing => {
                    j.phase = RunPhase::Paused;
                    j.paused_since = Some(Instant::now());
                    let id = j.id.clone();
                    let _ = self.core.db.set_progress(&id, &j.progress());
                    self.live.progress = Some(j.progress());
                    if j.tool.uses_spindle() {
                        if j.tool == Tool::Cnc {
                            // Out of the cut while the bit still spins, then stop it.
                            c.prio.extend(crate::cnc::lift(&j.motion, j.clearance_z));
                        }
                        c.prio.push_back("M5".into());
                        c.prio.extend(self.cfg.tool(j.tool).map(|t| t.pause_gcode.clone()).unwrap_or_default());
                        if self.cfg.detect_toolhead {
                            c.prio.push_back("M1006".into());
                        }
                    } else {
                        c.prio.extend(self.cfg.pause_gcode.iter().cloned());
                    }
                    self.live.state = "paused";
                    let _ = self.core.transition(&id, None, JobState::Paused, None, None);
                    continue;
                }
                RunPhase::Cancelling => {
                    if j.tool.uses_spindle() {
                        // end_job puts M5 (after the CNC lift) ahead of this.
                        c.prio.extend(self.cfg.tool(j.tool).map(|t| t.cancel_gcode.clone()).unwrap_or_default());
                    } else {
                        c.prio.extend(self.cfg.cancel_gcode.iter().cloned());
                    }
                    let (by, reason) = j.cancel.clone().unwrap_or(("unknown".into(), None));
                    self.end_job(JobState::Cancelled, None, Some(&by), reason.as_deref());
                    continue;
                }
                RunPhase::Printing => {
                    if j.eof {
                        self.end_job(JobState::Completed, None, None, None);
                        continue;
                    }
                    loop {
                        match j.lines.next_line().await {
                            Ok(Some(l)) => {
                                j.bytes += l.len() as u64 + 1;
                                let t = l.trim();
                                if t == ";LAYER_CHANGE" {
                                    j.layer = Some(j.layer.unwrap_or(0) + 1);
                                } else if let Some(z) = t.strip_prefix(";Z:") {
                                    j.z = z.trim().parse().ok();
                                }
                                if let Some(cmd) = gcode::command_of(&l) {
                                    let cmd = cmd.to_string();
                                    match gcode::code_of(&cmd).as_str() {
                                        "M3" | "M4" => j.spindle = Some(cmd.clone()),
                                        "M5" => j.spindle = None,
                                        _ => {}
                                    }
                                    if let Some(color) = gcode::filament_swap(&cmd)
                                        && j.tool == Tool::Fdm
                                    {
                                        // Not sent: Snapmaker's Marlin has no M600 (ADVANCED_PAUSE_FEATURE is off), so
                                        // uckprint pauses here itself. The G-code has already parked the head.
                                        j.swaps += 1;
                                        let swap =
                                            crate::model::FilamentSwap { color, index: j.swaps, count: j.swap_total };
                                        j.phase = RunPhase::Pausing;
                                        self.live.state = "pausing";
                                        let id = j.id.clone();
                                        let reason = swap_reason(&swap);
                                        let _ = self.core.transition(
                                            &id,
                                            None,
                                            JobState::Pausing,
                                            Some("printer"),
                                            Some(&reason),
                                        );
                                        self.core.events.publish(
                                            "job.filament_swap",
                                            Some(&self.cfg.id),
                                            json!({ "job_id": id, "filament_swap": swap }),
                                        );
                                        self.live.filament_swap = Some(swap);
                                        break;
                                    }
                                    j.motion.update(&cmd);
                                    return self.write_numbered(&cmd, Kind::Job).await;
                                }
                            }
                            Ok(None) => {
                                j.eof = true;
                                break;
                            }
                            Err(e) => {
                                let msg = format!("reading the G-code file failed: {e}");
                                self.end_job(JobState::Failed, Some(&msg), None, None);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    // ---- receiving ----------------------------------------------------------------------------

    fn on_line(&mut self, line: &str) {
        let Some(c) = self.conn.as_mut() else { return };
        c.last_rx = Instant::now();
        debug!(printer = %self.cfg.id, "<< {line}");
        if let Some(s) = marlin::parse_snapmaker(line) {
            self.on_snapmaker(s);
            return;
        }
        match marlin::parse_line(line) {
            Reply::Ok(temps) => {
                if let Some(t) = temps {
                    set_temps(&mut self.live, t);
                }
                c.timeouts = 0;
                if c.inflight.take() == Some(Kind::Handshake) {
                    if c.hs_step == 1 {
                        c.hs_step = 2;
                    } else if c.hs_step == 3 {
                        c.hs_step = 4;
                        c.phase = Phase::Ready;
                        if c.autoreport {
                            c.prio.push_back("M155 S2".into());
                        }
                        if self.cfg.detect_toolhead {
                            c.prio.push_back("M1006".into());
                        }
                        if self.cfg.enclosure {
                            c.prio.push_back("M1010".into());
                        }
                        c.prio.extend(self.cfg.connect_gcode.iter().cloned());
                        self.live.connection = "connected";
                        self.live.state = if self.job.is_some() { "printing" } else { "idle" };
                        self.live.error = None;
                        info!(printer = %self.cfg.id, firmware = ?self.live.firmware_name, "printer connected");
                    }
                }
            }
            Reply::Resend(n) => {
                debug!(printer = %self.cfg.id, "resend from {n}");
                c.resend_from = Some(n);
            }
            Reply::Busy => {}
            Reply::Temps(t) => set_temps(&mut self.live, t),
            Reply::Warning(w) => {
                debug!(printer = %self.cfg.id, "firmware: {w}");
                self.console(line);
            }
            Reply::Fatal(e) => {
                warn!(printer = %self.cfg.id, "firmware error: {e}");
                let msg = format!("firmware error: {e}");
                self.conn_lost(&msg);
                self.live.state = "error";
                self.want_connected = false;
            }
            Reply::Start => {
                if c.phase == Phase::Booting {
                    c.phase = Phase::Handshake;
                } else {
                    warn!(printer = %self.cfg.id, "printer reset");
                    c.phase = Phase::Handshake;
                    c.hs_step = 0;
                    c.inflight = None;
                    c.prio.clear();
                    self.live.connection = "connecting";
                    self.live.state = "offline";
                    self.fail_job("the printer reset during the print");
                }
            }
            Reply::Action(a) => {
                let a = a.split_whitespace().next().unwrap_or("").to_string();
                let action = match a.as_str() {
                    "pause" => Some(JobAction::Pause),
                    "resume" => Some(JobAction::Resume),
                    "cancel" => Some(JobAction::Cancel),
                    _ => None,
                };
                if let (Some(action), Some(id)) = (action, self.job.as_ref().map(|j| j.id.clone())) {
                    info!(printer = %self.cfg.id, "printer requested {a}");
                    let _ = self.job_action(
                        &id,
                        action,
                        "printer",
                        Some(&format!("requested by the printer (//action:{a})")),
                    );
                }
            }
            Reply::Firmware(f) => self.live.firmware_name = Some(marlin::firmware_name(&f)),
            Reply::Capability(k, v) => {
                if k == "AUTOREPORT_TEMP" {
                    c.autoreport = v;
                }
                self.live.capabilities.insert(k, v);
            }
            Reply::Other => self.console(line),
        }
    }

    /// Printer output that is not protocol traffic (e.g. M503 settings, echo: messages), for the console.
    fn console(&self, line: &str) {
        self.core.events.publish("printer.console", Some(&self.cfg.id), json!({ "line": line }));
    }

    fn on_snapmaker(&mut self, s: marlin::Snap) {
        use marlin::Snap;
        match s {
            Snap::ToolHead(name) => {
                let t = marlin::toolhead(&name);
                if self.live.toolhead.as_ref().map(|o| (&o.name, o.tool)) != Some((&t.name, t.tool)) {
                    info!(printer = %self.cfg.id, toolhead = %t.name, "toolhead detected");
                    self.core.events.publish("printer.toolhead", Some(&self.cfg.id), json!({ "toolhead": t }));
                }
                self.live.toolhead = Some(t);
            }
            Snap::OutputOn(on) => {
                if let Some(t) = self.live.toolhead.as_mut() {
                    t.output_on = Some(on);
                }
            }
            Snap::FocusHeight(h) => {
                if let Some(t) = self.live.toolhead.as_mut() {
                    t.focus_height_mm = Some(h);
                }
            }
            Snap::NoEnclosure => self.live.door_open = None,
            Snap::DoorOpen(open) => {
                let was = self.live.door_open.replace(open);
                if was != Some(open) {
                    self.core.events.publish("printer.enclosure", Some(&self.cfg.id), json!({ "door_open": open }));
                }
                let running = self.job.as_ref().filter(|j| j.tool.uses_spindle() && j.phase == RunPhase::Printing);
                if open && let Some(id) = running.map(|j| j.id.clone()) {
                    warn!(printer = %self.cfg.id, "enclosure door opened during a laser/CNC job: pausing");
                    let _ = self.job_action(&id, JobAction::Pause, "printer", Some("enclosure door opened"));
                }
            }
        }
    }

    // ---- timers -------------------------------------------------------------------------------

    /// Follow the persisted released/claimed state (set by the CLI or API).
    fn check_owner(&mut self, now: Instant) {
        if self.last_owner_check.is_some_and(|t| now.duration_since(t) < Duration::from_secs(1)) {
            return;
        }
        self.last_owner_check = Some(now);
        let released = self.core.is_released(&self.cfg.id);
        if released && self.live.connection != "released" {
            if self.job.is_some() {
                warn!(printer = %self.cfg.id, "release requested while printing; keeping the port until the job ends");
                return;
            }
            info!(printer = %self.cfg.id, "released: closing the serial port");
            self.conn = None;
            self.live.connection = "released";
            self.live.state = "offline";
            self.live.error = None;
            self.live.heaters.clear();
        } else if !released && self.live.connection == "released" {
            info!(printer = %self.cfg.id, "claimed: connecting");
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
        } else if let Some(c) = self.conn.as_mut() {
            match c.phase {
                Phase::Booting if now.duration_since(c.opened) > Duration::from_secs(2) => c.phase = Phase::Handshake,
                Phase::Handshake if c.inflight.is_some() && now.duration_since(c.last_rx) > Duration::from_secs(5) => {
                    c.hs_attempts += 1;
                    c.inflight = None;
                    c.hs_step = 0;
                    c.last_rx = now;
                    if c.hs_attempts >= 4 {
                        self.conn_lost("no reply from the printer (handshake)");
                        return;
                    }
                }
                Phase::Ready => {
                    let timeout = Duration::from_secs(self.cfg.comm_timeout_s);
                    if c.inflight.is_some() && now.duration_since(c.last_rx) > timeout {
                        c.timeouts += 1;
                        warn!(printer = %self.cfg.id, "no reply for {}s, assuming the ok was lost", timeout.as_secs());
                        c.inflight = None;
                        c.last_rx = now;
                        if c.timeouts >= 3 {
                            self.conn_lost("the printer stopped responding");
                            return;
                        }
                        // If the line itself was lost rather than its ok, the firmware only notices at the next
                        // numbered line (and asks for a resend). Send a harmless one now, so an idle printer
                        // (nothing else queued, e.g. with temperature autoreport) doesn't sit with a lost
                        // command such as M155 S2 until the next user command.
                        if !c.prio.iter().any(|p| p == "M105") {
                            c.prio.push_back("M105".into());
                        }
                    }
                    let spindle_job = self.job.as_ref().is_some_and(|j| j.tool.uses_spindle());
                    if self.cfg.enclosure
                        && (self.job.is_none() || spindle_job)
                        && now.duration_since(c.last_door_poll) > Duration::from_secs(5)
                        && !c.prio.iter().any(|p| p == "M1010")
                    {
                        c.last_door_poll = now;
                        c.prio.push_back("M1010".into());
                    }
                    let poll = if self.job.is_some() { 5 } else { 2 };
                    if !c.autoreport
                        && now.duration_since(c.last_poll) > Duration::from_secs(poll)
                        && !c.prio.iter().any(|p| p == "M105")
                    {
                        c.last_poll = now;
                        c.prio.push_back("M105".into());
                    }
                }
                _ => {}
            }
        }
        // progress
        self.live.progress = self.job.as_ref().map(|j| j.progress());
        if let Some(j) = self.job.as_mut() {
            let p = j.progress();
            if now.duration_since(j.last_saved.0) >= Duration::from_secs(5) && (p.percent - j.last_saved.1).abs() > 0.0
                || (p.percent - j.last_saved.1) >= 1.0
            {
                j.last_saved = (now, p.percent);
                let _ = self.core.db.set_progress(&j.id, &p);
                self.core.events.publish("job.progress", Some(&self.cfg.id), json!({"job_id": j.id, "progress": p}));
            }
        }
        let every = if self.job.is_some() { 2 } else { 30 };
        if now.duration_since(self.last_status_event) >= Duration::from_secs(every) {
            self.last_status_event = now;
            self.core.events.publish(
                "printer.status",
                Some(&self.cfg.id),
                json!({
                    "state": self.live.state, "connection": self.live.connection, "heaters": self.live.heaters,
                    "current_job": self.live.current_job,
                    "toolhead": self.live.toolhead, "door_open": self.live.door_open,
                    "progress": self.job.as_ref().map(|j| j.progress()),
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
        let ready = self.conn.as_ref().is_some_and(|c| c.phase == Phase::Ready);
        if !ready || self.job.is_some() || self.live.state != "idle" {
            return;
        }
        let core = self.core.clone();
        let pid = self.cfg.id.clone();
        let live = self.live.clone();
        let Some(job) = core.claim_next(&pid, |paused| live.gate(paused)) else { return };
        let job = &job;
        let file = match tokio::fs::File::open(core.data_path(&job.file_path)).await {
            Ok(f) => f,
            Err(e) => {
                core.fail_start(&job.id, &format!("G-code file missing: {e}"));
                return;
            }
        };
        let _ = core.transition(&job.id, None, JobState::Printing, None, None);
        if job.requirements.tool.uses_spindle()
            && let Some(c) = self.conn.as_mut()
        {
            c.prio.push_back("M5".into());
            if self.cfg.enclosure {
                // Let the firmware itself pause and cap laser power when the door opens.
                c.prio.push_back("M1010 S1".into());
            }
        }
        info!(printer = %pid, job = %job.id, "print started");
        self.live.state = "printing";
        self.live.current_job = Some(job.id.clone());
        self.job = Some(Running {
            id: job.id.clone(),
            lines: BufReader::with_capacity(64 * 1024, file).lines(),
            bytes: 0,
            total: job.file.size_bytes,
            started: Instant::now(),
            paused_since: None,
            paused_total: Duration::ZERO,
            phase: RunPhase::Printing,
            eof: false,
            layer: None,
            z: None,
            estimate: job.metadata.estimated_time_s,
            last_saved: (Instant::now(), 0.0),
            cancel: None,
            tool: job.requirements.tool,
            spindle: None,
            motion: crate::cnc::Motion::default(),
            clearance_z: job.metadata.work_bounds_z_mm.map(|b| b[1]),
            swaps: 0,
            swap_total: job.metadata.filament_swaps,
        });
    }

    fn end_job(&mut self, to: JobState, error: Option<&str>, by: Option<&str>, reason: Option<&str>) {
        let Some(j) = self.job.take() else { return };
        if j.tool.uses_spindle()
            && let Some(c) = self.conn.as_mut()
        {
            // Whatever the outcome, the laser/spindle goes off first; a CNC bit is lifted out of the work before that.
            c.prio.push_front("M5".into());
            if j.tool == Tool::Cnc {
                for l in crate::cnc::lift(&j.motion, j.clearance_z).into_iter().rev() {
                    c.prio.push_front(l);
                }
            }
            if self.cfg.detect_toolhead {
                c.prio.push_back("M1006".into());
            }
        }
        self.core.finish_job(&self.cfg.id, &j.id, j.progress(), to, error, by, reason);
        info!(printer = %self.cfg.id, job = %j.id, "print {}", to.as_str());
        self.live.current_job = None;
        self.live.filament_swap = None;
        self.live.progress = None;
        if self.live.connection == "connected" {
            self.live.state = "idle";
        }
    }

    fn fail_job(&mut self, why: &str) {
        if self.job.is_some() {
            self.end_job(JobState::Failed, Some(why), None, None);
        }
    }

    fn job_action(&mut self, job_id: &str, action: JobAction, actor: &str, reason: Option<&str>) -> Result<(), ActErr> {
        let Some(j) = self.job.as_mut().filter(|j| j.id == job_id) else {
            return Err(conflict("conflict", "the job is not running on this printer"));
        };
        let core = self.core.clone();
        if action == JobAction::Resume && j.tool.uses_spindle() && self.live.door_open == Some(true) {
            return Err(conflict("door_open", "close the enclosure door before resuming a laser/CNC job"));
        }
        match (action, j.phase) {
            (JobAction::Pause, RunPhase::Printing) => {
                j.phase = RunPhase::Pausing;
                self.live.state = "pausing";
                let _ = core.transition(job_id, None, JobState::Pausing, Some(actor), reason);
            }
            (JobAction::Resume, RunPhase::Paused) => {
                j.phase = RunPhase::Printing;
                if let Some(p) = j.paused_since.take() {
                    j.paused_total += p.elapsed();
                }
                if let Some(c) = self.conn.as_mut() {
                    if j.tool == Tool::Cnc {
                        let t = self.cfg.tool(Tool::Cnc).cloned().unwrap_or_default();
                        let s = j.spindle.as_deref();
                        let g = crate::cnc::resume(&j.motion, s, &t.resume_gcode, t.spinup_ms, t.plunge_feed_mm_min);
                        c.prio.extend(g);
                    } else if j.tool.uses_spindle() {
                        c.prio.extend(self.cfg.tool(j.tool).map(|t| t.resume_gcode.clone()).unwrap_or_default());
                        // The pause switched the laser/spindle off; restore the output the job last set.
                        c.prio.extend(j.spindle.clone());
                    } else {
                        c.prio.extend(self.cfg.resume_gcode.iter().cloned());
                        // Extruding by hand while paused (a filament swap) changed the E mode, position and feed.
                        c.prio.extend(crate::cnc::restore_extrusion(&j.motion));
                    }
                }
                self.live.filament_swap = None;
                self.live.state = "printing";
                let _ = core.transition(job_id, None, JobState::Printing, Some(actor), reason);
            }
            (JobAction::Resume, RunPhase::Pausing) => {
                j.phase = RunPhase::Printing;
                self.live.filament_swap = None;
                self.live.state = "printing";
                let _ = core.transition(job_id, None, JobState::Printing, Some(actor), reason);
            }
            (JobAction::Cancel, RunPhase::Printing | RunPhase::Pausing | RunPhase::Paused) => {
                j.phase = RunPhase::Cancelling;
                j.cancel = Some((actor.to_string(), reason.map(String::from)));
                self.live.state = "cancelling";
                let _ = core.transition(job_id, None, JobState::Cancelling, Some(actor), reason);
            }
            (a, p) => return Err(conflict("conflict", format!("cannot {a:?} while {p:?}").to_lowercase())),
        }
        Ok(())
    }

    // ---- commands -----------------------------------------------------------------------------

    fn require_ready(&self, allow_printing: bool) -> Result<(), ActErr> {
        if !self.conn.as_ref().is_some_and(|c| c.phase == Phase::Ready) {
            return Err(conflict("printer_offline", "the printer is not connected"));
        }
        if !allow_printing && self.job.is_some() {
            return Err(conflict("printer_busy", "the printer is printing"));
        }
        Ok(())
    }

    async fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Line(epoch, line) => {
                if self.conn.as_ref().is_some_and(|c| c.epoch == epoch) {
                    self.on_line(&line);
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
                if self.live.state == "error" && self.conn.is_none() {
                    self.live.state = "offline";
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
                let r = self.require_ready(while_printing).map(|_| {
                    let c = self.conn.as_mut().unwrap();
                    c.prio.extend(lines.iter().filter_map(|l| gcode::command_of(l)).map(String::from));
                });
                let _ = reply.send(r);
            }
            Cmd::Control { control, reply } => {
                // While an FDM job is paused (e.g. at a filament swap), extruding to load and purge is allowed.
                let paused_fdm = self.job.as_ref().is_some_and(|j| j.phase == RunPhase::Paused && j.tool == Tool::Fdm);
                let allowed =
                    control.allowed_while_printing() || (paused_fdm && matches!(control, Control::Extrude { .. }));
                let r = self.require_ready(allowed).map(|_| {
                    let c = self.conn.as_mut().unwrap();
                    c.prio.extend(control.gcode());
                });
                let _ = reply.send(r);
            }
            Cmd::JobAction { job_id, action, actor, reason, reply } => {
                let r = self.job_action(&job_id, action, &actor, reason.as_deref());
                let _ = reply.send(r);
            }
            Cmd::EmergencyStop { actor } => self.emergency_stop(&actor).await,
        }
    }

    async fn emergency_stop(&mut self, actor: &str) {
        warn!(printer = %self.cfg.id, "emergency stop");
        if let Some(c) = self.conn.as_mut() {
            let _ = c.w.write_all(b"M112\n").await;
            let _ = c.w.flush().await;
        }
        if self.job.is_some() {
            self.end_job(JobState::Failed, Some("emergency stop"), Some(actor), Some("emergency stop"));
        }
        self.conn = None;
        self.want_connected = false;
        self.live.connection = "disconnected";
        self.live.state = "error";
        self.live.error = Some("emergency stop: reset or power-cycle the printer, then connect".into());
        self.live.heaters.clear();
    }
}

/// Remaining seconds from the fraction done, time spent printing and the slicer estimate: the estimate early on,
/// the observed rate later.
pub fn remaining_estimate(p: f64, elapsed: u64, estimate: Option<u64>) -> Option<u64> {
    let observed = (p > 0.02).then_some(elapsed as f64 * (1.0 - p) / p);
    let est = estimate.map(|e| e as f64 * (1.0 - p));
    let remaining = match (est, observed) {
        (Some(e), Some(o)) => Some(e * (1.0 - p) + o * p),
        (Some(e), None) => Some(e),
        (None, Some(o)) if p > 0.05 => Some(o),
        _ => None,
    };
    remaining.map(|r| r.max(0.0).round() as u64)
}

pub fn set_temps(live: &mut Live, t: marlin::Temps) {
    for (k, (actual, target)) in t {
        live.heaters.insert(k, HeaterStatus { actual, target });
    }
}

#[cfg(test)]
mod control_tests {
    use super::Control;

    #[test]
    fn control_gcode() {
        let mv = Control::Move { x: Some(10.0), y: None, z: Some(-0.5), speed: 50.0 };
        assert_eq!(mv.gcode(), ["G91", "G1 X10 Z-0.5 F3000", "G90"]);
        assert_eq!(Control::Extrude { length: -2.5, speed: 5.0 }.gcode(), ["M83", "G1 E-2.5 F300"]);
        assert_eq!(Control::Fan(0.5).gcode(), ["M106 S128"]);
        assert_eq!(Control::Fan(0.0).gcode(), ["M107"]);
        assert_eq!(Control::Fan(1.0).gcode(), ["M106 S255"]);
        assert_eq!(Control::MotorsOff.gcode(), ["M84"]);
        assert_eq!(Control::Light { r: 1.0, g: 0.5, b: 0.0 }.gcode(), ["M150 R255 U128 B0"]);
        assert!(Control::Light { r: 0.0, g: 0.0, b: 0.0 }.allowed_while_printing());
        assert_eq!(Control::Home(vec!['x', 'y']).gcode(), ["G28 X Y"]);
        assert_eq!(Control::SetWorkOrigin(vec!['z']).gcode(), ["G92 Z0"]);
        assert!(!Control::SetWorkOrigin(vec!['z']).allowed_while_printing());
        assert!(Control::Fan(0.3).allowed_while_printing());
        assert!(!mv.allowed_while_printing());
        assert!(!Control::Extrude { length: 1.0, speed: 5.0 }.allowed_while_printing());
        assert!(!Control::MotorsOff.allowed_while_printing());
    }
}
