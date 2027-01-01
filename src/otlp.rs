//! Reads OpenTelemetry's OTLP/HTTP JSON trace export into spans.
//!
//! It understands the GenAI semantic conventions (`gen_ai.*`), which is what the common agent
//! frameworks and SDK instrumentations emit, and the OpenInference names (`openinference.span.kind`, `llm.*`,
//! `tool.name`) and OpenLLMetry ones (`traceloop.*`, `llm.request.type`) and the Vercel AI SDK's (`ai.*`) that other instrumentations use for the same
//! things. Anything else is kept as plain attributes.

use crate::model::{Kind, Span};
use serde_json::Value;
use std::collections::BTreeMap;

const TEXT_LIMIT: usize = 32 * 1024;
const NAME_LIMIT: usize = 400;
/// More tokens than any call could hold. A count above this is a broken exporter's, and a few of them added together
/// would pass the largest number there is and come out small.
const MOST_TOKENS: f64 = 1e12;
/// OTLP's ids are 32 and 16 characters. Anything much longer is not an id.
const LONGEST_ID: usize = 128;

fn text(value: &Value) -> Option<String> {
    // An OTLP attribute value is an object with exactly one typed field.
    if let Some(s) = value.get("stringValue").and_then(Value::as_str) {
        return Some(s.to_string());
    }
    for key in ["intValue", "doubleValue", "boolValue"] {
        if let Some(v) = value.get(key) {
            return Some(match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            });
        }
    }
    if let Some(items) = value.get("arrayValue") {
        let items = items.get("values").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        // A list of plain values, such as finish reasons, reads best as one; messages and the like are kept as JSON.
        if items.iter().all(|item| item.get("arrayValue").is_none() && item.get("kvlistValue").is_none()) {
            return Some(items.iter().filter_map(text).collect::<Vec<_>>().join(","));
        }
    }
    (value.get("arrayValue").is_some() || value.get("kvlistValue").is_some()).then(|| plain(value).to_string())
}

/// The value itself, out of OTLP's wrapping: `{"kvlistValue": {"values": [{"key": "id", "value": {"intValue": "7"}}]}}`
/// is `{"id": 7}`. Exporters send tool arguments and messages this way when they record them as structures.
fn plain(value: &Value) -> Value {
    let values = |name: &str| value.get(name).map(|list| list.get("values").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default());
    if let Some(items) = values("arrayValue") {
        return items.iter().map(plain).collect();
    }
    if let Some(items) = values("kvlistValue") {
        return Value::Object(items.iter().filter_map(|item| Some((item.get("key")?.as_str()?.to_string(), item.get("value").map(plain).unwrap_or(Value::Null)))).collect());
    }
    match (value.get("intValue"), value.as_object().and_then(|typed| typed.values().next())) {
        // A 64-bit number travels as a string.
        (Some(Value::String(digits)), _) => digits.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::from(digits.as_str())),
        (_, Some(inner)) => inner.clone(),
        _ => Value::Null,
    }
}

fn attributes(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for item in value.and_then(Value::as_array).into_iter().flatten() {
        if let (Some(key), Some(v)) = (item.get("key").and_then(Value::as_str), item.get("value").and_then(text)) {
            map.insert(key.to_string(), v);
        }
    }
    map
}

/// OTLP writes 64-bit numbers as strings; some exporters send plain numbers anyway.
fn number(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        _ => 0,
    }
}

fn clip(s: String) -> String {
    clip_to(TEXT_LIMIT, s)
}

/// Names end up in lists, titles and fingerprints, where there is no room for more than this.
fn clip_name(s: String) -> String {
    clip_to(NAME_LIMIT, s)
}

fn clip_to(limit: usize, mut s: String) -> String {
    if s.len() > limit {
        let mut cut = limit;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push_str(crate::model::CUT);
    }
    s
}

fn take(attrs: &mut BTreeMap<String, String>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| attrs.remove(*key))
}

/// Puts messages back together that were spread over one attribute per field, `gen_ai.prompt.0.role`,
/// `gen_ai.prompt.0.content`, `gen_ai.prompt.1.role` and so on, as the JSON list they came from. Takes them out of `attrs`.
fn messages(attrs: &mut BTreeMap<String, String>, prefix: &str) -> Option<String> {
    let mut found: BTreeMap<u32, serde_json::Map<String, Value>> = BTreeMap::new();
    let keys: Vec<String> = attrs.range(prefix.to_string()..).map(|(key, _)| key).take_while(|key| key.starts_with(prefix)).cloned().collect();
    for key in keys {
        let Some((index, field)) = key[prefix.len()..].split_once('.').and_then(|(index, field)| Some((index.parse().ok()?, field))) else { continue };
        // OpenInference says "message" once more in between.
        let field = field.strip_prefix("message.").unwrap_or(field).to_string();
        if let Some(value) = attrs.remove(&key) {
            found.entry(index).or_default().insert(field, Value::String(value));
        }
    }
    (!found.is_empty()).then(|| Value::from_iter(found.into_values().map(Value::Object)).to_string())
}

