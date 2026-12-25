//! The daemon: six signed POST calls over HTTP.

use crate::action::load_dir;
use crate::auth::{Claims, Grant, Identity, MAX_SKEW, any_match, now, reply_text, request_text, verify};
use crate::config::{Dir, Server};
use crate::runner;
use crate::store::{NewJob, Store};
use crate::wire::*;
use anyhow::Result;
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path as UrlPath, State as Shared},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_BODY: usize = 1_000_000;
const MAX_WAIT: u64 = 25;
const MAX_NONCE: usize = 64;
const TICK: Duration = Duration::from_secs(1);

struct Daemon {
    dir: Dir,
    machine: String,
    state_dir: PathBuf,
    identity: Identity,
    /// Read once: after an upgrade the path holds the new binary, while /proc/self/exe names the deleted one.
    exe: PathBuf,
    nonces: Mutex<HashMap<String, i64>>,
}

type App = Arc<Daemon>;

fn internal(e: impl std::fmt::Display) -> WireError {
    WireError::new("internal", format!("{e:#}"))
}

fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Reply<T> {
    serde_json::from_slice(body).map_err(|e| WireError::new("bad_request", e.to_string()))
}

/// Who is calling, for one action: the name for the log, and the grant when one was used.
fn allow(server: &Server, key: &str, grants: &[Value], action: &str) -> Reply<(String, Option<Claims>)> {
    let caller = server.caller.iter().find(|c| c.key == key);
    if let Some(caller) = caller
        && any_match(&caller.actions, action)
    {
        return Ok((caller.name.clone(), None));
    }
    let mut refusal = match caller {
        Some(c) => WireError::new("forbidden", format!("`{}` may not call `{action}`", c.name)),
        None => WireError::new("forbidden", format!("this key may not call `{action}`; it needs a grant")),
    };
    for value in grants {
        let claims = match Grant::verify(value, key, &server.machine, now()) {
            Ok(claims) => claims,
            Err(e) => {
                refusal = e;
                continue;
            }
        };
        if !any_match(&claims.actions, action) {
            continue;
        }
        if server.revoked_grants.contains(&claims.id) {
            refusal = WireError::new("forbidden", format!("grant {} is revoked", claims.id));
            continue;
        }
        let issuer = server.caller.iter().find(|c| c.key == claims.issuer);
        match issuer {
            Some(i) if any_match(&i.may_grant, action) => {
                return Ok((format!("{} via {}", claims.id, i.name), Some(claims)));
            }
            _ => refusal = WireError::new("forbidden", format!("the issuer of the grant may not grant `{action}`")),
        }
    }
    Err(refusal)
}

