//! Files under the config directory: farhand.toml (this machine), client.toml (other machines), actions/, grants/.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Caller {
    pub name: String,
    pub key: String,
    /// Actions this key may call.
    #[serde(default)]
    pub actions: Vec<String>,
    /// Actions this key may grant to other keys.
    #[serde(default)]
    pub may_grant: Vec<String>,
}

fn default_listen() -> Vec<String> {
    vec!["127.0.0.1:7433".into()]
}
fn default_running() -> i64 {
    8
}
fn default_keep() -> i64 {
    30
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub machine: String,
    #[serde(default = "default_listen")]
    pub listen: Vec<String>,
    pub state_dir: Option<PathBuf>,
    pub actions_dir: Option<PathBuf>,
    #[serde(default = "default_running")]
    pub max_running: i64,
    /// Finished jobs, and so their keys, are remembered this long.
    #[serde(default = "default_keep")]
    pub keep_days: i64,
    #[serde(default)]
    pub caller: Vec<Caller>,
    #[serde(default)]
    pub revoked_grants: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    /// Tried in order.
    pub urls: Vec<String>,
    pub key: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Client {
    #[serde(default)]
    pub machine: BTreeMap<String, Machine>,
}

#[derive(Debug, Clone)]
pub struct Dir(pub PathBuf);

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    toml::from_str(&text).with_context(|| path.display().to_string())
}

impl Dir {
    pub fn find(given: Option<PathBuf>) -> Result<Dir> {
        if let Some(dir) = given {
            return Ok(Dir(std::path::absolute(dir)?));
        }
        let home = std::env::var_os("HOME").context("HOME is not set; pass --config-dir")?;
        Ok(Dir(PathBuf::from(home).join(".config/farhand")))
    }

    pub fn identity(&self) -> PathBuf {
        self.0.join("identity.key")
    }

    pub fn server(&self) -> Result<Server> {
        let server: Server = read(&self.0.join("farhand.toml"))?;
        for (i, caller) in server.caller.iter().enumerate() {
            if server.caller[..i].iter().any(|c| c.key == caller.key || c.name == caller.name) {
                bail!("caller `{}` is listed twice", caller.name);
            }
        }
        Ok(server)
    }

    pub fn client(&self) -> Result<Client> {
        let path = self.0.join("client.toml");
        if path.exists() { read(&path) } else { Ok(Client::default()) }
    }

    pub fn actions(&self, server: &Server) -> PathBuf {
        self.0.join(server.actions_dir.clone().unwrap_or_else(|| "actions".into()))
    }

    pub fn state(&self, server: &Server) -> PathBuf {
        self.0.join(server.state_dir.clone().unwrap_or_else(|| "state".into()))
    }

    pub fn grants(&self) -> PathBuf {
        self.0.join("grants")
    }
}
