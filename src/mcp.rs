//! MCP server on stdio: the same six calls, for any agent that speaks MCP.

use crate::client::{Client, new_key};
use crate::config::Dir;
use crate::wire::{CallReq, Inputs};
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{InitializeResult, ServerCapabilities},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Long enough for most actions, short enough for the time limit MCP clients put on a tool call.
const DEFAULT_WAIT: u64 = 45;

pub struct Server {
    dir: Dir,
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiscoverArgs {
    /// Words the action's name or description must hold. Omit to list everything.
    query: Option<String>,
    /// Only this machine. Omit to ask all of them.
    machine: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DescribeArgs {
    machine: String,
    action: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CallArgs {
    machine: String,
    action: String,
    /// The inputs `describe` lists.
    #[serde(default)]
    inputs: Inputs,
    /// Your name for this one piece of work. A repeat with the same key returns the first job and runs nothing.
    key: Option<String>,
    /// What this is for; kept in the job log.
    task: Option<String>,
    /// Seconds to wait for the end, 45 when omitted. The job goes on after that.
    wait_seconds: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobArgs {
    machine: String,
    /// The job id, or the key you gave to `call`.
    job: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WatchArgs {
    machine: String,
    /// The job id.
    job: String,
    /// Seconds to wait for the end, 45 when omitted.
    wait_seconds: Option<u64>,
}

fn text(result: anyhow::Result<impl Serialize>) -> Result<String, String> {
    let value = result.map_err(|e| format!("{e:#}"))?;
    serde_json::to_string(&value).map_err(|e| e.to_string())
}

#[tool_router]
impl Server {
    fn new(dir: Dir) -> Self {
        Server { dir, tool_router: Self::tool_router() }
    }

    /// The client blocks, so it runs off the async threads. Opened per call: new machines and grants count at once.
    async fn with<T: Serialize + Send + 'static>(
        &self,
        work: impl FnOnce(Client) -> anyhow::Result<T> + Send + 'static,
    ) -> Result<String, String> {
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || text(Client::open(&dir).and_then(work))).await.map_err(|e| e.to_string())?
    }

    #[tool(description = "List the actions you may call on other machines.")]
    async fn discover(&self, Parameters(a): Parameters<DiscoverArgs>) -> Result<String, String> {
        let query = a.query.unwrap_or_default();
        self.with(move |c| match a.machine {
            Some(machine) => Ok(vec![c.discover(&machine, &query)?]),
            None => Ok(c.discover_all(&query)),
        })
        .await
    }

    #[tool(description = "Show one action's inputs, output, time limit and whether it is safe to repeat.")]
    async fn describe(&self, Parameters(a): Parameters<DescribeArgs>) -> Result<String, String> {
        self.with(move |c| c.describe(&a.machine, &a.action)).await
    }

    #[tool(
        description = "Run an action on a machine and wait for its result. After an error or a lost connection, call again with the same key: it cannot run twice. State `unknown` means nobody can tell whether it took effect; look before you repeat it under a new key."
    )]
    async fn call(&self, Parameters(a): Parameters<CallArgs>) -> Result<String, String> {
        self.with(move |c| {
            let key = a.key.map_or_else(new_key, Ok)?;
            let req = CallReq { action: a.action, key, inputs: a.inputs, task: a.task, grants: vec![] };
            c.call(&a.machine, req, Duration::from_secs(a.wait_seconds.unwrap_or(DEFAULT_WAIT)))
        })
        .await
    }

    #[tool(description = "Wait for a running job to end.")]
    async fn watch(&self, Parameters(a): Parameters<WatchArgs>) -> Result<String, String> {
        self.with(move |c| c.wait(&a.machine, &a.job, Duration::from_secs(a.wait_seconds.unwrap_or(DEFAULT_WAIT)))).await
    }

    #[tool(description = "Read a job's state and result without waiting.")]
    async fn result(&self, Parameters(a): Parameters<JobArgs>) -> Result<String, String> {
        self.with(move |c| c.result(&a.machine, &a.job)).await
    }

    #[tool(description = "Stop a job. One that already runs may have taken effect in part.")]
    async fn cancel(&self, Parameters(a): Parameters<JobArgs>) -> Result<String, String> {
        self.with(move |c| c.cancel(&a.machine, &a.job)).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Server {
    fn get_info(&self) -> InitializeResult {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(rmcp::model::Implementation::new("farhand", env!("CARGO_PKG_VERSION")))
            .with_instructions(
            "farhand runs declared actions on other machines. discover lists them, describe shows the inputs, call runs one. Every job has a key: repeating a call with the same key returns the same job and never runs it twice.",
        )
    }
}

pub async fn serve(dir: Dir) -> anyhow::Result<()> {
    Server::new(dir).serve(rmcp::transport::stdio()).await?.waiting().await?;
    Ok(())
}
