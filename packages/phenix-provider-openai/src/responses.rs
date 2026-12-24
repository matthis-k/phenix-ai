//! ChatGPT supports stateless streaming Responses. Reuse the host-selected
//! bindings, typed feedback and bounded SSE transport from Chat Completions.
//! <https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference>
use super::{
    fail, problem,
    tools::{Turn, WireCall},
};
use phenix_agent::model::status::Usage;
use phenix_graph::Failure;
use phenix_provider::Limits;
use serde_json::{Value, json};

const NAMESPACE: &str = "phenix";

pub(super) fn request(model: &str, turn: &Turn, limits: Limits) -> Result<Vec<u8>, Failure> {
    let mut input = Vec::new();
    for message in &turn.messages {
        let content = &message["content"];
        match message["role"].as_str() {
            Some("system") => input.push(json!({"role":"developer","content":content})),
            Some("tool") => input.push(json!({"type":"function_call_output","call_id":message["tool_call_id"],"output":content})),
            Some("assistant") => {
                if content.as_str().is_some_and(|text| !text.is_empty()) {
                    input.push(json!({"role":"assistant","content":content}));
                }
                if let Some(calls) = message["tool_calls"].as_array() {
                    for call in calls {
                        let function = &call["function"];
                        input.push(json!({"type":"function_call","namespace":NAMESPACE,"call_id":call["id"],
                            "name":function["name"],"arguments":function["arguments"]}));
                    }
                }
            }
            Some("user") => input.push(message.clone()),
            None if message["type"]=="reasoning" => input.push(message.clone()),
            _ => return Err(fail("invalid Responses input")),
        }
    }
    let mut body = json!({"model":model,"store":false,"stream":true,"input":input});
    let declarations: Vec<_> = turn
        .exchange
        .declarations()
        .into_iter()
        .map(|mut entry| {
            let mut function = entry["function"].take();
            function["type"] = json!("function");
            function["strict"] = json!(false);
            function
        })
        .collect();
    if !declarations.is_empty() {
        body["tools"] = json!([{"type":"namespace","name":NAMESPACE,
            "description":"Tools selected by the Phenix host","tools":declarations}]);
        body["parallel_tool_calls"] = json!(false);
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    let bytes = serde_json::to_vec(&body).map_err(|_| fail("Responses serialization failed"))?;
    if limits.request_bytes.is_some_and(|max| bytes.len() > max) {
        return Err(fail("Responses request exceeds byte limit"));
    }
    Ok(bytes)
}

pub(super) enum Event {
    Ignore,
    Delta(String),
    /// One finished output item.
    Item(Value),
    Complete {
        call: Option<WireCall>,
        reasoning: Vec<Value>,
        usage: Option<Usage>,
    },
}

/// Stream text immediately. Only a completed response can trigger a tool.
/// Plan inference may complete without repeating its output, so `items` holds
/// what the stream finished before. Partial arguments, failures and
/// unsupported tools cannot.
pub(super) fn event(data: &str, text: &str, items: &[Value]) -> Result<Event, Failure> {
    let unreadable = |what: &str| Failure::from(problem::unreadable(what));
    let frame: Value = serde_json::from_str(data).map_err(|_| unreadable("event"))?;
    let kind = frame["type"]
        .as_str()
        .ok_or_else(|| unreadable("event type"))?;
    match kind {
        "response.output_text.delta" | "response.refusal.delta" => {
            return Ok(Event::Delta(
                frame["delta"]
                    .as_str()
                    .ok_or_else(|| unreadable(kind))?
                    .into(),
            ));
        }
        "response.output_item.done" => return Ok(Event::Item(frame["item"].clone())),
        "response.completed" => {}
        "response.failed" | "response.incomplete" | "response.cancelled" | "error" => {
            // Failed responses nest the error; `error` events carry it directly.
            let error = [
                &frame["response"]["error"],
                &frame["response"]["incomplete_details"],
                &frame["error"],
                &frame,
            ]
            .into_iter()
            .find(|error| error.is_object())
            .unwrap_or(&Value::Null);
            return Err(problem::failed(kind, error).into());
        }
        // Only `response.completed` ends a turn, so other events are harmless.
        _ => return Ok(Event::Ignore),
    }
    let response = &frame["response"];
    if response["status"] != "completed" || !response["error"].is_null() {
        return Err(unreadable("response status"));
    }
    let mut call = None;
    let mut reasoning = vec![];
    let mut final_text = String::new();
    let output = match &response["output"] {
        Value::Array(output) if !output.is_empty() => output,
        Value::Array(_) | Value::Null => items,
        _ => return Err(unreadable("output")),
    };
    for item in output {
        match item["type"].as_str() {
            Some("function_call") if call.is_none() && item["namespace"] == NAMESPACE => {
                let field = |key: &str| {
                    item[key]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| unreadable("function_call"))
                };
                if item["status"]
                    .as_str()
                    .is_some_and(|status| status != "completed")
                {
                    return Err(unreadable("function_call"));
                }
                call = Some(WireCall {
                    id: field("call_id")?,
                    name: field("name")?,
                    arguments: field("arguments")?,
                });
            }
            Some("reasoning") => {
                if let Some(content) = item["encrypted_content"].as_str() {
                    reasoning
                        .push(json!({"type":"reasoning","summary":[],"encrypted_content":content}));
                }
            }
            Some("message") if item["role"] == "assistant" => {
                for part in item["content"]
                    .as_array()
                    .ok_or_else(|| unreadable("message"))?
                {
                    let field = match part["type"].as_str() {
                        Some("output_text") => "text",
                        Some("refusal") => "refusal",
                        other => return Err(unreadable(other.unwrap_or("message"))),
                    };
                    final_text.push_str(part[field].as_str().ok_or_else(|| unreadable(field))?);
                }
            }
            other => return Err(unreadable(other.unwrap_or("output item"))),
        }
    }
    if final_text != text {
        return Err(unreadable("text differs from stream"));
    }
    if call.is_none() && text.is_empty() {
        return Err(unreadable("no text"));
    }
    let usage = &response["usage"];
    Ok(Event::Complete {
        call,
        reasoning,
        usage: usage.is_object().then(|| Usage {
            input_tokens: usage["input_tokens"].as_u64(),
            output_tokens: usage["output_tokens"].as_u64(),
            cached_input_tokens: usage["input_tokens_details"]["cached_tokens"].as_u64(),
            reasoning_tokens: usage["output_tokens_details"]["reasoning_tokens"].as_u64(),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_single_completed_selected_namespace_call_can_run() {
        let call = json!({"type":"function_call","namespace":"phenix","name":"tool_0","call_id":"c","arguments":"{}"});
        let terminal = |items: Value| {
            json!({"type":"response.completed","response":{"status":"completed","output":items}})
                .to_string()
        };
        assert!(matches!(
            event(&terminal(json!([call])), "", &[]).unwrap(),
            Event::Complete { call: Some(_), .. }
        ));
        assert!(event(&terminal(json!([call, call])), "", &[]).is_err());
        assert!(event(&terminal(json!([call])), "omitted text", &[]).is_err());
        let mut forged = call;
        forged["namespace"] = json!("other");
        assert!(event(&terminal(json!([forged])), "", &[]).is_err());
        for kind in ["response.failed", "response.incomplete", "error"] {
            assert!(event(&json!({"type":kind}).to_string(), "", &[]).is_err());
        }
        assert!(matches!(
            event(r#"{"type":"keepalive"}"#, "", &[]),
            Ok(Event::Ignore)
        ));
    }

    #[test]
    fn known_failures_tell_the_user_what_to_do() {
        use phenix_agent::model::ModelProblem;
        let limit = json!({"code":"subscription_sharing_usage_limit_exceeded","message":"secret"});
        for frame in [
            json!({"type":"response.failed","response":{"status":"failed","error":limit}}),
            json!({"type":"error","error":limit}),
            json!({"type":"error","code":limit["code"]}),
        ] {
            let error = event(&frame.to_string(), "", &[]).err().unwrap();
            assert_eq!(ModelProblem::from_error(&error), Some(&problem::PLAN_LIMIT));
        }
        let unknown = json!({"type":"response.failed","response":{"error":{"code":"odd_code","message":"secret prose"}}});
        let error = event(&unknown.to_string(), "", &[]).err().unwrap();
        let shown = ModelProblem::from_error(&error).unwrap().message();
        assert!(shown.contains("response.failed, odd_code"), "{shown}");
        assert!(!shown.contains("secret"));
    }

    #[test]
    fn a_completed_response_may_rely_on_its_streamed_items() {
        let message = json!({"type":"message","role":"assistant",
            "content":[{"type":"output_text","text":"ok"}]});
        let done = json!({"type":"response.output_item.done","item":message}).to_string();
        let Ok(Event::Item(item)) = event(&done, "ok", &[]) else {
            panic!("missing item")
        };
        for response in [
            json!({"status":"completed","output":[]}),
            json!({"status":"completed"}),
        ] {
            let end = json!({"type":"response.completed","response":response}).to_string();
            assert!(matches!(
                event(&end, "ok", std::slice::from_ref(&item)),
                Ok(Event::Complete { call: None, .. })
            ));
            assert!(event(&end, "other", std::slice::from_ref(&item)).is_err());
            assert!(event(&end, "ok", &[]).is_err());
        }
    }
}
