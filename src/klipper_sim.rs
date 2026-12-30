//! A simulated klippy API server on an in-memory pipe (`klipper_socket = "sim"`), for development and tests.
//! Implements the subset uckprint uses: info, objects/subscribe, gcode/script (SDCARD_PRINT_FILE, PAUSE, RESUME,
//! CANCEL_PRINT, heater commands, M118, the TIMELAPSE_FRAME macro's output and dwell), objects/list, emergency_stop
//! and gcode/firmware_restart.
use std::{path::PathBuf, time::Duration};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, WriteHalf};

const ETX: u8 = 0x03;

#[derive(Debug, Clone)]
pub struct SimOptions {
    /// The `[virtual_sdcard] path`.
    pub gcode_dir: PathBuf,
    /// Time per G-code line while printing.
    pub line_delay: Duration,
}

struct Print {
    lines: Vec<String>,
    next: usize,
    offsets: Vec<u64>,
    size: u64,
}

struct State {
    webhooks: &'static str,
    message: String,
    print_state: &'static str,
    filename: String,
    print: Option<Print>,
    duration: f64,
    extruder: (f64, f64),
    bed: (f64, f64),
    z: f64,
    subscribed: bool,
    /// Console output waiting to be sent (gcode/subscribe_output).
    out: Vec<String>,
    output: bool,
    /// The print waits until then (the TIMELAPSE_FRAME macro's dwell).
    dwell_until: Option<tokio::time::Instant>,
    /// `[neopixel case_light]` colour.
    light: [f64; 3],
}

impl State {
    fn status(&self) -> Value {
        let (progress, pos, size) = match &self.print {
            Some(p) if p.size > 0 => {
                let pos = p.offsets.get(p.next).copied().unwrap_or(p.size);
                (pos as f64 / p.size as f64, pos, p.size)
            }
            _ => (0.0, 0, 0),
        };
        json!({
            "webhooks": {"state": self.webhooks, "state_message": self.message},
            "print_stats": {
                "state": self.print_state, "filename": self.filename, "message": "",
                "print_duration": self.duration, "total_duration": self.duration, "filament_used": 0.0,
                "info": {"current_layer": null, "total_layer": null},
            },
            "virtual_sdcard": {"progress": progress, "file_position": pos, "file_size": size, "is_active": self.print_state == "printing"},
            "pause_resume": {"is_paused": self.print_state == "paused"},
            "extruder": {"temperature": self.extruder.0, "target": self.extruder.1, "power": 0.0},
            "heater_bed": {"temperature": self.bed.0, "target": self.bed.1, "power": 0.0},
            "gcode_move": {"gcode_position": [0.0, 0.0, self.z, 0.0]},
            "neopixel case_light": {"color_data": [[self.light[0], self.light[1], self.light[2], 0.0]]},
        })
    }

    fn set_heater(&mut self, cmd: &str) {
        let code = cmd.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
        let s = crate::gcode::word(cmd, 'S').unwrap_or(0.0);
        match code.as_str() {
            "M104" | "M109" => self.extruder.1 = s,
            "M140" | "M190" => self.bed.1 = s,
            "TURN_OFF_HEATERS" => {
                self.extruder.1 = 0.0;
                self.bed.1 = 0.0;
            }
            "G1" | "G0" => {
                if let Some(z) = crate::gcode::word(cmd, 'Z') {
                    self.z = z;
                }
            }
            _ => {}
        }
    }

