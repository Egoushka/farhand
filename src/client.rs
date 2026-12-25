//! Calls other machines: signs requests, checks reply signatures, repeats a call under the same key when the link drops.

use crate::auth::{Grant, Identity, now, random_id, reply_text, request_text, verify};
use crate::config::{Dir, Machine};
use crate::wire::*;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub struct Client {
    identity: Identity,
    machines: BTreeMap<String, Machine>,
    grants: Vec<Value>,
}

/// No reply arrived, so nothing is known about the request.
#[derive(Debug)]
pub struct Unreachable(pub String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreachable {}

impl Client {
    pub fn open(dir: &Dir) -> Result<Client> {
        // Deprecated for lacking post-quantum key exchange. The signatures carry the trust here, and ring is already in the build.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut grants = Vec::new();
        if let Ok(files) = std::fs::read_dir(dir.grants()) {
            for file in files {
                let path = file?.path();
                let grant: Grant = serde_json::from_slice(&std::fs::read(&path)?)
                    .with_context(|| format!("{} is not a grant", path.display()))?;
                if grant.read().is_ok_and(|c| c.until > now()) {
                    grants.push(serde_json::to_value(grant)?);
                }
            }
        }
        Ok(Client { identity: Identity::load(&dir.identity())?, machines: dir.client()?.machine, grants })
    }

    pub fn machines(&self) -> Vec<String> {
        self.machines.keys().cloned().collect()
    }

    fn grants_for(&self, machine: &str) -> Vec<Value> {
        let fits = |v: &&Value| {
            serde_json::from_value::<Grant>((*v).clone()).is_ok_and(|g| g.read().is_ok_and(|c| c.machine == machine))
        };
        self.grants.iter().filter(fits).cloned().collect()
    }

    fn post(&self, name: &str, op: &str, body: &impl serde::Serialize, timeout: Duration) -> Result<Value> {
        let machine = self
            .machines
            .get(name)
            .with_context(|| format!("client.toml has no machine `{name}`; it has: {}", self.machines().join(", ")))?;
        let body = serde_json::to_vec(body)?;
        let mut failures = Vec::new();
        for url in &machine.urls {
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .http_status_as_error(false)
                .timeout_connect(Some(Duration::from_secs(3)))
                .timeout_global(Some(timeout))
                .build()
                .into();
            let (time, nonce) = (now(), random_id("")?);
            let sig = self.identity.sign(&request_text(name, op, time, &nonce, &body));
            let sent = agent
                .post(format!("{}/v1/{op}", url.trim_end_matches('/')))
                .header("content-type", "application/json")
                .header("farhand-key", self.identity.public())
                .header("farhand-time", time.to_string())
                .header("farhand-nonce", &nonce)
                .header("farhand-sig", sig)
                .send(&body[..]);
            let mut reply = match sent {
                Ok(reply) => reply,
                Err(e) => {
                    failures.push(format!("{url}: {e}"));
                    continue;
                }
            };
            let status = reply.status().as_u16();
            let sig = reply.headers().get("farhand-sig").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
            let bytes = match reply.body_mut().with_config().limit(8_000_000).read_to_vec() {
                Ok(bytes) => bytes,
                Err(e) => {
                    failures.push(format!("{url}: {e}"));
                    continue;
                }
            };
            if !verify(&machine.key, &reply_text(name, &nonce, status, &bytes), &sig) {
                failures.push(format!("{url}: the reply (HTTP {status}) is not signed by `{name}`"));
                continue;
            }
            let value: Value = serde_json::from_slice(&bytes)?;
            if let Some(error) = value.get("error") {
                return Err(serde_json::from_value::<WireError>(error.clone())?.into());
            }
            return Ok(value);
        }
        Err(Unreachable(format!("no answer from `{name}`: {}", failures.join("; "))).into())
    }

    pub fn discover(&self, machine: &str, query: &str) -> Result<Value> {
        let req = DiscoverReq { query: query.into(), grants: self.grants_for(machine) };
        self.post(machine, "discover", &req, Duration::from_secs(10))
    }

    /// Asks every machine at once. One that does not answer is listed with its error.
    pub fn discover_all(&self, query: &str) -> Vec<Value> {
        std::thread::scope(|scope| {
            let asked: Vec<_> =
                self.machines.keys().map(|name| (name, scope.spawn(move || self.discover(name, query)))).collect();
            asked
                .into_iter()
                .map(|(name, thread)| match thread.join() {
                    Ok(Ok(found)) => found,
                    Ok(Err(e)) => json!({"machine": name, "error": format!("{e:#}")}),
                    Err(_) => json!({"machine": name, "error": "the request crashed"}),
                })
                .collect()
        })
    }

    pub fn describe(&self, machine: &str, action: &str) -> Result<Value> {
        let req = DescribeReq { action: action.into(), grants: self.grants_for(machine) };
        self.post(machine, "describe", &req, Duration::from_secs(10))
    }

    fn job(value: &Value) -> Result<Job> {
        serde_json::from_value(value["job"].clone()).context("the reply holds no job")
    }

    /// Repeats `send` while the machine is unreachable or busy. Safe for `call`, because the key stays the same.
    fn keep_trying(&self, until: Instant, mut send: impl FnMut() -> Result<Value>) -> Result<Value> {
        let mut pause = Duration::from_millis(250);
        loop {
            let error = match send() {
                Ok(value) => return Ok(value),
                Err(e) => e,
            };
            let again = error.is::<Unreachable>() || error.downcast_ref::<WireError>().is_some_and(|e| e.retry == Retry::Same);
            if !again || Instant::now() + pause >= until {
                return Err(error);
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_secs(5));
        }
    }

    /// Starts the job and waits up to `wait` for its end. The job goes on when the wait runs out.
    pub fn call(&self, machine: &str, mut req: CallReq, wait: Duration) -> Result<Job> {
        req.grants = self.grants_for(machine);
        let start = Instant::now();
        let sending = start + wait.max(Duration::from_secs(10));
        let sent =
            self.keep_trying(sending, || self.post(machine, "call", &req, Duration::from_secs(10))).with_context(|| {
                format!("call `{}` on `{machine}`; repeat it with key {} and it cannot run twice", req.action, req.key)
            })?;
        let job = Self::job(&sent)?;
        if job.state.is_final() || wait.is_zero() {
            return Ok(job);
        }
        self.wait(machine, &job.id, wait.saturating_sub(start.elapsed()))
    }

    pub fn wait(&self, machine: &str, id: &str, wait: Duration) -> Result<Job> {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now()).as_secs().min(25);
            let req = JobReq { id: Some(id.into()), key: None, since: None, wait_seconds: Some(left) };
            let seen = self
                .keep_trying(deadline.max(Instant::now() + Duration::from_secs(10)), || {
                    self.post(machine, "watch", &req, Duration::from_secs(left + 10))
                })
                .with_context(|| format!("job {id} on `{machine}` goes on without this connection"))?;
            let job = Self::job(&seen)?;
            if job.state.is_final() || Instant::now() >= deadline {
                return Ok(job);
            }
        }
    }

    pub fn result(&self, machine: &str, id: &str) -> Result<Job> {
        Self::job(&self.post(machine, "result", &named(id), Duration::from_secs(10))?)
    }

    pub fn cancel(&self, machine: &str, id: &str) -> Result<Job> {
        Self::job(&self.post(machine, "cancel", &named(id), Duration::from_secs(10))?)
    }
}

