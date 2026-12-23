//! OpenAI function-name, argument-envelope and feedback adaptation.
use crate::fail;
use phenix_agent::{ToolCall, ToolOutcome, ToolResult, model::context::ModelContext};
use phenix_graph::Failure;
use phenix_provider_json::{Binding, Codecs};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub(crate) struct WireCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

struct Pending {
    wire: WireCall,
    call: ToolCall,
    text: String,
    reasoning: Vec<Value>,
}

#[derive(Default)]
pub(crate) struct Exchange {
    bindings: Vec<Binding>,
    pending: Mutex<Option<Pending>>,
}

fn name(index: usize) -> String {
    format!("tool_{index}")
}

impl Exchange {
    pub(crate) fn declarations(&self) -> Vec<Value> {
        self.bindings
            .iter()
            .enumerate()
            .map(|(index, binding)| {
                json!({
                    "type": "function",
                    "function": {
                        "name": name(index),
                        "description": format!(
                            "{}/{}: {}",
                            binding.environment(),
                            binding.descriptor().name,
                            binding.descriptor().description
                        ),
                        "parameters": {
                            "type": "object",
                            "properties": {"value": binding.arguments().json_schema()},
                            "required": ["value"],
                            "additionalProperties": false
                        }
                    }
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn accept(&self, wire: WireCall, text: String) -> Result<ToolCall, Failure> {
        self.accept_with_reasoning(wire, text, vec![])
    }

    pub(crate) fn accept_with_reasoning(
        &self,
        wire: WireCall,
        text: String,
        reasoning: Vec<Value>,
    ) -> Result<ToolCall, Failure> {
        if wire.id.is_empty() {
            return Err(fail("missing OpenAI tool call ID"));
        }
        let (index, binding) = self
            .bindings
            .iter()
            .enumerate()
            .find(|(index, _)| name(*index) == wire.name)
            .ok_or_else(|| fail("unselected OpenAI tool name"))?;
        debug_assert_eq!(name(index), wire.name);
        let args: Value = serde_json::from_str(&wire.arguments)
            .map_err(|_| fail("invalid OpenAI tool arguments JSON"))?;
        let value = args
            .as_object()
            .filter(|object| object.len() == 1)
            .and_then(|object| object.get("value"))
            .ok_or_else(|| fail("missing OpenAI tool argument envelope"))?;
        let call = ToolCall {
            name: binding.descriptor().name.clone(),
            environment: binding.environment().into(),
            arguments: binding.arguments().decode(value.clone())?,
        };
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| fail("OpenAI tool exchange lock poisoned"))?;
        if pending.is_some() {
            return Err(fail("OpenAI tool call already pending"));
        }
        *pending = Some(Pending {
            wire,
            call: call.clone(),
            text,
            reasoning,
        });
        Ok(call)
    }
}

pub(crate) struct Turn {
    pub messages: Vec<Value>,
    pub exchange: Arc<Exchange>,
}

impl Turn {
    pub(crate) fn new(
        prompt: &str,
        context: &ModelContext,
        codecs: &Codecs,
    ) -> Result<Self, Failure> {
        let exchange = Arc::new(Exchange {
            bindings: codecs.bind(&context.tools)?,
            ..Default::default()
        });
        let mut messages = Vec::new();
        let mut historical_names = BTreeMap::new();
        for skill in context.skills.values() {
            messages.push(json!({"role": "system", "content": skill.instructions}));
        }
        for recovery in &context.recovery {
            messages.push(json!({"role": "user", "content": recovery}));
        }
        for (turn_index, turn) in context.history.iter().enumerate() {
            messages.push(json!({"role": "user", "content": turn.prompt}));
            let mut position = 0;
            for (index, tool) in turn.tools.iter().enumerate() {
                let next = usize::try_from(tool.position)
                    .map_err(|_| fail("invalid historical tool position"))?;
                let text = turn
                    .assistant
                    .get(position..next)
                    .ok_or_else(|| fail("invalid historical tool text boundary"))?;
                // History is data, not a request to restore execution authority.
                // A tool-scoped codec wins; otherwise its native schema selects one.
                let selected = exchange.bindings.iter().position(|binding| {
                    binding.environment() == tool.call.environment
                        && binding.descriptor().name == tool.call.name
                });
                let name = if let Some(index) = selected {
                    name(index)
                } else {
                    let next = historical_names.len();
                    historical_names
                        .entry((tool.call.environment.clone(), tool.call.name.clone()))
                        .or_insert_with(|| format!("history_tool_{next}"))
                        .clone()
                };
                let arguments = codecs
                    .for_tool(
                        &tool.call.environment,
                        &tool.call.name,
                        tool.call.arguments.schema(),
                    )
                    .ok_or_else(|| fail("missing JSON codec for historical tool arguments"))?
                    .encode(&tool.call.arguments)?;
                let wire = WireCall {
                    id: format!("history_{turn_index}_{index}"),
                    name,
                    arguments: json!({"value": arguments}).to_string(),
                };
                append_exchange(
                    &mut messages,
                    &wire,
                    text,
                    &tool.call,
                    &tool.outcome,
                    codecs,
                )?;
                position = next;
            }
            messages.push(json!({"role": "assistant", "content": &turn.assistant[position..]}));
        }
        messages.push(json!({"role": "user", "content": prompt}));
        Ok(Self { messages, exchange })
    }

    pub(crate) fn feedback(&mut self, result: &ToolResult, codecs: &Codecs) -> Result<(), Failure> {
        let pending = self
            .exchange
            .pending
            .lock()
            .map_err(|_| fail("OpenAI tool exchange lock poisoned"))?
            .take()
            .ok_or_else(|| fail("unsolicited OpenAI tool feedback"))?;
        if result.invocation().call() != &pending.call {
            return Err(fail("OpenAI tool feedback mismatch"));
        }
        // The encrypted reasoning items are valid only within this turn.
        // Never persist them in the provider-neutral journal.
        self.messages.extend(pending.reasoning);
        append_exchange(
            &mut self.messages,
            &pending.wire,
            &pending.text,
            &pending.call,
            result.outcome(),
            codecs,
        )
    }
}

fn append_exchange(
    messages: &mut Vec<Value>,
    wire: &WireCall,
    text: &str,
    call: &ToolCall,
    outcome: &ToolOutcome,
    codecs: &Codecs,
) -> Result<(), Failure> {
    let output = outcome
        .output()
        .map(|output| {
            codecs
                .for_tool(&call.environment, &call.name, output.schema())
                .ok_or_else(|| fail("missing JSON codec for tool feedback"))?
                .encode(output)
        })
        .transpose()?;
    messages.push(json!({
        "role": "assistant",
        "content": text,
        "tool_calls": [{
            "id": wire.id,
            "type": "function",
            "function": {"name": wire.name, "arguments": wire.arguments}
        }]
    }));
    messages.push(json!({
        "role": "tool",
        "tool_call_id": wire.id,
        "content": json!({"output": output, "failure": outcome.failure()}).to_string()
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use phenix_agent::{
        ToolInvocation, ToolValue,
        conversation::{ToolExchange, TurnRecord},
        tools::ToolDescriptor,
    };
    use phenix_graph::ContractValue;
    use phenix_provider_json::{Codec, text};
    use std::collections::BTreeMap;

    fn fixture() -> (Codecs, ModelContext) {
        let mut codecs = Codecs::new();
        codecs.register(text()).unwrap();
        codecs
            .register(Codec::serde::<i64>(json!({"type": "integer"})))
            .unwrap();
        let descriptor = ToolDescriptor {
            name: "lookup".into(),
            description: "Lookup".into(),
            arguments: String::schema(),
            result: i64::schema(),
        };
        let context = ModelContext {
            tools: BTreeMap::from([
                (
                    "local".into(),
                    BTreeMap::from([("lookup".into(), descriptor.clone())]),
                ),
                (
                    "remote".into(),
                    BTreeMap::from([("lookup".into(), descriptor)]),
                ),
            ]),
            ..Default::default()
        };
        (codecs, context)
    }

    #[test]
    fn reviewed_recovery_is_context_without_executable_tool_authority() {
        let context = ModelContext {
            recovery: vec![
                "Interrupted turn 0; local/removed: UNKNOWN; review: inspected, retain the effect"
                    .into(),
            ],
            ..Default::default()
        };
        let turn = Turn::new("continue", &context, &Codecs::new()).unwrap();
        assert_eq!(turn.messages[0]["role"], "user");
        assert_eq!(turn.messages[0]["content"], context.recovery[0]);
        assert!(turn.exchange.declarations().is_empty());
        assert!(
            turn.exchange
                .accept(
                    WireCall {
                        id: "retry".into(),
                        name: "removed".into(),
                        arguments: "{}".into(),
                    },
                    String::new()
                )
                .is_err()
        );
    }

    #[test]
    fn selected_tool_and_correlated_feedback_roundtrip() {
        let (codecs, context) = fixture();
        let mut turn = Turn::new("prompt", &context, &codecs).unwrap();
        assert_eq!(turn.exchange.declarations().len(), 2);
        let call = turn
            .exchange
            .accept(
                WireCall {
                    id: "call_1".into(),
                    name: "tool_1".into(),
                    arguments: json!({"value": "query"}).to_string(),
                },
                "thinking".into(),
            )
            .unwrap();
        assert_eq!(call.environment, "remote");
        assert_eq!(call.name, "lookup");
        assert_eq!(call.arguments.as_text(), Some("query"));
        let result = ToolInvocation::new(call).complete(ToolOutcome::Succeeded {
            output: ToolValue::new(&42_i64),
        });
        turn.feedback(&result, &codecs).unwrap();
        assert_eq!(turn.messages[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(turn.messages[2]["tool_call_id"], "call_1");
        let content: Value =
            serde_json::from_str(turn.messages[2]["content"].as_str().unwrap()).unwrap();
        assert_eq!(content["output"], 42);
        assert!(turn.feedback(&result, &codecs).is_err());
    }

    #[test]
    fn rejects_unselected_or_malformed_calls() {
        let (codecs, context) = fixture();
        let turn = Turn::new("prompt", &context, &codecs).unwrap();
        for (name, arguments) in [
            ("tool_99", r#"{"value":"query"}"#),
            ("tool_0", r#"{"value":1}"#),
            ("tool_0", r#"{"value":"query","other":1}"#),
        ] {
            assert!(
                turn.exchange
                    .accept(
                        WireCall {
                            id: "call".into(),
                            name: name.into(),
                            arguments: arguments.into(),
                        },
                        String::new(),
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn durable_history_preserves_order_and_native_types() {
        let (codecs, mut context) = fixture();
        context.history.push(TurnRecord {
            prompt: "first".into(),
            assistant: "héllo".into(),
            tools: vec![ToolExchange {
                position: 3,
                call: ToolCall {
                    name: "lookup".into(),
                    environment: "local".into(),
                    arguments: "query".into(),
                },
                outcome: ToolOutcome::Succeeded {
                    output: ToolValue::new(&42_i64),
                },
            }],
        });
        let turn = Turn::new("next", &context, &codecs).unwrap();
        assert_eq!(turn.messages[1]["content"], "hé");
        assert_eq!(turn.messages[1]["tool_calls"][0]["id"], "history_0_0");
        assert_eq!(turn.messages[2]["tool_call_id"], "history_0_0");
        assert_eq!(turn.messages[3]["content"], "llo");
        assert_eq!(turn.messages[4]["content"], "next");
        context.history[0].tools[0].position = 2;
        assert!(Turn::new("next", &context, &codecs).is_err());
    }

    #[test]
    fn failed_integer_tool_needs_no_unrelated_text_codec() {
        let mut codecs = Codecs::new();
        codecs
            .register(Codec::serde::<i64>(json!({"type": "integer"})))
            .unwrap();
        let context = ModelContext {
            tools: BTreeMap::from([(
                "local".into(),
                BTreeMap::from([(
                    "increment".into(),
                    ToolDescriptor {
                        name: "increment".into(),
                        description: String::new(),
                        arguments: i64::schema(),
                        result: i64::schema(),
                    },
                )]),
            )]),
            ..Default::default()
        };
        let mut turn = Turn::new("next", &context, &codecs).unwrap();
        let call = turn
            .exchange
            .accept(
                WireCall {
                    id: "call_integer".into(),
                    name: "tool_0".into(),
                    arguments: r#"{"value":1}"#.into(),
                },
                String::new(),
            )
            .unwrap();
        let result = ToolInvocation::new(call).complete(ToolOutcome::Failed {
            output: None,
            reason: "denied".into(),
        });
        turn.feedback(&result, &codecs).unwrap();
        let content: Value =
            serde_json::from_str(turn.messages[2]["content"].as_str().unwrap()).unwrap();
        assert_eq!(content["failure"], "denied");
        assert!(content["output"].is_null());
    }

    #[test]
    fn history_replays_without_restoring_removed_tool_authority() {
        let (mut codecs, mut context) = fixture();
        codecs
            .register_for(
                "local",
                "lookup",
                Codec::new::<String>(
                    json!({"type": "object"}),
                    |_| Err(fail("archived mapping is encode-only")),
                    |query| Ok(json!({"archived_query": query})),
                ),
            )
            .unwrap();
        codecs
            .register_for(
                "local",
                "lookup",
                Codec::new::<i64>(
                    json!({"type": "string"}),
                    |_| Err(fail("archived mapping is encode-only")),
                    |count| Ok(json!(format!("archived-{count}"))),
                ),
            )
            .unwrap();
        context.history.push(TurnRecord {
            prompt: "first".into(),
            assistant: "answer".into(),
            tools: vec![ToolExchange {
                position: 0,
                call: ToolCall {
                    name: "lookup".into(),
                    environment: "local".into(),
                    arguments: "query".into(),
                },
                outcome: ToolOutcome::Succeeded {
                    output: ToolValue::new(&42_i64),
                },
            }],
        });
        context.tools.clear();
        let turn = Turn::new("next", &context, &codecs).unwrap();
        assert!(turn.exchange.declarations().is_empty());
        assert_eq!(turn.messages[2]["tool_call_id"], "history_0_0");
        let function = &turn.messages[1]["tool_calls"][0]["function"];
        let args: Value = serde_json::from_str(function["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args, json!({"value": {"archived_query": "query"}}));
        let reply: Value =
            serde_json::from_str(turn.messages[2]["content"].as_str().unwrap()).unwrap();
        assert_eq!(reply["output"], "archived-42");
        let historical_name = function["name"].as_str().unwrap();
        assert!(
            turn.exchange
                .accept(
                    WireCall {
                        id: "new_call".into(),
                        name: historical_name.into(),
                        arguments: r#"{"value":"query"}"#.into(),
                    },
                    String::new()
                )
                .is_err()
        );
    }
}
