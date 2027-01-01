//! Finds the failures an agent does not report: loops, swallowed tool errors, truncated answers, runaway spend.
//!
//! Every finding has a fingerprint, so the same problem on a thousand traces is one issue with a count.

use crate::model::{stop, Kind, Span, Stop};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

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

/// Which detectors run, and where each one draws its line. Kept in `settings.json` once changed from the Admin page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub loop_enabled: bool,
    /// The same tool called with the same arguments this many times in a row is a loop.
    pub loop_repeats: usize,
    /// Tool calls that failed: swallowed, retried, or ending the run.
    pub tool_errors_enabled: bool,
    /// Model calls the provider refused.
    pub model_errors_enabled: bool,
    pub truncated_enabled: bool,
    pub empty_enabled: bool,
    /// Answers the model declined to give, or that a content filter withheld.
    pub refused_enabled: bool,
    pub slow_tool_enabled: bool,
    pub slow_tool_ms: u64,
    pub cost_enabled: bool,
    /// A single trace costing more than this is flagged.
    pub cost_usd: f64,
    pub runaway_enabled: bool,
    /// A single trace making this many model calls is flagged.
    pub model_calls: usize,
    pub context_enabled: bool,
    /// A prompt of this many tokens is close enough to the window to be worth knowing about.
    pub context_tokens: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            loop_enabled: true, loop_repeats: 3, tool_errors_enabled: true, model_errors_enabled: true, truncated_enabled: true, empty_enabled: true, refused_enabled: true,
            slow_tool_enabled: true, slow_tool_ms: 20_000, cost_enabled: true, cost_usd: 1.0, runaway_enabled: true, model_calls: 25,
            context_enabled: true, context_tokens: 150_000,
        }
    }
}

/// One detector as the Admin page lists it: the finding kinds it produces and, where it has one, its limit.
pub struct Detector {
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
    pub kinds: &'static [&'static str],
    /// The limit's field name, its unit, and the smallest and largest value accepted.
    pub limit: Option<(&'static str, &'static str, f64, f64)>,
}

pub const DETECTORS: &[Detector] = &[
    Detector { id: "loop", name: "Loop", about: "The same tool called in a row with identical arguments.", kinds: &["loop"], limit: Some(("loop_repeats", "calls in a row", 2.0, 1_000.0)) },
    Detector { id: "tool_errors", name: "Tool failures", about: "A tool failed: swallowed by a run that reported success, retried, or ending the run.", kinds: &["tool_swallowed", "tool_retry", "tool_error"], limit: None },
    Detector { id: "model_errors", name: "Model failures", about: "The model provider returned an error, whether or not a retry succeeded.", kinds: &["model_retry", "model_error"], limit: None },
    Detector { id: "truncated", name: "Truncated answer", about: "The model stopped because it hit its output limit.", kinds: &["truncated"], limit: None },
    Detector { id: "empty", name: "Empty answer", about: "The model returned nothing and asked for no tool.", kinds: &["empty"], limit: None },
    Detector { id: "refused", name: "Refused answer", about: "The model declined to answer, or a content filter withheld what it wrote.", kinds: &["refused"], limit: None },
    Detector { id: "slow_tool", name: "Slow tool", about: "One tool call took at least this long.", kinds: &["slow_tool"], limit: Some(("slow_tool_ms", "ms", 1.0, 86_400_000.0)) },
    Detector { id: "cost", name: "Expensive run", about: "One run cost more than this.", kinds: &["cost"], limit: Some(("cost_usd", "US dollars", 0.0001, 1_000_000.0)) },
    Detector { id: "runaway", name: "Runaway run", about: "One run made at least this many model calls.", kinds: &["runaway"], limit: Some(("model_calls", "model calls", 2.0, 100_000.0)) },
    Detector { id: "context", name: "Context pressure", about: "A single call sent at least this many input tokens.", kinds: &["context"], limit: Some(("context_tokens", "tokens", 1.0, 100_000_000.0)) },
];

impl Limits {
    /// Refuses limits a detector could not sensibly work to, naming the field and the range it accepts.
    pub fn validate(&self) -> Result<(), String> {
        let values = [("loop_repeats", self.loop_repeats as f64), ("slow_tool_ms", self.slow_tool_ms as f64), ("cost_usd", self.cost_usd), ("model_calls", self.model_calls as f64), ("context_tokens", self.context_tokens as f64)];
        for detector in DETECTORS {
            let Some((field, unit, low, high)) = detector.limit else { continue };
            let value = values.iter().find(|(name, _)| *name == field).map(|(_, v)| *v).unwrap_or(f64::NAN);
            if !(value >= low && value <= high) {
                return Err(format!("{field} must be between {low} and {high} {unit}, got {value}"));
            }
        }
        Ok(())
    }

}