impl Daemon {
    fn authenticate(&self, op: &str, headers: &HeaderMap, body: &[u8]) -> Reply<String> {
        let get = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| WireError::new("unauthenticated", format!("header `{name}` is missing")))
        };
        let (key, nonce) = (get("farhand-key")?, get("farhand-nonce")?);
        // Used nonces are kept in memory, also for keys nobody listed here.
        if nonce.len() > MAX_NONCE {
            return Err(WireError::new("unauthenticated", format!("farhand-nonce is over {MAX_NONCE} bytes")));
        }
        let time: i64 =
            get("farhand-time")?.parse().map_err(|_| WireError::new("unauthenticated", "farhand-time is not a number"))?;
        if !verify(key, &request_text(&self.machine, op, time, nonce, body), get("farhand-sig")?) {
            return Err(WireError::new(
                "unauthenticated",
                format!("the signature does not fit this request to `{}`", self.machine),
            ));
        }
        let at = now();
        if (at - time).abs() > MAX_SKEW {
            return Err(WireError::new(
                "clock_skew",
                format!("the clocks differ by {} s; the limit is {MAX_SKEW}", (at - time).abs()),
            ));
        }
        let mut nonces = self.nonces.lock().unwrap_or_else(|e| e.into_inner());
        nonces.retain(|_, seen| at - *seen <= 2 * MAX_SKEW);
        if nonces.insert(format!("{key} {nonce}"), at).is_some() {
            return Err(WireError::new("unauthenticated", "this request was already used"));
        }
        Ok(key.to_string())
    }

    fn store(&self) -> Reply<Store> {
        Store::open(&self.state_dir).map_err(internal)
    }

    fn own_job(&self, key: &str, req: &JobReq) -> Reply<Job> {
        if req.id.is_some() == req.key.is_some() {
            return Err(WireError::new("bad_request", "name the job by `id` or by `key`"));
        }
        self.store()?
            .find(key, req.id.as_deref(), req.key.as_deref())
            .map_err(internal)?
            .ok_or_else(|| WireError::new("not_found", "you have no such job on this machine"))
    }

    fn answer(&self, op: &str, key: &str, body: &[u8]) -> Reply<Value> {
        // Read on every call, so an added action, a revoked grant or a removed caller counts at once.
        let server = self.dir.server().map_err(internal)?;
        let folder = self.dir.actions(&server);
        let actions = || load_dir(&folder).map(|(actions, _)| actions).map_err(internal);
        let missing = |name: &str| {
            let broken = crate::action::valid_name(name) && folder.join(format!("{name}.toml")).exists();
            let why = if broken { "has a broken file; run `farhand doctor` there" } else { "does not exist on this machine" };
            WireError::new("not_found", format!("action `{name}` {why}"))
        };
        match op {
            "discover" => {
                let req: DiscoverReq = parse(body)?;
                let words: Vec<String> = req.query.split_whitespace().map(str::to_lowercase).collect();
                let found: Vec<ActionSummary> = actions()?
                    .into_values()
                    .filter(|a| allow(&server, key, &req.grants, &a.name).is_ok())
                    .filter(|a| {
                        let text = format!("{} {}", a.name, a.description).to_lowercase();
                        words.iter().all(|w| text.contains(w))
                    })
                    .map(|a| ActionSummary { name: a.name, description: a.description, retry_safe: a.retry_safe })
                    .collect();
                Ok(json!({"machine": self.machine, "actions": found}))
            }
            "describe" => {
                let req: DescribeReq = parse(body)?;
                allow(&server, key, &req.grants, &req.action)?;
                let actions = actions()?;
                let action = actions.get(&req.action).ok_or_else(|| missing(&req.action))?;
                Ok(action.describe())
            }
            "call" => {
                let req: CallReq = parse(body)?;
                if req.key.is_empty() || req.key.len() > 200 {
                    return Err(WireError::new("bad_request", "`key` must hold 1 to 200 characters"));
                }
                // Answered from the log alone: the action file or the grant may have changed since the first call.
                if let Some(known) = self.store()?.find(key, None, Some(&req.key)).map_err(internal)? {
                    let same = known.action == req.action && req.inputs.iter().all(|(k, v)| known.inputs.get(k) == Some(v));
                    if !same {
                        return Err(key_conflict(&req.key, &known.id));
                    }
                    return Ok(json!({"job": known, "new": false}));
                }
                let (caller, grant) = allow(&server, key, &req.grants, &req.action)?;
                let actions = actions()?;
                let action = actions.get(&req.action).ok_or_else(|| missing(&req.action))?;
                let (plan, inputs) = action.plan(&req.inputs)?;
                let (job, new) = self.store()?.accept(&NewJob {
                    key: &req.key,
                    action: &req.action,
                    inputs: &inputs,
                    plan: &plan,
                    caller_key: key,
                    caller: &caller,
                    task: grant.as_ref().map(|g| g.task.as_str()).or(req.task.as_deref()),
                    grant: grant.as_ref(),
                    max_running: server.max_running,
                })?;
                if new && let Err(e) = runner::spawn(&self.exe, &self.dir.0, &self.state_dir, &job.id) {
                    // The job is in the log, so the next tick starts it.
                    eprintln!("farhand: job {}: {e:#}", job.id);
                }
                Ok(json!({"job": job, "new": new}))
            }
            "result" => Ok(json!({"job": self.own_job(key, &parse(body)?)?})),
            "cancel" => {
                let job = self.own_job(key, &parse(body)?)?;
                self.store()?.cancel(&job.id).map_err(internal)?;
                Ok(json!({"job": self.store()?.get(&job.id).map_err(internal)?}))
            }
            _ => Err(WireError::new("not_found", format!("there is no call `{op}`"))),
        }
    }

    fn tick(&self) -> Result<()> {
        let store = Store::open(&self.state_dir)?;
        runner::settle(&store)?;
        // A runner takes well under 3 s to pick up its job; past that, it never started.
        for job in store.in_state(State::Accepted, 3)? {
            runner::spawn(&self.exe, &self.dir.0, &self.state_dir, &job.id)?;
        }
        store.forget_before(now() - self.dir.server()?.keep_days * 86_400)
    }
}

