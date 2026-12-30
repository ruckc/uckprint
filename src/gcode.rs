//! G-code analysis: slicer header metadata, embedded thumbnails, build-volume check, and line preparation for
//! streaming.
use std::io::BufRead;

use base64::Engine;

use crate::{config::Volume, model::GcodeMetadata};

#[derive(Debug, Default)]
pub struct Analysis {
    pub metadata: GcodeMetadata,
    /// Largest embedded thumbnail: (width*height, mime, bytes).
    pub thumbnail: Option<(u64, &'static str, Vec<u8>)>,
    /// Bounding box of extrusion moves: (min, max).
    pub extrude_min: [f64; 3],
    pub extrude_max: [f64; 3],
    pub extrusion_moves: u64,
    pub command_lines: u64,
    /// Moves made while the laser/spindle is on (M3/M4 until M5).
    pub tool_on_moves: u64,
    /// Spindle/laser commands (M3, M4) seen.
    pub spindle_commands: u64,
    /// `M600` used (Klipper needs an `M600` macro as well as `FILAMENT_SWAP`).
    pub uses_m600: bool,
    /// Lowest and highest Z reached by any move once Z is known (for CNC: deepest cut, clearance height).
    pub z_range: Option<(f64, f64)>,
    /// First CNC safety problem found (see `analyze`); only enforced for CNC jobs.
    pub cnc_issue: Option<String>,
}

impl Analysis {
    /// Laser/CNC: first problem with the powered moves relative to the work area, if any. Coordinates are relative
    /// to the work origin set on the machine, so only the size of the job is checked.
    pub fn work_area_error(&self, x: f64, y: f64, tol: f64) -> Option<String> {
        let [x0, y0, x1, y1] = self.metadata.work_bounds_mm?;
        let (w, h) = (x1 - x0, y1 - y0);
        (w > x + tol || h > y + tol)
            .then(|| format!("the job is {w:.1} x {h:.1} mm, larger than the work area ({x:.0} x {y:.0} mm)"))
    }

