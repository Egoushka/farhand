//! Runs the real binary: daemon, runner processes and client.

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::sleep;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_farhand");

struct Box_ {
    dir: tempfile::TempDir,
    port: u16,
    daemon: Option<Child>,
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < end, "timed out: {what}");
        sleep(Duration::from_millis(30));
    }
}

impl Box_ {
    fn new() -> Box_ {
        let mut b = Box_ { dir: tempfile::tempdir().unwrap(), port: free_port(), daemon: None };
        assert!(b.cli(&["init", "box"]).status.success());
        for file in ["farhand.toml", "client.toml"] {
            b.edit(file, |t| t.replace("7433", &b.port.to_string()));
        }
        b.start();
        b
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn edit(&self, name: &str, change: impl Fn(String) -> String) {
        fs::write(self.path(name), change(fs::read_to_string(self.path(name)).unwrap())).unwrap();
    }

    fn start(&mut self) {
        let mut serve = Command::new(BIN);
        serve.args(["--config-dir", self.dir.path().to_str().unwrap(), "serve"]).stderr(Stdio::null());
        self.daemon = Some(serve.spawn().unwrap());
        until("the daemon listens", || TcpStream::connect(("127.0.0.1", self.port)).is_ok());
    }

    fn kill_daemon(&mut self) {
        let mut daemon = self.daemon.take().unwrap();
        daemon.kill().unwrap();
        daemon.wait().unwrap();
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(BIN).arg("--config-dir").arg(self.dir.path()).args(args).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.cli(args);
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)))
    }

    fn refused(&self, args: &[&str]) -> String {
        let out = self.cli(args);
        assert_eq!(out.status.code(), Some(2), "{args:?} went through");
        String::from_utf8(out.stderr).unwrap()
    }

    /// An `sh` action. `$D` is this test's directory.
    fn action(&self, name: &str, script: &str, rest: &str) {
        let script = script.replace("$D", self.dir.path().to_str().unwrap());
        let rest = rest.replace("$D", self.dir.path().to_str().unwrap());
        let text = format!("description = \"test\"\ncommand = [\"sh\", \"-c\", '''{script}''']\n{rest}\n");
        fs::write(self.path(&format!("actions/{name}.toml")), text).unwrap();
    }

    fn lines(&self, name: &str) -> usize {
        fs::read_to_string(self.path(name)).unwrap_or_default().lines().count()
    }

    fn wait_state(&self, key: &str, state: &str) -> Value {
        let mut job = Value::Null;
        until(&format!("{key} is {state}"), || {
            job = self.json(&["result", "box", key]);
            job["state"] == state
        });
        job
    }

    /// Kills the runner, and the action too when `all` is set, as a crash or the OOM killer would.
    fn crash(&self, all: bool) {
        until("the action wrote its pids", || self.lines("pids") > 0);
        let pids = fs::read_to_string(self.path("pids")).unwrap();
        let (runner, action) = pids.trim().split_once(' ').unwrap();
        let mut targets = vec![runner.to_string()];
        if all {
            targets.push(format!("-{action}"));
        }
        assert!(Command::new("kill").args(["-9", "--"]).args(targets).status().unwrap().success());
    }
}

impl Drop for Box_ {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
    }
}

const COUNT_THEN_HANG: &str = "echo x >> $D/runs; echo $PPID $$ > $D/pids; [ -e $D/fast ] || sleep 60";

#[test]
fn a_typed_result_comes_back() {
    let b = Box_::new();
    b.action(
        "add",
        "echo \"{{\\\"sum\\\": $(($1 + 1))}}\"",
        "retry_safe = true\n[output]\nformat = \"json\"\nfields = {sum = \"integer\"}",
    );
    b.edit("actions/add.toml", |t| t.replace("''']", "''', 'sh', '{n}']") + "[input.n]\ntype = \"integer\"\n");
    let job = b.json(&["call", "box", "add", "n=41"]);
    assert_eq!(job["output"], json!({"sum": 42}), "{job}");
    assert!(b.refused(&["call", "box", "add", "n=x"]).contains("must be of type integer"));
    assert!(b.refused(&["call", "box", "add"]).contains("`n` is missing"));
    assert!(b.refused(&["call", "box", "nope"]).contains("does not exist"));
    b.action("broken", "echo {oops}", "");
    assert!(b.refused(&["call", "box", "broken"]).contains("broken file"));
    let doctor = b.cli(&["doctor"]);
    assert_eq!(doctor.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("undeclared input `oops`"));
}

