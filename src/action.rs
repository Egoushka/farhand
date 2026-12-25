//! Action files: one TOML file declares one action.

use crate::wire::{Inputs, WireError};
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    String,
    Integer,
    Number,
    Boolean,
    Object,
    Array,
}

impl Kind {
    fn holds(self, value: &Value) -> bool {
        match self {
            Kind::String => value.is_string(),
            Kind::Integer => value.is_i64() || value.is_u64(),
            Kind::Number => value.is_number(),
            Kind::Boolean => value.is_boolean(),
            Kind::Object => value.is_object(),
            Kind::Array => value.is_array(),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Kind::String => "string",
            Kind::Integer => "integer",
            Kind::Number => "number",
            Kind::Boolean => "boolean",
            Kind::Object => "object",
            Kind::Array => "array",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    #[serde(rename = "type")]
    pub kind: Kind,
    #[serde(default)]
    pub description: String,
    /// The whole value has to match.
    pub pattern: Option<String>,
    pub one_of: Option<Vec<Value>>,
    pub default: Option<Value>,
    /// Lets a string start with `-`. Off, so a value cannot turn into an option of the command.
    #[serde(default)]
    pub allow_dash: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Text,
    Json,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    #[serde(default)]
    pub format: Format,
    /// Fields a JSON object result must have.
    #[serde(default)]
    pub fields: BTreeMap<String, Kind>,
}

fn default_timeout() -> u64 {
    60
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    #[serde(skip_deserializing)]
    pub name: String,
    pub description: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub input: BTreeMap<String, Input>,
    #[serde(default)]
    pub output: Output,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
    /// Running it twice has the same effect as running it once.
    #[serde(default)]
    pub retry_safe: bool,
    /// Answers "did it take effect?": exit 0 yes, exit 1 no, anything else cannot tell.
    pub check: Option<Vec<String>>,
    /// Exit codes that say nothing about the outcome, such as 255 from ssh.
    #[serde(default)]
    pub unknown_exit: Vec<i32>,
    /// Names of environment variables passed through. Values never appear in the job log.
    #[serde(default)]
    pub env: Vec<String>,
    pub cwd: Option<PathBuf>,
}

/// What the job runs, fixed when the call is accepted: later edits to the file do not reach it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub argv: Vec<String>,
    pub check: Option<Vec<String>>,
    pub output: Output,
    pub timeout_seconds: u64,
    pub retry_safe: bool,
    pub unknown_exit: Vec<i32>,
    pub env: Vec<String>,
    pub cwd: Option<PathBuf>,
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Splits `a{b}c` into literal and placeholder parts. `{{` and `}}` are literal braces.
fn parts(template: &str) -> Result<Vec<(bool, String)>> {
    let mut out = vec![(false, String::new())];
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' | '}' if chars.peek() == Some(&c) => {
                chars.next();
                out.last_mut().unwrap().1.push(c);
            }
            '{' => {
                let mut name = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some(c) => name.push(c),
                        None => bail!("`{template}` has an open brace"),
                    }
                }
                out.push((true, name));
                out.push((false, String::new()));
            }
            '}' => bail!("`{template}` has a stray closing brace"),
            c => out.last_mut().unwrap().1.push(c),
        }
    }
    Ok(out)
}

impl Action {
    pub fn load(path: &Path) -> Result<Action> {
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let mut action: Action = toml::from_str(&text).with_context(|| path.display().to_string())?;
        action.name = name;
        action.validate().with_context(|| path.display().to_string())?;
        Ok(action)
    }

    fn validate(&self) -> Result<()> {
        if !valid_name(&self.name) {
            bail!("the file name must be lowercase letters, digits and dashes");
        }
        if self.command.is_empty() || self.command[0].contains('{') {
            bail!("`command` needs a fixed program as its first word");
        }
        if self.check.as_ref().is_some_and(|c| c.is_empty() || c[0].contains('{')) {
            bail!("`check` needs a fixed program as its first word");
        }
        if self.timeout_seconds == 0 {
            bail!("`timeout_seconds` must be above 0");
        }
        if self.output.format == Format::Text && !self.output.fields.is_empty() {
            bail!("`output.fields` needs `output.format = \"json\"`");
        }
        for word in self.command.iter().chain(self.check.iter().flatten()) {
            for (is_input, name) in parts(word)? {
                if is_input && !self.input.contains_key(&name) {
                    bail!("`{word}` uses the undeclared input `{name}`");
                }
            }
        }
        for (name, input) in &self.input {
            if matches!(input.kind, Kind::Object | Kind::Array) {
                bail!("input `{name}` must be a string, integer, number or boolean");
            }
            if let Some(pattern) = &input.pattern {
                Regex::new(pattern).with_context(|| format!("input `{name}`"))?;
            }
            if let Some(default) = &input.default {
                input.check(name, default)?;
            }
        }
        Ok(())
    }