/// Whether a run of letters and digits is an id somebody's software made up, like `a3f09c1e` or `011CSHoEeqs5C35K2UUq`,
/// rather than a word with a number in it, like `utf8` or `sha256sum`.
fn made_up(word: &str) -> bool {
    let digits = word.bytes().filter(u8::is_ascii_digit).count();
    let changes = word.as_bytes().windows(2).filter(|pair| pair[0].is_ascii_digit() != pair[1].is_ascii_digit()).count();
    word.len() >= 8 && digits > 0 && digits < word.len() && (changes >= 3 || word.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The length of the UUID `text` starts with, if it does.
fn uuid(text: &str) -> Option<usize> {
    let bytes = text.as_bytes().get(..36)?;
    let fits = bytes.iter().enumerate().all(|(index, b)| if matches!(index, 8 | 13 | 18 | 23) { *b == b'-' } else { b.is_ascii_hexdigit() });
    (fits && !bytes_go_on(text, 36)).then_some(36)
}

fn bytes_go_on(text: &str, at: usize) -> bool {
    text.as_bytes().get(at).is_some_and(u8::is_ascii_alphanumeric)
}

/// Reduces an error message to its shape, so "order 1182 not found" and "order 97 not found" group together, and so do
/// two messages that differ only in the request id or UUID they name.
pub fn shape(message: &str) -> String {
    let end = message.char_indices().nth(120).map(|(at, _)| at).unwrap_or(message.len());
    let mut out = String::new();
    let mut at = 0;
    while at < end {
        let rest = &message[at..];
        let word = rest.bytes().take_while(u8::is_ascii_alphanumeric).count();
        if let Some(length) = uuid(rest) {
            out.push('#');
            at += length;
        } else if made_up(&rest[..word]) {
            out.push('#');
            at += word;
        } else if word > 0 {
            let mut in_number = false;
            for c in rest[..word.min(end - at)].chars() {
                if !c.is_ascii_digit() {
                    out.push(c.to_ascii_lowercase());
                } else if !in_number {
                    out.push('#');
                }
                in_number = c.is_ascii_digit();
            }
            at += word;
        } else {
            let c = rest.chars().next().unwrap_or(' ');
            out.extend(c.to_lowercase());
            at += c.len_utf8();
        }
    }
    out.trim().to_string()
}

/// A count with its thousands apart, as a person would write it: 177317 reads "177,317".
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Dollars to the cent, or to a hundredth of a cent below one cent, so a small amount over a small limit is not "$0.00".
fn dollars(amount: f64) -> String {
    if amount > 0.0 && amount < 0.01 { format!("${amount:.4}") } else { format!("${amount:.2}") }
}

/// Seconds in whole numbers from ten up, and to a tenth below, so a 700 ms call over a 500 ms limit is not "0 s".
fn seconds(micros: u64) -> String {
    let s = micros as f64 / 1e6;
    if s < 9.95 { format!("{s:.1} s") } else { format!("{s:.0} s") }
}

/// What a tool call is known by: the tool's name, or the span's own name where the exporter recorded no tool name.
fn tool_name(span: &Span) -> &str {
    span.tool.as_deref().unwrap_or(&span.name)
}

/// `spans` must be in start order. `failed` is whether the trace as a whole reported an error.
pub fn detect(spans: &[Span], failed: bool, cost: f64, limits: &Limits) -> Vec<Finding> {
    let mut found = Vec::new();
    // The agent the run goes by. The first span may be another service's, whose clock is a little ahead.
    let service = if spans.is_empty() { "unknown" } else { crate::engine::root(spans).service.as_str() };
    let tools: Vec<&Span> = spans.iter().filter(|s| s.kind == Kind::Tool).collect();
    let calls: Vec<&Span> = spans.iter().filter(|s| s.kind == Kind::Llm).collect();

    // Loops: one tool, identical arguments, again and again. Arguments are an opt-in attribute, and when an exporter
    // leaves them out there is no telling a loop from three different searches, so those calls are never counted.
    let mut i = 0;
    while i < tools.len() {
        let mut j = i + 1;
        while j < tools.len() && tool_name(tools[j]) == tool_name(tools[i]) && tools[i].same_args(tools[j]) {
            j += 1;
        }
        let run = j - i;
        if limits.loop_enabled && run >= limits.loop_repeats {
            let tool = tool_name(tools[i]);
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

    // Tool failures, and what became of them. Where each tool last worked is worked out once: looking ahead from every
    // failure would take seconds a batch on a run with tens of thousands of them.
    let last_good: HashMap<&str, usize> = tools.iter().enumerate().filter(|(_, span)| span.error.is_none()).map(|(index, span)| (tool_name(span), index)).collect();
    for (index, span) in tools.iter().enumerate().filter(|_| limits.tool_errors_enabled) {
        let Some(message) = &span.error else { continue };
        let tool = tool_name(span);
        let recovered = last_good.get(tool).is_some_and(|last| *last > index);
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
    let last_answered = calls.iter().rposition(|span| span.error.is_none());
    for (index, span) in calls.iter().enumerate().filter(|_| limits.model_errors_enabled) {
        let Some(message) = &span.error else { continue };
        let model = span.model.as_deref().unwrap_or("model");
        let recovered = last_answered.is_some_and(|last| last > index);
        found.push(Finding {
            kind: if recovered { "model_retry" } else { "model_error" },
            severity: if recovered { 1 } else { 2 },
            title: if recovered { format!("{model} call failed, then a retry succeeded") } else { format!("{model} call failed") },
            detail: format!("Error: {message}"),
            span_id: Some(span.span_id.clone()),
            fingerprint: format!("{}|{service}|{model}|{}", if recovered { "model_retry" } else { "model_error" }, shape(message)),
        });
    }

    // Context pressure is reported once a run, on the first call over the line; the calls after it are still read.
    let mut pressed = false;
    for span in &calls {
        if span.error.is_some() {
            continue;
        }
        if stop(span.finish.as_deref()) == Stop::CutOff && limits.truncated_enabled {
            let full = span.finish.as_deref().is_some_and(|reason| reason.contains("context_window"));
            found.push(Finding {
                kind: "truncated",
                severity: 2,
                title: if full { "Answer cut off by a full context window" } else { "Answer cut off at the output token limit" }.into(),
                detail: if full {
                    format!("The conversation filled the model's context window after {} output tokens, so the text ends mid-thought. Shorten or summarise the history that is sent.", grouped(span.output_tokens))
                } else {
                    format!("The model stopped because it ran out of output tokens ({} written), so the text ends mid-thought. Raise the limit or ask for a shorter answer.", grouped(span.output_tokens))
                },
                span_id: Some(span.span_id.clone()),
                fingerprint: format!("truncated|{service}|{}{}", span.name, if full { "|context" } else { "" }),
            });
        } else if limits.empty_enabled && span.answered_nothing() {
            found.push(Finding {
                kind: "empty",
                severity: 2,
                title: "Model returned an empty answer".into(),
                detail: "The call succeeded but produced no output tokens and asked for no tool.".into(),
                span_id: Some(span.span_id.clone()),
                fingerprint: format!("empty|{service}|{}", span.name),
            });
        }
        if limits.refused_enabled && stop(span.finish.as_deref()) == Stop::Refused {
            let reason = span.finish.as_deref().unwrap_or("");
            found.push(Finding {
                kind: "refused",
                severity: 2,
                title: "Model refused to answer".into(),
                detail: format!("The call succeeded, but the model declined or a content filter withheld its answer (stop reason: {}). A run that carries on from here does so without one.", reason.chars().take(60).collect::<String>()),
                span_id: Some(span.span_id.clone()),
                fingerprint: format!("refused|{service}|{}", span.name),
            });
        }
        if limits.context_enabled && !pressed && span.input_tokens >= limits.context_tokens {
            pressed = true;
            found.push(Finding {
                kind: "context",
                severity: 2,
                title: "Prompt is close to the context window".into(),
                detail: format!("One call sent {} input tokens. Conversations this long get slower, cost more, and fail outright once the window is full.", grouped(span.input_tokens)),
                span_id: Some(span.span_id.clone()),
                fingerprint: format!("context|{service}"),
            });
        }
    }

    if limits.runaway_enabled && calls.len() >= limits.model_calls {
        found.push(Finding {
            kind: "runaway",
            severity: 3,
            title: format!("{} model calls in a single run", calls.len()),
            detail: format!("Runs of this agent normally finish in far fewer steps; the limit is set at {}.", limits.model_calls),
            span_id: None,
            fingerprint: format!("runaway|{service}"),
        });
    }
    if limits.cost_enabled && cost > limits.cost_usd {
        found.push(Finding {
            kind: "cost",
            severity: 3,
            title: format!("One run cost {}", dollars(cost)),
            detail: format!("That is over the {} per-run limit.", dollars(limits.cost_usd)),
            span_id: None,
            fingerprint: format!("cost|{service}"),
        });
    }
    for span in &tools {
        if limits.slow_tool_enabled && span.error.is_none() && span.duration_us() / 1_000 >= limits.slow_tool_ms {
            let tool = tool_name(span);
            found.push(Finding {
                kind: "slow_tool",
                severity: 2,
                title: format!("{tool} took {}", seconds(span.duration_us())),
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
            cached_tokens: 0, cache_write_tokens: 0, tool: None, tool_args: None, finish: None, input: None, output: None, attrs: Default::default(), cost: None,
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
    fn tool_calls_recorded_without_a_tool_name_are_told_apart_by_their_span_names() {
        // Some exporters mark a span as a tool call and put the tool's name only in the span's name.
        let unnamed = |id: &str, name: &str, at: u64, error: Option<&str>| Span { tool: None, name: name.into(), ..tool(id, "", "{}", at, error) };
        let different = [unnamed("a", "execute_tool list_files", 0, None), unnamed("b", "execute_tool read_config", 1, None), unnamed("c", "execute_tool run_tests", 2, None)];
        assert!(detect(&different, false, 0.0, &Limits::default()).is_empty(), "three different tools with empty arguments are not a loop");
        let same: Vec<Span> = (0..3).map(|i| unnamed(&format!("s{i}"), "execute_tool list_files", i, None)).collect();
        assert_eq!(kinds(&detect(&same, false, 0.0, &Limits::default())), ["loop"]);
        // Another tool succeeding afterwards is not a retry of the one that failed.
        let unrelated = [unnamed("f", "execute_tool charge_card", 0, Some("declined")), unnamed("g", "execute_tool send_email", 1, None)];
        assert_eq!(kinds(&detect(&unrelated, false, 0.0, &Limits::default())), ["tool_swallowed"]);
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
    fn finish_reasons_are_understood_in_every_providers_words() {
        let limits = Limits::default();
        for reason in ["length", "max_tokens", "MAX_TOKENS", "max_output_tokens", "model_context_window_exceeded", "[\"length\"]"] {
            assert_eq!(kinds(&detect(&[chat("c", 0, 500, 4096, reason)], false, 0.0, &limits)), ["truncated"], "{reason}");
        }
        for (reason, tokens) in [("refusal", 12), ("content_filter", 0), ("SAFETY", 0), ("PROHIBITED_CONTENT", 0)] {
            assert_eq!(kinds(&detect(&[chat("c", 0, 500, tokens, reason)], false, 0.0, &limits)), ["refused"], "{reason}: refused, and not empty as well");
        }
        for reason in ["tool_use", "tool_calls", "TOOL_CALLS", "function_call"] {
            assert!(detect(&[chat("c", 0, 500, 0, reason)], false, 0.0, &limits).is_empty(), "{reason} asks for a tool");
        }
    }

    #[test]
    fn an_answer_whose_text_was_recorded_is_not_empty_because_its_tokens_were_not_counted() {
        let limits = Limits::default();
        let said = |output: &str| Span { output: Some(output.into()), ..chat("c", 0, 500, 0, "stop") };
        assert!(detect(&[said("Your order ships tomorrow.")], false, 0.0, &limits).is_empty());
        for nothing in ["", "  ", "[]"] {
            assert_eq!(kinds(&detect(&[said(nothing)], false, 0.0, &limits)), ["empty"], "{nothing:?}");
        }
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
    fn a_call_near_the_context_window_does_not_hide_what_later_calls_did() {
        let spans = [chat("big", 0, 160_000, 50, "tool_calls"), chat("bigger", 1, 170_000, 4_096, "length"), chat("blank", 2, 500, 0, "stop")];
        assert_eq!(kinds(&detect(&spans, false, 0.0, &Limits::default())), ["context", "truncated", "empty"], "context pressure is reported once, and the rest still is");
    }

    #[test]
    fn findings_state_small_amounts_exactly_and_large_counts_readably() {
        let limits = Limits { cost_usd: 0.002, slow_tool_ms: 500, ..Limits::default() };
        let mut slow = tool("t", "search", "{}", 0, None);
        slow.end_ns = slow.start_ns + 700_000_000;
        let found = detect(&[slow, chat("c", 1, 177_317, 10, "stop")], false, 0.0045, &limits);
        let said = |kind: &str| found.iter().find(|f| f.kind == kind).map(|f| format!("{} {}", f.title, f.detail)).unwrap();
        assert!(said("slow_tool").starts_with("search took 0.7 s"), "{}", said("slow_tool"));
        assert_eq!(said("cost"), "One run cost $0.0045 That is over the $0.0020 per-run limit.");
        assert!(said("context").contains("177,317 input tokens"), "{}", said("context"));
        assert_eq!((grouped(0), grouped(999), grouped(1_000), grouped(12_345_678)), ("0".into(), "999".into(), "1,000".into(), "12,345,678".into()));
        assert_eq!((seconds(25_400_000), dollars(1.5), dollars(0.0)), ("25 s".into(), "$1.50".into(), "$0.00".into()));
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

    #[test]
    fn a_detector_that_is_switched_off_reports_nothing_and_the_others_carry_on() {
        let repeat = |id: &str, at: u64| tool(id, "search", "{\"q\":\"refund\"}", at, None);
        let mut failing = tool("f", "lookup", "{}", 5, Some("not found"));
        failing.end_ns = failing.start_ns + 1_000;
        let mut slow = tool("s", "crawl", "{}", 6, None);
        slow.end_ns = slow.start_ns + 25_000_000_000;
        let mut refused = chat("m", 7, 100, 0, "");
        refused.error = Some("529 overloaded".into());
        let spans = [repeat("a", 0), repeat("b", 1), repeat("c", 2), failing, slow, refused, chat("blank", 8, 100, 0, "stop"), chat("cut", 9, 160_000, 4_096, "length"), chat("declined", 10, 100, 4, "refusal")];
        let all = detect(&spans, false, 2.0, &Limits { model_calls: 3, ..Limits::default() });
        let mut every: Vec<&str> = kinds(&all);
        every.sort_unstable();
        assert_eq!(every, ["context", "cost", "empty", "loop", "model_retry", "refused", "runaway", "slow_tool", "tool_swallowed", "truncated"]);
        for detector in DETECTORS {
            let mut limits = Limits { model_calls: 3, ..Limits::default() };
            match detector.id {
                "loop" => limits.loop_enabled = false,
                "tool_errors" => limits.tool_errors_enabled = false,
                "model_errors" => limits.model_errors_enabled = false,
                "truncated" => limits.truncated_enabled = false,
                "empty" => limits.empty_enabled = false,
                "refused" => limits.refused_enabled = false,
                "slow_tool" => limits.slow_tool_enabled = false,
                "cost" => limits.cost_enabled = false,
                "runaway" => limits.runaway_enabled = false,
                "context" => limits.context_enabled = false,
                other => panic!("no switch for {other}"),
            }
            let found = detect(&spans, false, 2.0, &limits);
            let left = kinds(&found);
            assert!(detector.kinds.iter().all(|kind| !left.contains(kind)), "{} still reported: {left:?}", detector.id);
            assert_eq!(left.len(), all.len() - 1, "switching {} off must not silence anything else", detector.id);
        }
    }

    #[test]
    fn a_moved_limit_moves_the_line() {
        let call = |id: &str, at: u64| tool(id, "search", "{\"q\":\"refund\"}", at, None);
        let twice = [call("a", 0), call("b", 1)];
        assert_eq!(kinds(&detect(&twice, false, 0.0, &Limits { loop_repeats: 2, ..Limits::default() })), ["loop"]);
        assert!(detect(&twice, false, 0.0, &Limits::default()).is_empty());
        let mut slow = tool("t", "crawl", "{}", 0, None);
        slow.end_ns = slow.start_ns + 25_000_000_000;
        assert!(detect(&[slow.clone()], false, 0.0, &Limits { slow_tool_ms: 30_000, ..Limits::default() }).is_empty());
        assert_eq!(kinds(&detect(&[slow], false, 0.0, &Limits { slow_tool_ms: 25_000, ..Limits::default() })), ["slow_tool"]);
        let one = [chat("c", 0, 10, 10, "stop")];
        assert!(detect(&one, false, 0.4, &Limits::default()).is_empty());
        assert_eq!(kinds(&detect(&one, false, 0.4, &Limits { cost_usd: 0.25, ..Limits::default() })), ["cost"]);
    }

    #[test]
    fn limits_outside_their_range_are_refused_by_name() {
        assert!(Limits::default().validate().is_ok());
        for (limits, field) in [
            (Limits { loop_repeats: 1, ..Limits::default() }, "loop_repeats"),
            (Limits { slow_tool_ms: 0, ..Limits::default() }, "slow_tool_ms"),
            (Limits { cost_usd: 0.0, ..Limits::default() }, "cost_usd"),
            (Limits { cost_usd: f64::NAN, ..Limits::default() }, "cost_usd"),
            (Limits { cost_usd: -3.0, ..Limits::default() }, "cost_usd"),
            (Limits { model_calls: 1, ..Limits::default() }, "model_calls"),
            (Limits { context_tokens: 0, ..Limits::default() }, "context_tokens"),
        ] {
            let error = limits.validate().unwrap_err();
            assert!(error.starts_with(field), "{error}");
        }
        // Every detector has a switch in the settings, named after it, and every limit is a field of them.
        let fields = serde_json::to_value(Limits::default()).unwrap();
        for detector in DETECTORS {
            assert_eq!(fields[format!("{}_enabled", detector.id)], true, "{}", detector.id);
            assert!(detector.limit.is_none_or(|(field, ..)| fields[field].is_number()), "{}", detector.id);
        }
    }

    #[test]
    fn a_run_through_several_services_is_filed_under_the_agent_it_goes_by_whoever_s_span_comes_first() {
        let root = Span { parent_id: None, service: "planner".into(), ..base("root", Kind::Agent, 1) };
        let failing = tool("t", "lookup", "{}", 2, Some("down"));
        let early = Span { service: "search-service".into(), ..base("x", Kind::Other, 0) };
        let (plain, skewed) = (detect(&[root.clone(), failing.clone()], false, 0.0, &Limits::default()), detect(&[early, root, failing], false, 0.0, &Limits::default()));
        assert!(plain[0].fingerprint.contains("|planner|"), "{}", plain[0].fingerprint);
        assert_eq!(plain[0].fingerprint, skewed[0].fingerprint, "one problem, one issue");
    }

    #[test]
    fn a_loop_is_seen_through_reordered_arguments_but_not_assumed_of_ones_that_were_cut() {
        let run = |args: [&str; 3]| kinds(&detect(&[tool("a", "search", args[0], 0, None), tool("b", "search", args[1], 1, None), tool("c", "search", args[2], 2, None)], false, 0.0, &Limits::default())).len();
        assert_eq!(run(["{\"q\":\"refund\",\"page\":1}", "{\"page\": 1, \"q\": \"refund\"}", "{\"q\":\"refund\",\"page\":1}"]), 1);
        assert_eq!(run(["{\"page\":12}", "{\"page\":21}", "{\"page\":12}"]), 0, "the same characters, but another page");
        assert_eq!(run(["{\"q\":\"a b\"}", "{\"q\":\"ab\"}", "{\"q\":\"a b\"}"]), 0, "spacing inside a value counts");
        assert_eq!(run(["refund", "refund", "refund"]), 1, "arguments need not be JSON");
        let cut = format!("{{\"file\":\"{}{}", "x".repeat(50), crate::model::CUT);
        assert_eq!(run([&cut, &cut, &cut]), 0, "they may differ where nothing was kept");
    }

    #[test]
    fn messages_that_differ_only_in_an_id_have_one_shape_and_words_with_numbers_keep_theirs() {
        let same = |a: &str, b: &str| assert_eq!(shape(a), shape(b), "{a} / {b}");
        same("order 1182 not found", "Order 97 not found");
        same("529 Overloaded (request_id: req_011CSHoEeqs5C35K2UUqR7Fy)", "529 overloaded (request_id: req_0a9ZTr44mVb1LkQ8xWn2P3dd)");
        same("no session 3f2b8c1a-9d4e-4abc-beef-0123456789ab", "no session aaaabbbb-cccc-dddd-eeee-ffffffffffff");
        same("blob 9f86d081884c7d659a2feaa0 missing", "blob 60303ae22b998861bce3b28f missing");
        assert_eq!(shape("order 1182 not found"), "order # not found");
        assert_eq!(shape("sha256sum of utf8 text in us-east-1 timed out"), "sha#sum of utf# text in us-east-# timed out");
        assert_ne!(shape("could not decode answer"), shape("could not reach database"));
        assert_eq!(shape(&"é".repeat(500)).chars().count(), 120, "only the start of a long message counts");
    }
}