/// What the last exception recorded on a span said. SDKs record a raised exception as a span event named
/// `exception`, and many set the status to error without repeating the message there.
fn exception(events: Option<&Value>) -> Option<String> {
    events.and_then(Value::as_array)?.iter().rev().filter(|event| event.get("name").and_then(Value::as_str) == Some("exception")).find_map(|event| {
        let attrs = attributes(event.get("attributes"));
        let kind = attrs.get("exception.type").filter(|t| !t.is_empty());
        match (attrs.get("exception.message").filter(|m| !m.is_empty()), kind) {
            (Some(message), Some(kind)) => Some(format!("{kind}: {message}")),
            (Some(only), None) | (None, Some(only)) => Some(only.clone()),
            (None, None) => None,
        }
    })
}

/// Brings in the prompt and the answer where they were recorded on the span's events, as the GenAI conventions have had
/// it in one version or another (`gen_ai.content.prompt`, `gen_ai.client.inference.operation.details`). What the span
/// itself says comes first.
fn recorded_on_events(events: Option<&Value>, attrs: &mut BTreeMap<String, String>) {
    for event in events.and_then(Value::as_array).into_iter().flatten() {
        if !event.get("name").and_then(Value::as_str).is_some_and(|name| name.starts_with("gen_ai.")) {
            continue;
        }
        for (key, value) in attributes(event.get("attributes")) {
            if matches!(key.as_str(), "gen_ai.prompt" | "gen_ai.completion" | "gen_ai.input.messages" | "gen_ai.output.messages") {
                attrs.entry(key).or_insert(value);
            }
        }
    }
}

/// An id as OTLP sends one, in lower case so that ids compare equal. An id of nothing but zeros is the standard's way
/// of saying there is none: taken as one, every such span would pile up in a single run.
fn id(raw: &Value, name: &str) -> Option<String> {
    raw.get(name).and_then(Value::as_str).filter(|id| id.bytes().any(|b| b != b'0') && id.len() <= LONGEST_ID).map(str::to_lowercase)
}