    pub fn plan(&self, inputs: &Inputs) -> Result<(Plan, Inputs), WireError> {
        let bad = |m: String| WireError::new("bad_input", m);
        if let Some(extra) = inputs.keys().find(|k| !self.input.contains_key(*k)) {
            return Err(bad(format!("`{}` has no input `{extra}`", self.name)));
        }
        let mut full = Inputs::new();
        for (name, input) in &self.input {
            let value = inputs.get(name).or(input.default.as_ref()).ok_or_else(|| bad(format!("input `{name}` is missing")))?;
            input.check(name, value)?;
            full.insert(name.clone(), value.clone());
        }
        let render = |words: &[String]| -> Result<Vec<String>, WireError> {
            words
                .iter()
                .map(|word| {
                    let parts = parts(word).map_err(|e| WireError::new("internal", e.to_string()))?;
                    Ok(parts
                        .into_iter()
                        .map(|(is_input, text)| match is_input {
                            false => text,
                            true => match &full[&text] {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            },
                        })
                        .collect())
                })
                .collect()
        };
        let plan = Plan {
            argv: render(&self.command)?,
            check: self.check.as_deref().map(render).transpose()?,
            output: self.output.clone(),
            timeout_seconds: self.timeout_seconds,
            retry_safe: self.retry_safe,
            unknown_exit: self.unknown_exit.clone(),
            env: self.env.clone(),
            cwd: self.cwd.clone(),
        };
        Ok((plan, full))
    }

    /// What a caller needs to use the action. The command line stays on the machine.
    pub fn describe(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "input": self.input,
            "output": self.output,
            "timeout_seconds": self.timeout_seconds,
            "retry_safe": self.retry_safe,
            "has_check": self.check.is_some(),
        })
    }
}

impl Input {
    fn check(&self, name: &str, value: &Value) -> Result<(), WireError> {
        let bad = |m: String| Err(WireError::new("bad_input", m));
        if !self.kind.holds(value) {
            return bad(format!("input `{name}` must be of type {}", self.kind.name()));
        }
        if let Some(allowed) = &self.one_of
            && !allowed.contains(value)
        {
            return bad(format!("input `{name}` must be one of {}", json!(allowed)));
        }
        let Value::String(text) = value else { return Ok(()) };
        if text.contains('\0') {
            return bad(format!("input `{name}` holds a NUL byte"));
        }
        if text.starts_with('-') && !self.allow_dash {
            return bad(format!("input `{name}` must not start with `-`"));
        }
        if let Some(pattern) = &self.pattern {
            let whole = Regex::new(&format!(r"\A(?:{pattern})\z")).map_err(|e| WireError::new("internal", e.to_string()))?;
            if !whole.is_match(text) {
                return bad(format!("input `{name}` must match `{pattern}`"));
            }
        }
        Ok(())
    }
}

impl Output {
    pub fn read(&self, bytes: &[u8]) -> Result<Value, String> {
        if self.format == Format::Text {
            return Ok(Value::String(String::from_utf8_lossy(bytes).into_owned()));
        }
        let value: Value = serde_json::from_slice(bytes).map_err(|e| format!("output is not JSON: {e}"))?;
        for (field, kind) in &self.fields {
            if !value.get(field).is_some_and(|v| kind.holds(v)) {
                return Err(format!("output field `{field}` is missing or not of type {}", kind.name()));
            }
        }
        Ok(value)
    }
}

/// Loads every action file. A broken file is reported and does not hide the others.
pub fn load_dir(dir: &Path) -> Result<(BTreeMap<String, Action>, Vec<String>)> {
    let mut actions = BTreeMap::new();
    let mut problems = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "toml") {
            continue;
        }
        match Action::load(&path) {
            Ok(action) => drop(actions.insert(action.name.clone(), action)),
            Err(e) => problems.push(format!("{e:#}")),
        }
    }
    Ok((actions, problems))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(text: &str) -> Result<Action> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("demo.toml");
        std::fs::write(&path, text)?;
        Action::load(&path)
    }

    fn inputs(value: Value) -> Inputs {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn one_input_stays_one_argument() {
        let a = action("description='d'\ncommand=['echo','{x}','n={x}']\n[input.x]\ntype='string'").unwrap();
        let (plan, _) = a.plan(&inputs(json!({"x": "a b; rm -rf $(y) {z}"}))).unwrap();
        assert_eq!(plan.argv, ["echo", "a b; rm -rf $(y) {z}", "n=a b; rm -rf $(y) {z}"]);
    }

    #[test]
    fn refuses_bad_inputs() {
        let a = action("description='d'\ncommand=['echo','{x}']\n[input.x]\ntype='string'\npattern='[a-z]+|-+'").unwrap();
        for bad in
            [json!({}), json!({"x": 1}), json!({"x": "a1"}), json!({"x": "a\n"}), json!({"x": "--"}), json!({"x": "a", "y": 1})]
        {
            assert_eq!(a.plan(&inputs(bad)).unwrap_err().kind, "bad_input");
        }
        assert!(a.plan(&inputs(json!({"x": "abc"}))).is_ok());
    }

    #[test]
    fn refuses_bad_files() {
        for bad in [
            "description='d'\ncommand=[]",
            "description='d'\ncommand=['{x}']\n[input.x]\ntype='string'",
            "description='d'\ncommand=['echo','{x}']",
            "description='d'\ncommand=['echo']\ntypo=1",
        ] {
            assert!(action(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn json_output_is_checked() {
        let out = Output { format: Format::Json, fields: [("n".to_string(), Kind::Integer)].into() };
        assert!(out.read(b"{\"n\": 1}").is_ok());
        assert!(out.read(b"{\"n\": \"1\"}").is_err());
        assert!(out.read(b"nope").is_err());
    }
}
