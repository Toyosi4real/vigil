//! "Where did it go wrong?": lines one run up against another and finds the first place they part ways.
//!
//! A run is reduced to its steps (model calls, tool calls, retrievals) in start order. Two runs are aligned the way
//! two texts are diffed, so a step one run has and the other lacks shifts nothing after it out of place. The first
//! aligned position where the runs did something different is the divergence.

use crate::detect::Finding;
use crate::engine::{Inner, Trace};
use crate::model::{Kind, Span};
use serde::Serialize;

/// Longer runs are compared on their first steps only; the table is this many squared at most.
pub const MAX_STEPS: usize = 1_500;
/// How many healthy runs, nearest in time first, are weighed as a baseline.
const MAX_CANDIDATES: usize = 200;
/// How many runs are looked at in search of those candidates before giving up.
const MAX_SCANNED: usize = 20_000;

/// One thing a run did: a model call, a tool call or a retrieval.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Step {
    /// Position in its own run, from 1.
    pub n: usize,
    pub span_id: String,
    pub kind: Kind,
    /// The tool's name, the model's name, or the span's name where neither was recorded.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// `ok`, `failed`, `truncated`, `empty` or `repeat` (the same tool with the same arguments as the call before).
    pub outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    pub offset_us: u64,
    pub duration_us: u64,
    /// The title of a warning or critical finding that points at this step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finding: Option<String>,
}

impl Step {
    /// What alignment matches on. Model calls match each other whatever the model, so that a change of model reads
    /// as one difference and not as every call replaced.
    fn key(&self) -> (Kind, &str) {
        (self.kind, if self.kind == Kind::Llm { "" } else { self.name.as_str() })
    }

    /// Whether a model call ended by asking for a tool or by answering, where the exporter recorded it.
    fn turn(&self) -> Option<&'static str> {
        let finish = self.finish.as_deref()?;
        if finish.contains("tool") || finish.contains("function") {
            Some("tool")
        } else if finish.contains("stop") || finish.contains("end_turn") {
            Some("answer")
        } else {
            None
        }
    }

    fn what(&self) -> String {
        match self.kind {
            Kind::Llm => "a model call".into(),
            Kind::Retrieval => format!("a retrieval ({})", self.name),
            _ => format!("a call to {}", self.name),
        }
    }
}

/// The steps of a run. `spans` must be in start order, as the store keeps them.
pub fn steps(spans: &[Span], findings: &[Finding]) -> Vec<Step> {
    let origin = spans.iter().map(|s| s.start_ns).min().unwrap_or(0);
    let mut out: Vec<Step> = Vec::new();
    let mut last_tool: Option<usize> = None;
    for span in spans.iter().filter(|s| matches!(s.kind, Kind::Llm | Kind::Tool | Kind::Retrieval)) {
        let name = match span.kind {
            Kind::Llm => span.model.clone(),
            Kind::Tool => span.tool.clone(),
            _ => None,
        }
        .unwrap_or_else(|| span.name.clone());
        let finish = span.finish.as_deref().unwrap_or("");
        let repeat = span.kind == Kind::Tool && span.tool_args.is_some() && last_tool.map(|i| out[i].name == name && out[i].args == span.tool_args).unwrap_or(false);
        let outcome = if span.error.is_some() {
            "failed"
        } else if span.kind == Kind::Llm && (finish.contains("length") || finish.contains("max_tokens")) {
            "truncated"
        } else if span.kind == Kind::Llm && span.output_tokens == 0 && span.input_tokens > 0 && !finish.contains("tool") {
            "empty"
        } else if repeat {
            "repeat"
        } else {
            "ok"
        };
        if span.kind == Kind::Tool {
            last_tool = Some(out.len());
        }
        out.push(Step {
            n: out.len() + 1,
            span_id: span.span_id.clone(),
            kind: span.kind,
            name,
            args: span.tool_args.clone(),
            error: span.error.clone(),
            outcome,
            finish: span.finish.clone(),
            input_tokens: span.input_tokens,
            output_tokens: span.output_tokens,
            cost: span.cost,
            offset_us: span.start_ns.saturating_sub(origin) / 1_000,
            duration_us: span.duration_us(),
            // A loop is marked on the calls that repeat, not on the first call, which did nothing wrong.
            finding: findings.iter().filter(|f| f.severity >= 2 && f.kind != "loop" && f.span_id.as_deref() == Some(span.span_id.as_str())).max_by_key(|f| f.severity).map(|f| f.title.clone()),
        });
    }
    out
}

