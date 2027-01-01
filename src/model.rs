//! The shapes everything else works with: a span, and the summary of a whole trace.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What a span was doing. Derived from OpenTelemetry's `gen_ai.operation.name` where present.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Agent,
    Llm,
    Tool,
    Retrieval,
    Other,
}

/// One timed step inside a trace.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Span {
    pub trace_id: String,
    pub span_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub name: String,
    pub kind: Kind,
    pub service: String,
    pub start_ns: u64,
    pub end_ns: u64,
    /// The error message, when the span failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// Input tokens that were read from the provider's prompt cache. A subset of `input_tokens`.
    #[serde(default)]
    pub cached_tokens: u64,
    /// Input tokens that were written to the prompt cache, which providers charge more for. Also a subset of `input_tokens`.
    #[serde(default, skip_serializing_if = "none")]
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_args: Option<String>,
    /// Why the model stopped: `stop`, `tool_calls`, `length`, and so on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Every other attribute the span carried, as text.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attrs: BTreeMap<String, String>,
    /// Worked out from the price table when the span is loaded; never written to disk, so a price change applies to history too.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
}

/// What text that was too long to keep whole ends in.
pub const CUT: &str = " …[truncated]";

fn none(count: &u64) -> bool {
    *count == 0
}

impl Span {
    /// About how many bytes the span takes up in memory, with what each text and map entry costs beyond its length.
    pub fn weight(&self) -> usize {
        const PIECE: usize = 16;
        let texts = [&self.parent_id, &self.error, &self.model, &self.tool, &self.tool_args, &self.finish, &self.input, &self.output];
        let attrs: usize = self.attrs.iter().map(|(key, value)| key.len() + value.len() + 2 * (PIECE + std::mem::size_of::<String>())).sum();
        std::mem::size_of::<Self>() + [&self.trace_id, &self.span_id, &self.name, &self.service].iter().map(|text| text.len() + PIECE).sum::<usize>()
            + texts.iter().filter_map(|text| text.as_ref()).map(|text| text.len() + PIECE).sum::<usize>() + attrs
    }

    pub fn duration_us(&self) -> u64 {
        self.end_ns.saturating_sub(self.start_ns) / 1_000
    }
}

/// Why a model call ended, as far as its recorded finish reason tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Answered,
    /// It asked for a tool.
    Tool,
    /// It ran into the output limit or the end of the context window.
    CutOff,
    /// It declined to answer, or a content filter withheld the answer.
    Refused,
    Unknown,
}

/// Reads a finish reason in the words of any provider: `length`, `max_tokens`, `MAX_TOKENS`, `max_output_tokens` and
/// `model_context_window_exceeded` all say the answer was cut off.
pub fn stop(reason: Option<&str>) -> Stop {
    let reason = reason.unwrap_or("").to_ascii_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| reason.contains(word));
    if says(&["length", "max_tokens", "max_output_tokens", "context_window"]) {
        Stop::CutOff
    } else if says(&["refusal", "content_filter", "content-filter", "safety", "prohibited_content", "blocklist", "guardrail"]) {
        Stop::Refused
    } else if says(&["tool", "function"]) {
        Stop::Tool
    } else if says(&["stop", "end_turn"]) {
        Stop::Answered
    } else {
        Stop::Unknown
    }
}

impl Span {
    /// Whether two tool calls were sent the same arguments. The same JSON in another order or spacing is the same: some
    /// clients write an object's keys in a different order each time. Arguments that were too long to keep whole are
    /// never taken for the same, since what was cut off may be where they differ.
    pub fn same_args(&self, other: &Span) -> bool {
        let (Some(a), Some(b)) = (self.tool_args.as_deref(), other.tool_args.as_deref()) else { return false };
        if a.ends_with(CUT) || b.ends_with(CUT) {
            return false;
        }
        // Parsing is saved for texts made of the same characters, which two different calls hardly ever are.
        let sum = |text: &str| text.bytes().filter(|b| !b.is_ascii_whitespace()).fold((0u64, 0u64), |(n, s), b| (n + 1, s + (b as u64).pow(3)));
        let parsed = |text: &str| serde_json::from_str::<serde_json::Value>(text).ok();
        a == b || (sum(a) == sum(b) && parsed(a).is_some_and(|a| Some(a) == parsed(b)))
    }

    /// Whether this model call succeeded and gave nothing back: no tokens, no recorded text and no tool asked for. Text
    /// that was recorded counts for more than a token count of zero, which often means the exporter had none to report.
    pub fn answered_nothing(&self) -> bool {
        self.kind == Kind::Llm && self.error.is_none() && self.output_tokens == 0 && self.input_tokens > 0
            && matches!(stop(self.finish.as_deref()), Stop::Answered | Stop::Unknown)
            && self.output.as_deref().is_none_or(|text| matches!(text.trim(), "" | "[]" | "null" | "\"\""))
    }
}

/// One model call, kept on the trace summary so per-model figures need no second pass over spans.
#[derive(Clone, Debug, Serialize)]
pub struct Call {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
    pub duration_us: u64,
    pub error: bool,
    pub start_ns: u64,
}

/// Everything the lists and charts need to know about a trace.
#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub trace_id: String,
    pub name: String,
    pub service: String,
    pub start_ns: u64,
    pub end_ns: u64,
    pub duration_ms: f64,
    pub spans: usize,
    pub llm_calls: usize,
    pub tool_calls: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
    /// True when at least one model call used a model the price table does not know.
    pub unpriced: bool,
    pub error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub models: Vec<String>,
    /// The conversation the run belongs to, where the agent recorded one. Several runs may share it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The worst finding on this trace: 0 none, 1 note, 2 warning, 3 critical.
    pub severity: u8,
    pub findings: usize,
    /// The kind of the worst of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst: Option<&'static str>,
    #[serde(skip)]
    pub calls: Vec<Call>,
}
