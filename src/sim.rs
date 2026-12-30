//! A simulated Marlin printer on an in-memory pipe (`port = "sim"`), for development and integration tests.
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

use crate::marlin::checksum;

#[derive(Debug, Clone, Default)]
pub struct SimOptions {
    pub line_delay: Duration,
    /// Corrupt (reject with a resend) every Nth numbered line.
    pub resend_every: Option<u64>,
    /// Swallow the numbered line with this number once, without any reply (a line lost on the wire).
    pub drop_line: Option<u64>,
    /// Firmware name reported by M115.
    pub firmware: Option<String>,
    /// Snapmaker toolhead name answered to M1006 (`3DP`, `10W LASER`, `CNC`); None: M1006 is unknown.
    pub toolhead: Option<String>,
    /// Snapmaker enclosure door (Some(open)); None: no enclosure.
    pub enclosure_open: Option<bool>,
}

struct Heater {
    actual: f64,
    target: f64,
}

impl Heater {
    fn step(&mut self) {
        let d = self.target.max(20.0) - self.actual;
        self.actual += d.clamp(-10.0, 10.0);
    }
}

/// Spawn the simulator; returns the host side of the pipe.
pub fn spawn(opts: SimOptions) -> DuplexStream {
    let (host, dev) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let _ = run(dev, opts).await;
    });
    host
}