const MATCH: i32 = 2;
const SWAP: i32 = -1;
const GAP: i32 = -1;
/// Low enough that a model call is never lined up against a tool call: two gaps always score better.
const NEVER: i32 = -1_000;

fn pair_score(a: &Step, b: &Step) -> i32 {
    if a.key() == b.key() {
        MATCH
    } else if a.kind == b.kind {
        SWAP
    } else {
        NEVER
    }
}

/// The score of the best alignment, without the alignment itself: two rows of the table are enough.
pub fn similarity(a: &[Step], b: &[Step]) -> i32 {
    let mut below: Vec<i32> = (0..=b.len()).map(|j| (b.len() - j) as i32 * GAP).collect();
    let mut row = vec![0; b.len() + 1];
    for i in (0..a.len()).rev() {
        row[b.len()] = (a.len() - i) as i32 * GAP;
        for j in (0..b.len()).rev() {
            row[j] = (pair_score(&a[i], &b[j]) + below[j + 1]).max(GAP + below[j]).max(GAP + row[j + 1]);
        }
        std::mem::swap(&mut row, &mut below);
    }
    below[0]
}

/// Global sequence alignment (Needleman–Wunsch) of two step lists. Each entry pairs a step of `a` with a step of `b`,
/// or holds one of them alone. Among equally good alignments it takes the one that matches earliest, so that steps
/// one run added show after the part the runs share, not before it.
pub fn align(a: &[Step], b: &[Step]) -> Vec<(Option<usize>, Option<usize>)> {
    let (n, m) = (a.len(), b.len());
    let width = m + 1;
    // best[i * width + j] is the best score for a[i..] against b[j..].
    let mut best = vec![0i32; (n + 1) * width];
    for j in 0..=m {
        best[n * width + j] = (m - j) as i32 * GAP;
    }
    for i in (0..n).rev() {
        best[i * width + m] = (n - i) as i32 * GAP;
        for j in (0..m).rev() {
            best[i * width + j] = (pair_score(&a[i], &b[j]) + best[(i + 1) * width + j + 1]).max(GAP + best[(i + 1) * width + j]).max(GAP + best[i * width + j + 1]);
        }
    }
    let mut out = Vec::with_capacity(n.max(m));
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        let here = best[i * width + j];
        if i < n && j < m && here == pair_score(&a[i], &b[j]) + best[(i + 1) * width + j + 1] {
            out.push((Some(i), Some(j)));
            i += 1;
            j += 1;
        } else if i < n && here == GAP + best[(i + 1) * width + j] {
            out.push((Some(i), None));
            i += 1;
        } else {
            out.push((None, Some(j)));
            j += 1;
        }
    }
    out
}

/// How many steps the two runs have in common from the start, by kind and name.
pub fn shared_prefix(a: &[Step], b: &[Step]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x.key() == y.key()).count()
}

/// One line of the side-by-side view.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Row {
    /// `same`, `differs` (the same step, with a different result), `replaced` (a different step in the same place),
    /// `extra` (only the first run has it) or `missing` (only the second has it).
    pub kind: &'static str,
    /// For `differs`: `outcome`, `turn`, `flagged` or `model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<&'static str>,
    /// Index into the first run's steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub a: Option<usize>,
    /// Index into the second run's steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub b: Option<usize>,
}

