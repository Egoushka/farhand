//! The job log: SQLite, shared by the daemon and the runner processes.

use crate::action::Plan;
use crate::auth::{Claims, now, random_id};
use crate::wire::{Inputs, Job, State, WireError, key_conflict};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SCHEMA_VERSION: i64 = 1;

pub struct Store {
    db: Connection,
    dir: PathBuf,
}

/// Fields a state change may set. `None` leaves the column as it is.
#[derive(Default)]
pub struct Change {
    pub exit: Option<i32>,
    pub output: Option<Value>,
    pub stderr: Option<String>,
    pub detail: Option<String>,
}

pub struct NewJob<'a> {
    pub key: &'a str,
    pub action: &'a str,
    pub inputs: &'a Inputs,
    pub plan: &'a Plan,
    pub caller_key: &'a str,
    pub caller: &'a str,
    pub task: Option<&'a str>,
    pub grant: Option<&'a Claims>,
    pub max_running: i64,
}

const COLUMNS: &str =
    "id, key, action, inputs, state, rev, attempt, caller, task, created, started, finished, exit, output, stderr, detail";

fn job(row: &Row) -> rusqlite::Result<Job> {
    let state: String = row.get(4)?;
    let inputs: String = row.get(3)?;
    let output: Option<String> = row.get(13)?;
    Ok(Job {
        id: row.get(0)?,
        key: row.get(1)?,
        action: row.get(2)?,
        inputs: serde_json::from_str(&inputs).unwrap_or_default(),
        state: State::parse(&state).unwrap_or(State::Unknown),
        rev: row.get(5)?,
        attempt: row.get(6)?,
        caller: row.get(7)?,
        task: row.get(8)?,
        created: row.get(9)?,
        started: row.get(10)?,
        finished: row.get(11)?,
        exit: row.get(12)?,
        output: output.and_then(|o| serde_json::from_str(&o).ok()),
        stderr: row.get(14)?,
        detail: row.get(15)?,
    })
}

fn internal(e: impl std::fmt::Display) -> WireError {
    WireError::new("internal", e.to_string())
}

