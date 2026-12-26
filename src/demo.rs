//! Simulated agents, for trying Vigil without wiring up a real one.
//!
//! Everything here is invented traffic. It is built as OTLP JSON and goes in through the same parser
//! and store as real traces, so what the dashboard shows is what real data would look like.

use serde_json::{json, Value};

/// xorshift64*: small, fast, and repeatable from a seed.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// A float from 0 up to, not including, 1.
    pub fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn between(&mut self, low: u64, high: u64) -> u64 {
        low + self.next() % (high - low + 1)
    }
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[(self.next() % items.len() as u64) as usize]
    }
    fn hex(&mut self, bytes: usize) -> String {
        (0..bytes).map(|_| format!("{:02x}", self.next() & 0xff)).collect()
    }
}

struct Agent {
    name: &'static str,
    model: &'static str,
    tools: &'static [(&'static str, &'static str)],
    asks: &'static [&'static str],
    answers: &'static [&'static str],
    /// How much of the traffic is this agent's.
    share: f64,
    /// How long this agent's model takes relative to the others.
    pace: f64,
}

const AGENTS: &[Agent] = &[
    Agent {
        name: "support-agent", pace: 0.45, model: "claude-haiku-5-5", share: 0.46,
        tools: &[("lookup_order", "{\"order_id\":\"A-%\"}"), ("search_kb", "{\"query\":\"refund policy %\"}"), ("issue_refund", "{\"order_id\":\"A-%\",\"amount\":%}"), ("send_email", "{\"template\":\"update\",\"customer\":%}")],
        asks: &["Where is my order? It was due on Tuesday.", "I was charged twice for the same order.", "How do I return a jacket that doesn't fit?", "Can I change the delivery address on my order?"],
        answers: &["Your order left the warehouse this morning and should arrive tomorrow. I've emailed you the tracking link.", "I found the duplicate charge and refunded it. It will show on your statement in 3 to 5 working days.", "You can return it free within 30 days. I've emailed a prepaid label to the address on your account."],
    },
    Agent {
        name: "research-agent", pace: 1.7, model: "claude-opus-5-6", share: 0.14,
        tools: &[("web_search", "{\"query\":\"% market size 2026\"}"), ("fetch_page", "{\"url\":\"https://example.com/report/%\"}"), ("extract_tables", "{\"document\":%}")],
        asks: &["Summarise what changed in EU battery regulation this year.", "Compare the three largest cold-chain logistics providers.", "Find recent studies on heat pump adoption in rented housing."],
        answers: &["Three changes matter most: recycled-content minimums, the battery passport, and due-diligence rules for raw materials. Sources are listed below.", "I compared them on network size, price per pallet and on-time rate. The full table and sources follow."],
    },
    Agent {
        name: "code-agent", pace: 1.0, model: "claude-sonnet-5-6", share: 0.26,
        tools: &[("read_file", "{\"path\":\"src/handlers/%.ts\"}"), ("grep", "{\"pattern\":\"retry%\"}"), ("apply_patch", "{\"file\":\"src/handlers/%.ts\"}"), ("run_tests", "{\"filter\":\"handlers/%\"}")],
        asks: &["Fix the flaky retry test in the payments handler.", "Add pagination to the invoices endpoint.", "The webhook handler drops events when the queue is full. Find out why."],
        answers: &["The test raced the retry timer. I injected a clock, updated the handler to use it, and the suite passes 50 runs in a row.", "Added cursor pagination with a default page of 50, plus tests for the first, middle and last page."],
    },
    Agent {
        name: "billing-agent", pace: 0.9, model: "claude-sonnet-5-6", share: 0.14,
        tools: &[("get_invoice", "{\"invoice\":\"INV-%\"}"), ("get_subscription", "{\"account\":%}"), ("apply_credit", "{\"account\":%,\"amount\":%}")],
        asks: &["Why did my invoice go up this month?", "Move me to the annual plan.", "I need a copy of last quarter's invoices."],
        answers: &["Your plan added two seats on the 4th, which accounts for the difference. I've attached the itemised invoice.", "You're on the annual plan from today. The unused part of this month was credited to your account."],
    },
];

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    Loop,
    Swallowed,
    Retried,
    Failed,
    Truncated,
    Overloaded,
    Runaway,
    SlowTool,
    Context,
    Empty,
}