/// Answers when the job is final, has moved past `since`, or the wait is over.
async fn watch(app: &App, key: &str, body: &[u8]) -> Reply<Value> {
    let req: JobReq = parse(body)?;
    let deadline = Instant::now() + Duration::from_secs(req.wait_seconds.unwrap_or(MAX_WAIT).min(MAX_WAIT));
    loop {
        let (daemon, who, asked) = (app.clone(), key.to_string(), req.clone());
        let job = tokio::task::spawn_blocking(move || daemon.own_job(&who, &asked)).await.map_err(internal)??;
        let moved = req.since.is_some_and(|since| job.rev > since);
        if job.state.is_final() || moved || Instant::now() >= deadline {
            return Ok(json!({"job": job}));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn handle(Shared(app): Shared<App>, UrlPath(op): UrlPath<String>, headers: HeaderMap, body: Bytes) -> Response {
    let answer = match app.authenticate(&op, &headers, &body) {
        Err(e) => Err(e),
        Ok(key) if op == "watch" => watch(&app, &key, &body).await,
        Ok(key) => {
            let (daemon, op) = (app.clone(), op.clone());
            tokio::task::spawn_blocking(move || daemon.answer(&op, &key, &body)).await.unwrap_or_else(|e| Err(internal(e)))
        }
    };
    let (status, value) = match answer {
        Ok(value) => (200, value),
        Err(e) => (e.status(), json!({"error": e})),
    };
    let text = value.to_string();
    let nonce = headers.get("farhand-nonce").and_then(|v| v.to_str().ok()).unwrap_or_default();
    let sig = app.identity.sign(&reply_text(&app.machine, nonce, status, text.as_bytes()));
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (code, [("content-type", "application/json".to_string()), ("farhand-sig", sig)], text).into_response()
}

pub async fn serve(dir: Dir) -> Result<()> {
    let server = dir.server()?;
    let state_dir = dir.state(&server);
    // SQLite writes its log back and syncs the disk when the last connection closes. Holding one keeps that out of every read.
    let _open = Store::open(&state_dir)?;
    let one = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(state_dir.join("daemon.lock"))?;
    one.try_lock().map_err(|_| anyhow::anyhow!("another farhand daemon uses {}", state_dir.display()))?;
    let app = Arc::new(Daemon {
        identity: Identity::load(&dir.identity())?,
        machine: server.machine.clone(),
        exe: std::env::current_exe()?,
        nonces: Mutex::default(),
        state_dir,
        dir,
    });

    let ticker = app.clone();
    std::thread::spawn(move || {
        loop {
            if let Err(e) = ticker.tick() {
                eprintln!("farhand: {e:#}");
            }
            std::thread::sleep(TICK);
        }
    });

    let router = Router::new().route("/v1/{op}", post(handle)).layer(DefaultBodyLimit::max(MAX_BODY)).with_state(app);
    let mut tasks = tokio::task::JoinSet::new();
    for address in server.listen.clone() {
        let (router, machine) = (router.clone(), server.machine.clone());
        // A VPN address can appear after the daemon starts, so an address that is not there yet is waited for.
        // Any other failure, such as a port in use, ends the daemon.
        tasks.spawn(async move {
            let mut told = false;
            let listener = loop {
                match tokio::net::TcpListener::bind(&address).await {
                    Ok(listener) => break listener,
                    Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable => {
                        if !told {
                            eprintln!("farhand: {address} is not on this machine yet; waiting for it");
                        }
                        told = true;
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    }
                    Err(e) => return Err(anyhow::Error::new(e).context(format!("listen on {address}"))),
                }
            };
            eprintln!("farhand: {machine} listens on {address}");
            anyhow::Ok(axum::serve(listener, router).await?)
        });
    }
    while let Some(ended) = tasks.join_next().await {
        ended??;
    }
    drop(one);
    Ok(())
}
