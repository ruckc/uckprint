//! SQLite persistence: jobs (+history), readiness, queue settings and API tokens.
use std::{path::Path, sync::Mutex};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::model::*;

pub struct Db {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS tokens (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  hash TEXT NOT NULL UNIQUE,
  scopes TEXT NOT NULL,
  created_at TEXT NOT NULL,
  last_used_at TEXT
);
CREATE TABLE IF NOT EXISTS jobs (
  id TEXT PRIMARY KEY,
  printer TEXT NOT NULL,
  name TEXT NOT NULL,
  state TEXT NOT NULL,
  hold INTEGER NOT NULL DEFAULT 0,
  queue_order REAL NOT NULL,
  requirements TEXT NOT NULL,
  source TEXT NOT NULL,
  metadata TEXT NOT NULL,
  file_name TEXT NOT NULL,
  file_path TEXT NOT NULL,
  size_bytes INTEGER NOT NULL,
  sha256 TEXT NOT NULL,
  has_thumbnail INTEGER NOT NULL DEFAULT 0,
  preview_path TEXT,
  progress TEXT NOT NULL,
  error TEXT,
  ended_by TEXT,
  end_reason TEXT,
  reprint_of TEXT,
  created_by TEXT NOT NULL,
  idempotency_key TEXT UNIQUE,
  source_system TEXT,
  source_ref TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  started_at TEXT,
  ended_at TEXT
);
CREATE INDEX IF NOT EXISTS jobs_printer_state ON jobs(printer, state);
CREATE INDEX IF NOT EXISTS jobs_updated ON jobs(updated_at);
CREATE TABLE IF NOT EXISTS job_history (
  id INTEGER PRIMARY KEY,
  job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
  at TEXT NOT NULL,
  from_state TEXT,
  to_state TEXT NOT NULL,
  actor TEXT,
  reason TEXT
);
CREATE TABLE IF NOT EXISTS readiness (
  printer TEXT PRIMARY KEY,
  state TEXT NOT NULL,
  filament TEXT,
  nozzle TEXT,
  reason TEXT,
  confirmed_by TEXT,
  confirmed_at TEXT,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS printer_owner (
  printer TEXT PRIMARY KEY,
  released INTEGER NOT NULL,
  changed_by TEXT,
  changed_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS printer_settings (
  printer TEXT PRIMARY KEY,
  queue_paused INTEGER NOT NULL DEFAULT 0
);
"#;

pub struct NewJob {
    pub id: String,
    pub printer: String,
    pub name: String,
    pub hold: bool,
    pub position: Option<i64>,
    pub requirements: Requirements,
    pub source: Source,
    pub metadata: GcodeMetadata,
    pub file_name: String,
    pub file_path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub has_thumbnail: bool,
    pub preview_path: Option<String>,
    pub reprint_of: Option<String>,
    pub created_by: String,
    pub actor: Option<String>,
    pub idempotency_key: Option<String>,
}

#[derive(Default)]
pub struct JobFilter {
    pub printer: Option<String>,
    pub states: Vec<JobState>,
    pub source_system: Option<String>,
    pub source_ref: Option<String>,
    pub updated_since: Option<String>,
    pub limit: usize,
    /// Cursor: list jobs created strictly before this (created_at, id).
    pub before: Option<(String, String)>,
}

pub struct Token {
    pub name: String,
    pub scopes: Vec<String>,
}

pub struct TokenInfo {
    pub name: String,
    pub scopes: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

fn j<T: serde::de::DeserializeOwned + Default>(s: String) -> T {
    serde_json::from_str(&s).unwrap_or_default()
}

fn job_from_row(r: &Row) -> rusqlite::Result<Job> {
    let state: String = r.get("state")?;
    Ok(Job {
        id: r.get("id")?,
        printer: r.get("printer")?,
        name: r.get("name")?,
        state: JobState::parse(&state).unwrap_or(JobState::Failed),
        position: None,
        blocked_reason: None,
        requirements: j(r.get("requirements")?),
        source: j(r.get("source")?),
        metadata: j(r.get("metadata")?),
        file: FileInfo {
            name: r.get("file_name")?,
            size_bytes: r.get::<_, i64>("size_bytes")? as u64,
            sha256: r.get("sha256")?,
            has_thumbnail: r.get::<_, i64>("has_thumbnail")? != 0,
        },
        progress: j(r.get("progress")?),
        error: r.get("error")?,
        ended_by: r.get("ended_by")?,
        end_reason: r.get("end_reason")?,
        reprint_of: r.get("reprint_of")?,
        has_preview: r.get::<_, Option<String>>("preview_path")?.is_some(),
        created_by: r.get("created_by")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        started_at: r.get("started_at")?,
        ended_at: r.get("ended_at")?,
        history: None,
        file_path: r.get("file_path")?,
        preview_path: r.get("preview_path")?,
        hold: r.get::<_, i64>("hold")? != 0,
        timelapse: None,
        filament_swap: None,
    })
}

/// Create the schema and add columns introduced after the first release.
fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    let has_tool: bool = conn.prepare("SELECT 1 FROM pragma_table_info('readiness') WHERE name='tool'")?.exists([])?;
    if !has_tool {
        conn.execute_batch("ALTER TABLE readiness ADD COLUMN tool TEXT")?;
    }
    let has_bit: bool = conn.prepare("SELECT 1 FROM pragma_table_info('readiness') WHERE name='bit'")?.exists([])?;
    if !has_bit {
        conn.execute_batch("ALTER TABLE readiness ADD COLUMN bit TEXT")?;
    }
    Ok(())
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        migrate(&conn)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        migrate(&conn)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn c(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- tokens -------------------------------------------------------------------------------

    pub fn token_create(&self, name: &str, hash: &str, scopes: &[String]) -> Result<()> {
        self.c().execute(
            "INSERT INTO tokens(name, hash, scopes, created_at) VALUES(?,?,?,?)",
            params![name, hash, scopes.join(" "), crate::now()],
        )?;
        Ok(())
    }

    pub fn token_lookup(&self, hash: &str) -> Result<Option<Token>> {
        let c = self.c();
        let t = c
            .query_row("SELECT name, scopes FROM tokens WHERE hash=?", [hash], |r| {
                Ok(Token {
                    name: r.get(0)?,
                    scopes: r.get::<_, String>(1)?.split_whitespace().map(String::from).collect(),
                })
            })
            .optional()?;
        if t.is_some() {
            c.execute("UPDATE tokens SET last_used_at=? WHERE hash=?", params![crate::now(), hash])?;
        }
        Ok(t)
    }

    pub fn token_list(&self) -> Result<Vec<TokenInfo>> {
        let c = self.c();
        let mut st = c.prepare("SELECT name, scopes, created_at, last_used_at FROM tokens ORDER BY name")?;
        let rows = st.query_map([], |r| {
            Ok(TokenInfo { name: r.get(0)?, scopes: r.get(1)?, created_at: r.get(2)?, last_used_at: r.get(3)? })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn token_revoke(&self, name: &str) -> Result<bool> {
        Ok(self.c().execute("DELETE FROM tokens WHERE name=?", [name])? > 0)
    }

    // ---- jobs ---------------------------------------------------------------------------------

    pub fn job_by_idempotency_key(&self, key: &str) -> Result<Option<Job>> {
        Ok(self.c().query_row("SELECT * FROM jobs WHERE idempotency_key=?", [key], job_from_row).optional()?)
    }

    pub fn insert_job(&self, n: NewJob) -> Result<()> {
        let now = crate::now();
        let state = if n.hold { JobState::Held } else { JobState::Queued };
        let mut c = self.c();
        let tx = c.transaction()?;
        let order = queue_order_for(&tx, &n.printer, n.position, None)?;
        tx.execute(
            "INSERT INTO jobs(id, printer, name, state, hold, queue_order, requirements, source, metadata, file_name, \
             file_path, size_bytes, sha256, has_thumbnail, preview_path, progress, reprint_of, created_by, \
             idempotency_key, source_system, source_ref, created_at, updated_at) \
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                n.id,
                n.printer,
                n.name,
                state.as_str(),
                n.hold as i64,
                order,
                serde_json::to_string(&n.requirements)?,
                serde_json::to_string(&n.source)?,
                serde_json::to_string(&n.metadata)?,
                n.file_name,
                n.file_path,
                n.size_bytes as i64,
                n.sha256,
                n.has_thumbnail as i64,
                n.preview_path,
                serde_json::to_string(&Progress::default())?,
                n.reprint_of,
                n.created_by,
                n.idempotency_key,
                n.source.system,
                n.source.source_ref(),
                now,
                now
            ],
        )?;
        tx.execute(
            "INSERT INTO job_history(job_id, at, from_state, to_state, actor, reason) VALUES(?,?,NULL,?,?,?)",
            params![
                n.id,
                now,
                state.as_str(),
                n.actor.as_ref().map(|a| format!("{} ({a})", n.created_by)).unwrap_or(n.created_by.clone()),
                n.reprint_of.as_ref().map(|r| format!("reprint of {r}"))
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn job(&self, id: &str) -> Result<Option<Job>> {
        let c = self.c();
        let Some(mut job) = c.query_row("SELECT * FROM jobs WHERE id=?", [id], job_from_row).optional()? else {
            return Ok(None);
        };
        let mut st =
            c.prepare("SELECT at, from_state, to_state, actor, reason FROM job_history WHERE job_id=? ORDER BY id")?;
        let hist = st
            .query_map([id], |r| {
                Ok(HistoryEntry { at: r.get(0)?, from: r.get(1)?, to: r.get(2)?, actor: r.get(3)?, reason: r.get(4)? })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        job.history = Some(hist);
        Ok(Some(job))
    }

    pub fn list_jobs(&self, f: &JobFilter) -> Result<Vec<Job>> {
        let mut sql = String::from("SELECT * FROM jobs WHERE 1=1");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![];
        if let Some(p) = &f.printer {
            sql += " AND printer=?";
            args.push(Box::new(p.clone()));
        }
        if !f.states.is_empty() {
            sql += &format!(" AND state IN ({})", vec!["?"; f.states.len()].join(","));
            for s in &f.states {
                args.push(Box::new(s.as_str()));
            }
        }
        if let Some(s) = &f.source_system {
            sql += " AND source_system=?";
            args.push(Box::new(s.clone()));
        }
        if let Some(s) = &f.source_ref {
            sql += " AND source_ref=?";
            args.push(Box::new(s.clone()));
        }
        if let Some(s) = &f.updated_since {
            sql += " AND updated_at>=?";
            args.push(Box::new(s.clone()));
        }
        if let Some((ca, id)) = &f.before {
            sql += " AND (created_at < ? OR (created_at = ? AND id < ?))";
            args.push(Box::new(ca.clone()));
            args.push(Box::new(ca.clone()));
            args.push(Box::new(id.clone()));
        }
        sql += " ORDER BY created_at DESC, id DESC LIMIT ?";
        args.push(Box::new(f.limit as i64));
        let c = self.c();
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map(rusqlite::params_from_iter(args.iter().map(|b| b.as_ref())), job_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Held and queued jobs of a printer in queue order.
    pub fn pending_jobs(&self, printer: &str) -> Result<Vec<Job>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT * FROM jobs WHERE printer=? AND state IN ('held','queued') ORDER BY queue_order, created_at",
        )?;
        let rows = st.query_map([printer], job_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The job that ended most recently on `printer`.
    pub fn last_ended_job(&self, printer: &str) -> Result<Option<Job>> {
        Ok(self
            .c()
            .query_row(
                "SELECT * FROM jobs WHERE printer=? AND ended_at IS NOT NULL ORDER BY ended_at DESC, rowid DESC LIMIT 1",
                [printer],
                job_from_row,
            )
            .optional()?)
    }

    /// Jobs in a running state (any printer); used at startup to fail prints interrupted by a restart.
    pub fn running_jobs(&self) -> Result<Vec<Job>> {
        let c = self.c();
        let mut st =
            c.prepare("SELECT * FROM jobs WHERE state IN ('starting','printing','pausing','paused','cancelling')")?;
        let rows = st.query_map([], job_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Change state with a history entry. When `expect` is given the update only happens if the current state is
    /// one of them; returns whether it happened.
    pub fn transition(
        &self,
        id: &str,
        expect: Option<&[JobState]>,
        to: JobState,
        actor: Option<&str>,
        reason: Option<&str>,
    ) -> Result<bool> {
        let now = crate::now();
        let mut c = self.c();
        let tx = c.transaction()?;
        let cur: Option<String> = tx.query_row("SELECT state FROM jobs WHERE id=?", [id], |r| r.get(0)).optional()?;
        let Some(cur) = cur else { return Ok(false) };
        let cur_state = JobState::parse(&cur);
        if let Some(exp) = expect
            && !cur_state.is_some_and(|s| exp.contains(&s))
        {
            return Ok(false);
        }
        if cur_state == Some(to) {
            return Ok(true);
        }
        let mut sql = String::from("UPDATE jobs SET state=?, updated_at=?");
        if to == JobState::Starting {
            sql += ", started_at=COALESCE(started_at, ?3)";
        } else if to.is_terminal() {
            sql += ", ended_at=?3";
        }
        if to == JobState::Held {
            sql += ", hold=1";
        } else if to == JobState::Queued {
            sql += ", hold=0";
        }
        sql += " WHERE id=?4";
        tx.execute(&sql, params![to.as_str(), now, now, id])?;
        tx.execute(
            "INSERT INTO job_history(job_id, at, from_state, to_state, actor, reason) VALUES(?,?,?,?,?,?)",
            params![id, now, cur, to.as_str(), actor, reason],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn set_job_end(
        &self,
        id: &str,
        error: Option<&str>,
        ended_by: Option<&str>,
        end_reason: Option<&str>,
    ) -> Result<()> {
        self.c().execute(
            "UPDATE jobs SET error=COALESCE(?, error), ended_by=COALESCE(?, ended_by), end_reason=COALESCE(?, end_reason), \
             updated_at=? WHERE id=?",
            params![error, ended_by, end_reason, crate::now(), id],
        )?;
        Ok(())
    }

    pub fn set_progress(&self, id: &str, p: &Progress) -> Result<()> {
        self.c().execute(
            "UPDATE jobs SET progress=?, updated_at=? WHERE id=?",
            params![serde_json::to_string(p)?, crate::now(), id],
        )?;
        Ok(())
    }

    pub fn rename_job(&self, id: &str, name: &str) -> Result<()> {
        self.c().execute("UPDATE jobs SET name=?, updated_at=? WHERE id=?", params![name, crate::now(), id])?;
        Ok(())
    }

    /// Move a pending job to `position` (0 = front) among the printer's pending jobs.
    pub fn move_job(&self, id: &str, printer: &str, position: i64) -> Result<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        let order = queue_order_for(&tx, printer, Some(position), Some(id))?;
        tx.execute("UPDATE jobs SET queue_order=?, updated_at=? WHERE id=?", params![order, crate::now(), id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete_job(&self, id: &str) -> Result<()> {
        self.c().execute("DELETE FROM jobs WHERE id=?", [id])?;
        Ok(())
    }

    /// Number of jobs referencing a stored file path (content-addressed files are shared by reprints).
    pub fn file_refs(&self, path: &str) -> Result<i64> {
        Ok(self
            .c()
            .query_row("SELECT COUNT(*) FROM jobs WHERE file_path=?1 OR preview_path=?1", [path], |r| r.get(0))?)
    }

    // ---- readiness / settings -----------------------------------------------------------------

    pub fn readiness(&self, printer: &str) -> Result<Readiness> {
        Ok(self
            .c()
            .query_row(
                "SELECT state, filament, nozzle, reason, confirmed_by, confirmed_at, updated_at, tool, bit FROM readiness \
                 WHERE printer=?",
                [printer],
                |r| {
                    Ok(Readiness {
                        state: r.get(0)?,
                        filament: r.get(1)?,
                        nozzle: r.get(2)?,
                        reason: r.get(3)?,
                        confirmed_by: r.get(4)?,
                        confirmed_at: r.get(5)?,
                        updated_at: r.get(6)?,
                        tool: r
                            .get::<_, Option<String>>(7)?
                            .and_then(|t| serde_json::from_value(serde_json::Value::String(t)).ok()),
                        bit: r.get::<_, Option<String>>(8)?.and_then(|b| serde_json::from_str(&b).ok()),
                    })
                },
            )
            .optional()?
            .unwrap_or_else(Readiness::unknown))
    }

    pub fn set_readiness(&self, printer: &str, r: &Readiness) -> Result<()> {
        self.c().execute(
            "INSERT INTO readiness(printer, state, filament, nozzle, reason, confirmed_by, confirmed_at, updated_at, tool, bit) \
             VALUES(?,?,?,?,?,?,?,?,?,?) ON CONFLICT(printer) DO UPDATE SET state=excluded.state, \
             filament=excluded.filament, nozzle=excluded.nozzle, reason=excluded.reason, \
             confirmed_by=excluded.confirmed_by, confirmed_at=excluded.confirmed_at, updated_at=excluded.updated_at, tool=excluded.tool, \
             bit=excluded.bit",
            params![
                printer,
                r.state,
                r.filament,
                r.nozzle,
                r.reason,
                r.confirmed_by,
                r.confirmed_at,
                r.updated_at,
                r.tool.map(|t| t.as_str()),
                r.bit.as_ref().map(|b| serde_json::to_string(b).unwrap_or_default())
            ],
        )?;
        Ok(())
    }

    /// Whether the printer was released to another host (e.g. OctoPrint); None if never set.
    pub fn released(&self, printer: &str) -> Result<Option<bool>> {
        Ok(self
            .c()
            .query_row("SELECT released FROM printer_owner WHERE printer=?", [printer], |r| r.get::<_, i64>(0))
            .optional()?
            .map(|v| v != 0))
    }

    pub fn set_released(&self, printer: &str, released: bool, by: &str) -> Result<()> {
        self.c().execute(
            "INSERT INTO printer_owner(printer, released, changed_by, changed_at) VALUES(?,?,?,?) \
             ON CONFLICT(printer) DO UPDATE SET released=excluded.released, changed_by=excluded.changed_by, \
             changed_at=excluded.changed_at",
            params![printer, released as i64, by, crate::now()],
        )?;
        Ok(())
    }

    pub fn queue_paused(&self, printer: &str) -> Result<bool> {
        Ok(self
            .c()
            .query_row("SELECT queue_paused FROM printer_settings WHERE printer=?", [printer], |r| r.get::<_, i64>(0))
            .optional()?
            .unwrap_or(0)
            != 0)
    }

    pub fn set_queue_paused(&self, printer: &str, paused: bool) -> Result<()> {
        self.c().execute(
            "INSERT INTO printer_settings(printer, queue_paused) VALUES(?,?) \
             ON CONFLICT(printer) DO UPDATE SET queue_paused=excluded.queue_paused",
            params![printer, paused as i64],
        )?;
        Ok(())
    }
}

/// queue_order value that places a job at `position` among the printer's pending jobs (excluding `exclude`).
fn queue_order_for(c: &Connection, printer: &str, position: Option<i64>, exclude: Option<&str>) -> Result<f64> {
    let mut st = c.prepare(
        "SELECT queue_order FROM jobs WHERE printer=? AND state IN ('held','queued') AND id IS NOT ? \
         ORDER BY queue_order, created_at",
    )?;
    let orders: Vec<f64> = st.query_map(params![printer, exclude], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let n = orders.len() as i64;
    let pos = position.unwrap_or(n).clamp(0, n) as usize;
    Ok(match (pos.checked_sub(1).map(|i| orders[i]), orders.get(pos).copied()) {
        (None, None) => 0.0,
        (None, Some(next)) => next - 1.0,
        (Some(prev), None) => prev + 1.0,
        (Some(prev), Some(next)) => (prev + next) / 2.0,
    })
}