fn attr(key: &str, value: Value) -> Value {
    let wrapped = match value {
        Value::String(s) => json!({ "stringValue": s }),
        Value::Number(n) if n.is_f64() => json!({ "doubleValue": n }),
        Value::Number(n) => json!({ "intValue": n.to_string() }),
        other => json!({ "stringValue": other.to_string() }),
    };
    json!({ "key": key, "value": wrapped })
}

fn fill(template: &str, rng: &mut Rng) -> String {
    let mut out = String::new();
    for c in template.chars() {
        if c == '%' {
            out.push_str(&rng.between(1000, 9999).to_string());
        } else {
            out.push(c);
        }
    }
    out
}

/// One whole run of one agent, ending at about `end_ns`, as an OTLP export request.
/// `incident` raises the failure rate of the support agent's order lookup, the way a broken dependency would.
pub fn trace(rng: &mut Rng, end_ns: u64, incident: bool) -> Value {
    let mut roll = rng.unit();
    let agent = AGENTS.iter().find(|a| { roll -= a.share; roll < 0.0 }).unwrap_or(&AGENTS[0]);
    let chance = rng.unit();
    let fault = if incident && agent.name == "support-agent" && chance < 0.45 {
        if rng.unit() < 0.6 { Fault::Swallowed } else { Fault::Failed }
    } else {
        match chance {
            c if c < 0.025 => Fault::Loop,
            c if c < 0.045 => Fault::Swallowed,
            c if c < 0.095 => Fault::Retried,
            c if c < 0.110 => Fault::Failed,
            c if c < 0.130 => Fault::Truncated,
            c if c < 0.160 => Fault::Overloaded,
            c if c < 0.166 && agent.name == "research-agent" => Fault::Runaway,
            c if c < 0.180 => Fault::SlowTool,
            c if c < 0.188 && agent.name == "code-agent" => Fault::Context,
            c if c < 0.194 => Fault::Empty,
            _ => Fault::None,
        }
    };

    let trace_id = rng.hex(16);
    let root_id = rng.hex(8);
    let mut spans: Vec<Value> = Vec::new();
    let mut clock = 0u64; // nanoseconds since the run began
    let ms = 1_000_000u64;
    let steps = match fault {
        Fault::Runaway => rng.between(26, 34),
        Fault::Loop => rng.between(4, 7),
        _ => rng.between(1, 5),
    };
    let ask = *rng.pick(agent.asks);
    let mut context = rng.between(700, 1_500);
    if fault == Fault::Context {
        context = rng.between(152_000, 188_000);
    }
    let looped = rng.pick(agent.tools);
    let looped_args = fill(looped.1, rng);
    let broken = if incident && agent.name == "support-agent" { &agent.tools[0] } else { rng.pick(agent.tools) };
    let mut failed = false;

    let chat = |spans: &mut Vec<Value>, rng: &mut Rng, clock: &mut u64, context: u64, output: u64, finish: &str, error: Option<&str>, text: &str| {
        let took = if error.is_some() { rng.between(150, 900) } else { ((350 + output * rng.between(9, 16) + context / 60) as f64 * agent.pace) as u64 } * ms;
        let cached = if context > 2_000 { context * rng.between(40, 85) / 100 } else { 0 };
        let mut attributes = vec![
            attr("gen_ai.operation.name", json!("chat")),
            attr("gen_ai.provider.name", json!("anthropic")),
            attr("gen_ai.request.model", json!(agent.model)),
            attr("gen_ai.request.max_tokens", json!(4096)),
            attr("gen_ai.usage.input_tokens", json!(if error.is_some() { 0 } else { context })),
            attr("gen_ai.usage.output_tokens", json!(if error.is_some() { 0 } else { output })),
            attr("gen_ai.usage.cache_read.input_tokens", json!(if error.is_some() { 0 } else { cached })),
            attr("gen_ai.input.messages", json!(format!("[{{\"role\":\"user\",\"content\":\"{ask}\"}}]"))),
        ];
        if error.is_none() {
            attributes.push(attr("gen_ai.response.finish_reasons", json!(finish)));
            attributes.push(attr("gen_ai.output.messages", json!(text)));
        }
        spans.push(json!({
            "traceId": trace_id, "spanId": rng.hex(8), "parentSpanId": root_id, "name": format!("chat {}", agent.model), "kind": 3,
            "startTimeUnixNano": clock.to_string(), "endTimeUnixNano": (*clock + took).to_string(), "attributes": attributes,
            "status": match error { Some(message) => json!({ "code": 2, "message": message }), None => json!({ "code": 1 }) },
        }));
        *clock += took + rng.between(2, 30) * ms;
    };
    let tool = |spans: &mut Vec<Value>, rng: &mut Rng, clock: &mut u64, name: &str, args: &str, took_ms: u64, error: Option<&str>| {
        let mut attributes = vec![attr("gen_ai.operation.name", json!("execute_tool")), attr("gen_ai.tool.name", json!(name)), attr("gen_ai.tool.call.arguments", json!(args))];
        if error.is_none() {
            attributes.push(attr("gen_ai.tool.call.result", json!(format!("{{\"ok\":true,\"rows\":{}}}", rng.between(1, 40)))));
        }
        spans.push(json!({
            "traceId": trace_id, "spanId": rng.hex(8), "parentSpanId": root_id, "name": format!("execute_tool {name}"), "kind": 1,
            "startTimeUnixNano": clock.to_string(), "endTimeUnixNano": (*clock + took_ms * ms).to_string(), "attributes": attributes,
            "status": match error { Some(message) => json!({ "code": 2, "message": message }), None => json!({ "code": 1 }) },
        }));
        *clock += took_ms * ms + rng.between(2, 20) * ms;
    };

    if fault == Fault::Overloaded {
        chat(&mut spans, rng, &mut clock, context, 0, "", Some("529 overloaded_error: the model is temporarily overloaded"), "");
        clock += rng.between(800, 2_500) * ms;
    }
    for step in 0..steps {
        let request = format!("[{{\"role\":\"assistant\",\"tool_call\":\"{}\"}}]", agent.tools[(step % agent.tools.len() as u64) as usize].0);
        let words = rng.between(30, 140);
        chat(&mut spans, rng, &mut clock, context, words, "tool_calls", None, &request);
        let (name, args) = if fault == Fault::Loop { (looped.0, looped_args.clone()) } else { let t = rng.pick(agent.tools); (t.0, fill(t.1, rng)) };
        let first = step == 0;
        match fault {
            Fault::Swallowed | Fault::Failed if first => {
                let message = *rng.pick(&["upstream timed out after 10000 ms", "503 service unavailable", "connection refused"]);
                let (args, took) = (fill(broken.1, rng), rng.between(900, 10_000));
                tool(&mut spans, rng, &mut clock, broken.0, &args, took, Some(message));
                failed = fault == Fault::Failed;
                if failed {
                    break;
                }
            }
            Fault::Retried if first => {
                let (first_try, second_try) = (rng.between(900, 5_000), rng.between(90, 700));
                tool(&mut spans, rng, &mut clock, name, &args, first_try, Some("connection reset by peer"));
                tool(&mut spans, rng, &mut clock, name, &args, second_try, None);
            }
            Fault::SlowTool if first => {
                let took = rng.between(21_000, 44_000);
                tool(&mut spans, rng, &mut clock, name, &args, took, None)
            }
            _ => {
                let took = rng.between(60, 900);
                tool(&mut spans, rng, &mut clock, name, &args, took, None)
            }
        }
        if fault != Fault::Context {
            context += rng.between(300, 1_900);
        }
    }
    if !failed {
        let answer = *rng.pick(agent.answers);
        match fault {
            Fault::Truncated => chat(&mut spans, rng, &mut clock, context, 4096, "length", None, &format!("{answer} Then, for each of the remaining cases, the")),
            Fault::Empty => chat(&mut spans, rng, &mut clock, context, 0, "stop", None, ""),
            _ => {
                let words = rng.between(60, 420);
                chat(&mut spans, rng, &mut clock, context, words, "stop", None, answer)
            }
        }
    }

    let start = end_ns.saturating_sub(clock);
    for span in &mut spans {
        for key in ["startTimeUnixNano", "endTimeUnixNano"] {
            let offset: u64 = span[key].as_str().and_then(|v| v.parse().ok()).unwrap_or(0);
            span[key] = json!((start + offset).to_string());
        }
    }
    spans.insert(0, json!({
        "traceId": trace_id, "spanId": root_id, "name": format!("invoke_agent {}", agent.name), "kind": 2,
        "startTimeUnixNano": start.to_string(), "endTimeUnixNano": end_ns.to_string(),
        "attributes": [attr("gen_ai.operation.name", json!("invoke_agent")), attr("gen_ai.agent.name", json!(agent.name)), attr("gen_ai.input.messages", json!(ask)), attr("deployment.environment", json!("production"))],
        "status": if failed { json!({ "code": 2, "message": "the agent could not complete the request" }) } else { json!({ "code": 1 }) },
    }));
    json!({ "resourceSpans": [{
        "resource": { "attributes": [attr("service.name", json!(agent.name)), attr("telemetry.sdk.language", json!("python")), attr("vigil.simulated", json!("true"))] },
        "scopeSpans": [{ "scope": { "name": "vigil.demo" }, "spans": spans }],
    }] })
}

