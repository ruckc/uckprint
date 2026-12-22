//! Marlin host protocol: line numbering/checksums and parsing of firmware replies.
use std::collections::BTreeMap;

pub fn checksum(s: &str) -> u8 {
    s.bytes().fold(0, |a, b| a ^ b)
}

/// `N<n> <cmd>*<checksum>`
pub fn numbered(n: u64, cmd: &str) -> String {
    let s = format!("N{n} {cmd}");
    let cs = checksum(&s);
    format!("{s}*{cs}")
}

/// heater name -> (actual, target)
pub type Temps = BTreeMap<String, (f64, Option<f64>)>;

#[derive(Debug, PartialEq)]
pub enum Reply {
    Ok(Option<Temps>),
    Resend(u64),
    Busy,
    Temps(Temps),
    /// Error that the protocol recovers from (followed by a Resend), or a harmless one.
    Warning(String),
    /// The firmware halted (kill, thermal runaway, ...).
    Fatal(String),
    /// The firmware (re)booted.
    Start,
    /// `//action:<name>` host action command.
    Action(String),
    Firmware(String),
    Capability(String, bool),
    Other,
}

fn heater_name(key: &str) -> Option<String> {
    match key {
        "T" | "T0" => Some("tool0".into()),
        "B" => Some("bed".into()),
        "C" => Some("chamber".into()),
        k if k.len() > 1 && k.starts_with('T') && k[1..].chars().all(|c| c.is_ascii_digit()) => {
            Some(format!("tool{}", &k[1..]))
        }
        _ => None,
    }
}

/// Parse ` T:210.0 /210.0 B:60.0 /60.0 @:0 B@:0`.
pub fn parse_temps(line: &str) -> Option<Temps> {
    let mut out = Temps::new();
    let toks: Vec<&str> = line.split_whitespace().collect();
    let mut i = 0;
    while i < toks.len() {
        if let Some((k, v)) = toks[i].split_once(':')
            && let (Some(name), Ok(actual)) = (heater_name(k), v.parse::<f64>())
        {
            let mut target = None;
            if let Some(t) = toks.get(i + 1).and_then(|t| t.strip_prefix('/')) {
                target = t.parse().ok();
                i += 1;
            } else if let Some((a, t)) = v.split_once('/') {
                // "T:210.0/210.0"
                let _ = a;
                target = t.parse().ok();
            }
            // T and T0 both map to tool0; keep the first.
            out.entry(name).or_insert((actual, target));
        }
        i += 1;
    }
    (!out.is_empty()).then_some(out)
}

pub fn parse_line(line: &str) -> Reply {
    let l = line.trim();
    if l == "ok" || l.starts_with("ok ") {
        return Reply::Ok(parse_temps(&l[2..]));
    }
    let lower = l.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("resend:").or_else(|| lower.strip_prefix("rs ")) {
        let n = rest.trim().trim_start_matches('n');
        if let Ok(n) = n.parse() {
            return Reply::Resend(n);
        }
    }
    if lower.starts_with("echo:busy") || lower.starts_with("busy:") {
        return Reply::Busy;
    }
    if lower == "start" {
        return Reply::Start;
    }
    if let Some(a) = l.strip_prefix("//action:") {
        return Reply::Action(a.trim().to_string());
    }
    if let Some(rest) = l.strip_prefix("Error:").or_else(|| l.strip_prefix("!!")) {
        let r = rest.trim();
        let rl = r.to_ascii_lowercase();
        let recoverable = ["checksum", "line number", "no checksum", "no line number", "unknown command"];
        if recoverable.iter().any(|k| rl.contains(k)) {
            return Reply::Warning(r.to_string());
        }
        let fatal =
            ["halted", "kill", "thermal runaway", "mintemp", "maxtemp", "heating failed", "stopped", "emergency"];
        if fatal.iter().any(|k| rl.contains(k)) {
            return Reply::Fatal(r.to_string());
        }
        return Reply::Warning(r.to_string());
    }
    if l.starts_with("FIRMWARE_NAME:") {
        return Reply::Firmware(l.to_string());
    }
    if let Some(cap) = l.strip_prefix("Cap:")
        && let Some((k, v)) = cap.rsplit_once(':')
    {
        return Reply::Capability(k.to_string(), v.trim() == "1");
    }
    if (l.contains("T:") || l.starts_with("T0:") || l.starts_with("B:"))
        && let Some(t) = parse_temps(l)
    {
        return Reply::Temps(t);
    }
    Reply::Other
}

/// Short firmware name from an M115 reply, e.g. `Marlin bugfix-2.1.x`.
pub fn firmware_name(m115: &str) -> String {
    let rest = m115.strip_prefix("FIRMWARE_NAME:").unwrap_or(m115);
    let end = rest.find(" SOURCE_CODE_URL:").or_else(|| rest.find(" PROTOCOL_VERSION:")).unwrap_or(rest.len());
    rest[..end].trim().trim_end_matches(['(', ' ']).to_string()
}

/// Status lines from Snapmaker 2.0 firmware (`M1006` toolhead query, `M1010` enclosure status). Source:
/// Snapmaker2-Controller `snapmaker/src/gcode/M1005_1007.cpp` and `M1010.cpp`.
#[derive(Debug, Clone, PartialEq)]
pub enum Snap {
    /// `Tool Head: 10W LASER`
    ToolHead(String),
    /// `Current Status: ON|OFF` (laser output)
    OutputOn(bool),
    /// `Focus Height: 12.30`
    FocusHeight(f64),
    /// `Enclosure door: Open|Closed`
    DoorOpen(bool),
    /// `Enclosure is not online.`
    NoEnclosure,
}

