//! SDK owns JSON-RPC framing and dispatch. The host owns session composition.
use super::{Session, internal, invalid};
use acp::schema::{
    ProtocolVersion,
    v1::{
        AgentCapabilities, CancelNotification, InitializeRequest, InitializeResponse,
        NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse,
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

type Peer = ConnectionTo<Client>;
type Pending = Arc<Mutex<Option<(String, Arc<AtomicBool>)>>>;

enum Command {
    Initialize(Box<InitializeRequest>, Responder<InitializeResponse>),
    New(NewSessionRequest, Responder<NewSessionResponse>),
    Prompt(
        PromptRequest,
        Responder<PromptResponse>,
        Peer,
        Arc<AtomicBool>,
    ),
}

impl Command {
    fn reject(self, error: acp::Error) -> acp::Result<()> {
        match self {
            Self::Initialize(_, reply) => reply.respond_with_error(error),
            Self::New(_, reply) => reply.respond_with_error(error),
            Self::Prompt(_, reply, _, _) => reply.respond_with_error(error),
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

/// Stable v1 initialize/new/prompt/cancel over stdio. The caller supplies
/// an explicitly authorized session factory. Cancellation is cooperative
/// between native owned jobs; a running blocking job is not preempted.
/// No session/load capability or remote client tool access is advertised.
pub fn serve(
    mut make_session: impl FnMut(&Path) -> Result<Session, CallbackError>,
) -> Result<(), CallbackError> {
    let (tx, rx) = sync_channel(16);
    let pending: Pending = Arc::new(Mutex::new(None));
    let closed = Arc::new(AtomicBool::new(false));
    let initialize = tx.clone();
    let new = tx.clone();
    let prompt = tx.clone();
    let admission = pending.clone();
    let cancellation = pending.clone();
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
            async move |request: PromptRequest, reply, peer| {
                let flag = Arc::new(AtomicBool::new(false));
                let mut slot = admission
                    .lock()
                    .map_err(|_| internal("admission unavailable"))?;
                if slot.is_some() {
                    return reply.respond_with_error(invalid("another prompt is active"));
                }
                *slot = Some((request.session_id.to_string(), flag.clone()));
                match prompt.try_send(Command::Prompt(request, reply, peer, flag)) {
                    Ok(()) => Ok(()),
                    Err(TrySendError::Full(command) | TrySendError::Disconnected(command)) => {
                        *slot = None;
                        command.reject(internal("ACP host unavailable or busy"))
                    }
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notice: CancelNotification, _peer| {
                let slot = cancellation
                    .lock()
                    .map_err(|_| internal("admission unavailable"))?;
                if let Some((session, flag)) = slot.as_ref()
                    && session == &notice.session_id.to_string()
                {
                    flag.store(true, Ordering::Release);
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
        let result = futures::executor::block_on(connection.connect_to(stdio(wire_closed.clone())))
            .map_err(|_| io::Error::other("ACP transport failed"));
        wire_closed.store(true, Ordering::Release);
        result
    });
    let mut initialized = false;
    let mut sessions = BTreeMap::<String, Session>::new();
    let mut next = 0_u64;
    while !closed.load(Ordering::Acquire) {
        let command = match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(command) => command,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match command {
            Command::Initialize(request, reply) => {
                let result = if request.protocol_version == ProtocolVersion::V1 {
                    initialized = true;
                    Ok(InitializeResponse::new(ProtocolVersion::V1)
                        .agent_capabilities(AgentCapabilities::new()))
                } else {
                    Err(invalid("unsupported ACP protocol version"))
                };
                let _ = reply.respond_with_result(result);
            }
            Command::New(request, reply) => {
                let result = if !initialized {
                    Err(invalid("initialize required"))
                } else if sessions.len() >= 32
                    || !request.cwd.is_absolute()
                    || !request.mcp_servers.is_empty()
                    || !request.additional_directories.is_empty()
                {
                    Err(invalid(
                        "unsupported session configuration or session limit",
                    ))
                } else {
                    make_session(&request.cwd)
                        .map_err(|_| internal("session creation failed"))
                        .map(|session| {
                            next += 1;
                            let id = format!("session-{next}");
                            sessions.insert(id.clone(), session);
                            NewSessionResponse::new(id)
                        })
                };
                let _ = reply.respond_with_result(result);
            }
            Command::Prompt(request, reply, peer, flag) => {
                let result = if !initialized {
                    Err(invalid("initialize required"))
                } else if let Some(session) = sessions.get_mut(&request.session_id.to_string()) {
                    session.prompt(
                        request,
                        || closed.load(Ordering::Acquire) || flag.load(Ordering::Acquire),
                        |update| peer.send_notification(update),
                    )
                } else {
                    Err(invalid("unknown session"))
                };
                if let Ok(mut slot) = pending.lock() {
                    *slot = None;
                }
                let _ = reply.respond_with_result(result);
            }
        }
    }
    drop(sessions);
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
