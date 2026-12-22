//! Start gate: which queued job may start, and why the others wait.
use crate::model::{Job, JobState, Readiness, Requirements, Tool};

/// Printer-side conditions that block every job.
#[derive(Debug, Clone, Copy)]
pub struct Gate {
    pub online: bool,
    pub busy: bool,
    pub queue_paused: bool,
    /// Toolhead reported by the firmware, if it can tell.
    pub detected_tool: Option<Tool>,
    pub detected_laser_w: Option<f64>,
    /// Enclosure door reported open (printers with `enclosure = true`).
    pub door_open: bool,
}

impl Gate {
    pub fn new(online: bool, busy: bool, queue_paused: bool) -> Self {
        Gate { online, busy, queue_paused, detected_tool: None, detected_laser_w: None, door_open: false }
    }
}

pub fn same_nozzle(a: &str, b: &str) -> bool {
    match (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
        (Ok(x), Ok(y)) => (x - y).abs() < 1e-6,
        _ => a.trim() == b.trim(),
    }
}

/// Why `req` cannot run with what is declared (and detected) on the printer, if anything.
pub fn readiness_block(req: &Requirements, r: &Readiness, g: &Gate) -> Option<&'static str> {
    if !r.is_ready() {
        return Some("needs_reset");
    }
    let declared = r.tool.unwrap_or_default();
    let mounted = g.detected_tool.unwrap_or(declared);
    if req.tool != mounted || mounted != declared {
        return Some("tool_mismatch");
    }
    if req.tool != Tool::Fdm {
        if let (Some(want), Some(have)) = (req.laser_w, g.detected_laser_w)
            && (want - have).abs() > 0.05
        {
            return Some("tool_mismatch");
        }
        if g.door_open {
            return Some("door_open");
        }
        return None;
    }
    if !r.nozzle.as_deref().is_some_and(|n| same_nozzle(n, &req.nozzle)) {
        return Some("nozzle_mismatch");
    }
    if !r.filament.as_deref().is_some_and(|f| f.eq_ignore_ascii_case(req.filament.trim())) {
        return Some("filament_mismatch");
    }
    None
}

/// Reason a job (as if it were `queued`) cannot start right now, ignoring other jobs.
pub fn own_block(job_hold: bool, req: &Requirements, gate: Gate, r: &Readiness) -> Option<&'static str> {
    if job_hold {
        return Some("held");
    }
    if !gate.online {
        return Some("printer_offline");
    }
    if gate.busy {
        return Some("printer_busy");
    }
    if gate.queue_paused {
        return Some("queue_paused");
    }
    readiness_block(req, r, &gate)
}

/// Set `position` and `blocked_reason` on the printer's pending jobs (in queue order). The first queued job whose
/// requirements match the declared readiness starts next; later startable jobs are `waiting_turn`.
pub fn annotate(pending: &mut [Job], gate: Gate, r: &Readiness) {
    let mut found = false;
    for (i, j) in pending.iter_mut().enumerate() {
        j.position = Some(i as i64);
        let own = own_block(j.state == JobState::Held, &j.requirements, gate, r);
        j.blocked_reason = match own {
            Some(b) => Some(b.to_string()),
            None if found => Some("waiting_turn".into()),
            None => {
                found = true;
                None
            }
        };
    }
}

/// Index of the job that should start now.
pub fn next_startable(pending: &[Job], gate: Gate, r: &Readiness) -> Option<usize> {
    pending.iter().position(|j| j.state == JobState::Queued && own_block(false, &j.requirements, gate, r).is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(f: &str, n: &str) -> Readiness {
        Readiness { state: "ready".into(), filament: Some(f.into()), nozzle: Some(n.into()), ..Readiness::unknown() }
    }
    fn req(f: &str, n: &str) -> Requirements {
        Requirements { filament: f.into(), nozzle: n.into(), ..Default::default() }
    }

    #[test]
    fn gate() {
        let g = Gate::new(true, false, false);
        assert_eq!(own_block(false, &req("pla", "0.4"), g, &ready("pla", "0.40")), None);
        assert_eq!(own_block(false, &req("PLA", "0.4"), g, &ready("pla", "0.4")), None);
        assert_eq!(own_block(false, &req("petg", "0.4"), g, &ready("pla", "0.4")), Some("filament_mismatch"));
        assert_eq!(own_block(false, &req("pla", "0.6"), g, &ready("pla", "0.4")), Some("nozzle_mismatch"));
        assert_eq!(own_block(false, &req("pla", "0.4"), g, &Readiness::unknown()), Some("needs_reset"));
        assert_eq!(own_block(true, &req("pla", "0.4"), g, &ready("pla", "0.4")), Some("held"));
        let off = Gate { online: false, ..g };
        assert_eq!(own_block(false, &req("pla", "0.4"), off, &ready("pla", "0.4")), Some("printer_offline"));

        // laser
        let laser = Requirements { tool: Tool::Laser, laser_w: Some(10.0), ..Default::default() };
        let laser_ready = Readiness { tool: Some(Tool::Laser), ..ready("pla", "0.4") };
        assert_eq!(own_block(false, &laser, g, &ready("pla", "0.4")), Some("tool_mismatch"));
        assert_eq!(own_block(false, &laser, g, &laser_ready), None);
        assert_eq!(own_block(false, &req("pla", "0.4"), g, &laser_ready), Some("tool_mismatch"));
        let det = |t, w| Gate { detected_tool: Some(t), detected_laser_w: w, ..g };
        assert_eq!(own_block(false, &laser, det(Tool::Laser, Some(10.0)), &laser_ready), None);
        assert_eq!(own_block(false, &laser, det(Tool::Laser, Some(1.6)), &laser_ready), Some("tool_mismatch"));
        assert_eq!(own_block(false, &laser, det(Tool::Fdm, None), &laser_ready), Some("tool_mismatch"));
        let door = Gate { door_open: true, ..det(Tool::Laser, Some(10.0)) };
        assert_eq!(own_block(false, &laser, door, &laser_ready), Some("door_open"));
    }
}