/// How busy the simulated product is at a given moment: quiet at night, busiest in the afternoon.
pub fn load(at_ns: u64) -> f64 {
    let hour = (at_ns / 1_000_000_000 % 86_400) as f64 / 3_600.0;
    0.55 + 0.45 * ((hour - 9.0) / 24.0 * std::f64::consts::TAU).sin().max(-0.6)
}

/// Simulated history: `hours` of traffic ending now, with one incident a couple of hours back.
pub fn history(rng: &mut Rng, now_ns: u64, hours: u64, per_minute: f64, mut each: impl FnMut(Value)) {
    let minute = 60_000_000_000u64;
    let from = now_ns.saturating_sub(hours * 60 * minute);
    let incident = (now_ns.saturating_sub(170 * minute), now_ns.saturating_sub(125 * minute));
    let mut at = from;
    while at < now_ns {
        let expected = per_minute * load(at);
        let mut count = expected.floor() as u64;
        if rng.unit() < expected.fract() {
            count += 1;
        }
        for _ in 0..count {
            let end = at + rng.between(0, minute - 1);
            if end < now_ns {
                each(trace(rng, end, end >= incident.0 && end < incident.1));
            }
        }
        at += minute;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otlp;

    #[test]
    fn every_simulated_trace_parses_and_hangs_together() {
        let mut rng = Rng::new(7);
        for i in 0..400u64 {
            let end = 1_800_000_000_000_000_000 + i * 1_000_000_000;
            let (spans, skipped) = otlp::parse(&trace(&mut rng, end, i % 10 == 0)).unwrap();
            assert_eq!(skipped, 0);
            assert!(spans.len() >= 2);
            let root = spans.iter().find(|s| s.parent_id.is_none()).expect("one root");
            assert_eq!(root.end_ns, end);
            for span in &spans {
                assert_eq!(span.trace_id, root.trace_id);
                assert!(span.start_ns >= root.start_ns && span.end_ns <= root.end_ns, "children sit inside the root");
            }
        }
    }

    #[test]
    fn the_same_seed_gives_the_same_traffic() {
        let (mut a, mut b) = (Rng::new(42), Rng::new(42));
        assert_eq!(trace(&mut a, 5_000_000_000_000, false), trace(&mut b, 5_000_000_000_000, false));
    }

    #[test]
    fn history_fills_the_whole_window_and_nothing_outside_it() {
        let now = 1_800_000_000_000_000_000u64;
        let mut ends = Vec::new();
        history(&mut Rng::new(3), now, 6, 4.0, |request| {
            let (spans, _) = otlp::parse(&request).unwrap();
            ends.push(spans.iter().find(|s| s.parent_id.is_none()).unwrap().end_ns);
        });
        assert!(ends.len() > 300, "six quiet early hours at up to four a minute, got {}", ends.len());
        assert!(ends.iter().all(|end| *end < now && *end >= now - 6 * 3_600_000_000_000));
    }
}
