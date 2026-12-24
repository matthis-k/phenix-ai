//! SDK owns JSON-RPC framing and dispatch. The host owns session composition.
use super::{Session, internal, invalid, management};
use acp::schema::{
    ProtocolVersion,
    v1::{
        AgentCapabilities, CancelNotification, InitializeRequest, InitializeResponse,
        ListSessionsRequest, ListSessionsResponse, LoadSessionRequest, LoadSessionResponse,
        NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse, SessionCapabilities,
        SessionListCapabilities,
    },
};
use acp::{Agent, Client, ConnectionTo, Responder};
use agent_client_protocol as acp;
use futures::SinkExt;
use phenix_kernel::CallbackError;
use std::{
    collections::BTreeMap,
    io::{self, BufRead},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    time::Duration,
};

mod session;
use session::SessionDriver;

type Peer = ConnectionTo<Client>;
type Sessions = Arc<Mutex<BTreeMap<String, SessionDriver>>>;

fn lookup(sessions: &Sessions, id: &str) -> acp::Result<Option<SessionDriver>> {
    Ok(sessions
        .lock()
        .map_err(|_| internal("session registry unavailable"))?
        .get(id)
        .cloned())
}

const MODEL_SELECTION: &str = "io.github.matthis-k.phenix-ai/modelSelection";
/// `session/load` accepts a model selection for an existing session.
const MODEL_SWITCH: &str = "io.github.matthis-k.phenix-ai/modelSwitch";
/// `_phenix/session/usage` reports the limits of a session's account.
const USAGE_REPORTS: &str = "io.github.matthis-k.phenix-ai/usageReports";
const ANONYMOUS_MODELS: &str = "io.github.matthis-k.phenix-ai/anonymousModels";
const LIVE_USER_MESSAGE: &str = "io.github.matthis-k.phenix-ai/liveUserMessage";

enum Command {
    Initialize(Box<InitializeRequest>, Responder<InitializeResponse>),
    New(NewSessionRequest, Responder<NewSessionResponse>),
    List(ListSessionsRequest, Responder<ListSessionsResponse>),
    Load(LoadSessionRequest, Responder<LoadSessionResponse>, Peer),
    Manage(management::Request, Responder<serde_json::Value>),
    Usage(management::SessionUsage, Responder<serde_json::Value>),
}

impl Command {
    fn reject(self, error: acp::Error) -> acp::Result<()> {
        match self {
            Self::Initialize(_, reply) => reply.respond_with_error(error),
            Self::New(_, reply) => reply.respond_with_error(error),
            Self::List(_, reply) => reply.respond_with_error(error),
            Self::Load(_, reply, _) => reply.respond_with_error(error),
            Self::Manage(_, reply) | Self::Usage(_, reply) => reply.respond_with_error(error),
        }
    }
}

fn submit(sender: &SyncSender<Command>, command: Command) -> acp::Result<()> {
    match sender.try_send(command) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(command) | TrySendError::Disconnected(command)) => {
            command.reject(internal("ACP host unavailable or busy"))
        }
    }
}

fn read_line(input: &mut impl BufRead) -> io::Result<Option<String>> {
    const MAX: usize = 1024 * 1024;
    let mut line = Vec::new();
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::other("unterminated ACP frame"))
            };
        }
        let end = buffer.iter().position(|byte| *byte == b'\n');
        let count = end.map_or(buffer.len(), |index| index + 1);
        if line.len().saturating_add(count) > MAX {
            return Err(io::Error::other("oversized ACP frame"));
        }
        line.extend_from_slice(&buffer[..count]);
        input.consume(count);
        if end.is_some() {
            line.pop();
            return String::from_utf8(line).map(Some).map_err(io::Error::other);
        }
    }
}

