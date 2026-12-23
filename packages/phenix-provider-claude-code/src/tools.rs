//! Private loopback MCP server for one Claude Code process.
//! <https://code.claude.com/docs/en/mcp>
//!
//! It describes tools and forwards calls. It cannot run one: the reply comes
//! from the agent loop, after the usual approval.
use crate::fail;
use hyper::{Request, body::Incoming, header::AUTHORIZATION, service::service_fn};
use hyper_util::rt::TokioIo;
use phenix_graph::Failure;
use phenix_provider_json::Binding;
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ListToolsResult, MetaObject,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
    },
};
use serde_json::{Value, json};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, TcpListener},
    process::Command,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
};
use tokio::sync::oneshot;
use tower_service::Service;

pub(crate) const SERVER: &str = "phenix";
const TOKEN: &str = "PHENIX_CLAUDE_CODE_MCP_TOKEN";
/// The largest value that Claude Code accepts. Beyond its limit, it replaces a
/// result with a path to a file that the model cannot open.
const RESULT_CHARACTERS: u32 = 500_000;
/// A person may take long to approve a call. Phenix ends the turn, not this.
const CALL_TIMEOUT_MS: u32 = 24 * 60 * 60 * 1000;

pub(crate) struct ToolRequest {
    pub name: String,
    pub arguments: Value,
    pub reply: oneshot::Sender<CallToolResult>,
}

pub(crate) fn name(index: usize) -> String {
    format!("tool_{index}")
}

pub(crate) struct Server {
    address: SocketAddr,
    token: String,
    calls: mpsc::Receiver<ToolRequest>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    pub(crate) fn start(bindings: &[Binding]) -> Result<Self, Failure> {
        let start = |error| Failure::external("Claude Code tool server could not start", error);
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|_| fail("no randomness for the tool server"))?;
        let token: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
        let (sender, calls) = mpsc::channel();
        let (stop, stopped) = oneshot::channel();
        let handler = Handler {
            tools: bindings.iter().enumerate().map(tool).collect(),
            calls: sender,
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(start)?;
        listener.set_nonblocking(true).map_err(start)?;
        let address = listener.local_addr().map_err(start)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(start)?;
        let expected = format!("Bearer {token}");
        let thread = thread::Builder::new()
            .name("claude-code-tools".into())
            .spawn(move || {
                // Leaving this block drops the runtime with every connection.
                runtime.block_on(async {
                    tokio::select! {
                        _ = stopped => {}
                        _ = serve(listener, handler, expected) => {}
                    }
                });
            })
            .map_err(start)?;
        Ok(Self {
            address,
            token,
            calls,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    pub(crate) fn configure(&self, command: &mut Command) {
        let config = json!({"mcpServers": {SERVER: {
            "type": "http",
            "url": format!("http://{}/", self.address),
            // Other local users can read arguments, but not the environment.
            "headers": {"Authorization": format!("Bearer ${{{TOKEN}}}")},
            "timeout": CALL_TIMEOUT_MS,
            "alwaysLoad": true,
        }}});
        command
            .arg(format!("--mcp-config={config}"))
            // Skips the prompt in Claude Code only. Phenix still decides.
            .arg(format!("--allowedTools=mcp__{SERVER}"))
            .env(TOKEN, &self.token);
        // A configured HTTP proxy cannot reach this loopback address.
        let direct = std::env::var("no_proxy")
            .or_else(|_| std::env::var("NO_PROXY"))
            .ok()
            .filter(|hosts| !hosts.is_empty())
            .map_or_else(|| "127.0.0.1".into(), |hosts| format!("{hosts},127.0.0.1"));
        command.env("no_proxy", &direct).env("NO_PROXY", direct);
    }

    pub(crate) fn poll(&self) -> Option<ToolRequest> {
        self.calls.try_recv().ok()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn tool((index, binding): (usize, &Binding)) -> Tool {
    let Value::Object(parameters) = binding.parameters() else {
        unreachable!("parameters are an object")
    };
    let mut meta = MetaObject::default();
    meta.0.insert(
        "anthropic/maxResultSizeChars".into(),
        json!(RESULT_CHARACTERS),
    );
    Tool::new(name(index), binding.description(), parameters).with_meta(meta)
}

async fn serve(listener: TcpListener, handler: Handler, expected: String) -> io::Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    // Without sessions, each POST is complete in itself. Its response is an
    // event stream with keep-alives, so a slow approval looks alive.
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default().with_legacy_session_mode(false),
    );
    let expected: Arc<str> = expected.into();
    loop {
        let (connection, _) = listener.accept().await?;
        let (service, expected) = (service.clone(), expected.clone());
        let service = service_fn(move |request: Request<Incoming>| {
            let allowed = request
                .headers()
                .get(AUTHORIZATION)
                .is_some_and(|value| value.as_bytes() == expected.as_bytes());
            let mut service = service.clone();
            async move {
                if !allowed {
                    // Closes the connection. Only Claude Code has the token.
                    return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                }
                service.call(request).await.map_err(|never| match never {})
            }
        });
        tokio::spawn(
            hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(connection), service),
        );
    }
}

#[derive(Clone)]
struct Handler {
    tools: Arc<[Tool]>,
    calls: mpsc::Sender<ToolRequest>,
}

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools.to_vec()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let ended = || ErrorData::internal_error("the Phenix turn ended", None);
        let (reply, result) = oneshot::channel();
        self.calls
            .send(ToolRequest {
                name: request.name.into(),
                arguments: Value::Object(request.arguments.unwrap_or_default()),
                reply,
            })
            .map_err(|_| ended())?;
        Ok(result.await.map_err(|_| ended())?.into())
    }
}