    /// First problem with the extrusion moves relative to the build volume, if any.
    pub fn bounds_error(&self, v: &Volume, tol: f64) -> Option<String> {
        if self.extrusion_moves == 0 {
            return None;
        }
        let max = [v.x, v.y, v.z];
        for (i, axis) in ["X", "Y", "Z"].iter().enumerate() {
            if self.extrude_min[i] < -tol {
                return Some(format!("extrusion at {axis}={:.2} is below 0", self.extrude_min[i]));
            }
            if self.extrude_max[i] > max[i] + tol {
                return Some(format!(
                    "extrusion at {axis}={:.2} exceeds the build volume ({axis} max {:.0})",
                    self.extrude_max[i], max[i]
                ));
            }
        }
        None
    }
}

/// Parse a duration like `1d 2h 3m 4s` or `23m 52s`.
pub fn parse_duration(s: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut any = false;
    for part in s.split_whitespace() {
        let (num, unit) = part.split_at(part.find(|c: char| c.is_alphabetic())?);
        let n: f64 = num.parse().ok()?;
        total += (n * match unit {
            "d" => 86400.0,
            "h" => 3600.0,
            "m" => 60.0,
            "s" => 1.0,
            _ => return None,
        }) as u64;
        any = true;
    }
    any.then_some(total)
}

fn header_kv(comment: &str) -> Option<(&str, &str)> {
    // "; key = value" or "; key: value"
    let c = comment.trim_start_matches(';').trim();
    if let Some((k, v)) = c.split_once(" = ") {
        return Some((k.trim(), v.trim()));
    }
    c.split_once(": ").map(|(k, v)| (k.trim(), v.trim()))
}

fn first_of_list(v: &str) -> String {
    v.trim_matches('"').split([';', ',']).next().unwrap_or("").trim().trim_matches('"').to_string()
}

/// Strip comments and whitespace; `None` for lines with no command.
pub fn command_of(line: &str) -> Option<&str> {
    let code = match line.find(';') {
        Some(i) => &line[..i],
        None => line,
    };
    let code = code.trim();
    (!code.is_empty()).then_some(code)
}

/// A filament swap requested by the G-code: `FILAMENT_SWAP [COLOR=<name>]` or `M600`. Returns the colour (None for
/// `M600` or no `COLOR`), or None when `cmd` is not a swap.
pub fn filament_swap(cmd: &str) -> Option<Option<String>> {
    match code_of(cmd).as_str() {
        "M600" => Some(None),
        "FILAMENT_SWAP" => Some(cmd.split_whitespace().skip(1).find_map(|w| {
            let (k, v) = w.split_once('=')?;
            k.eq_ignore_ascii_case("COLOR").then(|| v.trim_matches('"').to_string()).filter(|v| !v.is_empty())
        })),
        _ => None,
    }
}

/// Value of a word like `X12.5` in a command.
pub fn word(cmd: &str, letter: char) -> Option<f64> {
    cmd.split_whitespace().skip(1).find_map(|w| {
        let mut ch = w.chars();
        (ch.next()?.eq_ignore_ascii_case(&letter)).then(|| ch.as_str().parse().ok()).flatten()
    })
}

pub fn code_of(cmd: &str) -> String {
    let first = cmd.split_whitespace().next().unwrap_or("");
    let first = first.to_ascii_uppercase();
    // normalise G01 -> G1
    if let Some(num) = first.get(1..).and_then(|n| n.parse::<u32>().ok()) {
        format!("{}{}", &first[..1], num)
    } else {
        first
    }
}

pub fn analyze(reader: impl BufRead) -> std::io::Result<Analysis> {
    let mut a = Analysis { extrude_min: [f64::MAX; 3], extrude_max: [f64::MIN; 3], ..Default::default() };
    let mut m = GcodeMetadata::default();
    let (mut abs_xyz, mut abs_e) = (true, true);
    let mut pos = [0.0f64; 3];
    let mut e = 0.0f64;
    let mut thumb: Option<(u64, &'static str, String)> = None;
    let mut first_line = true;
    let mut layer_changes = 0u32;
    let mut tool_on = false;
    // CNC: Z set yet, spindle has dwelt since it started, line number for messages.
    let (mut z_known, mut dwelt, mut lineno) = (false, true, 0u64);
    let mut cnc_issue: Option<String> = None;
    let mut issue = |n: u64, msg: &str| {
        if cnc_issue.is_none() {
            cnc_issue = Some(format!("line {n}: {msg}"));
        }
    };
    let (mut wmin, mut wmax) = ([f64::MAX; 2], [f64::MIN; 2]);

    for line in reader.lines() {
        let line = line?;
        lineno += 1;
        let t = line.trim();
        if first_line {
            first_line = false;
            if let Some(rest) = t.strip_prefix("; generated by ") {
                m.slicer = Some(rest.split(" on ").next().unwrap_or(rest).to_string());
            }
        }
        if let Some(cmt) = t.strip_prefix(';') {
            let c = cmt.trim();
            if let Some((_, mime, data)) = thumb.as_mut() {
                if c.starts_with("thumbnail") && c.ends_with(" end") || c == "thumbnail end" {
                    let (wh, mime, data) = thumb.take().unwrap();
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data.as_bytes())
                        && a.thumbnail.as_ref().is_none_or(|(b, _, _)| wh > *b)
                    {
                        a.thumbnail = Some((wh, mime, bytes));
                    }
                } else {
                    data.push_str(c);
                    let _ = mime;
                }
                continue;
            }
            // "; thumbnail begin 300x300 12345", "; thumbnail_JPG begin 300x300 123", "; thumbnail_QOI begin" (ignored)
            if let Some(rest) = c.strip_prefix("thumbnail") {
                let (kind, rest) = rest.split_once(" begin ").unwrap_or(("?", ""));
                let mime = match kind {
                    "" | "_PNG" => Some("image/png"),
                    "_JPG" => Some("image/jpeg"),
                    _ => None,
                };
                if let (Some(mime), Some(dims)) = (mime, rest.split_whitespace().next())
                    && let Some((w, h)) = dims.split_once('x')
                {
                    let wh = w.parse::<u64>().unwrap_or(0) * h.parse::<u64>().unwrap_or(0);
                    thumb = Some((wh, mime, String::new()));
                }
                continue;
            }
            if c == "LAYER_CHANGE" {
                layer_changes += 1;
                continue;
            }
            if let Some((k, v)) = header_kv(cmt) {
                match k {
                    "estimated printing time (normal mode)" | "estimated printing time" => {
                        m.estimated_time_s = m.estimated_time_s.or(parse_duration(v))
                    }
                    "total filament used [g]" => m.filament_used_g = v.parse().ok().or(m.filament_used_g),
                    "filament used [g]" => {
                        m.filament_used_g =
                            m.filament_used_g.or(v.split(',').map(|x| x.trim().parse::<f64>().ok()).sum())
                    }
                    "filament used [mm]" => {
                        m.filament_used_mm = v.split(',').map(|x| x.trim().parse::<f64>().ok()).sum()
                    }
                    "total layers count" | "total layer number" => m.layer_count = v.parse().ok(),
                    "max_z_height" => m.max_z_mm = v.parse().ok(),
                    "printer_model" => m.sliced_for = Some(v.trim_matches('"').to_string()),
                    "nozzle_diameter" => m.nozzle_diameter = Some(first_of_list(v)),
                    "filament_type" => m.filament_type = Some(first_of_list(v)),
                    "tool" => m.tool = Some(v.trim().to_ascii_lowercase()),
                    _ => {}
                }
            }
            continue;
        }
        let Some(cmd) = command_of(t) else { continue };
        a.command_lines += 1;
        match code_of(cmd).as_str() {
            "TIMELAPSE_FRAME" => *m.timelapse_frames.get_or_insert(0) += 1,
            c @ ("FILAMENT_SWAP" | "M600") => {
                *m.filament_swaps.get_or_insert(0) += 1;
                a.uses_m600 |= c == "M600";
            }
            "G90" => abs_xyz = true,
            "G91" => abs_xyz = false,
            "G53" => issue(lineno, "G53 machine coordinates are not allowed; use the work origin"),
            "G4" => dwelt = true,
            "M3" | "M4" => {
                a.spindle_commands += 1;
                if word(cmd, 'P').is_none() && word(cmd, 'S').is_some() {
                    issue(lineno, "spindle speed must be M3 P<percent>: the Snapmaker CNC module ignores S");
                }
                if !tool_on {
                    dwelt = false;
                }
                // M3 S0 / P0 leaves the output off; no S/P means "on at the current power".
                tool_on = !matches!(word(cmd, 'S').or(word(cmd, 'P')), Some(v) if v <= 0.0);
            }
            "M5" => {
                tool_on = false;
                dwelt = true;
            }
            "M82" => abs_e = true,
            "M83" => abs_e = false,
            "G92" => {
                for (i, l) in ['X', 'Y', 'Z'].iter().enumerate() {
                    if let Some(v) = word(cmd, *l) {
                        pos[i] = v;
                    }
                }
                if let Some(v) = word(cmd, 'E') {
                    e = v;
                }
            }
            "G28" => {
                issue(lineno, "G28 homes the machine and clears the work origin; CNC G-code must not home");
                // Homing: position becomes the home position; assume origin for the axes homed.
                let any = ['X', 'Y', 'Z'].iter().any(|l| cmd.to_ascii_uppercase().contains(*l));
                for (i, l) in ['X', 'Y', 'Z'].iter().enumerate() {
                    if !any || cmd.to_ascii_uppercase().contains(*l) {
                        pos[i] = 0.0;
                    }
                }
            }
            c @ ("G0" | "G1" | "G2" | "G3") => {
                let start = pos;
                for (i, l) in ['X', 'Y', 'Z'].iter().enumerate() {
                    if let Some(v) = word(cmd, *l) {
                        pos[i] = if abs_xyz { v } else { pos[i] + v };
                    }
                }
                let extrudes = match word(cmd, 'E') {
                    Some(v) if abs_e => {
                        let x = v > e + 1e-9;
                        e = v;
                        x
                    }
                    Some(v) => v > 1e-9,
                    None => false,
                };
                let moves_xy = start[0] != pos[0] || start[1] != pos[1] || c == "G2" || c == "G3";
                if word(cmd, 'Z').is_some() && (abs_xyz || z_known) {
                    z_known = true;
                }
                if z_known {
                    let (lo, hi) = a.z_range.unwrap_or((pos[2], pos[2]));
                    a.z_range = Some((lo.min(pos[2]).min(start[2]), hi.max(pos[2])));
                    if pos[2] < -1e-6 {
                        if !tool_on {
                            issue(lineno, "move below Z0 (into the stock) with the spindle off");
                        } else if !dwelt {
                            issue(
                                lineno,
                                "move below Z0 before a G4 dwell after the spindle started (it needs time to reach speed)",
                            );
                        }
                    }
                } else if moves_xy {
                    issue(lineno, "X/Y move before any move to a safe Z: lift first (e.g. G0 Z5)");
                }
                if tool_on && moves_xy {
                    a.tool_on_moves += 1;
                    for p in [start, pos] {
                        for i in 0..2 {
                            wmin[i] = wmin[i].min(p[i]);
                            wmax[i] = wmax[i].max(p[i]);
                        }
                    }
                }
                if extrudes && moves_xy {
                    a.extrusion_moves += 1;
                    for p in [start, pos] {
                        for i in 0..3 {
                            a.extrude_min[i] = a.extrude_min[i].min(p[i]);
                            a.extrude_max[i] = a.extrude_max[i].max(p[i]);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if m.layer_count.is_none() && layer_changes > 0 {
        m.layer_count = Some(layer_changes);
    }
    if m.max_z_mm.is_none() && a.extrusion_moves > 0 {
        m.max_z_mm = Some((a.extrude_max[2] * 1000.0).round() / 1000.0);
    }
    if a.extrusion_moves == 0 {
        a.extrude_min = [0.0; 3];
        a.extrude_max = [0.0; 3];
    }
    if a.tool_on_moves > 0 {
        let r = |v: f64| (v * 1000.0).round() / 1000.0;
        m.work_bounds_mm = Some([r(wmin[0]), r(wmin[1]), r(wmax[0]), r(wmax[1])]);
    }
    a.cnc_issue = cnc_issue;
    a.metadata = m;
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "; generated by OrcaSlicer 2.5.4 on 2026-12-22 at 10:00:00 UTC
; thumbnail begin 2x2 12
; iVBORw0KGgo=
; thumbnail end
; HEADER_BLOCK_START
; estimated printing time (normal mode) = 23m 52s
; total layer number: 100
; HEADER_BLOCK_END
M140 S60
M104 S210
G28
G90
M83
G1 Z0.2 F600
G1 X10 Y10 F3000 ; travel
;LAYER_CHANGE
;Z:0.2
G1 X20 Y10 E0.5
G1 X20 Y20 E0.5
G91
G1 Z5
G90
; filament used [mm] = 1234.50
; filament used [g] = 3.70
; total filament used [g] = 4.34
; max_z_height: 0.20
; CONFIG_BLOCK_START
; filament_type = PLA
; nozzle_diameter = 0.4
; printer_model = uckslice Ender 5 (Microswiss NG DD)
; CONFIG_BLOCK_END
";

    #[test]
    fn parses_orca() {
        let a = analyze(SAMPLE.as_bytes()).unwrap();
        let m = &a.metadata;
        assert_eq!(m.slicer.as_deref(), Some("OrcaSlicer 2.5.4"));
        assert_eq!(m.estimated_time_s, Some(23 * 60 + 52));
        assert_eq!(m.filament_used_g, Some(4.34));
        assert_eq!(m.filament_used_mm, Some(1234.5));
        assert_eq!(m.layer_count, Some(100));
        assert_eq!(m.max_z_mm, Some(0.2));
        assert_eq!(m.filament_type.as_deref(), Some("PLA"));
        assert_eq!(m.nozzle_diameter.as_deref(), Some("0.4"));
        assert_eq!(m.sliced_for.as_deref(), Some("uckslice Ender 5 (Microswiss NG DD)"));
        assert_eq!(a.extrusion_moves, 2);
        assert_eq!(a.extrude_max, [20.0, 20.0, 0.2]);
        assert_eq!(a.extrude_min, [10.0, 10.0, 0.2]);
        let (wh, mime, bytes) = a.thumbnail.unwrap();
        assert_eq!((wh, mime), (4, "image/png"));
        assert_eq!(&bytes[1..4], b"PNG");
        assert_eq!(a.command_lines, 12);
    }

    #[test]
    fn bounds() {
        let g = "G90\nM82\nG1 X0 Y0\nG1 X240 Y10 E1\n";
        let a = analyze(g.as_bytes()).unwrap();
        let v = Volume { x: 230.0, y: 225.0, z: 300.0 };
        assert!(a.bounds_error(&v, 1.0).unwrap().contains("X=240.00"));
        let v = Volume { x: 320.0, y: 350.0, z: 325.0 };
        assert!(a.bounds_error(&v, 1.0).is_none());
        // travel outside the volume is fine
        let a = analyze("G1 X500 Y500\n".as_bytes()).unwrap();
        assert!(a.bounds_error(&v, 1.0).is_none());
    }

    #[test]
    fn laser() {
        let g = ";uckslice laser\n;tool: laser\n;mode: vector\n;bounds: 5,5,105,55\nG21\nG90\nM5\n\
                 G0 X5 Y5\nM3 S128\nG1 X105 Y5 F1200\nG1 X105 Y55\nM5\nG0 X300 Y300\nM3 S0\nG1 X400 Y400\nM5\n";
        let a = analyze(g.as_bytes()).unwrap();
        assert_eq!(a.metadata.tool.as_deref(), Some("laser"));
        assert_eq!(a.tool_on_moves, 2);
        assert_eq!(a.spindle_commands, 2);
        assert_eq!(a.extrusion_moves, 0);
        assert_eq!(a.metadata.work_bounds_mm, Some([5.0, 5.0, 105.0, 55.0]));
        assert!(a.work_area_error(320.0, 350.0, 1.0).is_none());
        assert!(a.work_area_error(90.0, 350.0, 1.0).unwrap().contains("100.0 x 50.0"));
    }

    #[test]
    fn helpers() {
        assert_eq!(parse_duration("1d 2h 3m 4s"), Some(93784));
        assert_eq!(parse_duration("45s"), Some(45));
        assert_eq!(parse_duration(""), None);
        assert_eq!(command_of("  G1 X1 ; hi"), Some("G1 X1"));
        assert_eq!(command_of("; only comment"), None);
        assert_eq!(word("G1 X1.5 Y-2 E0.3", 'Y'), Some(-2.0));
        assert_eq!(code_of("g01 X1"), "G1");
        assert_eq!(filament_swap("FILAMENT_SWAP COLOR=water-blue"), Some(Some("water-blue".into())));
        assert_eq!(filament_swap("filament_swap"), Some(None));
        assert_eq!(filament_swap("M600"), Some(None));
        assert_eq!(filament_swap("M601"), None);
        let a = analyze("G1 X1\nFILAMENT_SWAP COLOR=red\nG1 X2\nM600\n".as_bytes()).unwrap();
        assert_eq!((a.metadata.filament_swaps, a.uses_m600), (Some(2), true));
    }

    #[test]
    fn cnc_checks() {
        let ok = ";tool: cnc\nG90\nG0 Z5\nG0 X10 Y10\nM3 P80\nG4 S3\nG1 Z-2 F200\nG1 X40 F800\nG0 Z5\nM5\n";
        let a = analyze(ok.as_bytes()).unwrap();
        assert_eq!(a.cnc_issue, None);
        assert_eq!(a.z_range, Some((-2.0, 5.0)));
        let issue = |g: String| analyze(g.as_bytes()).unwrap().cnc_issue.unwrap_or_default();
        assert!(issue(ok.replace("G0 X10", "G28\nG0 X10")).contains("G28"));
        assert!(issue(ok.replace("M3 P80", "M3 S12000")).contains("M3 P"));
        assert!(issue(ok.replace("G4 S3\n", "")).contains("G4"));
        assert!(issue(ok.replace("G0 Z5\nG0 X10 Y10", "G0 X10 Y10\nG0 Z5")).contains("safe Z"));
        assert!(issue(ok.replace("M3 P80\nG4 S3\n", "")).contains("spindle off"));
        assert!(issue(ok.replace("G1 X40", "G53 G0 X0\nG1 X40")).contains("G53"));
    }
}
