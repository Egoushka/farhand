mod action;
mod auth;
mod client;
mod config;
mod mcp;
mod runner;
mod server;
mod store;
mod wire;

use anyhow::{Context, Result, bail};
use auth::{Claims, Grant, Identity};
use clap::{Parser, Subcommand};
use client::Client;
use config::Dir;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use wire::{CallReq, Job, State};

/// Run declared actions on other machines, once, with a result that survives a dropped connection.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Default: ~/.config/farhand
    #[arg(long, global = true, env = "FARHAND_CONFIG_DIR")]
    config_dir: Option<PathBuf>,
    #[command(subcommand)]
    verb: Verb,
}

#[derive(Subcommand)]
enum Verb {
    /// Create this machine's key and config files
    Init { machine: String },
    /// Print this machine's public key
    Id,
    /// Check the config, every action file and the way to every machine
    Doctor,
    /// Run the daemon
    Serve,
    #[command(hide = true)]
    RunJob { id: String },
    /// Serve MCP on stdio
    Mcp,
    /// List actions on one machine, or on all of them
    Discover {
        #[arg(long)]
        on: Option<String>,
        words: Vec<String>,
    },
    /// Show an action's inputs and output
    Describe { machine: String, action: String },
    /// Run an action and print the job. Exit: 0 succeeded, 1 not, 2 refused or unreachable, 3 unknown, 4 still running
    Call {
        machine: String,
        action: String,
        /// Inputs as name=value
        inputs: Vec<String>,
        /// The same key never runs twice; one is made up when omitted
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        task: Option<String>,
        /// Seconds to wait for the end; the job goes on after that
        #[arg(long, default_value_t = 600)]
        wait: u64,
    },
    /// Wait for a job to end
    Watch {
        machine: String,
        id: String,
        #[arg(long, default_value_t = 600)]
        wait: u64,
    },
    /// Read a job by its id or key
    Result { machine: String, job: String },
    /// Stop a job by its id or key
    Cancel { machine: String, job: String },
    /// Let another key call actions for a limited time; prints the grant
    Grant {
        /// The public key of the holder
        holder: String,
        #[arg(long)]
        machine: String,
        /// Repeatable; `*` matches any run of characters
        #[arg(long = "action", required = true)]
        actions: Vec<String>,
        #[arg(long)]
        task: String,
        #[arg(long)]
        minutes: i64,
        #[arg(long)]
        max_calls: Option<i64>,
    },
    /// List the jobs this machine ran
    Jobs {
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
}

fn init(dir: &Dir, machine: &str) -> Result<()> {
    if !action::valid_name(machine) {
        bail!("a machine name is lowercase letters, digits and dashes");
    }
    std::fs::create_dir_all(dir.0.join("actions"))?;
    std::fs::create_dir_all(dir.grants())?;
    let identity = Identity::create(&dir.identity())?;
    let key = identity.public();
    let files = [
        (
            "farhand.toml",
            format!(
                "machine = \"{machine}\"\nlisten = [\"127.0.0.1:7433\"]\n\n[[caller]]\nname = \"{machine}\"\nkey = \"{key}\"\nactions = [\"*\"]\nmay_grant = [\"*\"]\n"
            ),
        ),
        ("client.toml", format!("[machine.{machine}]\nurls = [\"http://127.0.0.1:7433\"]\nkey = \"{key}\"\n")),
        (
            "actions/uptime.toml",
            "description = \"How long this machine has been up, and its load\"\ncommand = [\"uptime\"]\nretry_safe = true\n"
                .into(),
        ),
    ];
    for (name, text) in files {
        let path = dir.0.join(name);
        if !path.exists() {
            std::fs::write(&path, text)?;
        }
    }
    println!("{key}");
    Ok(())
}

fn doctor(dir: &Dir) -> Result<ExitCode> {
    let server = dir.server()?;
    Identity::load(&dir.identity())?;
    let (actions, problems) = action::load_dir(&dir.actions(&server))?;
    for action in actions.values() {
        let open = if action.retry_safe || action.check.is_some() {
            ""
        } else {
            "  (ends `unknown` when cut off: no check, not retry_safe)"
        };
        println!("ok    {}{open}", action.name);
    }
    for address in &server.listen {
        if address.starts_with("0.0.0.0") || address.starts_with("[::]") {
            println!("warn  {address} is open to every network; calls are signed, not encrypted");
        }
    }
    for seen in Client::open(dir)?.discover_all("") {
        let name = seen["machine"].as_str().unwrap_or_default();
        match seen["error"].as_str() {
            None => println!("ok    machine {name} answers"),
            Some(error) => println!("warn  machine {name}: {error}"),
        }
    }
    for problem in &problems {
        println!("bad   {problem}");
    }
    Ok(if problems.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn show(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn report(job: &Job) -> Result<ExitCode> {
    show(job)?;
    Ok(ExitCode::from(match job.state {
        State::Succeeded => 0,
        State::Failed | State::TimedOut | State::Cancelled => 1,
        State::Unknown => 3,
        State::Accepted | State::Running | State::Settling => 4,
    }))
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?)
}

fn run(cli: Cli) -> Result<ExitCode> {
    let dir = Dir::find(cli.config_dir)?;
    let store = |dir: &Dir| -> Result<store::Store> { store::Store::open(&dir.state(&dir.server()?)) };
    match cli.verb {
        Verb::Init { machine } => init(&dir, &machine)?,
        Verb::Id => println!("{}", Identity::load(&dir.identity())?.public()),
        Verb::Doctor => return doctor(&dir),
        Verb::Serve => runtime()?.block_on(server::serve(dir))?,
        Verb::RunJob { id } => runner::run(&store(&dir)?, &id).with_context(|| format!("job {id}"))?,
        Verb::Mcp => runtime()?.block_on(mcp::serve(dir))?,
        Verb::Discover { on, words } => {
            let (client, query) = (Client::open(&dir)?, words.join(" "));
            match on {
                Some(machine) => show(&client.discover(&machine, &query)?)?,
                None => show(&client.discover_all(&query))?,
            }
        }
        Verb::Describe { machine, action } => show(&Client::open(&dir)?.describe(&machine, &action)?)?,
        Verb::Call { machine, action, inputs, key, task, wait } => {
            let client = Client::open(&dir)?;
            let mut inputs = client::parse_inputs(&inputs)?;
            if !inputs.is_empty() {
                inputs = client::typed(inputs, &client.describe(&machine, &action)?);
            }
            let key = key.map_or_else(client::new_key, Ok)?;
            // Printed first: if this process dies, the key still finds the job.
            eprintln!("key {key}");
            let req = CallReq { action, key, inputs, task, grants: vec![] };
            return report(&client.call(&machine, req, Duration::from_secs(wait))?);
        }
        Verb::Watch { machine, id, wait } => {
            return report(&Client::open(&dir)?.wait(&machine, &id, Duration::from_secs(wait))?);
        }
        Verb::Result { machine, job } => return report(&Client::open(&dir)?.result(&machine, &job)?),
        Verb::Cancel { machine, job } => show(&Client::open(&dir)?.cancel(&machine, &job)?)?,
        Verb::Grant { holder, machine, actions, task, minutes, max_calls } => {
            let identity = Identity::load(&dir.identity())?;
            let from = auth::now();
            let id = auth::random_id("g")?;
            let until = from + minutes * 60;
            let claims = Claims { id, issuer: identity.public(), holder, machine, actions, task, from, until, max_calls };
            show(&Grant::issue(&identity, &claims)?)?;
        }
        Verb::Jobs { limit } => {
            for j in store(&dir)?.recent(limit)? {
                println!("{}  {:<9}  {}  by {}  {}", j.id, j.state.as_str(), j.action, j.caller, j.detail.unwrap_or_default());
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("farhand: {e:#}");
            ExitCode::from(2)
        }
    }
}