impl Store {
    pub fn open(dir: &Path) -> Result<Store> {
        std::fs::create_dir_all(dir.join("jobs"))?;
        let db = Connection::open(dir.join("jobs.db"))?;
        db.busy_timeout(Duration::from_secs(10))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        // FULL: an accepted key has to survive a power cut, or the same key could run twice.
        db.pragma_update(None, "synchronous", "FULL")?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        anyhow::ensure!(version <= SCHEMA_VERSION, "the job log was written by a newer farhand");
        if version < SCHEMA_VERSION {
            db.execute_batch(
                "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS job (
                id TEXT PRIMARY KEY, caller_key TEXT NOT NULL, key TEXT NOT NULL, action TEXT NOT NULL,
                inputs TEXT NOT NULL, plan TEXT NOT NULL, state TEXT NOT NULL, rev INTEGER NOT NULL DEFAULT 1,
                attempt INTEGER NOT NULL DEFAULT 1, caller TEXT NOT NULL, task TEXT, grant_id TEXT,
                created INTEGER NOT NULL, touched INTEGER NOT NULL, started INTEGER, finished INTEGER,
                exit INTEGER, output TEXT, stderr TEXT, detail TEXT, cancel INTEGER NOT NULL DEFAULT 0,
                UNIQUE (caller_key, key));
             CREATE INDEX IF NOT EXISTS job_state ON job (state);
             CREATE INDEX IF NOT EXISTS job_grant ON job (grant_id);
             PRAGMA user_version = 1;
             COMMIT;",
            )?;
        }
        Ok(Store { db, dir: dir.to_path_buf() })
    }

    pub fn file(&self, id: &str, ext: &str) -> PathBuf {
        self.dir.join("jobs").join(format!("{id}.{ext}"))
    }

    /// Records the call, or returns the job this key already started. The flag says whether it is new.
    pub fn accept(&mut self, new: &NewJob) -> Result<(Job, bool), WireError> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(internal)?;
        let inputs = serde_json::to_string(new.inputs).map_err(internal)?;
        let old = tx
            .query_row(
                &format!("SELECT {COLUMNS} FROM job WHERE caller_key = ?1 AND key = ?2"),
                params![new.caller_key, new.key],
                job,
            )
            .optional()
            .map_err(internal)?;
        if let Some(old) = old {
            if old.action != new.action || &old.inputs != new.inputs {
                return Err(key_conflict(new.key, &old.id));
            }
            return Ok((old, false));
        }
        let running: i64 = tx
            .query_row("SELECT count(*) FROM job WHERE state IN ('accepted','running','settling')", [], |r| r.get(0))
            .map_err(internal)?;
        if running >= new.max_running {
            return Err(WireError::new("busy", format!("{running} jobs are running; the limit is {}", new.max_running)));
        }
        if let Some(grant) = new.grant
            && let Some(max) = grant.max_calls
        {
            let used: i64 =
                tx.query_row("SELECT count(*) FROM job WHERE grant_id = ?1", [&grant.id], |r| r.get(0)).map_err(internal)?;
            if used >= max {
                return Err(WireError::new("forbidden", format!("grant {} allows {max} calls and all are used", grant.id)));
            }
        }
        let id = random_id("j").map_err(internal)?;
        let plan = serde_json::to_string(new.plan).map_err(internal)?;
        tx.execute(
            "INSERT INTO job (id, caller_key, key, action, inputs, plan, state, caller, task, grant_id, created, touched)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'accepted', ?7, ?8, ?9, ?10, ?10)",
            params![id, new.caller_key, new.key, new.action, inputs, plan, new.caller, new.task, new.grant.map(|g| &g.id), now()],
        )
        .map_err(internal)?;
        let made = Self::by_id(&tx, &id).map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok((made, true))
    }

    fn by_id(tx: &Transaction, id: &str) -> rusqlite::Result<Job> {
        tx.query_row(&format!("SELECT {COLUMNS} FROM job WHERE id = ?1"), [id], job)
    }

    pub fn get(&self, id: &str) -> Result<Option<Job>> {
        Ok(self.db.query_row(&format!("SELECT {COLUMNS} FROM job WHERE id = ?1"), [id], job).optional()?)
    }

    /// A caller sees its own jobs only.
    pub fn find(&self, caller_key: &str, id: Option<&str>, key: Option<&str>) -> Result<Option<Job>> {
        let sql = format!("SELECT {COLUMNS} FROM job WHERE caller_key = ?1 AND (id = ?2 OR key = ?3)");
        Ok(self.db.query_row(&sql, params![caller_key, id, key], job).optional()?)
    }

    pub fn plan(&self, id: &str) -> Result<Plan> {
        let text: String = self.db.query_row("SELECT plan FROM job WHERE id = ?1", [id], |r| r.get(0))?;
        Ok(serde_json::from_str(&text)?)
    }

    pub fn cancel_asked(&self, id: &str) -> Result<bool> {
        Ok(self.db.query_row("SELECT cancel FROM job WHERE id = ?1", [id], |r| r.get(0))?)
    }

    /// Cancels a job that has not started, or asks its runner to stop it.
    pub fn cancel(&self, id: &str) -> Result<()> {
        if !self.shift(
            id,
            State::Accepted,
            State::Cancelled,
            Change { detail: Some("cancelled before it started".into()), ..Change::default() },
        )? {
            self.db
                .execute("UPDATE job SET cancel = 1, rev = rev + 1 WHERE id = ?1 AND state IN ('running','settling')", [id])?;
        }
        Ok(())
    }

    /// Moves a job from one state to another. False when it was not in `from`: somebody else moved it.
    pub fn shift(&self, id: &str, from: State, to: State, change: Change) -> Result<bool> {
        let at = now();
        let n = self.db.execute(
            "UPDATE job SET state = ?3, rev = rev + 1, touched = ?4,
                started = CASE WHEN ?3 = 'running' THEN ?4 ELSE started END,
                finished = CASE WHEN ?5 THEN ?4 ELSE NULL END,
                attempt = attempt + (?2 = 'settling' AND ?3 = 'accepted'),
                exit = coalesce(?6, exit), output = coalesce(?7, output),
                stderr = coalesce(?8, stderr), detail = coalesce(?9, detail)
             WHERE id = ?1 AND state = ?2",
            params![
                id,
                from.as_str(),
                to.as_str(),
                at,
                to.is_final(),
                change.exit,
                change.output.map(|o| o.to_string()),
                change.stderr,
                change.detail
            ],
        )?;
        Ok(n == 1)
    }

    pub fn in_state(&self, state: State, untouched_for: i64) -> Result<Vec<Job>> {
        let mut q = self.db.prepare(&format!("SELECT {COLUMNS} FROM job WHERE state = ?1 AND touched <= ?2 ORDER BY created"))?;
        let rows = q.query_map(params![state.as_str(), now() - untouched_for], job)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn recent(&self, limit: i64) -> Result<Vec<Job>> {
        let mut q = self.db.prepare(&format!("SELECT {COLUMNS} FROM job ORDER BY created DESC, rowid DESC LIMIT ?1"))?;
        let rows = q.query_map([limit], job)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn forget_before(&self, time: i64) -> Result<()> {
        let mut q = self.db.prepare("DELETE FROM job WHERE finished < ?1 RETURNING id")?;
        let ids: Vec<String> = q.query_map([time], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        for id in ids {
            let _ = std::fs::remove_file(self.file(&id, "lock"));
        }
        Ok(())
    }
}