pub fn parse_snapmaker(line: &str) -> Option<Snap> {
    let l = line.trim();
    let l = l.strip_prefix("echo:").unwrap_or(l).trim();
    if let Some(v) = l.strip_prefix("Tool Head:") {
        return Some(Snap::ToolHead(v.trim().to_string()));
    }
    if let Some(v) = l.strip_prefix("Current Status:") {
        return Some(Snap::OutputOn(v.trim().eq_ignore_ascii_case("on")));
    }
    if let Some(v) = l.strip_prefix("Focus Height:") {
        return v.trim().trim_end_matches("mm").trim().parse().ok().map(Snap::FocusHeight);
    }
    if let Some(v) = l.strip_prefix("Enclosure door:") {
        return Some(Snap::DoorOpen(v.trim().eq_ignore_ascii_case("open")));
    }
    if l.starts_with("Enclosure is not online") {
        return Some(Snap::NoEnclosure);
    }
    None
}

/// Interpret an M1006 `Tool Head:` name.
pub fn toolhead(name: &str) -> crate::model::Toolhead {
    use crate::model::Tool;
    let n = name.trim().to_ascii_uppercase();
    let (tool, laser_w) = if n == "3DP" || n.contains("EXTRUDER") {
        (Some(Tool::Fdm), None)
    } else if n == "LASER" {
        (Some(Tool::Laser), Some(1.6))
    } else if n.ends_with("LASER") {
        // "10W LASER", "20W LASER", "40W LASER", "2W RED LASER"
        (Some(Tool::Laser), n.split('W').next().and_then(|x| x.trim().parse::<f64>().ok()))
    } else if n.contains("CNC") {
        (Some(Tool::Cnc), None)
    } else {
        (None, None)
    };
    crate::model::Toolhead { tool, name: name.trim().to_string(), laser_w, output_on: None, focus_height_mm: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapmaker() {
        assert_eq!(parse_snapmaker("Tool Head: 10W LASER"), Some(Snap::ToolHead("10W LASER".into())));
        assert_eq!(parse_snapmaker("echo:Current Status: OFF"), Some(Snap::OutputOn(false)));
        assert_eq!(parse_snapmaker("Focus Height: 12.50"), Some(Snap::FocusHeight(12.5)));
        assert_eq!(parse_snapmaker("Enclosure door: Open"), Some(Snap::DoorOpen(true)));
        assert_eq!(parse_snapmaker("Enclosure is not online."), Some(Snap::NoEnclosure));
        assert_eq!(parse_snapmaker("ok"), None);
        use crate::model::Tool;
        assert_eq!(toolhead("LASER").laser_w, Some(1.6));
        assert_eq!(toolhead("10W LASER").laser_w, Some(10.0));
        assert_eq!(toolhead("2W RED LASER").laser_w, Some(2.0));
        assert_eq!(toolhead("3DP").tool, Some(Tool::Fdm));
        assert_eq!(toolhead("CNC").tool, Some(Tool::Cnc));
        assert_eq!(toolhead("UNKNOWN").tool, None);
    }

    #[test]
    fn checksums() {
        // Reference values from the RepRap wiki / OctoPrint.
        assert_eq!(numbered(0, "M110 N0"), "N0 M110 N0*125");
        assert_eq!(numbered(1, "M105"), "N1 M105*38");
    }

    #[test]
    fn replies() {
        assert_eq!(parse_line("ok"), Reply::Ok(None));
        match parse_line("ok T:210.0 /210.0 B:60.1 /60.0 @:0 B@:0") {
            Reply::Ok(Some(t)) => {
                assert_eq!(t["tool0"], (210.0, Some(210.0)));
                assert_eq!(t["bed"], (60.1, Some(60.0)));
            }
            r => panic!("{r:?}"),
        }
        match parse_line(" T:20.1 /0.0 B:19.9 /0.0 T0:20.1 /0.0 @:0 B@:0") {
            Reply::Temps(t) => assert_eq!(t.len(), 2),
            r => panic!("{r:?}"),
        }
        assert_eq!(parse_line("Resend: 42"), Reply::Resend(42));
        assert_eq!(parse_line("rs N42"), Reply::Resend(42));
        assert_eq!(parse_line("echo:busy: processing"), Reply::Busy);
        assert_eq!(parse_line("start"), Reply::Start);
        assert_eq!(parse_line("//action:pause"), Reply::Action("pause".into()));
        assert!(matches!(parse_line("Error:checksum mismatch, Last Line: 4"), Reply::Warning(_)));
        assert!(matches!(parse_line("Error:Printer halted. kill() called!"), Reply::Fatal(_)));
        assert!(matches!(parse_line("Error:Thermal Runaway, system stopped! Heater_ID: 0"), Reply::Fatal(_)));
        assert_eq!(parse_line("Cap:AUTOREPORT_TEMP:1"), Reply::Capability("AUTOREPORT_TEMP".into(), true));
        assert_eq!(
            firmware_name(
                "FIRMWARE_NAME:Marlin bugfix-2.1.x (Dec 19 2026 10:00:00) SOURCE_CODE_URL:github.com/MarlinFirmware/Marlin PROTOCOL_VERSION:1.0"
            ),
            "Marlin bugfix-2.1.x (Dec 19 2026 10:00:00)"
        );
    }
}