    /// Run one script line; Err is the message of a gcode error.
    fn run(&mut self, line: &str, opts: &SimOptions) -> Result<(), String> {
        let code = line.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
        if self.webhooks != "ready" {
            return Err(format!("Klipper is {}", self.webhooks));
        }
        match code.as_str() {
            "SDCARD_PRINT_FILE" => {
                if self.print_state == "printing" || self.print_state == "paused" {
                    return Err("SD busy".into());
                }
                let name = line.split_once("FILENAME=").map(|x| x.1.trim().trim_matches('"')).unwrap_or("");
                let text = std::fs::read_to_string(opts.gcode_dir.join(name))
                    .map_err(|e| format!("Unable to open file \"{name}\": {e}"))?;
                let mut offsets = Vec::new();
                let mut off = 0u64;
                let mut lines = Vec::new();
                for l in text.split_inclusive('\n') {
                    offsets.push(off);
                    off += l.len() as u64;
                    lines.push(l.trim().to_string());
                }
                self.print = Some(Print { lines, next: 0, offsets, size: off });
                self.filename = name.to_string();
                self.print_state = "printing";
                self.duration = 0.0;
            }
            "PAUSE" => {
                if self.print_state != "printing" {
                    return Err("Print already paused".into());
                }
                self.print_state = "paused";
            }
            "RESUME" => {
                if self.print_state != "paused" {
                    return Err("Print is not paused, resume aborted".into());
                }
                self.print_state = "printing";
            }
            "CANCEL_PRINT" => {
                self.print = None;
                self.print_state = "cancelled";
            }
            "M112" => self.shutdown("Shutdown due to M112 command"),
            "SET_LED" => {
                let word = |k: &str| {
                    line.split_whitespace().find_map(|w| w.strip_prefix(k)).and_then(|v| v.parse::<f64>().ok())
                };
                self.light = [word("RED=").unwrap_or(0.0), word("GREEN=").unwrap_or(0.0), word("BLUE=").unwrap_or(0.0)];
            }
            "TIMELAPSE_FRAME" => self.out.push(crate::timelapse::MARKER.into()),
            "M118" => self.out.push(format!("// {}", line.split_once(' ').map(|x| x.1).unwrap_or(""))),
            _ => self.set_heater(line),
        }
        Ok(())
    }

    fn shutdown(&mut self, why: &str) {
        self.webhooks = "shutdown";
        self.message = why.into();
        if self.print_state == "printing" || self.print_state == "paused" {
            self.print_state = "error";
        }
        self.print = None;
    }

    /// Advance the print by one line; true when something changed.
    fn step(&mut self) -> bool {
        if self.print_state != "printing" {
            return false;
        }
        if self.dwell_until.is_some_and(|t| tokio::time::Instant::now() < t) {
            return false;
        }
        let Some(p) = self.print.as_mut() else { return false };
        if p.next >= p.lines.len() {
            self.print = None;
            self.print_state = "complete";
            return true;
        }
        let line = p.lines[p.next].clone();
        p.next += 1;
        if let Some(cmd) = crate::gcode::command_of(&line) {
            if let Some(color) = crate::gcode::filament_swap(cmd) {
                // the FILAMENT_SWAP macro: RESPOND, then PAUSE
                self.out.push(format!("{} {}", crate::klipper::SWAP_MARKER, color.as_deref().unwrap_or("none")));
                self.print_state = "paused";
                return true;
            }
            if crate::gcode::code_of(cmd) == "TIMELAPSE_FRAME" {
                self.out.push(crate::timelapse::MARKER.into());
                self.dwell_until = Some(tokio::time::Instant::now() + Duration::from_millis(400));
            }
            self.set_heater(cmd);
        }
        true
    }
}

pub fn spawn(opts: SimOptions) -> DuplexStream {
    let (host, dev) = tokio::io::duplex(256 * 1024);
    tokio::spawn(async move {
        let _ = run(dev, opts).await;
    });
    host
}

async fn send(w: &mut WriteHalf<DuplexStream>, v: Value) -> std::io::Result<()> {
    let mut b = serde_json::to_vec(&v).unwrap();
    b.push(ETX);
    w.write_all(&b).await
}