fn stdio(closed: Arc<AtomicBool>) -> impl acp::ConnectTo<Agent> {
    let (mut sender, receiver) = futures::channel::mpsc::channel::<io::Result<String>>(16);
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            match read_line(&mut input) {
                Ok(Some(line)) => {
                    if futures::executor::block_on(sender.send(Ok(line))).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = sender.try_send(Err(error));
                    break;
                }
            }
        }
        closed.store(true, Ordering::Release);
    });
    let outgoing = futures::sink::unfold(
        blocking::Unblock::new(io::stdout()),
        |mut output, line: String| async move {
            use futures::AsyncWriteExt;
            output.write_all(line.as_bytes()).await?;
            output.write_all(b"\n").await?;
            output.flush().await?;
            Ok::<_, io::Error>(output)
        },
    );
    acp::Lines::new(outgoing, receiver)
}

/// The launcher chooses whether a session may be reopened and maps the
/// opaque ID to an explicitly granted conversation store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionAction {
    Create,
    Load,
}

fn valid_id(id: &str) -> bool {
    id.len() <= 96
        && id.starts_with("s-")
        && id[2..].bytes().all(|b| b.is_ascii_digit() || b == b'-')
        && id.len() > 2
}

/// Stable ACP v1; load is advertised only for a restorable session factory.
/// The workspace resolver validates client paths and supplies the host's
/// workspace identity, including for loads of already-open sessions.
/// Cancellation retires the request without waiting for a running native job.
pub fn serve(
    restorable: bool,
    workspace_key: impl Fn(&Path) -> Result<String, CallbackError>,
    make_session: impl FnMut(SessionAction, &str, &str) -> Result<Session, CallbackError>,
) -> Result<(), CallbackError> {
    serve_on(restorable, workspace_key, make_session, None, stdio)
}

/// Only the trusted launcher installs a management grant.
pub fn serve_with_management(
    restorable: bool,
    management: &mut dyn management::Management,
) -> Result<(), CallbackError> {
    serve_on(
        restorable,
        |_| Err(io::Error::other("managed host owns workspace resolution").into()),
        |_, _, _| Err(io::Error::other("managed host owns session composition").into()),
        Some(management),
        stdio,
    )
}

