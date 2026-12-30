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
        if req.tool == Tool::Cnc
            && let Some(want) = &req.bit
            && !r.bit.as_ref().is_some_and(|b| b.same(want))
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

/// A multi-file job part-way through on a printer: `(group, index of the next part)`. It is open when the last job
/// to end on the printer was a completed part that is not the last one, and the next part is still pending.
pub fn open_sequence(last_ended: Option<&Job>, pending: &[Job]) -> Option<(String, u32)> {
    let l = last_ended.filter(|l| l.state == JobState::Completed)?;
    let s = l.requirements.sequence.as_ref()?;
    let next = s.index + 1;
    let pending_next =
        pending.iter().any(|j| j.requirements.sequence.as_ref().is_some_and(|p| p.group == s.group && p.index == next));
    (next < s.count && pending_next).then(|| (s.group.clone(), next))
}

/// Why `req` cannot start given the open multi-file job, if anything.
pub fn sequence_block(req: &Requirements, open: Option<&(String, u32)>) -> Option<&'static str> {
    match (open, &req.sequence) {
        (Some((g, n)), Some(s)) if s.group == *g && s.index == *n => None,
        (Some((g, _)), Some(s)) if s.group == *g => Some("sequence_order"),
        (Some(_), _) => Some("sequence_in_progress"),
        (None, Some(s)) if s.index > 0 => Some("sequence_order"),
        (None, _) => None,
    }
}

fn block(j: &Job, held: bool, gate: Gate, r: &Readiness, open: Option<&(String, u32)>) -> Option<&'static str> {
    // A part waiting for an earlier one says so before anything about the bit or readiness.
    if held {
        return Some("held");
    }
    sequence_block(&j.requirements, open).or_else(|| own_block(false, &j.requirements, gate, r))
}

/// Set `position` and `blocked_reason` on the printer's pending jobs (in queue order). The first queued job whose
/// requirements match the declared readiness starts next; later startable jobs are `waiting_turn`. `last_ended` is
/// the job that ended most recently on the printer (for multi-file jobs).
pub fn annotate(pending: &mut [Job], gate: Gate, r: &Readiness, last_ended: Option<&Job>) {
    let open = open_sequence(last_ended, pending);
    let mut found = false;
    for (i, j) in pending.iter_mut().enumerate() {
        j.position = Some(i as i64);
        let own = block(j, j.state == JobState::Held, gate, r, open.as_ref());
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
pub fn next_startable(pending: &[Job], gate: Gate, r: &Readiness, last_ended: Option<&Job>) -> Option<usize> {
    let open = open_sequence(last_ended, pending);
    pending.iter().position(|j| j.state == JobState::Queued && block(j, false, gate, r, open.as_ref()).is_none())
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

    #[test]
    fn sequences() {
        use crate::model::Sequence;
        let seq = |g: &str, i: u32| Requirements {
            tool: Tool::Cnc,
            sequence: Some(Sequence { group: g.into(), index: i, count: 2, label: None }),
            ..Default::default()
        };
        let open = Some(("a".to_string(), 1));
        assert_eq!(sequence_block(&seq("a", 1), open.as_ref()), None);
        assert_eq!(sequence_block(&seq("a", 0), open.as_ref()), Some("sequence_order"));
        assert_eq!(sequence_block(&seq("b", 0), open.as_ref()), Some("sequence_in_progress"));
        assert_eq!(sequence_block(&Requirements::default(), open.as_ref()), Some("sequence_in_progress"));
        assert_eq!(sequence_block(&seq("a", 0), None), None);
        assert_eq!(sequence_block(&seq("a", 1), None), Some("sequence_order"));
        assert_eq!(sequence_block(&Requirements::default(), None), None);
    }
}