#[test]
fn one_key_runs_once_under_a_race() {
    let b = Box_::new();
    b.action("count", "echo x >> $D/runs; sleep 0.3", "");
    let gate = Barrier::new(12);
    let ids: Vec<Value> = std::thread::scope(|s| {
        let calls: Vec<_> = (0..12)
            .map(|_| {
                s.spawn(|| {
                    gate.wait();
                    b.json(&["call", "box", "count", "--key", "same"])["id"].clone()
                })
            })
            .collect();
        calls.into_iter().map(|c| c.join().unwrap()).collect()
    });
    assert!(ids.iter().all(|id| id == &ids[0]));
    assert_eq!(b.lines("runs"), 1);
    b.action("other", "true", "");
    assert!(b.refused(&["call", "box", "other", "--key", "same"]).contains("key_conflict"));
    fs::remove_file(b.path("actions/count.toml")).unwrap();
    assert_eq!(b.json(&["call", "box", "count", "--key", "same"])["id"], ids[0]);
}

#[test]
fn a_job_outlives_the_daemon() {
    let mut b = Box_::new();
    b.action("slow", "echo x >> $D/runs; sleep 1.5; echo done", "");
    b.cli(&["call", "box", "slow", "--key", "k", "--wait", "0"]);
    until("it runs", || b.lines("runs") == 1);
    b.kill_daemon();
    sleep(Duration::from_secs(2));
    b.start();
    assert_eq!(b.wait_state("k", "succeeded")["output"], "done\n");
    assert_eq!(b.lines("runs"), 1);
}

#[test]
fn a_crash_without_a_check_ends_unknown() {
    let b = Box_::new();
    b.action("hang", COUNT_THEN_HANG, "");
    b.cli(&["call", "box", "hang", "--key", "k", "--wait", "0"]);
    b.crash(true);
    b.wait_state("k", "unknown");
    assert_eq!(b.cli(&["call", "box", "hang", "--key", "k"]).status.code(), Some(3));
    assert_eq!(b.lines("runs"), 1);
}

#[test]
fn the_check_settles_a_crash() {
    for (exit, state) in [("0", "succeeded"), ("1", "failed"), ("7", "unknown")] {
        let b = Box_::new();
        b.action("hang", COUNT_THEN_HANG, &format!("check = [\"sh\", \"-c\", \"exit {exit}\"]"));
        b.cli(&["call", "box", "hang", "--key", "k", "--wait", "0"]);
        b.crash(true);
        b.wait_state("k", state);
        assert_eq!(b.lines("runs"), 1);
    }
}

#[test]
fn a_repeatable_action_runs_again_after_a_crash() {
    let b = Box_::new();
    b.action("hang", COUNT_THEN_HANG, "retry_safe = true");
    b.cli(&["call", "box", "hang", "--key", "k", "--wait", "0"]);
    until("the action wrote its pids", || b.lines("pids") > 0);
    fs::write(b.path("fast"), "").unwrap();
    b.crash(true);
    assert_eq!(b.wait_state("k", "succeeded")["attempt"], 2);
    assert_eq!(b.lines("runs"), 2);
}

#[test]
fn an_action_that_lost_its_runner_is_not_repeated_while_it_lives() {
    let b = Box_::new();
    b.action(
        "orphan",
        "echo x >> $D/runs; echo $PPID $$ > $D/pids; [ -e $D/again ] || sleep 4; touch $D/again",
        "retry_safe = true",
    );
    b.cli(&["call", "box", "orphan", "--key", "k", "--wait", "0"]);
    b.crash(false);
    sleep(Duration::from_millis(2500));
    assert_eq!(b.json(&["result", "box", "k"])["state"], "running");
    assert_eq!(b.lines("runs"), 1);
    b.wait_state("k", "succeeded");
    assert_eq!(b.lines("runs"), 2);
}

#[test]
fn an_exit_code_can_mean_unknown() {
    let b = Box_::new();
    b.action("link", "echo x >> $D/runs; exit 255", "unknown_exit = [255]");
    assert_eq!(b.json(&["call", "box", "link", "--key", "k"])["state"], "unknown");
    assert_eq!(b.lines("runs"), 1);
}