/// Turns an `ExportTraceServiceRequest` into spans. Spans without a trace id, a span id or a start time are skipped
/// and counted: a span dated to 1970 would sit outside every time range, held and never shown.
pub fn parse(body: &Value) -> Result<(Vec<Span>, usize), String> {
    let resources = body.get("resourceSpans").and_then(Value::as_array).ok_or("expected an object with a \"resourceSpans\" array")?;
    let (mut spans, mut skipped) = (Vec::new(), 0);
    for resource in resources {
        let resource_attrs = attributes(resource.get("resource").and_then(|r| r.get("attributes")));
        let service = resource_attrs.get("service.name").filter(|name| !name.trim().is_empty()).cloned().map(clip_name).unwrap_or_else(|| "unknown".into());
        for scope in resource.get("scopeSpans").and_then(Value::as_array).into_iter().flatten() {
            for raw in scope.get("spans").and_then(Value::as_array).into_iter().flatten() {
                let start_ns = number(raw.get("startTimeUnixNano"));
                let (Some(trace_id), Some(span_id), true) = (id(raw, "traceId"), id(raw, "spanId"), start_ns > 0) else {
                    skipped += 1;
                    continue;
                };
                let mut attrs = attributes(raw.get("attributes"));
                recorded_on_events(raw.get("events"), &mut attrs);
                let name = raw.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()).unwrap_or("span").to_string();
                let operation = take(&mut attrs, &["gen_ai.operation.name"]);
                // OpenInference says what a span is in one attribute of its own, in capitals.
                let inference = take(&mut attrs, &["openinference.span.kind"]).map(|kind| kind.to_ascii_uppercase());
                // OpenLLMetry marks its own spans with one attribute and its model calls with another, in small letters.
                let traceloop = take(&mut attrs, &["traceloop.span.kind"]);
                let request = take(&mut attrs, &["llm.request.type"]);
                // The Vercel AI SDK names the function a span stands for. Only its model calls carry `gen_ai.*` names as well.
                let sdk = take(&mut attrs, &["ai.operationId"]);
                let tool = take(&mut attrs, &["gen_ai.tool.name", "tool.name", "ai.toolCall.name"]).or_else(|| if traceloop.as_deref() == Some("tool") { take(&mut attrs, &["traceloop.entity.name"]) } else { None });
                let model = take(&mut attrs, &["gen_ai.response.model"]).or_else(|| attrs.get("gen_ai.request.model").cloned()).or_else(|| take(&mut attrs, &["llm.model_name", "ai.model.id"]));
                attrs.remove("gen_ai.request.model");
                let kind = match (operation.as_deref(), inference.as_deref()) {
                    (Some("chat" | "text_completion" | "generate_content"), _) => Kind::Llm,
                    (Some("execute_tool"), _) => Kind::Tool,
                    (Some("invoke_agent" | "create_agent" | "invoke_workflow"), _) => Kind::Agent,
                    (Some("embeddings" | "retrieval"), _) => Kind::Retrieval,
                    (_, Some("LLM")) => Kind::Llm,
                    (_, Some("TOOL")) => Kind::Tool,
                    (_, Some("AGENT")) => Kind::Agent,
                    (_, Some("RETRIEVER" | "EMBEDDING" | "RERANKER")) => Kind::Retrieval,
                    // A chain or a guardrail that names a model is still not a model call.
                    (_, Some(_)) => Kind::Other,
                    _ if sdk.as_deref().is_some_and(|name| name.starts_with("ai.")) => match sdk.as_deref().unwrap_or("") {
                        "ai.toolCall" => Kind::Tool,
                        name if name.starts_with("ai.embed") => if name.contains(".do") { Kind::Retrieval } else { Kind::Other },
                        // `ai.generateText.doGenerate` is one call to the model; `ai.generateText` is the whole exchange around it.
                        name if name.contains(".do") => Kind::Llm,
                        _ => Kind::Agent,
                    },
                    _ if traceloop.is_some() => match traceloop.as_deref() { Some("tool") => Kind::Tool, Some("agent" | "workflow") => Kind::Agent, _ => Kind::Other },
                    _ if matches!(request.as_deref(), Some("embedding" | "rerank")) => Kind::Retrieval,
                    _ if tool.is_some() => Kind::Tool,
                    _ if model.is_some() => Kind::Llm,
                    _ => Kind::Other,
                };
                let status = raw.get("status");
                let failed = match status.and_then(|s| s.get("code")) {
                    Some(Value::Number(n)) => n.as_u64() == Some(2),
                    Some(Value::String(s)) => s == "STATUS_CODE_ERROR" || s == "2",
                    _ => false,
                };
                let error = failed.then(|| {
                    status.and_then(|s| s.get("message")).and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_string)
                        .or_else(|| exception(raw.get("events")))
                        .or_else(|| attrs.get("error.type").cloned())
                        .unwrap_or_else(|| "error".into())
                }).map(clip);
                let end_ns = number(raw.get("endTimeUnixNano")).max(start_ns);
                let parent_id = id(raw, "parentSpanId");
                let amount = |attrs: &mut BTreeMap<String, String>, keys: &[&str]| take(attrs, keys).and_then(|v| v.parse::<f64>().ok()).map(|v| v.clamp(0.0, MOST_TOKENS) as u64).unwrap_or(0);
                let input_tokens = amount(&mut attrs, &["gen_ai.usage.input_tokens", "gen_ai.usage.prompt_tokens", "llm.token_count.prompt", "ai.usage.inputTokens", "ai.usage.promptTokens"]);
                let output_tokens = amount(&mut attrs, &["gen_ai.usage.output_tokens", "gen_ai.usage.completion_tokens", "llm.token_count.completion", "ai.usage.outputTokens", "ai.usage.completionTokens"]);
                let cached_tokens = amount(&mut attrs, &["gen_ai.usage.cache_read.input_tokens", "gen_ai.usage.cache_read_input_tokens", "gen_ai.usage.cached_tokens", "llm.token_count.prompt_details.cache_read", "ai.usage.cachedInputTokens"]);
                let cache_write_tokens = amount(&mut attrs, &["gen_ai.usage.cache_creation.input_tokens", "gen_ai.usage.cache_creation_input_tokens", "llm.token_count.prompt_details.cache_write"]);
                // OpenInference has no attribute for a tool call's arguments: they are the tool span's input.
                let finish = take(&mut attrs, &["gen_ai.response.finish_reasons", "gen_ai.response.finish_reason", "ai.response.finishReason"]).or_else(|| take(&mut attrs, &["gen_ai.completion.0.finish_reason"]));
                let asked = messages(&mut attrs, "gen_ai.prompt.").or_else(|| messages(&mut attrs, "llm.input_messages."));
                let answered = messages(&mut attrs, "gen_ai.completion.").or_else(|| messages(&mut attrs, "llm.output_messages."));
                let tool_args = take(&mut attrs, &["gen_ai.tool.call.arguments", "gen_ai.tool.arguments", "ai.toolCall.args"])
                    .or_else(|| if kind == Kind::Tool { take(&mut attrs, &["input.value", "traceloop.entity.input"]) } else { None });
                spans.push(Span {
                    trace_id,
                    span_id,
                    parent_id,
                    name: clip_name(name),
                    kind,
                    service: service.clone(),
                    start_ns,
                    end_ns,
                    error,
                    model: model.map(clip_name),
                    input_tokens,
                    output_tokens,
                    cached_tokens,
                    cache_write_tokens,
                    tool: tool.map(clip_name),
                    tool_args: tool_args.map(clip),
                    finish: finish.map(clip_name),
                    input: take(&mut attrs, &["gen_ai.input.messages", "gen_ai.prompt", "input.value", "traceloop.entity.input", "ai.prompt.messages", "ai.prompt"]).or(asked).map(clip),
                    output: take(&mut attrs, &["gen_ai.output.messages", "gen_ai.completion", "gen_ai.tool.call.result", "output.value", "traceloop.entity.output", "ai.toolCall.result", "ai.response.text", "ai.response.object", "ai.response.toolCalls"]).or(answered).map(clip),
                    // Attributes Vigil has no field for can be as long as a prompt, and are held in memory like one.
                    attrs: attrs.into_iter().map(|(key, value)| (key, clip(value))).collect(),
                    cost: None,
                });
            }
        }
    }
    Ok((spans, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(span: Value) -> Value {
        json!({ "resourceSpans": [{ "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "support-agent" } }] },
            "scopeSpans": [{ "spans": [span] }] }] })
    }

    #[test]
    fn a_chat_span_with_genai_attributes_is_read_in_full() {
        let body = request(json!({
            "traceId": "5B8EFFF798038103D269B633813FC60C", "spanId": "EEE19B7EC3C1B174", "parentSpanId": "EEE19B7EC3C1B173",
            "name": "chat claude-sonnet-5-6", "startTimeUnixNano": "1544712660000000000", "endTimeUnixNano": "1544712661500000000",
            "attributes": [
                { "key": "gen_ai.operation.name", "value": { "stringValue": "chat" } },
                { "key": "gen_ai.request.model", "value": { "stringValue": "claude-sonnet-5-6" } },
                { "key": "gen_ai.usage.input_tokens", "value": { "intValue": "1200" } },
                { "key": "gen_ai.usage.output_tokens", "value": { "intValue": 85 } },
                { "key": "gen_ai.response.finish_reasons", "value": { "arrayValue": { "values": [{ "stringValue": "tool_calls" }] } } },
                { "key": "http.status_code", "value": { "intValue": "200" } }
            ],
            "status": { "code": 1 }
        }));
        let (spans, skipped) = parse(&body).unwrap();
        assert_eq!(skipped, 0);
        let span = &spans[0];
        assert_eq!(span.trace_id, "5b8efff798038103d269b633813fc60c", "ids are lower-cased so they compare equal");
        assert_eq!(span.kind, Kind::Llm);
        assert_eq!(span.service, "support-agent");
        assert_eq!(span.model.as_deref(), Some("claude-sonnet-5-6"));
        assert_eq!((span.input_tokens, span.output_tokens), (1200, 85));
        assert_eq!(span.finish.as_deref(), Some("tool_calls"));
        assert_eq!(span.duration_us(), 1_500_000);
        assert_eq!(span.error, None);
        assert_eq!(span.attrs.get("http.status_code").map(String::as_str), Some("200"), "unknown attributes are kept");
        assert!(!span.attrs.contains_key("gen_ai.usage.input_tokens"), "recognised attributes are not stored twice");
    }

    #[test]
    fn a_retrieval_or_a_workflow_that_names_a_model_is_not_a_model_call() {
        for (operation, kind) in [("retrieval", Kind::Retrieval), ("embeddings", Kind::Retrieval), ("invoke_workflow", Kind::Agent), ("generate_content", Kind::Llm)] {
            let body = request(json!({ "traceId": "aa", "spanId": "bb", "startTimeUnixNano": 10, "attributes": [
                { "key": "gen_ai.operation.name", "value": { "stringValue": operation } }, { "key": "gen_ai.request.model", "value": { "stringValue": "claude-sonnet-5-6" } }] }));
            assert_eq!(parse(&body).unwrap().0[0].kind, kind, "{operation}");
        }
    }

    #[test]
    fn a_failed_tool_span_carries_its_message() {
        let body = request(json!({
            "traceId": "aa", "spanId": "bb", "name": "execute_tool lookup_order", "startTimeUnixNano": 10, "endTimeUnixNano": 20,
            "attributes": [
                { "key": "gen_ai.operation.name", "value": { "stringValue": "execute_tool" } },
                { "key": "gen_ai.tool.name", "value": { "stringValue": "lookup_order" } },
                { "key": "gen_ai.tool.call.arguments", "value": { "stringValue": "{\"id\":7}" } }
            ],
            "status": { "code": "STATUS_CODE_ERROR", "message": "upstream timed out" }
        }));
        let span = &parse(&body).unwrap().0[0];
        assert_eq!(span.kind, Kind::Tool);
        assert_eq!(span.tool.as_deref(), Some("lookup_order"));
        assert_eq!(span.tool_args.as_deref(), Some("{\"id\":7}"));
        assert_eq!(span.error.as_deref(), Some("upstream timed out"));
        assert_eq!(span.parent_id, None);
    }

    #[test]
    fn a_failed_span_with_no_status_message_takes_it_from_the_exception_it_recorded() {
        let failed = |status: Value, events: Value| {
            let body = request(json!({ "traceId": "aa", "spanId": "bb", "startTimeUnixNano": 10, "endTimeUnixNano": 20, "status": status, "events": events,
                "attributes": [{ "key": "error.type", "value": { "stringValue": "500" } }] }));
            parse(&body).unwrap().0[0].error.clone()
        };
        let raised = |kind: &str, message: &str| json!({ "name": "exception", "attributes": [
            { "key": "exception.type", "value": { "stringValue": kind } }, { "key": "exception.message", "value": { "stringValue": message } }] });
        let events = json!([raised("ValueError", "first try"), { "name": "retry" }, raised("TimeoutError", "upstream took 30 s")]);
        assert_eq!(failed(json!({ "code": 2 }), events.clone()).as_deref(), Some("TimeoutError: upstream took 30 s"), "the last exception is the one that ended the span");
        assert_eq!(failed(json!({ "code": 2, "message": "gave up" }), events.clone()).as_deref(), Some("gave up"), "the status message comes first");
        assert_eq!(failed(json!({ "code": 2 }), json!([raised("TimeoutError", "")])).as_deref(), Some("TimeoutError"));
        assert_eq!(failed(json!({ "code": 2 }), json!([{ "name": "retry" }])).as_deref(), Some("500"), "with no exception, error.type still serves");
        assert_eq!(failed(json!({ "code": 1 }), events), None, "an exception that was handled does not fail the span");
    }

    #[test]
    fn openinference_spans_are_read_as_model_calls_tool_calls_and_retrievals() {
        let span = |attributes: Value| parse(&request(json!({ "traceId": "aa", "spanId": "bb", "name": "step", "startTimeUnixNano": 10, "endTimeUnixNano": 20, "attributes": attributes }))).unwrap().0.remove(0);
        let attr = |key: &str, value: Value| json!({ "key": key, "value": value });
        let call = span(json!([
            attr("openinference.span.kind", json!({ "stringValue": "LLM" })), attr("llm.model_name", json!({ "stringValue": "claude-sonnet-5-6" })),
            attr("llm.token_count.prompt", json!({ "intValue": "1200" })), attr("llm.token_count.completion", json!({ "intValue": 85 })),
            attr("llm.token_count.prompt_details.cache_read", json!({ "intValue": "1000" })), attr("llm.token_count.prompt_details.cache_write", json!({ "intValue": "150" })), attr("input.value", json!({ "stringValue": "hello" })),
        ]));
        assert_eq!((call.kind, call.model.as_deref(), call.input_tokens, call.output_tokens, call.cached_tokens, call.cache_write_tokens), (Kind::Llm, Some("claude-sonnet-5-6"), 1200, 85, 1000, 150));
        assert_eq!((call.input.as_deref(), call.tool_args), (Some("hello"), None));
        assert!(call.attrs.is_empty(), "recognised attributes are not stored twice: {:?}", call.attrs);

        let tool = span(json!([attr("openinference.span.kind", json!({ "stringValue": "TOOL" })), attr("tool.name", json!({ "stringValue": "lookup_order" })), attr("input.value", json!({ "stringValue": "{\"id\":7}" }))]));
        assert_eq!((tool.kind, tool.tool.as_deref(), tool.tool_args.as_deref(), tool.input), (Kind::Tool, Some("lookup_order"), Some("{\"id\":7}"), None), "a tool span's input is its arguments");

        for (named, kind) in [("RETRIEVER", Kind::Retrieval), ("EMBEDDING", Kind::Retrieval), ("AGENT", Kind::Agent), ("CHAIN", Kind::Other), ("GUARDRAIL", Kind::Other)] {
            // A chain often repeats the model's name; that does not make it a model call.
            let read = span(json!([attr("openinference.span.kind", json!({ "stringValue": named })), attr("llm.model_name", json!({ "stringValue": "claude-sonnet-5-6" }))]));
            assert_eq!(read.kind, kind, "{named}");
        }
        // Where a span carries both conventions, the GenAI operation decides.
        let both = span(json!([attr("openinference.span.kind", json!({ "stringValue": "CHAIN" })), attr("gen_ai.operation.name", json!({ "stringValue": "chat" }))]));
        assert_eq!(both.kind, Kind::Llm);
    }

    #[test]
    fn openllmetry_spans_are_read_as_what_they_say_they_are() {
        let span = |attributes: &[(&str, &str)]| {
            let attributes: Vec<Value> = attributes.iter().map(|(key, value)| json!({ "key": key, "value": { "stringValue": value } })).collect();
            parse(&request(json!({ "traceId": "aa", "spanId": "bb", "name": "step", "startTimeUnixNano": 10, "attributes": attributes }))).unwrap().0.remove(0)
        };
        let tool = span(&[("traceloop.span.kind", "tool"), ("traceloop.entity.name", "lookup_order"), ("traceloop.entity.input", "{\"id\":7}"), ("traceloop.entity.output", "shipped")]);
        assert_eq!((tool.kind, tool.tool.as_deref(), tool.tool_args.as_deref(), tool.input, tool.output.as_deref()), (Kind::Tool, Some("lookup_order"), Some("{\"id\":7}"), None, Some("shipped")));
        assert!(tool.attrs.is_empty(), "{:?}", tool.attrs);
        let agent = span(&[("traceloop.span.kind", "workflow"), ("traceloop.entity.name", "support"), ("traceloop.entity.input", "hello")]);
        assert_eq!((agent.kind, agent.tool, agent.input.as_deref()), (Kind::Agent, None, Some("hello")));
        assert_eq!(span(&[("traceloop.span.kind", "task"), ("gen_ai.request.model", "claude-sonnet-5-6")]).kind, Kind::Other);
        for (request, kind) in [("chat", Kind::Llm), ("completion", Kind::Llm), ("embedding", Kind::Retrieval), ("rerank", Kind::Retrieval)] {
            assert_eq!(span(&[("llm.request.type", request), ("gen_ai.request.model", "some-model")]).kind, kind, "{request}");
        }
    }

    #[test]
    fn spans_of_the_vercel_ai_sdk_are_read_as_the_exchange_its_model_calls_and_its_tool_calls() {
        let span = |attributes: &[(&str, &str)]| {
            let attributes: Vec<Value> = attributes.iter().map(|(key, value)| json!({ "key": key, "value": { "stringValue": value } })).collect();
            parse(&request(json!({ "traceId": "aa", "spanId": "bb", "name": "step", "startTimeUnixNano": 10, "attributes": attributes }))).unwrap().0.remove(0)
        };
        // The outer span repeats the model and the usage of the calls inside it. It must not count as one more call.
        let outer = span(&[("ai.operationId", "ai.generateText"), ("ai.model.id", "claude-sonnet-5-6"), ("ai.usage.promptTokens", "900"), ("ai.prompt", "{\"prompt\":\"hi\"}"), ("ai.response.text", "hello")]);
        assert_eq!((outer.kind, outer.input.as_deref(), outer.output.as_deref()), (Kind::Agent, Some("{\"prompt\":\"hi\"}"), Some("hello")));
        let call = span(&[("ai.operationId", "ai.streamText.doStream"), ("gen_ai.request.model", "claude-sonnet-5-6"), ("gen_ai.usage.input_tokens", "900"), ("ai.usage.promptTokens", "900"), ("ai.usage.completionTokens", "12"), ("ai.response.finishReason", "length"), ("ai.prompt.messages", "[]")]);
        assert_eq!((call.kind, call.input_tokens, call.output_tokens, call.finish.as_deref(), call.input.as_deref()), (Kind::Llm, 900, 12, Some("length"), Some("[]")));
        let tool = span(&[("ai.operationId", "ai.toolCall"), ("ai.toolCall.name", "weather"), ("ai.toolCall.args", "{\"city\":\"Oslo\"}"), ("ai.toolCall.result", "4 C")]);
        assert_eq!((tool.kind, tool.tool.as_deref(), tool.tool_args.as_deref(), tool.output.as_deref()), (Kind::Tool, Some("weather"), Some("{\"city\":\"Oslo\"}"), Some("4 C")));
        assert_eq!((span(&[("ai.operationId", "ai.embedMany.doEmbed"), ("ai.model.id", "e")]).kind, span(&[("ai.operationId", "ai.embedMany"), ("ai.model.id", "e")]).kind), (Kind::Retrieval, Kind::Other));
    }

    #[test]
    fn messages_spread_over_numbered_attributes_are_put_back_together_in_order() {
        let attr = |key: String, value: &str| json!({ "key": key, "value": { "stringValue": value } });
        let mut attributes = vec![attr("gen_ai.request.model".into(), "claude-sonnet-5-6"), attr("gen_ai.completion.0.content".into(), "Your order"), attr("gen_ai.completion.0.finish_reason".into(), "max_tokens"), attr("gen_ai.prompt.cached".into(), "yes")];
        // Twelve of them, so that the tenth must not sort before the second.
        for index in 0..12 {
            attributes.push(attr(format!("gen_ai.prompt.{index}.role"), if index % 2 == 0 { "user" } else { "assistant" }));
            attributes.push(attr(format!("gen_ai.prompt.{index}.content"), &format!("message {index}")));
        }
        let span = parse(&request(json!({ "traceId": "aa", "spanId": "bb", "startTimeUnixNano": 10, "attributes": attributes }))).unwrap().0.remove(0);
        let asked: Value = serde_json::from_str(span.input.as_deref().unwrap()).unwrap();
        assert_eq!((asked.as_array().unwrap().len(), &asked[2], &asked[10]["content"]), (12, &json!({ "role": "user", "content": "message 2" }), &json!("message 10")));
        assert_eq!(serde_json::from_str::<Value>(span.output.as_deref().unwrap()).unwrap(), json!([{ "content": "Your order" }]));
        assert_eq!(span.finish.as_deref(), Some("max_tokens"), "so a cut-off answer is found here too");
        assert_eq!(span.attrs.keys().collect::<Vec<_>>(), ["gen_ai.prompt.cached"]);
        let inference = json!([attr("openinference.span.kind".into(), "LLM"), attr("llm.input_messages.0.message.role".into(), "user"), attr("llm.input_messages.0.message.content".into(), "hi")]);
        let span = parse(&request(json!({ "traceId": "aa", "spanId": "bb", "startTimeUnixNano": 10, "attributes": inference }))).unwrap().0.remove(0);
        assert_eq!(serde_json::from_str::<Value>(span.input.as_deref().unwrap()).unwrap(), json!([{ "role": "user", "content": "hi" }]));
    }

    #[test]
    fn arguments_and_messages_recorded_as_structures_are_kept_as_plain_json() {
        let args = json!({ "kvlistValue": { "values": [
            { "key": "order", "value": { "intValue": "7" } }, { "key": "note", "value": { "stringValue": "say \"hi\"" } }, { "key": "rush", "value": { "boolValue": true } },
            { "key": "items", "value": { "arrayValue": { "values": [{ "stringValue": "a" }, { "doubleValue": 1.5 }] } } }, { "key": "none", "value": {} } ] } });
        let messages = json!({ "arrayValue": { "values": [{ "kvlistValue": { "values": [{ "key": "role", "value": { "stringValue": "user" } }] } }] } });
        let body = request(json!({ "traceId": "aa", "spanId": "bb", "name": "t", "startTimeUnixNano": 10, "endTimeUnixNano": 20, "attributes": [
            { "key": "gen_ai.tool.name", "value": { "stringValue": "ship" } }, { "key": "gen_ai.tool.call.arguments", "value": args }, { "key": "gen_ai.input.messages", "value": messages },
            { "key": "tags", "value": { "arrayValue": { "values": [{ "stringValue": "x" }, { "intValue": "2" }] } } }, { "key": "nothing", "value": { "arrayValue": {} } }] }));
        let span = &parse(&body).unwrap().0[0];
        let read = |text: &Option<String>| serde_json::from_str::<Value>(text.as_deref().unwrap()).unwrap();
        assert_eq!(read(&span.tool_args), json!({ "order": 7, "note": "say \"hi\"", "rush": true, "items": ["a", 1.5], "none": null }));
        assert_eq!(read(&span.input), json!([{ "role": "user" }]));
        assert_eq!((span.attrs["tags"].as_str(), span.attrs["nothing"].as_str()), ("x,2", ""), "a list of plain values stays a plain list");
    }

    #[test]
    fn spans_without_ids_are_skipped_and_counted() {
        let (spans, skipped) = parse(&request(json!({ "name": "orphan" }))).unwrap();
        assert!(spans.is_empty());
        assert_eq!(skipped, 1);
    }

    #[test]
    fn ids_of_nothing_but_zeros_count_as_missing() {
        let read = |trace: &str, span: &str, parent: &str| parse(&request(json!({ "traceId": trace, "spanId": span, "parentSpanId": parent, "startTimeUnixNano": 5 }))).unwrap();
        let zeros = "0".repeat(32);
        assert_eq!((read(&zeros, "01", "").1, read("ab", &zeros[..16], "").1, read(&"a".repeat(129), "01", "").1), (1, 1, 1));
        let (spans, skipped) = read("ab00", "01", &zeros[..16]);
        assert_eq!((spans[0].parent_id.as_deref(), skipped), (None, 0), "a span whose parent is all zeros is the top of its run");
    }

    #[test]
    fn a_span_without_a_start_time_is_skipped_and_counted() {
        for start in [json!(null), json!("0"), json!(0), json!("soon")] {
            let (spans, skipped) = parse(&request(json!({ "traceId": "a", "spanId": "b", "startTimeUnixNano": start, "endTimeUnixNano": "20" }))).unwrap();
            assert_eq!((spans.len(), skipped), (0, 1), "{start}");
        }
    }

    #[test]
    fn impossible_token_counts_are_held_to_what_can_be_added_up() {
        let count = |value: Value| {
            let span = parse(&request(json!({ "traceId": "ab", "spanId": "01", "startTimeUnixNano": 5, "attributes": [{ "key": "gen_ai.usage.input_tokens", "value": value }] }))).unwrap().0.remove(0);
            span.input_tokens
        };
        assert_eq!((count(json!({ "intValue": "18446744073709551615" })), count(json!({ "stringValue": "inf" }))), (MOST_TOKENS as u64, MOST_TOKENS as u64));
        assert_eq!((count(json!({ "intValue": "-5" })), count(json!({ "stringValue": "NaN" })), count(json!({ "doubleValue": 12.0 }))), (0, 0, 12));
    }

    #[test]
    fn a_body_that_is_not_a_trace_export_is_refused() {
        assert!(parse(&json!({ "hello": 1 })).is_err());
    }

    #[test]
    fn an_end_before_the_start_does_not_produce_a_negative_duration() {
        let span = &parse(&request(json!({ "traceId": "a", "spanId": "b", "startTimeUnixNano": "50", "endTimeUnixNano": "10" }))).unwrap().0[0];
        assert_eq!(span.duration_us(), 0);
    }

    #[test]
    fn names_are_cut_to_a_length_a_list_can_show_and_blank_ones_are_replaced() {
        let long = "n".repeat(100_000);
        let text = |key: &str| json!({ "key": key, "value": { "stringValue": long } });
        let body = json!({ "resourceSpans": [{ "resource": { "attributes": [text("service.name")] }, "scopeSpans": [{ "spans": [
            { "traceId": "ab", "spanId": "01", "name": long, "startTimeUnixNano": 5, "attributes": [text("gen_ai.tool.name"), text("gen_ai.request.model"), text("gen_ai.response.finish_reason")] }] }] }] });
        let span = parse(&body).unwrap().0.remove(0);
        for name in [&span.name, &span.service, span.tool.as_ref().unwrap(), span.model.as_ref().unwrap(), span.finish.as_ref().unwrap()] {
            assert!(name.len() < 450 && name.ends_with("[truncated]"), "{}", name.len());
        }
        let blank = json!({ "resourceSpans": [{ "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": " " } }] }, "scopeSpans": [{ "spans": [{ "traceId": "ab", "spanId": "01", "name": "", "startTimeUnixNano": 5 }] }] }] });
        let span = parse(&blank).unwrap().0.remove(0);
        assert_eq!((span.service.as_str(), span.name.as_str()), ("unknown", "span"), "a row nobody can read or press helps no one");
    }

    #[test]
    fn very_long_text_is_clipped_on_a_character_boundary() {
        let long = "é".repeat(40_000);
        let body = request(json!({ "traceId": "a", "spanId": "b", "startTimeUnixNano": "5", "attributes": [{ "key": "gen_ai.prompt", "value": { "stringValue": long } }, { "key": "llm.input_messages", "value": { "stringValue": long } }] }));
        let span = parse(&body).unwrap().0.remove(0);
        for text in [span.input.as_deref().unwrap(), &span.attrs["llm.input_messages"]] {
            assert!(text.len() < 33_000 && text.ends_with("[truncated]"));
        }
    }

    #[test]
    fn messages_recorded_on_events_become_the_call_s_input_and_output() {
        let event = |name: &str, key: &str, text: &str| json!({ "name": name, "attributes": [{ "key": key, "value": { "stringValue": text } }] });
        let read = |attributes: Value, events: Value| parse(&request(json!({ "traceId": "aa", "spanId": "bb", "startTimeUnixNano": 10, "attributes": attributes, "events": events }))).unwrap().0.remove(0);
        let span = read(json!([]), json!([event("gen_ai.content.prompt", "gen_ai.prompt", "[1]"), event("gen_ai.content.completion", "gen_ai.completion", "[2]"), event("cache.miss", "gen_ai.prompt", "no")]));
        assert_eq!((span.input.as_deref(), span.output.as_deref()), (Some("[1]"), Some("[2]")));
        let own = json!([{ "key": "gen_ai.input.messages", "value": { "stringValue": "mine" } }]);
        assert_eq!(read(own, json!([event("gen_ai.client.inference.operation.details", "gen_ai.input.messages", "theirs")])).input.as_deref(), Some("mine"));
    }
}
