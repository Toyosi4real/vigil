//! Finds the failures an agent does not report: loops, swallowed tool errors, truncated answers, runaway spend.
//!
//! Every finding has a fingerprint, so the same problem on a thousand traces is one issue with a count.

use crate::model::{Kind, Span};
use serde::Serialize;

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Finding {
    pub kind: &'static str,
    /// 1 note, 2 warning, 3 critical.
    pub severity: u8,
    pub title: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    pub fingerprint: String,
}

/// Where each detector draws its line.
#[derive(Clone, Debug)]
pub struct Limits {
    /// The same tool called with the same arguments this many times in a row is a loop.
    pub loop_repeats: usize,
    pub slow_tool_ms: u64,
    /// A single trace costing more than this is flagged.
    pub cost_usd: f64,
    /// A single trace making this many model calls is flagged.
    pub model_calls: usize,
    /// A prompt of this many tokens is close enough to the window to be worth knowing about.
    pub context_tokens: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { loop_repeats: 3, slow_tool_ms: 20_000, cost_usd: 1.0, model_calls: 25, context_tokens: 150_000 }
    }
}

/// Reduces an error message to its shape, so "order 1182 not found" and "order 97 not found" group together.
pub fn shape(message: &str) -> String {
    let mut out = String::new();
    let mut in_number = false;
    for c in message.chars().take(120) {
        if c.is_ascii_digit() {
            if !in_number {
                out.push('#');
            }
            in_number = true;
        } else {
            in_number = false;
            out.extend(c.to_lowercase());
        }
    }
    out.trim().to_string()
}