/// Job ids are `j` and 32 hex digits; anything else is a key the caller chose.
fn named(text: &str) -> JobReq {
    let is_id = text.len() == 33 && text.starts_with('j') && text[1..].bytes().all(|b| b.is_ascii_hexdigit());
    let (id, key) = if is_id { (Some(text.into()), None) } else { (None, Some(text.into())) };
    JobReq { id, key, since: None, wait_seconds: None }
}

pub fn new_key() -> Result<String> {
    random_id("k")
}

pub fn parse_inputs(pairs: &[String]) -> Result<Inputs> {
    let mut inputs = Inputs::new();
    for pair in pairs {
        let Some((name, value)) = pair.split_once('=') else { bail!("`{pair}` is not name=value") };
        inputs.insert(name.into(), Value::String(value.into()));
    }
    Ok(inputs)
}

/// The command line knows only text; the action's declaration says which inputs are numbers or booleans.
pub fn typed(inputs: Inputs, described: &Value) -> Inputs {
    inputs
        .into_iter()
        .map(|(name, value)| {
            let wants_text = described["input"][&name]["type"] == "string";
            let read = value.as_str().and_then(|s| serde_json::from_str(s).ok());
            let value = if wants_text { value } else { read.unwrap_or(value) };
            (name, value)
        })
        .collect()
}
