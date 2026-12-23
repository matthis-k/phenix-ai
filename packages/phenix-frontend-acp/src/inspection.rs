//! Passive view of a session's compiled network for development clients.
use agent_client_protocol as acp;
use phenix_graph::network::CompiledNetwork;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Asks how a session is composed. The answer holds process paths, ports
/// and connections, never payloads, prompts or credentials.
/// It is available while a turn runs because it does not touch the session.
#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/sessions/graph", response = Value)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct SessionGraph {
    pub session_id: String,
}

pub(crate) fn graph(network: &CompiledNetwork) -> Value {
    let processes = network.processes();
    let end = |(index, port): (usize, &str)| json!([processes[index].path(), port]);
    json!({
        "processes": processes.iter().map(|process| json!({
            "path": process.path(),
            "inputs": process.interface().inputs().keys().collect::<Vec<_>>(),
            "outputs": process.interface().outputs().keys().collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "connections": network.connections().iter().map(|connection| json!({
            "from": end(connection.from()),
            "to": end(connection.to()),
            "capacity": connection.capacity(),
        })).collect::<Vec<_>>(),
        "inputs": network.inputs().iter().map(|(name, ends)| {
            (name.clone(), ends.iter().map(|(index, port)| end((*index, port))).collect())
        }).collect::<serde_json::Map<_, _>>(),
        "outputs": network.outputs().iter().map(|(name, (index, port))| {
            (name.clone(), end((*index, port)))
        }).collect::<serde_json::Map<_, _>>(),
    })
}
