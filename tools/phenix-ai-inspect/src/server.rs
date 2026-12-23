//! MCP tools over one disposable session.
use crate::{
    scenario::{Scenario, play_file, valid_name},
    session::{Session, Start, Step},
};
use rmcp::{
    ServerHandler,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::Mutex;

struct Open {
    session: Session,
    start: Start,
    /// Everything that worked since the start, in order.
    steps: Vec<Step>,
}

#[derive(Clone)]
pub struct Inspector {
    agent: PathBuf,
    scenarios: PathBuf,
    open: Arc<Mutex<Option<Open>>>,
}

#[derive(Deserialize, JsonSchema)]
pub struct Act {
    /// Steps to run in order. Stops at the first one that fails.
    steps: Vec<Step>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    /// Last turn, restored history and process paths.
    State,
    /// The compiled network: processes, ports and connections.
    Graph,
    /// Every ACP update so far, as on the wire.
    Events,
}

#[derive(Deserialize, JsonSchema)]
pub struct Inspect {
    topic: Topic,
}

#[derive(Deserialize, JsonSchema)]
pub struct Save {
    /// Lowercase words joined by hyphens. Becomes the file name.
    name: String,
    /// What would be wrong if this broke.
    description: String,
    /// What must hold at the end, in `expect` form. Optional when the session
    /// already contains `expect` steps.
    expect: Option<Map<String, Value>>,
    /// Replace an existing scenario of this name.
    #[serde(default)]
    replace: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct Replay {
    /// Scenario name, without `.json`.
    name: String,
}

fn reply(result: Result<String, String>) -> CallToolResult {
    match result {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(text) => CallToolResult::error(vec![ContentBlock::text(text)]),
    }
}

#[tool_router]
impl Inspector {
    pub fn new(agent: PathBuf, scenarios: PathBuf) -> Self {
        Self {
            agent,
            scenarios,
            open: Arc::default(),
        }
    }

    async fn begin(&self, start: Start) -> Result<Open, String> {
        let session = Session::start(&self.agent, start.clone()).await?;
        Ok(Open {
            session,
            start,
            steps: Vec::new(),
        })
    }

    #[tool(
        description = "Start a Phenix AI with the offline provider in a temporary workspace, ending any earlier one."
    )]
    async fn start(&self, Parameters(start): Parameters<Start>) -> CallToolResult {
        let mut open = self.open.lock().await;
        *open = None;
        reply(match self.begin(start).await {
            Ok(begun) => {
                let state = begun.session.state().to_string();
                *open = Some(begun);
                Ok(state)
            }
            Err(error) => Err(error),
        })
    }

    #[tool(
        description = "Prompt Phenix AI, restart it or check expectations, and return the state. Starts a `local` session if none runs. A refused or cancelled turn is a result, not a failure: see `error` and `stop` in the state."
    )]
    async fn act(&self, Parameters(act): Parameters<Act>) -> CallToolResult {
        let mut open = self.open.lock().await;
        if open.is_none() {
            match self.begin(Start::default()).await {
                Ok(begun) => *open = Some(begun),
                Err(error) => return reply(Err(error)),
            }
        }
        let Some(current) = open.as_mut() else {
            return reply(Err("no session".into()));
        };
        for (index, step) in act.steps.into_iter().enumerate() {
            if let Err(error) = current.session.run(&step).await.and_then(|met| met) {
                let problem = format!("step {} {}: {error}", index + 1, step.label());
                return reply(Err(
                    json!({"problem": problem, "state": current.session.state()}).to_string()
                ));
            }
            current.steps.push(step);
        }
        reply(Ok(json!({"state": current.session.state()}).to_string()))
    }

    #[tool(description = "Read the state, the compiled graph or every ACP event of the running session.")]
    async fn inspect(&self, Parameters(inspect): Parameters<Inspect>) -> CallToolResult {
        let open = self.open.lock().await;
        let Some(current) = open.as_ref() else {
            return reply(Err("nothing runs; use `start` or `act`".into()));
        };
        reply(Ok(match inspect.topic {
            Topic::State => current.session.state().to_string(),
            Topic::Graph => current.session.graph().to_string(),
            Topic::Events => json!(current.session.events).to_string(),
        }))
    }

    #[tool(
        description = "Turn this session into a test: write its successful steps and what must hold to a scenario file. It is saved only after two fresh runs reproduce it. Tell the person what it checks; they decide whether that is right."
    )]
    async fn save_scenario(&self, Parameters(save): Parameters<Save>) -> CallToolResult {
        let open = self.open.lock().await;
        reply(match open.as_ref() {
            Some(current) => self.save(current, save).await,
            None => Err("there is no session to save".into()),
        })
    }

    async fn save(&self, current: &Open, save: Save) -> Result<String, String> {
        let mut steps = current.steps.clone();
        steps.extend(save.expect.map(|state| Step::Expect { state, note: None }));
        let scenario = Scenario {
            version: 1,
            name: save.name,
            description: save.description,
            start: current.start.clone(),
            steps,
        };
        scenario.check()?;
        let target = self.scenarios.join(format!("{}.json", scenario.name));
        if target.exists() && !save.replace {
            return Err(format!("{} exists; pass `replace` to change it", target.display()));
        }
        let mut log = String::new();
        for _ in 0..2 {
            let report = scenario.play(&self.agent).await;
            if !report.passed {
                return Err(format!("not saved, a fresh run did not reproduce it:\n{}", report.log));
            }
            log = report.log;
        }
        let file = scenario.to_file().map_err(|error| error.to_string())?;
        std::fs::write(&target, file).map_err(|error| format!("{}: {error}", target.display()))?;
        Ok(format!("Saved {}\n{log}", target.display()))
    }

    #[tool(description = "Run a saved scenario in a fresh Phenix AI, the way CI does.")]
    async fn replay_scenario(&self, Parameters(which): Parameters<Replay>) -> CallToolResult {
        if !valid_name(&which.name) {
            return reply(Err(format!("`{}` is not a scenario name", which.name)));
        }
        let report = play_file(&self.agent, &self.scenarios.join(format!("{}.json", which.name))).await;
        reply(if report.passed { Ok(report.log) } else { Err(report.log) })
    }
}

#[tool_handler(
    name = "phenix-ai-inspect",
    instructions = "Operate and inspect a disposable Phenix AI. It is the subject, not your assistant: its provider is an offline fixture whose answers follow fixed rules, so judge the harness, not the text. Work with `act`, look closer with `inspect`, and keep a finding with `save_scenario`."
)]
impl ServerHandler for Inspector {}
