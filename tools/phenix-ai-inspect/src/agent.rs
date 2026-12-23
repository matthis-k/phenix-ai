//! One running `phenix-agent`, spoken to through the official ACP client.
use acp::schema::{
    ProtocolVersion,
    v1::{
        CancelNotification, ContentBlock, InitializeRequest, LoadSessionRequest, NewSessionRequest,
        PermissionOptionKind, PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
        RequestPermissionResponse, SelectedPermissionOutcome, SessionNotification, TextContent,
    },
};
use acp::{Agent, Client, ConnectionTo, Responder};
use agent_client_protocol as acp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::oneshot,
    time::timeout,
};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

/// The offline provider answers in milliseconds.
const ANSWER: Duration = Duration::from_secs(30);

/// What to do when Phenix AI asks for permission. Every workspace here is a
/// temporary one that this process created, so allowing risks nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    #[default]
    Deny,
    Allow,
    /// Cancel the turn while it waits for the answer.
    Cancel,
}

#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/sessions/graph", response = Value)]
#[serde(rename_all = "camelCase")]
struct SessionGraph {
    session_id: String,
}

/// What arrived since it was last taken.
#[derive(Default)]
pub struct Heard {
    pub updates: Vec<Value>,
    pub permissions: Vec<Value>,
}

#[derive(Default)]
struct Shared {
    heard: Heard,
    permission: Permission,
}

fn locked(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|error| error.into_inner())
}

pub struct Running {
    connection: ConnectionTo<Agent>,
    shared: Arc<Mutex<Shared>>,
    child: Child,
    _finish: oneshot::Sender<()>,
}

/// An ACP error is an answer of the subject, so it is returned as data.
pub type Reply<T> = Result<Result<T, acp::Error>, String>;

async fn answer<T: Send>(request: impl Future<Output = Result<T, acp::Error>>) -> Reply<T> {
    timeout(ANSWER, request)
        .await
        .map_err(|_| "phenix-agent did not answer within 30 seconds".to_owned())
}

fn decide(
    request: RequestPermissionRequest,
    responder: Responder<RequestPermissionResponse>,
    connection: &ConnectionTo<Agent>,
    shared: &Mutex<Shared>,
) -> Result<(), acp::Error> {
    let mut shared = locked(shared);
    let decision = shared.permission;
    shared.heard.permissions.push(json!({
        "title": request.tool_call.fields.title,
        "decision": decision,
    }));
    let wanted = match decision {
        Permission::Allow => PermissionOptionKind::AllowOnce,
        Permission::Deny => PermissionOptionKind::RejectOnce,
        Permission::Cancel => {
            connection.send_notification(CancelNotification::new(request.session_id))?;
            return responder.respond(RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled));
        }
    };
    match request.options.iter().find(|option| option.kind == wanted) {
        Some(option) => responder.respond(RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new(option.option_id.clone()),
        ))),
        None => {
            responder.respond_with_error(acp::Error::invalid_params().data("the offered options lack the scripted one"))
        }
    }
}

impl Running {
    /// Nothing of the caller's environment reaches the subject, credentials
    /// included.
    pub async fn start(agent: &Path, home: &Path, cwd: &Path, args: &[String]) -> Result<Self, String> {
        let mut child = Command::new(agent)
            .args(args)
            .env_clear()
            .env("HOME", home)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("cannot start {}: {error}", agent.display()))?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("phenix-agent has no stdio".into());
        };
        let transport = acp::ByteStreams::new(input.compat_write(), output.compat());
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (heard, asked) = (shared.clone(), shared.clone());
        let (ready, connected) = oneshot::channel();
        let (finish, finished) = oneshot::channel::<()>();
        tokio::spawn(async move {
            Client
                .builder()
                .name("phenix-ai-inspect")
                .on_receive_notification(
                    async move |notice: SessionNotification, _connection| {
                        let update = serde_json::to_value(notice.update).map_err(acp::Error::into_internal_error)?;
                        locked(&heard).heard.updates.push(update);
                        Ok(())
                    },
                    acp::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |request: RequestPermissionRequest, responder, connection| {
                        decide(request, responder, &connection, &asked)
                    },
                    acp::on_receive_request!(),
                )
                .connect_with(transport, async move |connection: ConnectionTo<Agent>| {
                    let _ = ready.send(connection);
                    let _ = finished.await;
                    Ok(())
                })
                .await
        });
        let connection = connected.await.map_err(|_| "the ACP connection failed".to_owned())?;
        let running = Self {
            connection,
            shared,
            child,
            _finish: finish,
        };
        answer(
            running
                .connection
                .send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task(),
        )
        .await?
        .map_err(|error| format!("initialize failed: {error}"))?;
        Ok(running)
    }

    pub fn take(&self) -> Heard {
        std::mem::take(&mut locked(&self.shared).heard)
    }

    pub async fn open(&self, cwd: &Path) -> Reply<String> {
        let request = self.connection.send_request(NewSessionRequest::new(cwd));
        Ok(answer(request.block_task())
            .await?
            .map(|new| new.session_id.to_string()))
    }

    pub async fn load(&self, session: &str, cwd: &Path) -> Reply<()> {
        let request = LoadSessionRequest::new(session.to_owned(), cwd);
        Ok(answer(self.connection.send_request(request).block_task())
            .await?
            .map(|_| ()))
    }

    /// The stop reason, as on the wire.
    pub async fn prompt(&self, session: &str, text: &str, permission: Permission) -> Reply<Value> {
        locked(&self.shared).permission = permission;
        let content = vec![ContentBlock::Text(TextContent::new(text))];
        let request = PromptRequest::new(session.to_owned(), content);
        Ok(answer(self.connection.send_request(request).block_task())
            .await?
            .map(|response| json!(response.stop_reason)))
    }

    pub async fn graph(&self, session: &str) -> Reply<Value> {
        let request = SessionGraph {
            session_id: session.to_owned(),
        };
        answer(self.connection.send_request(request).block_task()).await
    }

    /// End the process without letting it finish anything, like a crash.
    pub async fn kill(mut self) -> Result<(), String> {
        self.child.kill().await.map_err(|error| error.to_string())
    }
}
