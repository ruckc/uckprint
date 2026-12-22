//! Shared state used by the printer actors and the HTTP API.
use std::path::PathBuf;

use serde_json::json;

use crate::{config::Config, db::Db, events::EventBus, model::*};

pub struct Core {
    pub cfg: Config,
    pub db: Db,
    pub events: EventBus,
}

impl Core {
    pub fn new(cfg: Config, db: Db) -> Self {
        let events = EventBus::new(cfg.event_buffer);
        Self { cfg, db, events }
    }

    pub fn data_path(&self, rel: &str) -> PathBuf {
        self.cfg.data_dir.join(rel)
    }

    /// Change a job's state and publish `job.state`. Returns false when `expect` did not match.
    pub fn transition(
        &self,
        id: &str,
        expect: Option<&[JobState]>,
        to: JobState,
        actor: Option<&str>,
        reason: Option<&str>,
    ) -> anyhow::Result<bool> {
        let Some(before) = self.db.job(id)? else { return Ok(false) };
        if !self.db.transition(id, expect, to, actor, reason)? {
            return Ok(false);
        }
        if before.state != to {
            self.events.publish(
                "job.state",
                Some(&before.printer),
                json!({
                    "job_id": id,
                    "from": before.state,
                    "to": to,
                    "source_ref": before.source.source_ref(),
                    "actor": actor,
                    "reason": reason,
                }),
            );
        }
        Ok(true)
    }

    pub fn is_released(&self, printer: &str) -> bool {
        let start = self.cfg.printer(printer).is_some_and(|p| p.start_released);
        self.db.released(printer).ok().flatten().unwrap_or(start)
    }

    /// Hand the printer to another host (`release=true`) or take it back. Refused while a job runs on it.
    pub fn set_released(&self, printer: &str, release: bool, by: &str) -> anyhow::Result<()> {
        if release && self.db.running_jobs()?.iter().any(|j| j.printer == printer) {
            anyhow::bail!("a print is running on {printer}; cancel it or wait for it to finish");
        }
        self.db.set_released(printer, release, by)?;
        self.events.publish("printer.owner", Some(printer), json!({"released": release, "by": by}));
        Ok(())
    }

    /// Mark the bed as no longer clear (a print started or ended). Keeps the declared filament and nozzle.
    pub fn needs_reset(&self, printer: &str, reason: &str) -> anyhow::Result<()> {
        let mut r = self.db.readiness(printer)?;
        r.state = "needs_reset".into();
        r.reason = Some(reason.into());
        r.updated_at = crate::now();
        self.db.set_readiness(printer, &r)?;
        self.events.publish("printer.readiness", Some(printer), json!({ "readiness": r }));
        Ok(())
    }

    /// At startup: prints that were running when uckprint stopped cannot be resumed (reconnecting resets most
    /// boards), so mark them failed.
    pub fn fail_interrupted(&self) -> anyhow::Result<()> {
        for j in self.db.running_jobs()? {
            let msg = "uckprint restarted during the print";
            self.db.set_job_end(&j.id, Some(msg), None, None)?;
            self.transition(&j.id, None, JobState::Failed, Some("uckprint"), Some(msg))?;
            self.needs_reset(&j.printer, &format!("job {} interrupted by a restart", j.id))?;
        }
        Ok(())
    }
}
