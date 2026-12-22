//! Start gate: which queued job may start, and why the others wait.
use crate::model::{Job, JobState, Readiness, Requirements};

/// Printer-side conditions that block every job.
#[derive(Debug, Clone, Copy)]
pub struct Gate {
    pub online: bool,
    pub busy: bool,
    pub queue_paused: bool,
}

fn same_nozzle(a: &str, b: &str) -> bool {
    match (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
        (Ok(x), Ok(y)) => (x - y).abs() < 1e-6,
        _ => a.trim() == b.trim(),
    }
}

/// Why `req` cannot print with what is declared loaded, if anything.
pub fn readiness_block(req: &Requirements, r: &Readiness) -> Option<&'static str> {
    if !r.is_ready() {
        return Some("needs_reset");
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
    readiness_block(req, r)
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
        let g = Gate { online: true, busy: false, queue_paused: false };
        assert_eq!(own_block(false, &req("pla", "0.4"), g, &ready("pla", "0.40")), None);
        assert_eq!(own_block(false, &req("PLA", "0.4"), g, &ready("pla", "0.4")), None);
        assert_eq!(own_block(false, &req("petg", "0.4"), g, &ready("pla", "0.4")), Some("filament_mismatch"));
        assert_eq!(own_block(false, &req("pla", "0.6"), g, &ready("pla", "0.4")), Some("nozzle_mismatch"));
        assert_eq!(own_block(false, &req("pla", "0.4"), g, &Readiness::unknown()), Some("needs_reset"));
        assert_eq!(own_block(true, &req("pla", "0.4"), g, &ready("pla", "0.4")), Some("held"));
        let off = Gate { online: false, ..g };
        assert_eq!(own_block(false, &req("pla", "0.4"), off, &ready("pla", "0.4")), Some("printer_offline"));
    }
}