#[test]
fn timeout_and_cancel_stop_the_whole_group() {
    let b = Box_::new();
    let script = "sleep 60 & echo $! >> $D/children; sleep 60";
    b.action("long", script, "timeout_seconds = 2");
    assert_eq!(b.json(&["call", "box", "long"])["state"], "timed_out");
    b.action("long", script, "");
    b.cli(&["call", "box", "long", "--key", "k", "--wait", "0"]);
    until("the second child started", || b.lines("children") == 2);
    b.cli(&["cancel", "box", "k"]);
    b.wait_state("k", "cancelled");
    for child in fs::read_to_string(b.path("children")).unwrap().lines() {
        let alive = || Command::new("ps").args(["-o", "stat=", "-p", child]).output().unwrap().stdout;
        until("the child is gone", || matches!(alive().first(), None | Some(b'Z')));
    }
}

#[test]
fn grants_open_only_what_they_name() {
    let b = Box_::new();
    b.action("disk-free", "true", "");
    b.action("reboot", "true", "");
    let guest = tempfile::tempdir().unwrap();
    let as_guest = |args: &[&str]| Command::new(BIN).arg("--config-dir").arg(guest.path()).args(args).output().unwrap();
    let key = String::from_utf8(as_guest(&["init", "guest"]).stdout).unwrap().trim().to_string();
    fs::copy(b.path("client.toml"), guest.path().join("client.toml")).unwrap();
    let err = |o: Output| String::from_utf8(o.stderr).unwrap();
    assert!(err(as_guest(&["call", "box", "disk-free"])).contains("needs a grant"));

    let grant =
        b.cli(&["grant", &key, "--machine", "box", "--action", "disk-*", "--task", "t1", "--minutes", "5", "--max-calls", "2"]);
    fs::write(guest.path().join("grants/g.json"), &grant.stdout).unwrap();
    let job: Value = serde_json::from_slice(&as_guest(&["call", "box", "disk-free", "--key", "a"]).stdout).unwrap();
    assert_eq!((&job["state"], &job["task"]), (&json!("succeeded"), &json!("t1")));
    let seen: Value = serde_json::from_slice(&as_guest(&["discover", "--on", "box"]).stdout).unwrap();
    assert_eq!(seen["actions"].as_array().unwrap().len(), 1);
    assert!(err(as_guest(&["call", "box", "reboot"])).contains("forbidden"));
    // A repeat under a used key is not a new call.
    assert!(as_guest(&["call", "box", "disk-free", "--key", "a"]).status.success());
    assert!(as_guest(&["call", "box", "disk-free", "--key", "b"]).status.success());
    assert!(err(as_guest(&["call", "box", "disk-free", "--key", "c"])).contains("all are used"));
    // One caller cannot read another's job.
    assert!(b.refused(&["result", "box", job["id"].as_str().unwrap()]).contains("no such job"));

    let claims: Value = serde_json::from_slice(&grant.stdout).unwrap();
    let id = serde_json::from_str::<Value>(claims["claims"].as_str().unwrap()).unwrap()["id"].as_str().unwrap().to_string();
    b.edit("farhand.toml", |t| format!("revoked_grants = [\"{id}\"]\n{t}"));
    assert!(err(as_guest(&["call", "box", "disk-free", "--key", "d"])).contains("revoked"));
}

/// Forwards connections to the daemon. `lose` says, per connection, whether to swallow the reply.
fn proxy(to: u16, lose: impl Fn(usize) -> bool + Send + 'static) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    std::thread::spawn(move || {
        for (n, client) in listener.incoming().flatten().enumerate() {
            seen.fetch_add(1, Ordering::SeqCst);
            let lost = lose(n);
            std::thread::spawn(move || {
                let mut server = TcpStream::connect(("127.0.0.1", to)).unwrap();
                let (mut c, mut s) = (client.try_clone().unwrap(), server.try_clone().unwrap());
                std::thread::spawn(move || std::io::copy(&mut c, &mut s));
                let mut first = [0u8; 4096];
                let n = server.read(&mut first).unwrap_or(0);
                if lost {
                    let _ = client.shutdown(std::net::Shutdown::Both);
                    return;
                }
                let mut client = client;
                let _ = client.write_all(&first[..n]);
                let _ = std::io::copy(&mut server, &mut client);
            });
        }
    });
    (port, count)
}