/// Why two steps that line up still count as different, if they do.
fn difference(a: &Step, b: &Step) -> Option<&'static str> {
    if a.outcome != b.outcome {
        Some("outcome")
    } else if a.turn().is_some() && b.turn().is_some() && a.turn() != b.turn() {
        Some("turn")
    } else if a.finding.is_some() != b.finding.is_some() {
        Some("flagged")
    } else if a.kind == Kind::Llm && a.name != b.name {
        Some("model")
    } else {
        None
    }
}

pub fn rows(a: &[Step], b: &[Step]) -> Vec<Row> {
    align(a, b)
        .into_iter()
        .map(|pair| match pair {
            (Some(i), Some(j)) if a[i].key() != b[j].key() => Row { kind: "replaced", why: None, a: Some(i), b: Some(j) },
            (Some(i), Some(j)) => match difference(&a[i], &b[j]) {
                Some(why) => Row { kind: "differs", why: Some(why), a: Some(i), b: Some(j) },
                None => Row { kind: "same", why: None, a: Some(i), b: Some(j) },
            },
            (i, None) => Row { kind: "extra", why: None, a: i, b: None },
            (None, j) => Row { kind: "missing", why: None, a: None, b: j },
        })
        .collect()
}

/// The first row where the runs part ways.
pub fn divergence(rows: &[Row]) -> Option<usize> {
    rows.iter().position(|row| row.kind != "same")
}

fn outcome_words(step: &Step) -> String {
    match step.outcome {
        "failed" => format!("failed{}", step.error.as_deref().map(|e| format!(" ({})", clip(e, 120))).unwrap_or_default()),
        "truncated" => "was cut off at the output token limit".into(),
        "empty" => "returned nothing".into(),
        "repeat" => "repeated the call before it with identical arguments".into(),
        _ => "succeeded".into(),
    }
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        text.chars().take(limit).chain("…".chars()).collect()
    }
}

fn capital(text: String) -> String {
    let mut chars = text.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// The divergence in a sentence or two. `other` names the second run: "the healthy run" or "the other run".
pub fn explain(row: &Row, a: &[Step], b: &[Step], other: &str) -> String {
    let (x, y) = (row.a.map(|i| &a[i]), row.b.map(|j| &b[j]));
    match (row.kind, x, y) {
        ("replaced", Some(x), Some(y)) => format!("This run made {} where {other} made {}.", x.what(), y.what()),
        ("extra", Some(x), _) => {
            let tail = match x.outcome {
                "ok" => String::new(),
                _ => format!(" It {}.", outcome_words(x)),
            };
            format!("This run made {} that {other} did not make.{tail}", x.what())
        }
        ("missing", _, Some(y)) => format!("{} made {} here. This run did not.", capital(other.to_string()), y.what()),
        ("differs", Some(x), Some(y)) => {
            let subject = match x.kind { Kind::Llm => "the model call".to_string(), Kind::Retrieval => format!("the retrieval ({})", x.name), _ => format!("the call to {}", x.name) };
            match row.why {
                Some("outcome") if x.outcome == "repeat" && y.outcome == "ok" => format!("{} was repeated here with the same arguments as the call before it. {} did not repeat it.", capital(subject), capital(other.to_string())),
                Some("outcome") => format!("{} {} here. In {other} the same step {}.", capital(subject), outcome_words(x), outcome_words(y)),
                Some("turn") if x.turn() == Some("tool") => format!("The model asked for another tool here. In {other} it gave its answer at this point."),
                Some("turn") => format!("The model gave its answer here. In {other} it went on to call a tool."),
                Some("flagged") => match (&x.finding, &y.finding) {
                    (Some(title), _) => format!("{title}. The same step in {other} was not flagged."),
                    (_, Some(title)) => format!("The same step in {other} was flagged ({title}); here it was not."),
                    _ => String::new(),
                },
                _ => format!("This run used {} here; {other} used {}.", x.name, y.name),
            }
        }
        _ => String::new(),
    }
}

/// What a run did from a given step to its end.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Tail {
    pub steps: usize,
    pub model_calls: usize,
    pub tool_calls: usize,
    pub failed: usize,
    pub tokens: u64,
    pub cost: f64,
    /// From the start of the first of those steps to the end of the last.
    pub duration_us: u64,
}