async fn run(dev: DuplexStream, opts: SimOptions) -> std::io::Result<()> {
    let (r, mut w) = tokio::io::split(dev);
    let mut lines = BufReader::new(r).lines();
    let mut tool = Heater { actual: 21.0, target: 0.0 };
    let mut bed = Heater { actual: 20.0, target: 0.0 };
    let mut last_n: u64 = 0;
    let mut received: u64 = 0;
    let mut dropped = false;
    let mut autoreport: Option<Duration> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut next_report = tokio::time::Instant::now();
    let mut halted = false;
    let mut laser_on = false;
    let mut laser_power = 0.0f64;
    let mut door_check = false;
    // CNC module: where the bit is, whether the spindle has had a dwell since it started, and how many unsafe
    // moments (spindle stopped below Z0, or a plunge below Z0 without a running, settled spindle) were seen.
    let cnc = opts.toolhead.as_deref().is_some_and(|t| t.contains("CNC"));
    let mut motion = crate::cnc::Motion::default();
    let mut settled = true;
    let mut unsafe_events = 0u32;
    w.write_all(b"start\necho: uckprint simulated Marlin\n").await?;

    let temps = |t: &Heater, b: &Heater| {
        format!("T:{:.1} /{:.1} B:{:.1} /{:.1} @:0 B@:0", t.actual, t.target, b.actual, b.target)
    };

    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { return Ok(()) };
                let line = line.trim().to_string();
                if line.is_empty() { continue; }
                if halted { continue; }
                // Emergency parser: M112 works unnumbered and immediately.
                if line == "M112" || line.ends_with(" M112") || line.contains(" M112*") {
                    halted = true;
                    w.write_all(b"Error:Printer halted. kill() called!\n").await?;
                    continue;
                }
                let mut cmd = line.as_str();
                if let Some(rest) = line.strip_prefix('N') {
                    let Some((body, cs)) = line.rsplit_once('*') else {
                        w.write_all(format!("Error:No Checksum with line number, Last Line: {last_n}\nResend: {}\nok\n", last_n + 1).as_bytes()).await?;
                        continue;
                    };
                    let n: u64 = rest.split_whitespace().next().unwrap_or("").parse().unwrap_or(u64::MAX);
                    if opts.drop_line == Some(n) && !dropped {
                        dropped = true;
                        continue;
                    }
                    received += 1;
                    let corrupt = opts.resend_every.is_some_and(|k| received.is_multiple_of(k));
                    if corrupt || cs.parse::<u8>().ok() != Some(checksum(body)) {
                        w.write_all(format!("Error:checksum mismatch, Last Line: {last_n}\nResend: {}\nok\n", last_n + 1).as_bytes()).await?;
                        continue;
                    }
                    let c = body.split_once(' ').map(|x| x.1).unwrap_or("");
                    if c.starts_with("M110") {
                        last_n = n;
                        w.write_all(b"ok\n").await?;
                        continue;
                    }
                    if n != last_n + 1 {
                        if n <= last_n {
                            // duplicate of an already processed line: acknowledge and ignore
                            w.write_all(b"ok\n").await?;
                            continue;
                        }
                        w.write_all(format!("Error:Line Number is not Last Line Number+1, Last Line: {last_n}\nResend: {}\nok\n", last_n + 1).as_bytes()).await?;
                        continue;
                    }
                    last_n = n;
                    cmd = c;
                }
                let code = cmd.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
                let s = crate::gcode::word(cmd, 'S');
                if cnc {
                    let below = |m: &crate::cnc::Motion| m.pos[2].is_some_and(|z| z < -1e-6);
                    match code.as_str() {
                        "M3" | "M4" if !laser_on => settled = false,
                        "G4" => settled = true,
                        "M5" if laser_on && below(&motion) => unsafe_events += 1,
                        "G0" | "G1" | "G2" | "G3" => {
                            motion.update(cmd);
                            if below(&motion) && !(laser_on && settled) {
                                unsafe_events += 1;
                            }
                        }
                        _ => motion.update(cmd),
                    }
                }
                match code.as_str() {
                    "M105" => { w.write_all(format!("ok {}\n", temps(&tool, &bed)).as_bytes()).await?; }
                    "M115" => {
                        let fw = opts.firmware.clone().unwrap_or_else(|| "Marlin uckprint-sim".into());
                        w.write_all(format!("FIRMWARE_NAME:{fw} SOURCE_CODE_URL:github.com/ruckc/uckprint PROTOCOL_VERSION:1.0 MACHINE_TYPE:Simulated EXTRUDER_COUNT:1\nCap:AUTOREPORT_TEMP:1\nCap:EMERGENCY_PARSER:1\nok\n").as_bytes()).await?;
                    }
                    "M503" => {
                        w.write_all(b"echo:; Steps per unit:\necho:  M92 X80.00 Y80.00 Z400.00 E93.00\necho:; Z-Probe Offset (mm):\necho:  M851 X-44.00 Y-6.00 Z-1.85\nok\n").await?;
                    }
                    "M155" => {
                        autoreport = s.filter(|s| *s > 0.0).map(Duration::from_secs_f64);
                        w.write_all(b"ok\n").await?;
                    }
                    "M104" | "M109" => {
                        tool.target = s.unwrap_or(0.0);
                        if code == "M109" { tool.actual = tool.target.max(20.0); }
                        w.write_all(b"ok\n").await?;
                    }
                    "M140" | "M190" => {
                        bed.target = s.unwrap_or(0.0);
                        if code == "M190" { bed.actual = bed.target.max(20.0); }
                        w.write_all(b"ok\n").await?;
                    }
                    "M3" | "M4" => {
                        if let Some(p) = crate::gcode::word(cmd, 'P') { laser_power = p.clamp(0.0, 100.0); }
                        if let Some(s) = s { laser_power = (s.clamp(0.0, 255.0) * 100.0 / 255.0).round(); }
                        laser_on = true;
                        w.write_all(b"ok\n").await?;
                    }
                    "M5" => {
                        laser_on = false;
                        w.write_all(b"ok\n").await?;
                    }
                    "M1006" if opts.toolhead.is_some() => {
                        let th = opts.toolhead.clone().unwrap_or_default();
                        let mut r = format!("echo:Tool Head: {th}\n");
                        if th.ends_with("LASER") {
                            r += &format!("Current Status: {}\nCurrent Power: {laser_power}\nFocus Height: 12.00\n", if laser_on { "ON" } else { "OFF" });
                        }
                        if cnc {
                            let z = motion.pos[2].map(|z| format!("{z:.3}")).unwrap_or_else(|| "?".into());
                            r += &format!("echo:sim cnc spindle={} z={z} unsafe={unsafe_events}\n", if laser_on { "on" } else { "off" });
                        }
                        w.write_all(format!("{r}ok\n").as_bytes()).await?;
                    }
                    "M1010" => {
                        let r = match opts.enclosure_open {
                            None => "echo:Enclosure is not online.\n".to_string(),
                            Some(open) => {
                                if s == Some(1.0) { door_check = true; }
                                if s == Some(0.0) { door_check = false; }
                                format!("Enclosure online: On\nEnclosure door checking: {}\nEnclosure door: {}\n",
                                    if door_check { "On" } else { "Off" }, if open { "Open" } else { "Closed" })
                            }
                        };
                        w.write_all(format!("{r}ok\n").as_bytes()).await?;
                    }
                    "G28" | "G29" => {
                        w.write_all(b"echo:busy: processing\n").await?;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        w.write_all(b"ok\n").await?;
                    }
                    _ => {
                        if !opts.line_delay.is_zero() { tokio::time::sleep(opts.line_delay).await; }
                        w.write_all(b"ok\n").await?;
                    }
                }
            }
            _ = tick.tick() => {
                tool.step();
                bed.step();
                if let Some(iv) = autoreport
                    && tokio::time::Instant::now() >= next_report && !halted {
                        next_report = tokio::time::Instant::now() + iv;
                        w.write_all(format!(" {}\n", temps(&tool, &bed)).as_bytes()).await?;
                    }
            }
        }
    }
}
