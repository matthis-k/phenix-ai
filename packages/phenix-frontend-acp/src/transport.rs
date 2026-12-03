//! SDK owns JSON-RPC framing and dispatch. The host owns session composition.
use super::{Session, internal, invalid};
use acp::schema::{
    ProtocolVersion,
    v1::{
        AgentCapabilities, CancelNotification, InitializeRequest, InitializeResponse,
        LoadSessionRequest, LoadSessionResponse, NewSessionRequest, NewSessionResponse,
        PromptRequest,
    },
};
use acp::{Agent, Client, ConnectionTo, Responder};
use agent_client_protocol as acp;
use futures::SinkExt;
mod session;
use phenix_kernel::CallbackError;
use session::SessionDriver;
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

type Peer = ConnectionTo<Client>;
type Sessions = Arc<Mutex<BTreeMap<String, SessionDriver>>>;

fn lookup(sessions: &Sessions, id: &str) -> acp::Result<Option<SessionDriver>> {
    Ok(sessions
        .lock()
        .map_err(|_| internal("session registry unavailable"))?
        .get(id)
        .cloned())
}

const LIVE_USER_MESSAGE: &str = "io.github.matthis-k.phenix-ai/liveUserMessage";

enum Command {
    Initialize(Box<InitializeRequest>, Responder<InitializeResponse>),
    New(NewSessionRequest, Responder<NewSessionResponse>),
    Load(LoadSessionRequest, Responder<LoadSessionResponse>, Peer),
}

impl Command {
    fn reject(self, error: acp::Error) -> acp::Result<()> {
        match self {
            Self::Initialize(_, reply) => reply.respond_with_error(error),
            Self::New(_, reply) => reply.respond_with_error(error),
            Self::Load(_, reply, _) => reply.respond_with_error(error),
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
/// Cancellation retires the request without waiting for a running native job.
pub fn serve(
    restorable: bool,
    workspace_key: impl Fn(&Path) -> Result<String, CallbackError>,
    make_session: impl FnMut(SessionAction, &str, &str) -> Result<Session, CallbackError>,
) -> Result<(), CallbackError> {
    serve_on(restorable, workspace_key, make_session, stdio)
}

pub(super) fn serve_on<T: acp::ConnectTo<Agent>>(
    restorable: bool,
    workspace_key: impl Fn(&Path) -> Result<String, CallbackError>,
    mut make_session: impl FnMut(SessionAction, &str, &str) -> Result<Session, CallbackError>,
    transport: impl FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
) -> Result<(), CallbackError> {
    let sessions: Sessions = Default::default();
    let mut drivers = Vec::new();
    let (tx, rx) = sync_channel(16);
    let closed = Arc::new(AtomicBool::new(false));
    let initialize = tx.clone();
    let new = tx.clone();
    let load = tx.clone();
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
            async move |request: LoadSessionRequest, reply, peer| {
                submit(&load, Command::Load(request, reply, peer))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, reply, peer| match lookup(
                &admission,
                &request.session_id.to_string(),
            )? {
                Some(session) => session.prompt(request, reply, peer),
                None => reply.respond_with_error(invalid("unknown session")),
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
    let mut open = |action,
                    id: &str,
                    workspace: String,
                    echo_live_user|
     -> Result<SessionDriver, CallbackError> {
        // Only this command thread adds sessions. No plugin code runs under the registry lock.
        if sessions
            .lock()
            .map_err(|_| io::Error::other("session registry unavailable"))?
            .len()
            >= 32
        {
            return Err(io::Error::other("session capacity reached").into());
        }
        let mut session = make_session(action, id, &workspace)?;
        session.echo_live_user = echo_live_user;
        let (driver, handle) = SessionDriver::start(session, workspace, closed.clone())?;
        sessions
            .lock()
            .map_err(|_| io::Error::other("session registry unavailable"))?
            .insert(id.into(), driver.clone());
        drivers.push(handle);
        Ok(driver)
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
                    if echo_live_user {
                        capabilities = capabilities.meta(
                            [(LIVE_USER_MESSAGE.into(), true.into())]
                                .into_iter()
                                .collect::<acp::schema::v1::Meta>(),
                        );
                    }
                    Ok(InitializeResponse::new(ProtocolVersion::V1)
                        .agent_capabilities(capabilities))
                } else {
                    Err(invalid("unsupported ACP protocol version"))
                };
                let _ = reply.respond_with_result(result);
            }
            Command::New(request, reply) => {
                let result = if !initialized {
                    Err(invalid("initialize required"))
                } else if !request.cwd.is_absolute()
                    || !request.mcp_servers.is_empty()
                    || !request.additional_directories.is_empty()
                {
                    Err(invalid(
                        "unsupported session configuration or session limit",
                    ))
                } else {
                    next += 1;
                    let id = format!("s-{}-{stamp}-{next}", std::process::id());
                    workspace_key(&request.cwd)
                        .and_then(|workspace| {
                            open(SessionAction::Create, &id, workspace, echo_live_user)
                        })
                        .map_err(|_| invalid("session creation failed for this workspace"))
                        .map(|_| NewSessionResponse::new(id))
                };
                let _ = reply.respond_with_result(result);
            }
            Command::Load(request, reply, peer) => {
                let id = request.session_id.to_string();
                let result = (|| -> acp::Result<SessionDriver> {
                    if !initialized || !restorable || !valid_id(&id) {
                        return Err(invalid("session load unavailable"));
                    }
                    if !request.cwd.is_absolute()
                        || !request.mcp_servers.is_empty()
                        || !request.additional_directories.is_empty()
                    {
                        return Err(invalid("unsupported session configuration"));
                    }
                    let workspace = workspace_key(&request.cwd)
                        .map_err(|_| invalid("workspace unavailable"))?;
                    if let Some(driver) = lookup(&sessions, &id)? {
                        if driver.workspace != workspace {
                            return Err(invalid("session workspace mismatch"));
                        }
                        return Ok(driver);
                    }
                    open(SessionAction::Load, &id, workspace, echo_live_user)
                        .map_err(|_| invalid("session unavailable for this configuration"))
                })();
                let _ = match result {
                    Ok(driver) => driver.replay(id, reply, peer),
                    Err(error) => reply.respond_with_error(error),
                };
            }
        }
    }
    closed.store(true, Ordering::Release);
    sessions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
    for driver in drivers {
        let _ = driver.join();
    }
    drop(tx);
    drop(rx);
    wire.join()
        .map_err(|_| io::Error::other("ACP transport panicked"))??;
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