pub fn tail(steps: &[Step], from: usize) -> Tail {
    let rest = &steps[from.min(steps.len())..];
    let start = rest.iter().map(|s| s.offset_us).min().unwrap_or(0);
    let end = rest.iter().map(|s| s.offset_us + s.duration_us).max().unwrap_or(0);
    Tail {
        steps: rest.len(),
        model_calls: rest.iter().filter(|s| s.kind == Kind::Llm).count(),
        tool_calls: rest.iter().filter(|s| s.kind == Kind::Tool).count(),
        failed: rest.iter().filter(|s| s.error.is_some()).count(),
        tokens: rest.iter().map(|s| s.input_tokens + s.output_tokens).sum(),
        cost: rest.iter().filter_map(|s| s.cost).sum(),
        duration_us: end.saturating_sub(start),
    }
}

/// The index of the first step at or after `row` on each side, for summing up what came after the divergence.
pub fn from_row(rows: &[Row], row: usize) -> (Option<usize>, Option<usize>) {
    (rows[row..].iter().find_map(|r| r.a), rows[row..].iter().find_map(|r| r.b))
}

/// A healthy run weighed as the baseline for another.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Candidate {
    pub trace_id: String,
    #[serde(skip)]
    pub start_ns: u64,
    /// Steps in common from the start.
    pub shared_prefix: usize,
    /// The alignment score: higher is closer.
    pub similarity: i32,
    /// How far apart in time the two runs started, in milliseconds.
    pub apart_ms: u64,
    pub steps: usize,
}

/// What the search for a baseline came to.
#[derive(Debug, Default)]
pub struct Choice {
    /// Best first.
    pub ranked: Vec<Candidate>,
    /// Other runs of the same agent and workflow that are held, healthy or not.
    pub peers: usize,
    /// Of those, the healthy ones.
    pub healthy: usize,
    /// Healthy ones that could not be used because no model or tool call was recorded on them.
    pub unusable: usize,
}

pub fn is_healthy(trace: &Trace) -> bool {
    !trace.summary.error && trace.summary.severity < 2
}

/// Puts candidates in order: most steps in common from the start, then the closest alignment, then nearest in time.
pub fn rank(subject: &[Step], subject_start_ns: u64, candidates: impl IntoIterator<Item = (String, u64, Vec<Step>)>) -> Vec<Candidate> {
    let mut ranked: Vec<Candidate> = candidates
        .into_iter()
        .map(|(trace_id, start_ns, steps)| Candidate {
            shared_prefix: shared_prefix(subject, &steps),
            // The full table is only worth its cost on runs of ordinary length; very long ones rank on the other two.
            similarity: if subject.len() * steps.len() <= 60_000 { similarity(subject, &steps) } else { 0 },
            apart_ms: subject_start_ns.abs_diff(start_ns) / 1_000_000,
            steps: steps.len(),
            trace_id,
            start_ns,
        })
        .collect();
    ranked.sort_by(|x, y| y.shared_prefix.cmp(&x.shared_prefix).then(y.similarity.cmp(&x.similarity)).then(subject_start_ns.abs_diff(x.start_ns).cmp(&subject_start_ns.abs_diff(y.start_ns))).then(x.trace_id.cmp(&y.trace_id)));
    ranked
}