async fn run(dev: DuplexStream, opts: SimOptions) -> std::io::Result<()> {
    let (r, mut w) = tokio::io::split(dev);
    let mut r = BufReader::new(r);
    let mut st = State {
        webhooks: "startup",
        message: "Printer is not ready".into(),
        print_state: "standby",
        filename: String::new(),
        print: None,
        duration: 0.0,
        extruder: (21.0, 0.0),
        bed: (20.0, 0.0),
        z: 0.0,
        subscribed: false,
        out: Vec::new(),
        output: false,
        dwell_until: None,
        light: [0.0; 3],
    };
    let started = tokio::time::Instant::now();
    let mut restart_at: Option<tokio::time::Instant> = None;
    let step = if opts.line_delay.is_zero() { Duration::from_millis(1) } else { opts.line_delay };
    let mut line_tick = tokio::time::interval(step);
    let mut report = tokio::time::interval(Duration::from_millis(100));
    let mut buf = Vec::new();
    loop {
        tokio::select! {
            n = r.read_until(ETX, &mut buf) => {
                if n? == 0 { return Ok(()); }
                if buf.last() == Some(&ETX) { buf.pop(); }
                let req: Value = serde_json::from_slice(&buf).unwrap_or(Value::Null);
                buf.clear();
                let id = req["id"].clone();
                let reply = match req["method"].as_str().unwrap_or("") {
                    "info" => json!({"id": id, "result": {
                        "state": st.webhooks, "state_message": st.message,
                        "software_version": "v0.14.0-sim", "hostname": "sim",
                    }}),
                    "objects/subscribe" => {
                        st.subscribed = true;
                        json!({"id": id, "result": {"status": st.status(), "eventtime": 0.0}})
                    }
                    "gcode/script" => {
                        let script = req["params"]["script"].as_str().unwrap_or("").to_string();
                        let mut res = Ok(());
                        for l in script.lines().filter(|l| !l.trim().is_empty()) {
                            res = st.run(l.trim(), &opts);
                            if res.is_err() { break; }
                        }
                        match res {
                            Ok(()) => json!({"id": id, "result": {}}),
                            Err(m) => json!({"id": id, "error": {"error": "WebRequestError", "message": m}}),
                        }
                    }
                    "objects/list" => json!({"id": id, "result": {"objects": [
                        "webhooks", "print_stats", "virtual_sdcard", "extruder", "heater_bed", "gcode_macro TIMELAPSE_FRAME", "neopixel case_light", "gcode_macro FILAMENT_SWAP", "gcode_macro M600",
                    ]}}),
                    "gcode/subscribe_output" => {
                        st.output = true;
                        json!({"id": id, "result": {}})
                    }
                    "emergency_stop" => {
                        st.shutdown("Shutdown due to webhooks request");
                        json!({"id": id, "result": {}})
                    }
                    "gcode/firmware_restart" => {
                        st.webhooks = "startup";
                        st.message = "Printer is not ready".into();
                        st.print_state = "standby";
                        st.subscribed = false;
                        restart_at = Some(tokio::time::Instant::now() + Duration::from_millis(300));
                        json!({"id": id, "result": {}})
                    }
                    m => json!({"id": id, "error": {"error": "WebRequestError", "message": format!("Invalid path {m}")}}),
                };
                if !id.is_null() { send(&mut w, reply).await?; }
                for line in std::mem::take(&mut st.out) {
                    if st.output {
                        send(&mut w, json!({"params": {"response": line}, "uckprint": "output"})).await?;
                    }
                }
            }
            _ = line_tick.tick() => {
                if st.webhooks == "startup" && restart_at.is_none() && started.elapsed() > Duration::from_millis(300) {
                    st.webhooks = "ready";
                    st.message = "Printer is ready".into();
                }
                if let Some(t) = restart_at && tokio::time::Instant::now() >= t {
                    restart_at = None;
                    st.webhooks = "ready";
                    st.message = "Printer is ready".into();
                }
                if st.step() {
                    st.duration += step.as_secs_f64();
                }
                for line in std::mem::take(&mut st.out) {
                    if st.output {
                        send(&mut w, json!({"params": {"response": line}, "uckprint": "output"})).await?;
                    }
                }
            }
            _ = report.tick() => {
                // heaters approach their targets
                for h in [&mut st.extruder, &mut st.bed] {
                    let d = h.1.max(20.0) - h.0;
                    h.0 += d.clamp(-5.0, 5.0);
                }
                if st.subscribed {
                    send(&mut w, json!({"params": {"status": st.status(), "eventtime": 0.0}, "uckprint": "status"})).await?;
                }
            }
        }
    }
}
