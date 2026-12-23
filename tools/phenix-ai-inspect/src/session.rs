//! A disposable Phenix AI with everything it did so far.
use crate::{
    agent::{Heard, Permission, Running},
    expect::unmet,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};
use tempfile::TempDir;

/// Host composition, as `phenix-agent run --profile` names it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Profile {
    /// The basic harness. Every prompt runs the `repeat` tool once.
    #[default]
    Local,
    /// The advanced harness. With `files`, the prompts `read` and `list` ask
    /// for permission to use the project, and `recall` searches the history.
    /// `read` opens `sample.txt`.
    Advanced,
    /// A prompt names one of `files` and reads it through its grant.
    ReadFixture,
}

/// How Phenix AI starts. The provider is always the offline one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Start {
    pub profile: Profile,
    /// Files for the temporary workspace, by relative path.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
    /// Keep the session on disk, so that `restart` can restore it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub durable: bool,
    #[serde(skip_serializing_if = "Limits::is_unset")]
    pub limits: Limits,
}

/// Turn limits of the launcher. Unset means unlimited.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tool_calls: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_jobs: Option<u64>,
}

impl Limits {
    fn is_unset(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "do", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    /// Run one turn.
    Prompt {
        text: String,
        /// Answer to every permission request of this turn.
        #[serde(default)]
        permission: Permission,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Kill the process and restore the session in a new one. Needs `durable`.
    Restart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Fail unless the state holds these values.
    Expect {
        /// A path into the state with a value, or a rule: at_least, at_most,
        /// contains, not. Example: {"stop": "end_turn", "answer": {"contains": "abab"}}
        state: Map<String, Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

impl Step {
    pub fn label(&self) -> &str {
        match self {
            Self::Prompt { note, .. } => note.as_deref().unwrap_or("prompt"),
            Self::Restart { note } => note.as_deref().unwrap_or("restart"),
            Self::Expect { note, .. } => note.as_deref().unwrap_or("expect"),
        }
    }
}

/// Text and tools of a stream of ACP updates.
fn project(updates: &[Value]) -> Map<String, Value> {
    let mut texts = BTreeMap::from([
        ("agent_message_chunk", String::new()),
        ("user_message_chunk", String::new()),
    ]);
    let mut tools: Vec<Value> = Vec::new();
    for update in updates {
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        if let Some(text) = texts.get_mut(kind) {
            text.push_str(update["content"]["text"].as_str().unwrap_or_default());
        } else if kind == "tool_call" {
            tools.push(json!({"id": update["toolCallId"], "title": update["title"], "status": update["status"]}));
        } else if kind == "tool_call_update"
            && let Some(tool) = tools.iter_mut().find(|tool| tool["id"] == update["toolCallId"])
        {
            tool["status"] = update["status"].clone();
            tool["output"] = update["content"][0]["content"]["text"].clone();
        }
    }
    // Ids carry the process number; a scenario that names one never repeats.
    for tool in &mut tools {
        tool.as_object_mut().map(|tool| tool.remove("id"));
    }
    Map::from_iter([
        ("answer".into(), json!(texts["agent_message_chunk"])),
        ("user".into(), json!(texts["user_message_chunk"])),
        ("tools".into(), json!(tools)),
    ])
}

pub struct Session {
    agent: PathBuf,
    start: Start,
    running: Option<Running>,
    id: String,
    turns: usize,
    last: Map<String, Value>,
    replayed: Option<Map<String, Value>>,
    /// Every ACP update since the start, in order.
    pub events: Vec<Value>,
    graph: Value,
    directory: TempDir,
}

fn relative(name: &str) -> Result<&Path, String> {
    let path = Path::new(name);
    let plain = path.components().all(|part| matches!(part, Component::Normal(_)));
    if name.is_empty() || !plain {
        return Err(format!("`{name}` must be a relative path inside the workspace"));
    }
    Ok(path)
}

impl Session {
    pub async fn start(agent: &Path, start: Start) -> Result<Self, String> {
        let directory = TempDir::new().map_err(|error| format!("temporary directory: {error}"))?;
        // Fails as soon as the workspace or the session root cannot be private.
        for name in ["workspace", "sessions", "home"] {
            create_private(&directory.path().join(name))?;
        }
        for (name, content) in &start.files {
            let path = directory.path().join("workspace").join(relative(name)?);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| format!("{name}: {error}"))?;
            }
            std::fs::write(&path, content).map_err(|error| format!("{name}: {error}"))?;
        }
        let mut session = Self {
            agent: agent.into(),
            start,
            running: None,
            id: String::new(),
            turns: 0,
            last: Map::new(),
            replayed: None,
            events: Vec::new(),
            graph: Value::Null,
            directory,
        };
        let running = session.launch().await?;
        session.id = running
            .open(&session.workspace())
            .await?
            .map_err(|error| format!("session/new failed: {error}"))?;
        session.adopt(running).await?;
        Ok(session)
    }

    fn workspace(&self) -> PathBuf {
        self.directory.path().join("workspace")
    }

    fn arguments(&self) -> Result<Vec<String>, String> {
        let start = &self.start;
        let workspace = self.workspace();
        let shown = |path: &Path| path.display().to_string();
        let profile = match start.profile {
            Profile::Local => "local",
            Profile::Advanced => "advanced",
            Profile::ReadFixture => "read-fixture",
        };
        let mut args: Vec<String> = ["run", "--frontend", "acp", "--provider", "fake", "--profile", profile]
            .map(Into::into)
            .into();
        match (start.profile, start.files.is_empty()) {
            (Profile::Local, false) => return Err("the local profile grants no files".into()),
            (Profile::Advanced, false) => args.extend(["--workspace".into(), shown(&workspace)]),
            (Profile::ReadFixture, false) => {
                for name in start.files.keys() {
                    args.extend(["--file".into(), format!("{name}={}", shown(&workspace.join(name)))]);
                }
            }
            (_, true) => {}
        }
        if start.durable {
            if start.profile == Profile::ReadFixture || !start.files.is_empty() {
                return Err("only the local and advanced profiles without files can be durable".into());
            }
            args.extend(["--session-root".into(), shown(&self.directory.path().join("sessions"))]);
        } else {
            args.push("--ephemeral".into());
        }
        for (name, limit) in [
            ("--max-tool-calls", start.limits.max_tool_calls),
            ("--max-output-bytes", start.limits.max_output_bytes),
            ("--max-jobs", start.limits.max_jobs),
        ] {
            if let Some(limit) = limit {
                args.extend([name.into(), limit.to_string()]);
            }
        }
        Ok(args)
    }

    async fn launch(&self) -> Result<Running, String> {
        let home = self.directory.path().join("home");
        Running::start(&self.agent, &home, &self.workspace(), &self.arguments()?).await
    }

    async fn adopt(&mut self, running: Running) -> Result<(), String> {
        self.graph = running
            .graph(&self.id)
            .await?
            .map_err(|error| format!("this phenix-agent does not describe its graph: {error}"))?;
        self.running = Some(running);
        Ok(())
    }

    fn running(&self) -> Result<&Running, String> {
        self.running
            .as_ref()
            .ok_or_else(|| "Phenix AI is not running; start a new session".into())
    }

    /// `Ok(Err)` is an unmet expectation. `Err` means that the step could not
    /// run; a refused turn is a result and appears in the state as `error`.
    pub async fn run(&mut self, step: &Step) -> Result<Result<(), String>, String> {
        match step {
            Step::Prompt { text, permission, .. } => {
                let running = self.running()?;
                let reply = running.prompt(&self.id, text, *permission).await?;
                let Heard { updates, permissions } = running.take();
                self.turns += 1;
                self.last = project(&updates);
                self.last.remove("user");
                self.last.insert("permissions".into(), permissions.into());
                let (stop, error) = match reply {
                    Ok(stop) => (stop, Value::Null),
                    Err(error) => (Value::Null, json!(error.to_string())),
                };
                self.last.insert("stop".into(), stop);
                self.last.insert("error".into(), error);
                self.events.extend(updates);
            }
            Step::Restart { .. } => {
                if !self.start.durable {
                    return Err("`restart` needs a session started with `durable`".into());
                }
                if let Some(running) = self.running.take() {
                    running.kill().await?;
                }
                let running = self.launch().await?;
                running
                    .load(&self.id, &self.workspace())
                    .await?
                    .map_err(|error| format!("session/load failed: {error}"))?;
                let updates = running.take().updates;
                self.replayed = Some(project(&updates));
                self.events.extend(updates);
                self.adopt(running).await?;
            }
            Step::Expect { state, .. } => return Ok(unmet(&self.state(), state)),
        }
        Ok(Ok(()))
    }

    pub fn graph(&self) -> &Value {
        &self.graph
    }

    /// The last turn, what a restart replayed and the shape of the graph.
    pub fn state(&self) -> Value {
        let paths: Vec<_> = self.graph["processes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|process| process["path"].clone())
            .collect();
        let mut state = self.last.clone();
        state.insert("turns".into(), json!(self.turns));
        state.insert("replayed".into(), json!(self.replayed));
        state.insert(
            "graph".into(),
            json!({"processes": paths, "connections": self.graph["connections"].as_array().map_or(0, Vec::len)}),
        );
        state.into()
    }
}

fn create_private(path: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(path)
        .map_err(|error| format!("{}: {error}", path.display()))
}