/// Looks for healthy runs of the same agent doing the same job as `subject`, nearest in time first, and ranks them.
pub fn baseline(inner: &Inner, subject: &Trace, subject_steps: &[Step]) -> Choice {
    let at = subject.summary.start_ns;
    let key = (at, subject.summary.trace_id.clone());
    let mut earlier = inner.order.range(..&key).rev().peekable();
    let mut later = inner.order.range(&key..).peekable();
    let mut choice = Choice::default();
    let mut found = Vec::new();
    for _ in 0..MAX_SCANNED {
        // Walk outwards from the run in both directions, always taking whichever neighbour is nearer in time.
        let next = match (earlier.peek(), later.peek()) {
            (Some(e), Some(l)) => if at - e.0 <= l.0 - at { earlier.next() } else { later.next() },
            (Some(_), None) => earlier.next(),
            (None, Some(_)) => later.next(),
            (None, None) => break,
        };
        let Some((start, id)) = next else { break };
        let Some(trace) = inner.traces.get(id) else { continue };
        if id == &subject.summary.trace_id || trace.summary.service != subject.summary.service || trace.summary.name != subject.summary.name {
            continue;
        }
        choice.peers += 1;
        if !is_healthy(trace) {
            continue;
        }
        choice.healthy += 1;
        let mut candidate = steps(&trace.spans, &trace.findings);
        if candidate.is_empty() {
            choice.unusable += 1;
            continue;
        }
        candidate.truncate(MAX_STEPS);
        found.push((id.clone(), *start, candidate));
        if found.len() >= MAX_CANDIDATES {
            break;
        }
    }
    choice.ranked = rank(subject_steps, at, found);
    choice
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::{config, scratch, span};
    use crate::engine::Engine;

    fn chat(n: usize, finish: &str) -> Step {
        Step { n, span_id: format!("c{n}"), kind: Kind::Llm, name: "claude-haiku-5-5".into(), args: None, error: None, outcome: "ok", finish: Some(finish.into()), input_tokens: 1_000, output_tokens: 100, cost: Some(0.01), offset_us: n as u64 * 1_000, duration_us: 900, finding: None }
    }
    fn tool(n: usize, name: &str) -> Step {
        Step { n, span_id: format!("t{n}"), kind: Kind::Tool, name: name.into(), args: Some(format!("{{\"n\":{n}}}")), error: None, outcome: "ok", finish: None, input_tokens: 0, output_tokens: 0, cost: None, offset_us: n as u64 * 1_000, duration_us: 500, finding: None }
    }
    /// A run from a compact description: `c` a model call that asks for a tool, `a` one that answers, any other
    /// word a call to the tool of that name.
    fn run(text: &str) -> Vec<Step> {
        text.split_whitespace().enumerate().map(|(i, word)| match word { "c" => chat(i + 1, "tool_calls"), "a" => chat(i + 1, "stop"), name => tool(i + 1, name) }).collect()
    }
    fn kinds(rows: &[Row]) -> Vec<&'static str> {
        rows.iter().map(|r| r.kind).collect()
    }

    #[test]
    fn identical_runs_line_up_step_for_step_and_do_not_diverge() {
        let (a, b) = (run("c lookup c refund a"), run("c lookup c refund a"));
        let rows = rows(&a, &b);
        assert_eq!(kinds(&rows), ["same"; 5]);
        assert_eq!(divergence(&rows), None);
        assert_eq!(similarity(&a, &b), 10);
    }

    #[test]
    fn a_step_only_one_run_has_does_not_push_the_rest_out_of_line() {
        // An index-by-index zip would call every step after the inserted pair different.
        let (a, b) = (run("c lookup c search c refund a"), run("c lookup c refund a"));
        let rows = rows(&a, &b);
        assert_eq!(rows.iter().filter(|r| r.kind == "extra").count(), 2);
        assert_eq!(rows.iter().filter(|r| r.a.is_some() && r.b.is_some()).count(), 5);
        // refund is paired with refund, and the final answers with each other.
        let refund = rows.iter().find(|r| r.a == Some(5)).unwrap();
        assert_eq!((refund.kind, refund.b), ("same", Some(3)));
        assert_eq!(rows.last().unwrap().b, Some(4));
    }

    #[test]
    fn a_model_call_is_never_lined_up_against_a_tool_call() {
        let (a, b) = (run("c lookup a"), run("lookup c a"));
        for row in rows(&a, &b) {
            if let (Some(i), Some(j)) = (row.a, row.b) {
                assert_eq!(a[i].kind, b[j].kind);
            }
        }
    }

    #[test]
    fn extra_steps_at_the_end_come_after_the_shared_part_and_the_turn_that_led_to_them_is_the_divergence() {
        let (a, b) = (run("c lookup c lookup c lookup a"), run("c lookup a"));
        let rows = rows(&a, &b);
        assert_eq!(kinds(&rows), ["same", "same", "differs", "extra", "extra", "extra", "extra"]);
        let at = divergence(&rows).unwrap();
        assert_eq!((at, rows[at].why), (2, Some("turn")));
        assert_eq!(explain(&rows[at], &a, &b, "the healthy run"), "The model asked for another tool here. In the healthy run it gave its answer at this point.");
        let (from_a, from_b) = from_row(&rows, at);
        assert_eq!((tail(&a, from_a.unwrap()).steps, tail(&b, from_b.unwrap()).steps), (5, 1));
        assert_eq!(tail(&a, from_a.unwrap()).tool_calls, 2);
    }

    #[test]
    fn a_tool_that_failed_where_the_other_run_s_succeeded_is_the_divergence() {
        let (mut a, b) = (run("c lookup c refund a"), run("c lookup c refund a"));
        a[1].error = Some("upstream timed out after 10000 ms".into());
        a[1].outcome = "failed";
        let rows = rows(&a, &b);
        assert_eq!(divergence(&rows), Some(1));
        assert_eq!((rows[1].kind, rows[1].why), ("differs", Some("outcome")));
        assert_eq!(explain(&rows[1], &a, &b, "the healthy run"), "The call to lookup failed (upstream timed out after 10000 ms) here. In the healthy run the same step succeeded.");
    }

    #[test]
    fn a_loop_diverges_at_the_first_repeated_call_even_when_the_other_run_called_the_same_tool() {
        let (mut a, b) = (run("c search c search c search a"), run("c search c search c search a"));
        for i in [3, 5] {
            a[i].args = a[1].args.clone();
            a[i].outcome = "repeat";
        }
        let rows = rows(&a, &b);
        assert_eq!(divergence(&rows), Some(3));
        assert_eq!(explain(&rows[3], &a, &b, "the healthy run"), "The call to search was repeated here with the same arguments as the call before it. The healthy run did not repeat it.");
    }

    #[test]
    fn a_different_tool_in_the_same_place_is_a_replacement() {
        let (a, b) = (run("c grep c patch a"), run("c read c patch a"));
        let rows = rows(&a, &b);
        assert_eq!(kinds(&rows), ["same", "replaced", "same", "same", "same"]);
        assert_eq!(explain(&rows[1], &a, &b, "the other run"), "This run made a call to grep where the other run made a call to read.");
    }

    #[test]
    fn a_change_of_model_is_one_difference_per_call_and_not_a_broken_alignment() {
        let (mut a, b) = (run("c lookup a"), run("c lookup a"));
        a[0].name = "claude-opus-5-6".into();
        let rows = rows(&a, &b);
        assert_eq!((rows[0].kind, rows[0].why), ("differs", Some("model")));
        assert_eq!(kinds(&rows[1..]), ["same", "same"]);
    }

    #[test]
    fn an_empty_run_against_a_full_one_is_all_missing() {
        let b = run("c lookup a");
        assert_eq!(kinds(&rows(&[], &b)), ["missing"; 3]);
        assert_eq!(kinds(&rows(&b, &[])), ["extra"; 3]);
        assert!(rows(&[], &[]).is_empty());
        assert_eq!(similarity(&[], &b), -3);
    }

    #[test]
    fn the_score_alone_agrees_with_the_full_alignment() {
        let texts = ["c lookup c search c refund a", "c lookup a", "c grep c patch c tests a", "lookup lookup c a", "c c c a", ""];
        for x in texts {
            for y in texts {
                let (a, b) = (run(x), run(y));
                let from_pairs: i32 = align(&a, &b).iter().map(|pair| match pair { (Some(i), Some(j)) => pair_score(&a[*i], &b[*j]), _ => GAP }).sum();
                assert_eq!(similarity(&a, &b), from_pairs, "{x:?} against {y:?}");
            }
        }
    }

    #[test]
    fn steps_are_read_from_spans_with_repeats_failures_and_findings_marked() {
        let mut spans = vec![span("t", "root", None, Kind::Agent, 1_000)];
        for (i, id) in ["a", "b", "c"].iter().enumerate() {
            let mut call = span("t", id, Some("root"), Kind::Tool, 2_000 + i as u64 * 10_000_000);
            call.tool = Some("search_kb".into());
            call.tool_args = Some("{\"query\":\"refunds\"}".into());
            spans.push(call);
        }
        spans[3].error = Some("503".into());
        let mut answer = span("t", "d", Some("root"), Kind::Llm, 90_000_000);
        answer.model = Some("claude-haiku-5-5".into());
        answer.finish = Some("length".into());
        answer.output_tokens = 4_096;
        spans.push(answer);
        spans.push(span("t", "http", Some("root"), Kind::Other, 95_000_000));
        let findings = crate::detect::detect(&spans, false, 0.0, &Default::default());
        let steps = steps(&spans, &findings);
        assert_eq!(steps.iter().map(|s| s.outcome).collect::<Vec<_>>(), ["ok", "repeat", "failed", "truncated"], "the agent span and the plain HTTP span are not steps");
        assert_eq!(steps.iter().map(|s| s.n).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(steps[3].name, "claude-haiku-5-5");
        assert_eq!(steps[0].finding, None, "a loop shows on the calls that repeat, not on the first one");
        assert!(steps[2].finding.as_deref().unwrap().contains("failed but the run reported success"));
        assert!(steps[3].finding.as_deref().unwrap().contains("cut off"));
        assert_eq!((steps[0].offset_us, steps[1].offset_us), (1, 10_001), "offsets count from the start of the run");
    }

    #[test]
    fn calls_without_recorded_arguments_are_never_called_repeats() {
        let mut spans = Vec::new();
        for (i, id) in ["a", "b"].iter().enumerate() {
            let mut call = span("t", id, None, Kind::Tool, 1_000 + i as u64);
            call.tool = Some("search_kb".into());
            spans.push(call);
        }
        assert_eq!(steps(&spans, &[]).iter().map(|s| s.outcome).collect::<Vec<_>>(), ["ok", "ok"]);
    }

    #[test]
    fn the_baseline_shares_the_most_first_steps_then_is_the_closest_match_then_the_nearest_in_time() {
        let subject = run("c lookup c refund c email a");
        let ranked = rank(&subject, 1_000_000_000, vec![
            ("near-but-different".to_string(), 1_001_000_000, run("c search a")),
            ("same-start-far".to_string(), 9_000_000_000, run("c lookup c refund a")),
            ("same-start-near".to_string(), 2_000_000_000, run("c lookup c refund a")),
            ("same-start-less-alike".to_string(), 1_000_500_000, run("c lookup c refund c search c search c search c search a")),
        ]);
        let order: Vec<&str> = ranked.iter().map(|c| c.trace_id.as_str()).collect();
        assert_eq!(order, ["same-start-near", "same-start-far", "same-start-less-alike", "near-but-different"]);
        assert_eq!((ranked[0].shared_prefix, ranked[0].apart_ms, ranked[0].steps), (5, 1_000, 5));
        assert_eq!(ranked[3].shared_prefix, 1);
    }

    /// One run of `service`: a model call, one call to each tool named, and a closing model call.
    fn stored(trace: &str, service: &str, at: u64, tools: &[&str], broken: bool) -> Vec<Span> {
        let mut spans = vec![Span { service: service.into(), name: format!("invoke_agent {service}"), end_ns: at + 900_000_000, ..span(trace, "root", None, Kind::Agent, at) }];
        for (i, name) in tools.iter().enumerate() {
            let mut call = span(trace, &format!("tool{i}"), Some("root"), Kind::Tool, at + 1_000 + i as u64 * 1_000_000);
            call.tool = Some(name.to_string());
            call.service = service.into();
            if broken && i == 0 {
                call.error = Some("connection refused".into());
            }
            spans.push(call);
        }
        spans
    }

    #[test]
    fn only_healthy_runs_of_the_same_agent_doing_the_same_job_are_offered_as_a_baseline() {
        let dir = scratch("baseline");
        let engine = Engine::open(config(&dir)).unwrap();
        let second = 1_000_000_000u64;
        engine.ingest(stored("bad", "support-agent", 100 * second, &["lookup_order", "send_email"], true)).unwrap();
        engine.ingest(stored("also-bad", "support-agent", 101 * second, &["lookup_order", "send_email"], true)).unwrap();
        engine.ingest(stored("other-agent", "billing-agent", 102 * second, &["lookup_order", "send_email"], false)).unwrap();
        engine.ingest(stored("good-far", "support-agent", 10 * second, &["lookup_order", "send_email"], false)).unwrap();
        engine.ingest(stored("good-near", "support-agent", 99 * second, &["lookup_order", "send_email"], false)).unwrap();
        engine.ingest(stored("good-unlike", "support-agent", 100 * second + 5, &["search_kb"], false)).unwrap();
        engine.ingest(vec![Span { name: "invoke_agent support-agent".into(), ..span("good-empty", "root", None, Kind::Agent, 100 * second + 9) }]).unwrap();
        let inner = engine.inner.read().unwrap();
        let subject = &inner.traces["bad"];
        let subject_steps = steps(&subject.spans, &subject.findings);
        let choice = baseline(&inner, subject, &subject_steps);
        let order: Vec<&str> = choice.ranked.iter().map(|c| c.trace_id.as_str()).collect();
        assert_eq!(order, ["good-near", "good-far", "good-unlike"], "the nearest of the two that took the same steps comes first");
        assert_eq!((choice.peers, choice.healthy, choice.unusable), (5, 4, 1));

        // Against the chosen baseline, the failed lookup is where the runs part.
        let best = &inner.traces[&choice.ranked[0].trace_id];
        let rows = rows(&subject_steps, &steps(&best.spans, &best.findings));
        assert_eq!((divergence(&rows), rows[0].why), (Some(0), Some("outcome")));
        drop(inner);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_agent_with_no_healthy_run_has_no_baseline() {
        let dir = scratch("no-baseline");
        let engine = Engine::open(config(&dir)).unwrap();
        engine.ingest(stored("bad", "support-agent", 5_000, &["lookup_order"], true)).unwrap();
        engine.ingest(stored("bad-too", "support-agent", 6_000, &["lookup_order"], true)).unwrap();
        engine.ingest(stored("elsewhere", "billing-agent", 7_000, &["lookup_order"], false)).unwrap();
        let inner = engine.inner.read().unwrap();
        let subject = &inner.traces["bad"];
        let choice = baseline(&inner, subject, &steps(&subject.spans, &subject.findings));
        assert!(choice.ranked.is_empty());
        assert_eq!((choice.peers, choice.healthy), (1, 0));
        drop(inner);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