#[test]
fn a_lost_reply_does_not_run_the_action_twice() {
    let b = Box_::new();
    b.action("count", "echo x >> $D/runs; sleep 0.5; echo fine", "");
    let (port, count) = proxy(b.port, |n| n < 3);
    b.edit("client.toml", |t| t.replace(&b.port.to_string(), &port.to_string()));
    let job = b.json(&["call", "box", "count"]);
    assert_eq!(job["output"], "fine\n");
    assert!(count.load(Ordering::SeqCst) > 3);
    assert_eq!(b.lines("runs"), 1);
}

#[test]
fn an_impostor_is_not_believed() {
    let b = Box_::new();
    let other = Box_::new();
    b.edit("client.toml", |t| t.replace(&b.port.to_string(), &other.port.to_string()));
    let out = b.cli(&["discover", "--on", "box"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("not signed by `box`"));
}

#[test]
fn a_captured_request_cannot_be_replayed() {
    let b = Box_::new();
    // Stands in for the machine and keeps the bytes of one request.
    let trap = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = trap.local_addr().unwrap().port();
    b.edit("client.toml", |t| t.replace(&b.port.to_string(), &port.to_string()));
    let mut call = Command::new(BIN);
    call.arg("--config-dir").arg(b.dir.path()).args(["discover", "--on", "box"]).stderr(Stdio::null());
    let mut call = call.spawn().unwrap();
    let (mut stream, _) = trap.accept().unwrap();
    stream.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let mut request = Vec::new();
    let _ = stream.read_to_end(&mut request);
    let _ = call.kill();
    let _ = call.wait();
    let send = |bytes: &[u8]| {
        let mut s = TcpStream::connect(("127.0.0.1", b.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        s.write_all(bytes).unwrap();
        // The connection stays open, so the read ends by its timeout.
        let mut reply = Vec::new();
        let _ = s.read_to_end(&mut reply);
        String::from_utf8(reply).unwrap()
    };
    let text = String::from_utf8(request.clone()).unwrap();
    assert!(send(text.replace("/v1/discover", "/v1/call").as_bytes()).contains("401"));
    let long = text
        .lines()
        .map(|l| if l.to_lowercase().starts_with("farhand-nonce") { format!("{l}{}", "a".repeat(100)) } else { l.into() });
    let long = long.collect::<Vec<String>>().join("\r\n") + "\r\n\r\n";
    assert!(send(long.as_bytes()).contains("over 64 bytes"));
    assert!(send(&request).starts_with("HTTP/1.1 200"));
    assert!(send(&request).contains("already used"));
}

#[test]
fn mcp_runs_an_action() {
    let b = Box_::new();
    b.action("hello", "echo hello", "");
    let mut mcp = Command::new(BIN);
    mcp.arg("--config-dir").arg(b.dir.path()).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut mcp = mcp.spawn().unwrap();
    let mut to = mcp.stdin.take().unwrap();
    let mut from = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let mut ask = |message: Value| {
        writeln!(to, "{message}").unwrap();
        if message.get("id").is_none() {
            return Value::Null;
        }
        serde_json::from_str::<Value>(&from.next().unwrap().unwrap()).unwrap()
    };
    let hello = ask(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}));
    assert_eq!(hello["result"]["serverInfo"]["name"], "farhand");
    ask(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let tools = ask(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 6);
    let reply = ask(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
        "name": "call", "arguments": {"machine": "box", "action": "hello", "key": "m"}}}));
    let job: Value = serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(job["output"], "hello\n");
    let _ = mcp.kill();
    let _ = mcp.wait();
}

#[test]
fn an_address_that_is_not_there_yet_does_not_stop_the_others() {
    let mut b = Box_::new();
    b.kill_daemon();
    // 192.0.2.1 is a documentation address, so no machine has it.
    b.edit("farhand.toml", |s| s.replace("listen = [", "listen = [\"192.0.2.1:7433\", "));
    b.start();
    b.action("hello", "echo hello", "");
    assert_eq!(b.json(&["call", "box", "hello"])["state"], "succeeded");
}
