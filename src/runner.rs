//! Runs one job in its own process, so a restart of the daemon does not touch it.
//!
//! The runner holds a lock on the job's lock file and the action inherits it. While the lock is taken, something of the job is
//! alive. When it is free and the log still says `running`, the job was cut off and `settle` finds out what happened.

use crate::action::{Format, Plan};
use crate::store::{Change, Store};
use crate::wire::{Job, State};
use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const MAX_OUTPUT: u64 = 1_000_000;
const MAX_STDERR: u64 = 8_000;
const MAX_FILE: u64 = 64_000_000;
const MAX_ATTEMPTS: i64 = 3;
const POLL: Duration = Duration::from_millis(50);
const TERM_GRACE: Duration = Duration::from_secs(5);
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// Starts a runner for the job in a new session, away from the daemon's terminal and signals.
pub fn spawn(exe: &Path, config_dir: &Path, state_dir: &Path, id: &str) -> Result<()> {
    let log = OpenOptions::new().create(true).append(true).open(state_dir.join("runner.log"))?;
    let mut command = Command::new(exe);
    command.arg("--config-dir").arg(config_dir).arg("run-job").arg(id);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    unsafe {
        command.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut child = command.spawn().context("start a runner")?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

fn lock(path: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

fn command(argv: &[String], plan: &Plan, job: &Job) -> Command {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).env_clear().stdin(Stdio::null());
    let base = ["PATH", "HOME", "USER", "LANG", "TMPDIR"];
    for name in base.into_iter().chain(plan.env.iter().map(String::as_str)) {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.env("FARHAND_JOB", &job.id).env("FARHAND_KEY", &job.key);
    if let Some(cwd) = &plan.cwd {
        command.current_dir(cwd);
    }
    command.process_group(0);
    command
}

/// The last `max` bytes of a file, and whether anything was cut.
fn tail(path: &Path, max: u64) -> Result<(Vec<u8>, bool)> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(max)))?;
    let mut bytes = Vec::new();
    file.take(max).read_to_end(&mut bytes)?;
    Ok((bytes, len > max))
}

fn stop(child: &mut Child) -> Result<ExitStatus> {
    let group = -(child.id() as i32);
    unsafe { libc::kill(group, libc::SIGTERM) };
    let deadline = Instant::now() + TERM_GRACE;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            unsafe { libc::kill(group, libc::SIGKILL) };
            return Ok(status);
        }
        std::thread::sleep(POLL);
    }
    unsafe { libc::kill(group, libc::SIGKILL) };
    Ok(child.wait()?)
}