pub(super) fn serve_on<T: acp::ConnectTo<Agent>>(
    restorable: bool,
    workspace_key: impl Fn(&Path) -> Result<String, CallbackError>,
    mut make_session: impl FnMut(SessionAction, &str, &str) -> Result<Session, CallbackError>,
    mut management: Option<&mut dyn management::Management>,
    transport: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
) -> Result<(), CallbackError> {
    let sessions: Sessions = Default::default();
    let mut drivers = Vec::new();
    let (tx, rx) = sync_channel(16);
    let closed = Arc::new(AtomicBool::new(false));
    let initialize = tx.clone();
    let new = tx.clone();
    let load = tx.clone();
    let list = tx.clone();
    let providers = tx.clone();
    let status = tx.clone();
    let auth_begin = tx.clone();
    let auth_poll = tx.clone();
    let auth_cancel = tx.clone();
    let models = tx.clone();
    let usage = tx.clone();
    let capabilities = tx.clone();
    let import = tx.clone();
    let revoke = tx.clone();
    let admission = sessions.clone();
    let cancellation = sessions.clone();
    let on_close = closed.clone();
    let connection = Agent
        .builder()
        .name("phenix")
        .on_receive_request(
            async move |request: InitializeRequest, reply, _peer| {
                submit(&initialize, Command::Initialize(Box::new(request), reply))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, reply, _peer| {
                submit(&new, Command::New(request, reply))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: ListSessionsRequest, reply, _peer| {
                submit(&list, Command::List(request, reply))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: LoadSessionRequest, reply, peer| {
                submit(&load, Command::Load(request, reply, peer))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: management::ProviderList, reply, _peer| {
                submit(
                    &providers,
                    Command::Manage(management::Request::Providers(request), reply),
                )
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: management::ProviderStatus, reply, _peer| {
                submit(
                    &status,
                    Command::Manage(management::Request::Status(request), reply),
                )
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: management::AuthBegin, reply, _peer| {
                submit(
                    &auth_begin,
                    Command::Manage(management::Request::AuthBegin(request), reply),
                )
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: management::AuthPoll, reply, _peer| {
                submit(
                    &auth_poll,
                    Command::Manage(management::Request::AuthPoll(request), reply),
                )
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: management::AuthCancel, reply, _peer| {
                submit(
                    &auth_cancel,
                    Command::Manage(management::Request::AuthCancel(request), reply),
                )
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: management::ProviderModels, reply, _peer| {
                submit(
                    &models,
                    Command::Manage(management::Request::Models(request), reply),
                )
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: management::SessionUsage, reply, _peer| {
                submit(&usage, Command::Usage(request, reply))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |_request: management::Capabilities, reply, _peer| {
                submit(
                    &capabilities,
                    Command::Manage(management::Request::Capabilities, reply),
                )
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: management::Import, reply, _peer| {
                submit(
                    &import,
                    Command::Manage(management::Request::Import(request), reply),
                )
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: management::Revoke, reply, _peer| {
                submit(
                    &revoke,
                    Command::Manage(management::Request::Revoke(request), reply),
                )
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, reply: Responder<PromptResponse>, peer| {
                match lookup(&admission, &request.session_id.to_string())? {
                    Some(session) => session.prompt(request, reply, peer),
                    None => reply.respond_with_error(invalid("unknown session")),
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notice: CancelNotification, _peer| {
                if let Some(session) = lookup(&cancellation, &notice.session_id.to_string())? {
                    session.cancel()?;
                }
                Ok(())
            },
            acp::on_receive_notification!(),
        )
        .on_close(move |_peer| async move {
            on_close.store(true, Ordering::Release);
            Ok(())
        });
    let wire_closed = closed.clone();
    let wire = std::thread::spawn(move || {
        let result =
            futures::executor::block_on(connection.connect_to(transport(wire_closed.clone())))
                .map_err(|_| io::Error::other("ACP transport failed"));
        wire_closed.store(true, Ordering::Release);
        result
    });
    let mut initialized = false;
    let mut echo_live_user = false;
    let mut next = 0_u64;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let mut install = |id: &str, session, workspace| -> acp::Result<()> {
        let (driver, handle) = SessionDriver::start(session, workspace, closed.clone())
            .map_err(|_| internal("session worker unavailable"))?;
        sessions
            .lock()
            .map_err(|_| internal("session registry unavailable"))?
            .insert(id.into(), driver);
        drivers.push(handle);
        Ok(())
    };
    let at_capacity = || -> acp::Result<bool> {
        Ok(sessions
            .lock()
            .map_err(|_| internal("session registry unavailable"))?
            .len()
            >= 32)
    };
    while !closed.load(Ordering::Acquire) {
        let command = match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(command) => command,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match command {
            Command::Initialize(request, reply) => {
                let result = if request.protocol_version == ProtocolVersion::V1 {
                    if !initialized {
                        echo_live_user = request
                            .client_capabilities
                            .meta
                            .as_ref()
                            .and_then(|meta| meta.get(LIVE_USER_MESSAGE))
                            .and_then(|value| value.as_bool())
                            == Some(true);
                        initialized = true;
                    }
                    let mut capabilities = AgentCapabilities::new().load_session(restorable);
                    if management
                        .as_ref()
                        .is_some_and(|host| host.can_list_sessions())
                    {
                        capabilities = capabilities.session_capabilities(
                            SessionCapabilities::new().list(SessionListCapabilities::new()),
                        );
                    }
                    let managed_selection = management
                        .as_ref()
                        .is_some_and(|host| host.can_create_sessions());
                    if echo_live_user || managed_selection {
                        capabilities.meta = Some(Default::default());
                        if let Some(meta) = capabilities.meta.as_mut() {
                            if echo_live_user {
                                meta.insert(LIVE_USER_MESSAGE.into(), true.into());
                            }
                            if managed_selection {
                                meta.insert(MODEL_SELECTION.into(), true.into());
                                if let Some(host) = management.as_ref() {
                                    if host.can_switch_models() {
                                        meta.insert(MODEL_SWITCH.into(), true.into());
                                    }
                                    if host.can_report_usage() {
                                        meta.insert(USAGE_REPORTS.into(), true.into());
                                    }
                                    if let Some(advanced) = host.advanced() {
                                        meta.insert(
                                            "io.github.matthis-k.phenix-ai/advanced".into(),
                                            advanced,
                                        );
                                    }
                                    let models = host.anonymous_models();
                                    if !models.is_empty() {
                                        meta.insert(ANONYMOUS_MODELS.into(), models.into());
                                    }
                                }
                            }
                        }
                    }
                    Ok(InitializeResponse::new(ProtocolVersion::V1)
                        .agent_capabilities(capabilities))
                } else {
                    Err(invalid("unsupported ACP protocol version"))
                };
                let _ = reply.respond_with_result(result);
            }
            Command::New(request, reply) => {
                let result = (|| {
                    if !initialized {
                        return Err(invalid("initialize required"));
                    }
                    if at_capacity()?
                        || !request.cwd.is_absolute()
                        || !request.mcp_servers.is_empty()
                        || !request.additional_directories.is_empty()
                    {
                        return Err(invalid(
                            "unsupported session configuration or session limit",
                        ));
                    }
                    next += 1;
                    let id = format!("s-{}-{stamp}-{next}", std::process::id());
                    let (mut session, workspace) = if let Some(host) = management.as_deref_mut() {
                        let selection = request
                            .meta
                            .as_ref()
                            .and_then(|meta| meta.get(MODEL_SELECTION))
                            .cloned()
                            .ok_or_else(|| {
                                invalid("explicit account and model selection required")
                            });
                        (host.create_session(&id, &request.cwd, selection?)?, None)
                    } else {
                        let workspace = workspace_key(&request.cwd)
                            .map_err(|_| invalid("workspace unavailable"))?;
                        let session = make_session(SessionAction::Create, &id, &workspace)
                            .map_err(|_| internal("session creation failed"))?;
                        (session, Some(workspace))
                    };
                    session.echo_live_user = echo_live_user;
                    install(&id, session, workspace)?;
                    Ok(NewSessionResponse::new(id))
                })();
                let _ = reply.respond_with_result(result);
            }
            Command::List(request, reply) => {
                let result = (|| {
                    if !initialized {
                        return Err(invalid("initialize required"));
                    }
                    let host = management
                        .as_ref()
                        .filter(|host| host.can_list_sessions())
                        .ok_or_else(acp::Error::method_not_found)?;
                    let cwd = match request.cwd {
                        Some(path) if path.is_absolute() => path,
                        Some(_) => return Err(invalid("absolute project required")),
                        None => {
                            std::env::current_dir().map_err(|_| internal("project unavailable"))?
                        }
                    };
                    host.list_sessions(&cwd, request.cursor.as_deref())
                })();
                let _ = reply.respond_with_result(result);
            }
            Command::Load(request, reply, peer) => {
                let id = request.session_id.to_string();
                let result = (|| {
                    if !initialized || !restorable || !valid_id(&id) {
                        return Err(invalid("session load unavailable"));
                    }
                    if !request.cwd.is_absolute()
                        || !request.mcp_servers.is_empty()
                        || !request.additional_directories.is_empty()
                    {
                        return Err(invalid("unsupported session configuration"));
                    }
                    let selection = request
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get(MODEL_SELECTION))
                        .cloned();
                    if selection.is_some()
                        && !management
                            .as_ref()
                            .is_some_and(|host| host.can_switch_models())
                    {
                        return Err(invalid("session/load cannot change model selection"));
                    }
                    let existing = lookup(&sessions, &id)?;
                    if existing.is_none() && at_capacity()? {
                        return Err(invalid("session limit"));
                    }
                    // Reserve an open session before the host revokes its provider
                    // instance or rebinds its journal. A running turn wins.
                    let existing = match existing {
                        Some(driver) => {
                            let admission = driver
                                .admit()?
                                .ok_or_else(|| invalid("this session is busy"))?;
                            Some((driver, admission))
                        }
                        None => None,
                    };
                    let (mut session, workspace) = if let Some(host) = management.as_deref_mut() {
                        let session = match selection {
                            Some(selection) => host.switch_session(&id, &request.cwd, selection),
                            None => host.load_session(&id, &request.cwd),
                        };
                        (session?, None)
                    } else {
                        let workspace = workspace_key(&request.cwd)
                            .map_err(|_| invalid("workspace unavailable"))?;
                        if let Some((driver, admission)) = existing {
                            if driver.workspace.as_deref() != Some(&workspace) {
                                return Err(invalid("session workspace mismatch"));
                            }
                            return Ok(Some((driver, admission, None)));
                        }
                        let session = make_session(SessionAction::Load, &id, &workspace)
                            .map_err(|_| invalid("session unavailable for this configuration"))?;
                        (session, Some(workspace))
                    };
                    session.echo_live_user = echo_live_user;
                    if let Some((driver, admission)) = existing {
                        return Ok(Some((driver, admission, Some(Box::new(session)))));
                    }
                    session.replay(&id, |update| peer.send_notification(update))?;
                    install(&id, session, workspace)?;
                    Ok(None)
                })();
                let _ = match result {
                    Ok(Some((driver, admission, replacement))) => {
                        driver.replay(id, reply, peer, replacement, admission)
                    }
                    Ok(None) => reply.respond_with_result(Ok(LoadSessionResponse::new())),
                    Err(error) => reply.respond_with_error(error),
                };
            }
            Command::Usage(request, reply) => {
                let query = if !initialized {
                    Err(invalid("initialize required"))
                } else if let Some(host) = management.as_deref_mut() {
                    host.session_usage(&request.session_id)
                } else {
                    Err(acp::Error::method_not_found())
                };
                match query {
                    Ok(query) => {
                        // Read-only and bounded by the provider, so shutdown
                        // does not wait for it.
                        std::thread::spawn(move || reply.respond_with_result(query()));
                    }
                    Err(error) => {
                        let _ = reply.respond_with_error(error);
                    }
                }
            }
            Command::Manage(request, reply) => {
                let result = if !initialized {
                    Err(invalid("initialize required"))
                } else if let Some(host) = management.as_deref_mut() {
                    request.dispatch(host)
                } else {
                    Err(acp::Error::method_not_found())
                };
                let _ = reply.respond_with_result(result);
            }
        }
    }
    closed.store(true, Ordering::Release);
    sessions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
    let mut driver_panicked = false;
    for driver in drivers {
        driver_panicked |= driver.join().is_err();
    }
    drop(tx);
    drop(rx);
    wire.join()
        .map_err(|_| io::Error::other("ACP transport panicked"))??;
    if driver_panicked {
        return Err(io::Error::other("ACP session driver panicked").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::read_line;
    use std::io::Cursor;

    #[test]
    fn physical_frames_are_bounded_and_not_protocol_parsed() {
        let mut input = Cursor::new(b"{}\n[]\n");
        assert_eq!(read_line(&mut input).unwrap().as_deref(), Some("{}"));
        assert_eq!(read_line(&mut input).unwrap().as_deref(), Some("[]"));
        assert!(read_line(&mut input).unwrap().is_none());
        assert!(read_line(&mut Cursor::new(b"no newline")).is_err());
        assert!(read_line(&mut Cursor::new(vec![b'a'; 1024 * 1024 + 1])).is_err());
    }
}
