//! CNC (Snapmaker spindle) safety sequences: where the job's tool is while streaming, and the G-code that lifts it
//! clear before the spindle stops and brings it back only once the spindle is running again.
//!
//! Firmware facts (Snapmaker2-Controller `snapmaker/src/gcode/M3-M5.cpp`, `module/toolhead_cnc.cpp`): `M3`/`M5`
//! wait for the planner to empty (`planner.synchronize()`), then send the CAN speed command and return at once, so
//! there is no wait for spin-up. The 50 W module takes `M3 P<percent>`; `S` alone is ignored (it keeps the previous
//! power).
use crate::gcode::{code_of, word};

/// Modal state of the job's own G-code, in its coordinates (relative to the work origin).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Motion {
    /// Last commanded position; None until the G-code sets that axis.
    pub pos: [Option<f64>; 3],
    pub absolute: bool,
    /// Last `F` word (mm/min).
    pub feed: Option<f64>,
    /// Extruder position as the G-code sees it, and whether E is absolute (`M82`, or `G90` in Marlin) or relative.
    pub e: Option<f64>,
    pub absolute_e: bool,
}

impl Default for Motion {
    fn default() -> Self {
        Motion { pos: [None; 3], absolute: true, feed: None, e: None, absolute_e: true }
    }
}

impl Motion {
    /// Follow one command line (already stripped of comments).
    pub fn update(&mut self, cmd: &str) {
        match code_of(cmd).as_str() {
            // Marlin: G90/G91 set the E mode too
            "G90" => (self.absolute, self.absolute_e) = (true, true),
            "G91" => (self.absolute, self.absolute_e) = (false, false),
            "M82" => self.absolute_e = true,
            "M83" => self.absolute_e = false,
            "G92" => {
                for (i, l) in ['X', 'Y', 'Z'].into_iter().enumerate() {
                    if let Some(v) = word(cmd, l) {
                        self.pos[i] = Some(v);
                    }
                }
                if let Some(v) = word(cmd, 'E') {
                    self.e = Some(v);
                }
            }
            "G0" | "G1" | "G2" | "G3" => {
                for (i, l) in ['X', 'Y', 'Z'].into_iter().enumerate() {
                    if let Some(v) = word(cmd, l) {
                        self.pos[i] = if self.absolute { Some(v) } else { self.pos[i].map(|p| p + v) };
                    }
                }
                if let Some(f) = word(cmd, 'F') {
                    self.feed = Some(f);
                }
                if let Some(v) = word(cmd, 'E') {
                    self.e = if self.absolute_e { Some(v) } else { self.e.map(|e| e + v) };
                }
            }
            _ => {}
        }
    }
}

fn num(v: f64) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.into() }
}

/// Lift to the job's clearance height (its highest Z), or stay if already higher. Sent before `M5`, so the bit
/// leaves the cut while it still spins. Empty when neither height is known.
pub fn lift(m: &Motion, clearance_z: Option<f64>) -> Vec<String> {
    let target = match (m.pos[2], clearance_z) {
        (Some(z), Some(c)) if z >= c => return vec![],
        (_, Some(c)) => c,
        (_, None) => return vec![],
    };
    vec!["G90".into(), format!("G0 Z{}", num(target))]
}

/// Restore the spindle, wait for it to reach speed, go back down to the paused height at `plunge_feed`, and restore
/// the job's feed and distance mode. `extra` (the tool's `resume_gcode`) goes first.
pub fn resume(m: &Motion, spindle: Option<&str>, extra: &[String], spinup_ms: u64, plunge_feed: f64) -> Vec<String> {
    let mut g: Vec<String> = vec!["G90".into()];
    g.extend(extra.iter().cloned());
    if let Some(s) = spindle {
        g.push(s.to_string());
        if spinup_ms > 0 {
            g.push(format!("G4 P{spinup_ms}"));
        }
    }
    if let Some(z) = m.pos[2] {
        g.push(format!("G1 Z{} F{}", num(z), num(plunge_feed)));
    }
    if let Some(f) = m.feed {
        g.push(format!("G1 F{}", num(f)));
    }
    if !m.absolute {
        g.push("G91".into());
    }
    g
}

/// After a filament swap (manual extrusion with `M83` at its own feed): put back the job's E mode, E position and
/// feed so its next move extrudes as written.
pub fn restore_extrusion(m: &Motion) -> Vec<String> {
    let mut g = vec![if m.absolute_e { "M82".to_string() } else { "M83".to_string() }];
    if m.absolute_e {
        g.push(format!("G92 E{}", num(m.e.unwrap_or(0.0))));
    }
    if let Some(f) = m.feed {
        g.push(format!("G1 F{}", num(f)));
    }
    g
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lines: &[&str]) -> Motion {
        let mut m = Motion::default();
        for l in lines {
            m.update(l);
        }
        m
    }

    #[test]
    fn tracks_position() {
        let m = run(&["G90", "G0 Z5", "G0 X10 Y20", "G1 Z-1.5 F200", "G1 X30 F800"]);
        assert_eq!(m.pos, [Some(30.0), Some(20.0), Some(-1.5)]);
        assert_eq!(m.feed, Some(800.0));
        let m = run(&["G92 X0 Y0 Z0", "G91", "G1 Z-2", "G1 X5"]);
        assert_eq!(m.pos, [Some(5.0), Some(0.0), Some(-2.0)]);
        assert!(!m.absolute);
        // relative moves before the position is known stay unknown
        assert_eq!(run(&["G91", "G1 Z1"]).pos[2], None);
    }

    #[test]
    fn extrusion() {
        let m = run(&["M82", "G92 E0", "G1 X10 E1.5 F1200", "G1 X20 E3.25"]);
        assert_eq!(restore_extrusion(&m), ["M82", "G92 E3.25", "G1 F1200"]);
        let m = run(&["M83", "G1 X10 E1.5 F900"]);
        assert_eq!(restore_extrusion(&m), ["M83", "G1 F900"]);
    }

    #[test]
    fn lift_and_resume() {
        let m = run(&["G0 Z5", "G1 Z-1.5 F200", "G1 X30 F800"]);
        assert_eq!(lift(&m, Some(5.0)), ["G90", "G0 Z5"]);
        assert!(lift(&run(&["G0 Z8"]), Some(5.0)).is_empty());
        assert_eq!(lift(&Motion::default(), Some(5.0)), ["G90", "G0 Z5"]);
        assert!(lift(&m, None).is_empty());
        assert_eq!(
            resume(&m, Some("M3 P80"), &[], 4000, 150.0),
            ["G90", "M3 P80", "G4 P4000", "G1 Z-1.5 F150", "G1 F800"]
        );
        let rel = run(&["G0 Z5", "G91", "G1 Z-6.5 F100"]);
        assert_eq!(resume(&rel, None, &[], 4000, 150.0), ["G90", "G1 Z-1.5 F150", "G1 F100", "G91"]);
    }
}