/// `spans` must be in start order. `failed` is whether the trace as a whole reported an error.
pub fn detect(spans: &[Span], failed: bool, cost: f64, limits: &Limits) -> Vec<Finding> {
    let mut found = Vec::new();
    let service = spans.first().map(|s| s.service.as_str()).unwrap_or("unknown");
    let tools: Vec<&Span> = spans.iter().filter(|s| s.kind == Kind::Tool).collect();
    let calls: Vec<&Span> = spans.iter().filter(|s| s.kind == Kind::Llm).collect();

    // Loops: one tool, identical arguments, again and again. Arguments are an opt-in attribute, and when an exporter
    // leaves them out there is no telling a loop from three different searches, so those calls are never counted.
    let mut i = 0;
    while i < tools.len() {
        let mut j = i + 1;
        while j < tools.len() && tools[i].tool_args.is_some() && tools[j].tool == tools[i].tool && tools[j].tool_args == tools[i].tool_args {
            j += 1;
        }
        let run = j - i;
        if run >= limits.loop_repeats {
            let tool = tools[i].tool.as_deref().unwrap_or(&tools[i].name);
            found.push(Finding {
                kind: "loop",
                severity: 3,
                title: format!("{tool} called {run} times in a row with identical arguments"),
                detail: "The agent repeated the same tool call without changing its input, which usually means it is not using the result. Each repeat costs another model call.".into(),
                span_id: Some(tools[i].span_id.clone()),
                fingerprint: format!("loop|{service}|{tool}"),
            });
        }
        i = j;
    }

    // Tool failures, and what became of them.
    for (index, span) in tools.iter().enumerate() {
        let Some(message) = &span.error else { continue };
        let tool = span.tool.as_deref().unwrap_or(&span.name);
        let recovered = tools[index + 1..].iter().any(|later| later.tool == span.tool && later.error.is_none());
        let (kind, severity, title, detail) = if recovered {
            ("tool_retry", 1, format!("{tool} failed, then succeeded on a retry"), "A later call to the same tool worked. Worth watching if it becomes frequent.")
        } else if !failed {
            ("tool_swallowed", 3, format!("{tool} failed but the run reported success"), "The tool never succeeded and the trace still ended without an error, so the agent answered without the data it asked for.")
        } else {
            ("tool_error", 2, format!("{tool} failed"), "The tool call failed and the run ended in an error.")
        };
        found.push(Finding { kind, severity, title, detail: format!("{detail} Error: {message}"), span_id: Some(span.span_id.clone()), fingerprint: format!("{kind}|{service}|{tool}|{}", shape(message)) });
    }

    // Model calls that failed outright.
    for (index, span) in calls.iter().enumerate() {
        let Some(message) = &span.error else { continue };
        let model = span.model.as_deref().unwrap_or("model");
        let recovered = calls[index + 1..].iter().any(|later| later.error.is_none());
        found.push(Finding {
            kind: if recovered { "model_retry" } else { "model_error" },
            severity: if recovered { 1 } else { 2 },
            title: if recovered { format!("{model} call failed, then a retry succeeded") } else { format!("{model} call failed") },
            detail: format!("Error: {message}"),
            span_id: Some(span.span_id.clone()),
            fingerprint: format!("{}|{service}|{model}|{}", if recovered { "model_retry" } else { "model_error" }, shape(message)),
        });
    }

    for span in &calls {
        if span.error.is_some() {
            continue;
        }
        let finish = span.finish.as_deref().unwrap_or("");
        if finish.contains("length") || finish.contains("max_tokens") {
            found.push(Finding {
                kind: "truncated",
                severity: 2,
                title: "Answer cut off at the output token limit".into(),
                detail: format!("The model stopped because it ran out of output tokens ({} written), so the text ends mid-thought. Raise the limit or ask for a shorter answer.", span.output_tokens),
                span_id: Some(span.span_id.clone()),
                fingerprint: format!("truncated|{service}|{}", span.name),
            });
        } else if span.output_tokens == 0 && !finish.contains("tool") && span.input_tokens > 0 {
            found.push(Finding {
                kind: "empty",
                severity: 2,
                title: "Model returned an empty answer".into(),
                detail: "The call succeeded but produced no output tokens and asked for no tool.".into(),
                span_id: Some(span.span_id.clone()),
                fingerprint: format!("empty|{service}|{}", span.name),
            });
        }
        if span.input_tokens >= limits.context_tokens {
            found.push(Finding {
                kind: "context",
                severity: 2,
                title: "Prompt is close to the context window".into(),
                detail: format!("One call sent {} input tokens. Conversations this long get slower, cost more, and fail outright once the window is full.", span.input_tokens),
                span_id: Some(span.span_id.clone()),
                fingerprint: format!("context|{service}"),
            });
            break;
        }
    }

    if calls.len() >= limits.model_calls {
        found.push(Finding {
            kind: "runaway",
            severity: 3,
            title: format!("{} model calls in a single run", calls.len()),
            detail: format!("Runs of this agent normally finish in far fewer steps; the limit is set at {}.", limits.model_calls),
            span_id: None,
            fingerprint: format!("runaway|{service}"),
        });
    }
    if cost > limits.cost_usd {
        found.push(Finding {
            kind: "cost",
            severity: 3,
            title: format!("One run cost ${cost:.2}"),
            detail: format!("That is over the ${:.2} per-run limit.", limits.cost_usd),
            span_id: None,
            fingerprint: format!("cost|{service}"),
        });
    }
    for span in &tools {
        if span.error.is_none() && span.duration_us() / 1_000 >= limits.slow_tool_ms {
            let tool = span.tool.as_deref().unwrap_or(&span.name);
            found.push(Finding {
                kind: "slow_tool",
                severity: 2,
                title: format!("{tool} took {:.0} s", span.duration_us() as f64 / 1e6),
                detail: "The whole run waits on a tool call this slow.".into(),
                span_id: Some(span.span_id.clone()),
                fingerprint: format!("slow_tool|{service}|{tool}"),
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(id: &str, kind: Kind, at: u64) -> Span {
        Span {
            trace_id: "t".into(), span_id: id.into(), parent_id: Some("root".into()), name: id.into(), kind, service: "support-agent".into(),
            start_ns: at * 1_000_000_000, end_ns: at * 1_000_000_000 + 500_000_000, error: None, model: None, input_tokens: 0, output_tokens: 0,
            cached_tokens: 0, tool: None, tool_args: None, finish: None, input: None, output: None, attrs: Default::default(), cost: None,
        }
    }
    fn tool(id: &str, name: &str, args: &str, at: u64, error: Option<&str>) -> Span {
        Span { tool: Some(name.into()), tool_args: Some(args.into()), error: error.map(str::to_string), ..base(id, Kind::Tool, at) }
    }
    fn chat(id: &str, at: u64, input: u64, output: u64, finish: &str) -> Span {
        Span { model: Some("claude-sonnet-5-6".into()), input_tokens: input, output_tokens: output, finish: Some(finish.into()), ..base(id, Kind::Llm, at) }
    }
    fn kinds(found: &[Finding]) -> Vec<&str> {
        found.iter().map(|f| f.kind).collect()
    }

    #[test]
    fn a_healthy_run_has_no_findings() {
        let spans = [chat("c1", 0, 900, 40, "tool_calls"), tool("t1", "search", "{\"q\":\"a\"}", 1, None), chat("c2", 2, 1400, 120, "stop")];
        assert!(detect(&spans, false, 0.01, &Limits::default()).is_empty());
    }

    #[test]
    fn three_identical_calls_in_a_row_are_a_loop_but_two_are_not() {
        let call = |id: &str, at| tool(id, "search", "{\"q\":\"refund\"}", at, None);
        assert!(detect(&[call("a", 0), call("b", 1)], false, 0.0, &Limits::default()).is_empty());
        let found = detect(&[call("a", 0), call("b", 1), call("c", 2), call("d", 3)], false, 0.0, &Limits::default());
        assert_eq!(kinds(&found), ["loop"]);
        assert!(found[0].title.contains("4 times"));
    }

    #[test]
    fn the_same_tool_with_different_arguments_is_not_a_loop() {
        let spans: Vec<Span> = (0..5).map(|i| tool(&format!("t{i}"), "search", &format!("{{\"page\":{i}}}"), i, None)).collect();
        assert!(detect(&spans, false, 0.0, &Limits::default()).is_empty());
    }

    #[test]
    fn repeated_calls_whose_arguments_were_not_recorded_are_not_called_a_loop() {
        let spans: Vec<Span> = (0..5).map(|i| Span { tool_args: None, ..tool(&format!("t{i}"), "search", "", i, None) }).collect();
        assert!(detect(&spans, false, 0.0, &Limits::default()).is_empty());
    }

    #[test]
    fn a_tool_failure_is_judged_by_what_happened_next() {
        let limits = Limits::default();
        let retried = [tool("a", "lookup", "{}", 0, Some("timeout")), tool("b", "lookup", "{}", 1, None)];
        assert_eq!(kinds(&detect(&retried, false, 0.0, &limits)), ["tool_retry"]);
        let failed_run = [tool("a", "lookup", "{}", 0, Some("timeout"))];
        assert_eq!(kinds(&detect(&failed_run, true, 0.0, &limits)), ["tool_error"]);
        // The dangerous one: it never worked, and the run still said it was fine.
        let swallowed = detect(&failed_run, false, 0.0, &limits);
        assert_eq!(kinds(&swallowed), ["tool_swallowed"]);
        assert_eq!(swallowed[0].severity, 3);
    }

    #[test]
    fn errors_that_differ_only_in_numbers_share_a_fingerprint() {
        let limits = Limits::default();
        let a = detect(&[tool("a", "lookup", "{}", 0, Some("Order 1182 not found"))], true, 0.0, &limits);
        let b = detect(&[tool("b", "lookup", "{}", 0, Some("order 97 not found"))], true, 0.0, &limits);
        assert_eq!(a[0].fingerprint, b[0].fingerprint);
        let other = detect(&[tool("c", "lookup", "{}", 0, Some("permission denied"))], true, 0.0, &limits);
        assert_ne!(a[0].fingerprint, other[0].fingerprint);
    }

    #[test]
    fn truncated_and_empty_answers_are_told_apart_from_tool_requests() {
        let limits = Limits::default();
        assert_eq!(kinds(&detect(&[chat("c", 0, 500, 4096, "length")], false, 0.0, &limits)), ["truncated"]);
        assert_eq!(kinds(&detect(&[chat("c", 0, 500, 0, "stop")], false, 0.0, &limits)), ["empty"]);
        assert!(detect(&[chat("c", 0, 500, 0, "tool_calls")], false, 0.0, &limits).is_empty(), "asking for a tool with no text is normal");
    }

    #[test]
    fn spend_call_count_context_and_slow_tools_each_have_a_limit() {
        let limits = Limits::default();
        assert_eq!(kinds(&detect(&[chat("c", 0, 10, 10, "stop")], false, 1.5, &limits)), ["cost"]);
        let many: Vec<Span> = (0..25).map(|i| chat(&format!("c{i}"), i, 100, 10, "stop")).collect();
        assert_eq!(kinds(&detect(&many, false, 0.0, &limits)), ["runaway"]);
        assert_eq!(kinds(&detect(&[chat("c", 0, 160_000, 10, "stop")], false, 0.0, &limits)), ["context"]);
        let mut slow = tool("t", "crawl", "{}", 0, None);
        slow.end_ns = slow.start_ns + 25_000_000_000;
        assert_eq!(kinds(&detect(&[slow], false, 0.0, &limits)), ["slow_tool"]);
    }

    #[test]
    fn a_model_error_followed_by_a_good_call_is_only_a_note() {
        let mut bad = chat("c1", 0, 100, 0, "");
        bad.error = Some("529 overloaded".into());
        let found = detect(&[bad.clone(), chat("c2", 1, 100, 20, "stop")], false, 0.0, &Limits::default());
        assert_eq!((found[0].kind, found[0].severity), ("model_retry", 1));
        let found = detect(&[bad], true, 0.0, &Limits::default());
        assert_eq!((found[0].kind, found[0].severity), ("model_error", 2));
    }
}