pub fn run(store: &Store, id: &str) -> Result<()> {
    let lock_path = store.file(id, "lock");
    let deadline = Instant::now() + Duration::from_secs(2);
    let held = loop {
        match lock(&lock_path)? {
            Some(file) => break file,
            None if Instant::now() > deadline => return Ok(()),
            None => std::thread::sleep(POLL),
        }
    };
    // Written before the action starts: a crash from here on leaves `running`, never a silent second run.
    if !store.shift(id, State::Accepted, State::Running, Change::default())? {
        return Ok(());
    }
    let job = store.get(id)?.context("the job is gone")?;
    let plan = store.plan(id)?;
    let (out, err) = (store.file(id, "out"), store.file(id, "err"));
    let mut command = command(&plan.argv, &plan, &job);
    command.stdout(File::create(&out)?).stderr(File::create(&err)?);
    let fd = held.as_raw_fd();
    unsafe {
        // Clears close-on-exec in the child, so the action and its children keep the lock.
        command
            .pre_exec(move || if libc::fcntl(fd, libc::F_SETFD, 0) < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let finish = |to: State, change: Change| -> Result<()> {
        store.shift(id, State::Running, to, change)?;
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&err);
        Ok(())
    };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let detail = format!("`{}` did not start: {e}", plan.argv[0]);
            return finish(State::Failed, Change { detail: Some(detail), ..Change::default() });
        }
    };
    let deadline = Instant::now() + Duration::from_secs(plan.timeout_seconds);
    let size = |path: &PathBuf| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut ticks = 0u32;
    let (status, stopped) = loop {
        if let Some(status) = child.try_wait()? {
            break (status, None);
        }
        if Instant::now() > deadline {
            let detail = format!("stopped after {} s; it may have taken effect in part", plan.timeout_seconds);
            break (stop(&mut child)?, Some((State::TimedOut, detail)));
        }
        ticks += 1;
        if ticks.is_multiple_of(5) {
            // A locked or slow log must not orphan the action, so a failed read counts as "not asked".
            if store.cancel_asked(id).unwrap_or(false) {
                let detail = "cancelled while it ran; it may have taken effect in part".to_string();
                break (stop(&mut child)?, Some((State::Cancelled, detail)));
            }
            if size(&out) > MAX_FILE || size(&err) > MAX_FILE {
                let detail = format!("stopped: it wrote more than {MAX_FILE} bytes of output");
                break (stop(&mut child)?, Some((State::Failed, detail)));
            }
        }
        std::thread::sleep(POLL);
    };

    let (stdout, cut) = tail(&out, MAX_OUTPUT)?;
    let (stderr, _) = tail(&err, MAX_STDERR)?;
    let mut change = Change {
        exit: status.code(),
        stderr: (!stderr.is_empty()).then(|| String::from_utf8_lossy(&stderr).into_owned()),
        ..Change::default()
    };
    if let Some((state, detail)) = stopped {
        change.detail = Some(detail);
        return finish(state, change);
    }
    let state = match status.code() {
        Some(0) if cut && plan.output.format == Format::Json => {
            change.detail = Some(format!("the command exited 0 but its output is over {MAX_OUTPUT} bytes"));
            State::Failed
        }
        Some(0) => match plan.output.read(&stdout) {
            Ok(output) => {
                change.output = Some(output);
                change.detail = cut.then(|| format!("output cut to its last {MAX_OUTPUT} bytes"));
                State::Succeeded
            }
            Err(e) => {
                change.detail = Some(format!("the command exited 0 but its {e}"));
                State::Failed
            }
        },
        Some(code) if plan.unknown_exit.contains(&code) => {
            change.detail = Some(format!("exit {code} does not say whether it took effect"));
            State::Settling
        }
        code => {
            change.output = (!stdout.is_empty()).then(|| String::from_utf8_lossy(&stdout).into_owned().into());
            change.detail = Some(match code {
                Some(code) => format!("exit {code}"),
                None => format!("killed by signal {}", status.signal().unwrap_or(0)),
            });
            State::Failed
        }
    };
    finish(state, change)
}

/// Finds jobs that were cut off and decides what happened to them. The daemon calls it every second or so.
pub fn settle(store: &Store) -> Result<()> {
    for job in store.in_state(State::Running, 0)? {
        let Some(_held) = lock(&store.file(&job.id, "lock"))? else { continue };
        let change = Change { detail: Some("cut off while it ran".into()), ..Change::default() };
        store.shift(&job.id, State::Running, State::Settling, change)?;
    }
    for job in store.in_state(State::Settling, 0)? {
        let Some(_held) = lock(&store.file(&job.id, "lock"))? else { continue };
        let plan = store.plan(&job.id)?;
        let why = job.detail.clone().unwrap_or_default();
        let answer = match &plan.check {
            Some(check) => run_check(check, &plan, &job),
            None => None,
        };
        let cancelled = store.cancel_asked(&job.id)?;
        let again = plan.retry_safe && job.attempt < MAX_ATTEMPTS && !cancelled;
        let (to, detail) = match answer {
            Some(true) => (State::Succeeded, format!("{why}; the check says it took effect")),
            _ if again => (State::Accepted, format!("{why}; it is safe to repeat, so it runs again")),
            Some(false) if cancelled => (State::Cancelled, format!("{why}; the check says it did not take effect")),
            Some(false) => (State::Failed, format!("{why}; the check says it did not take effect")),
            None if plan.check.is_some() => (State::Unknown, format!("{why}; the check could not tell")),
            None => (State::Unknown, format!("{why}; the action has no check")),
        };
        store.shift(&job.id, State::Settling, to, Change { detail: Some(detail), ..Change::default() })?;
    }
    Ok(())
}

fn run_check(argv: &[String], plan: &Plan, job: &Job) -> Option<bool> {
    let mut child = command(argv, plan, job).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok()?;
    let deadline = Instant::now() + CHECK_TIMEOUT;
    loop {
        match child.try_wait().ok()? {
            Some(status) => {
                return match status.code() {
                    Some(0) => Some(true),
                    Some(1) => Some(false),
                    _ => None,
                };
            }
            None if Instant::now() > deadline => {
                let _ = stop(&mut child);
                return None;
            }
            None => std::thread::sleep(POLL),
        }
    }
}
