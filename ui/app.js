// Vigil's dashboard. No framework and no build step: the Rust binary serves this file as it is.
// Everything that came from a trace is written with textContent, never as HTML.

const state = { range: "24h", service: "", page: "overview", arg: "", tab: "open", filters: { q: "", status: "all", model: "", min_ms: "" }, limit: 100, selected: null, meta: null, fresh: new Set() };
const view = document.getElementById("view");
const tip = document.getElementById("tip");
const SVG = "http://www.w3.org/2000/svg";

// ---------- small helpers ----------
function h(tag, props, ...kids) {
  const el = document.createElement(tag);
  for (const [key, value] of Object.entries(props || {})) {
    if (value == null || value === false) continue;
    if (key === "class") el.className = value;
    else if (key.startsWith("on")) el.addEventListener(key.slice(2), value);
    else if (key === "style") el.style.cssText = value;
    else el.setAttribute(key, value === true ? "" : value);
  }
  for (const kid of kids.flat(Infinity)) if (kid != null && kid !== false) el.append(kid.nodeType ? kid : document.createTextNode(kid));
  return el;
}
function s(tag, props, ...kids) {
  const el = document.createElementNS(SVG, tag);
  for (const [key, value] of Object.entries(props || {})) if (value != null) el.setAttribute(key, value);
  for (const kid of kids.flat(Infinity)) if (kid) el.append(kid.nodeType ? kid : document.createTextNode(kid));
  return el;
}
const css = (name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();
async function api(path, params) {
  const query = new URLSearchParams(Object.entries(params || {}).filter(([, v]) => v !== "" && v != null));
  const response = await fetch(`/api/${path}${query.size ? "?" + query : ""}`);
  if (!response.ok) throw new Error((await response.json().catch(() => ({}))).error || `${response.status} from the server`);
  return response.json();
}

const fmt = {
  // The thresholds sit where the smaller unit would round up into the larger one, so 999,950 reads "1.00M" and not "1000k".
  count(n) { return n >= 999.95e6 ? (n / 1e9).toFixed(2) + "B" : n >= 999.5e3 ? (n / 1e6).toFixed(n >= 1e7 ? 1 : 2) + "M" : n >= 1e4 ? (n / 1e3).toFixed(n >= 99950 ? 0 : 1) + "k" : Math.round(n).toLocaleString("en-US"); },
  ms(ms) {
    if (ms < 999.5) return ms === 0 ? "0" : ms < 1 ? "<1 ms" : Math.round(ms) + " ms";
    if (ms < 59950) return (ms / 1000).toFixed(ms < 9995 ? 2 : 1) + " s";
    const seconds = Math.round(ms / 1000); // rounded before splitting, so 119.6 s is "2m 0s" and never "1m 60s"
    return Math.floor(seconds / 60) + "m " + (seconds % 60) + "s";
  },
  usd(v) { return v === 0 ? "$0" : v < 0.01 ? "$" + v.toFixed(4) : v < 100 ? "$" + v.toFixed(2) : "$" + Math.round(v).toLocaleString("en-US"); },
  pct(v) { return (v * 100).toFixed(v < 0.1 ? 1 : 0) + "%"; },
  bytes(b) { return b < 1e6 ? (b / 1e3).toFixed(0) + " kB" : b < 1e9 ? (b / 1e6).toFixed(1) + " MB" : (b / 1e9).toFixed(2) + " GB"; },
  ago(ms) { const sec = Math.max(0, (Date.now() - ms) / 1000); return sec < 5 ? "just now" : sec < 60 ? Math.floor(sec) + "s ago" : sec < 3600 ? Math.floor(sec / 60) + "m ago" : sec < 86400 ? Math.floor(sec / 3600) + "h ago" : Math.floor(sec / 86400) + "d ago"; },
  clock(ms, withDay) { const d = new Date(ms); const t = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }); return withDay ? d.toLocaleDateString([], { month: "short", day: "numeric" }) + " " + t : t; },
};
const kindName = { llm: "Model call", tool: "Tool call", agent: "Agent", retrieval: "Retrieval", other: "Step" };
const shortName = (name) => name.replace(/^(invoke_agent|execute_tool|chat) /, "");

function showTip(event, title, rows) {
  tip.replaceChildren(h("h5", null, title), ...rows.map(([label, value, colour]) => h("div", null, h("span", null, colour && h("i", { style: `background:${colour}` }), label), h("span", null, value))));
  tip.hidden = false;
  const box = tip.getBoundingClientRect();
  tip.style.left = Math.min(event.clientX + 14, innerWidth - box.width - 8) + "px";
  tip.style.top = Math.max(8, event.clientY - box.height - 12) + "px";
}
const hideTip = () => { tip.hidden = true; };
// For a row that is neither a link nor a button: reachable with Tab, and Enter or Space does what a click does.
function pressable(el) {
  el.tabIndex = 0;
  el.setAttribute("role", "button");
  el.addEventListener("keydown", (event) => { if (event.target === el && (event.key === "Enter" || event.key === " ")) { event.preventDefault(); el.click(); } });
  return el;
}

// ---------- charts ----------
// One shared time axis and one value axis per chart. `bars` stack; `lines` overlay.
function chart(series, { bars = [], lines = [], height = 190, value = fmt.count }) {
  const width = 760, pad = { l: 44, r: 8, t: 8, b: 22 };
  const inner = { w: width - pad.l - pad.r, h: height - pad.t - pad.b };
  const top = Math.max(1e-9, ...series.map((p) => Math.max(bars.reduce((sum, b) => sum + p[b.key], 0), ...lines.map((l) => p[l.key]), 0)));
  const nice = niceMax(top);
  const x = (i) => pad.l + (i / series.length) * inner.w;
  const y = (v) => pad.t + inner.h - (v / nice) * inner.h;
  const svg = s("svg", { class: "chart", viewBox: `0 0 ${width} ${height}`, role: "img" });
  for (let g = 0; g <= 3; g++) {
    const v = (nice / 3) * g;
    svg.append(s("line", { class: "gridline", x1: pad.l, x2: width - pad.r, y1: y(v), y2: y(v) }), s("text", { x: pad.l - 8, y: y(v) + 3.5, "text-anchor": "end" }, value(v)));
  }
  const spanMs = series.length > 1 ? series[series.length - 1].t - series[0].t : 0;
  for (let g = 0; g < 6; g++) {
    const i = Math.round((g / 5) * (series.length - 1));
    svg.append(s("text", { x: x(i + 0.5), y: height - 5, "text-anchor": g === 0 ? "start" : g === 5 ? "end" : "middle" }, fmt.clock(series[i].t, spanMs > 36 * 3600e3)));
  }
  const band = inner.w / series.length;
  const gap = Math.min(2, band * 0.2);
  series.forEach((p, i) => {
    let base = 0;
    for (const bar of bars) {
      const v = p[bar.key];
      if (v <= 0) continue;
      const y1 = y(base + v), h1 = y(base) - y1;
      svg.append(s("rect", { x: x(i) + gap / 2, y: y1, width: Math.max(1, band - gap), height: Math.max(0.6, h1 - (base > 0 ? 1 : 0)), rx: Math.min(2, band / 4), fill: bar.colour }));
      base += v;
    }
  });
  for (const line of lines) {
    const points = series.map((p, i) => `${x(i + 0.5).toFixed(1)},${y(p[line.key]).toFixed(1)}`).join(" ");
    svg.append(s("polyline", { points, fill: "none", stroke: line.colour, "stroke-width": 2, "stroke-linejoin": "round", "stroke-linecap": "round" }));
  }
  const cursor = s("rect", { class: "hover", y: pad.t, width: band, height: inner.h, visibility: "hidden", rx: 2 });
  const dots = lines.map((line) => s("circle", { r: 4, fill: line.colour, stroke: css("--panel"), "stroke-width": 2, visibility: "hidden" }));
  svg.append(cursor, ...dots);
  svg.addEventListener("mousemove", (event) => {
    const box = svg.getBoundingClientRect();
    const i = Math.floor((((event.clientX - box.left) / box.width) * width - pad.l) / band);
    if (i < 0 || i >= series.length) return void leave();
    const p = series[i];
    cursor.setAttribute("x", x(i)); cursor.setAttribute("visibility", "visible");
    dots.forEach((dot, n) => { dot.setAttribute("cx", x(i + 0.5)); dot.setAttribute("cy", y(p[lines[n].key])); dot.setAttribute("visibility", "visible"); });
    showTip(event, fmt.clock(p.t, true), [...bars, ...lines].map((m) => [m.label, value(p[m.key]), m.colour]));
  });
  const leave = () => { cursor.setAttribute("visibility", "hidden"); dots.forEach((d) => d.setAttribute("visibility", "hidden")); hideTip(); };
  svg.addEventListener("mouseleave", leave);
  return svg;
}
function niceMax(v) {
  const power = Math.pow(10, Math.floor(Math.log10(v)));
  for (const step of [1, 1.5, 2, 3, 5, 7.5, 10]) if (v <= step * power) return step * power;
  return 10 * power;
}
function spark(values, colour) {
  const max = Math.max(...values, 1e-9), w = 120, hgt = 38;
  const points = values.map((v, i) => [(i / (values.length - 1)) * w, hgt - 3 - (v / max) * (hgt - 8)]);
  const line = points.map((p) => p.map((n) => n.toFixed(1)).join(",")).join(" ");
  return s("svg", { class: "spark", viewBox: `0 0 ${w} ${hgt}`, preserveAspectRatio: "none" },
    s("polygon", { points: `0,${hgt} ${line} ${w},${hgt}`, fill: colour, opacity: 0.1 }),
    s("polyline", { points: line, fill: "none", stroke: colour, "stroke-width": 1.5, "vector-effect": "non-scaling-stroke" }));
}
function trend(values, colour) {
  const max = Math.max(...values, 1), w = 150, hgt = 34, band = w / values.length;
  const svg = s("svg", { class: "trend", viewBox: `0 0 ${w} ${hgt}` });
  values.forEach((v, i) => {
    const bar = v === 0 ? 1.5 : Math.max(3, (v / max) * (hgt - 2));
    const rect = s("rect", { x: i * band + 1, y: hgt - bar, width: band - 2, height: bar, rx: 1.5, fill: v === 0 ? css("--line-2") : colour });
    svg.append(rect);
  });
  svg.addEventListener("mousemove", (event) => {
    const box = svg.getBoundingClientRect();
    const i = Math.min(values.length - 1, Math.max(0, Math.floor(((event.clientX - box.left) / box.width) * values.length)));
    const hoursBack = values.length - 1 - i;
    showTip(event, hoursBack === 0 ? "the last hour" : `${hoursBack}h ago`, [["Runs affected", String(values[i]), colour]]);
  });
  svg.addEventListener("mouseleave", hideTip);
  return svg;
}

// ---------- pieces ----------
function card(title, note, ...body) {
  return h("div", { class: "card" }, title && h("header", null, h("h2", null, title), typeof note === "string" ? h("small", null, note) : note), h("div", { class: "body" }, ...body));
}
function empty(title, text) { return h("div", { class: "empty" }, h("b", null, title), text); }
function delta(now, before, { lowerIsBetter = false, format = fmt.pct, enough = true } = {}) {
  if (!before || !enough) return h("div", { class: "delta" }, "no earlier data");
  const change = (now - before) / before;
  if (Math.abs(change) < 0.005) return h("div", { class: "delta" }, h("b", null, "0%"), "vs prior");
  const up = change > 0, good = up !== lowerIsBetter;
  return h("div", { class: "delta", title: "Compared with the same length of time just before this period" }, h("b", { class: `${up ? "up" : "down"}-${good ? "good" : "bad"}` }, (up ? "+" : "−") + format(Math.abs(change))), "vs prior");
}
const severityWord = ["", "Note", "Warning", "Critical"];
function statusDot(row) { return h("i", { class: `dot ${row.error ? "err" : row.severity >= 2 ? "s" + row.severity : ""}`, title: row.error ? "The run failed" : row.severity >= 2 ? "Finished, with a problem found" : "Healthy" }); }

// ---------- pages ----------
async function overview() {
  const data = await api("overview", { range: state.range, service: state.service });
  const k = data.kpis, p = k.previous, series = data.series;
  for (const point of series) { point.ok = point.traces - point.errors - Math.max(0, point.flagged - point.errors); point.warned = Math.max(0, point.flagged - point.errors); }
  if (!k.traces) return [empty("No runs in this period", "Send traces to /v1/traces, or start Vigil with --demo to see simulated agents.")];
  const good = css("--good"), warn = css("--warn"), bad = css("--bad"), accent = css("--accent"), ink3 = css("--ink-3");
  const kpi = (label, value, unit, change, sparkValues, colour) => h("div", { class: "card kpi" }, h("label", null, label), h("strong", null, value, unit && h("small", null, unit)), change, sparkValues && spark(sparkValues, colour));
  const enough = p.traces >= Math.max(20, k.traces * 0.1);
  const flaggedRate = k.flagged / k.traces, flaggedBefore = p.traces ? p.flagged / p.traces : 0;
  const totalCost = data.models.reduce((sum, m) => sum + m.cost, 0) || 1;
  return [
    h("div", { class: "grid kpis" },
      kpi("Runs", fmt.count(k.traces), null, delta(k.traces, p.traces, { enough }), series.map((x) => x.traces), accent),
      kpi("Runs with a problem", fmt.pct(flaggedRate), null, delta(flaggedRate, flaggedBefore, { lowerIsBetter: true, enough }), series.map((x) => (x.traces ? x.flagged / x.traces : 0)), warn),
      kpi("Failed runs", fmt.pct(k.error_rate), null, delta(k.error_rate, p.error_rate, { lowerIsBetter: true, enough }), series.map((x) => x.error_rate), bad),
      kpi("Slowest 5% take over", fmt.ms(k.p95_ms), null, delta(k.p95_ms, p.p95_ms, { lowerIsBetter: true, enough }), series.map((x) => x.p95_ms), ink3),
      kpi("Spend", fmt.usd(k.cost), null, delta(k.cost, p.cost, { lowerIsBetter: true, enough }), series.map((x) => x.cost), accent)),
    h("div", { class: "grid two" },
      h("div", { class: "stack" },
        card("Runs", h("div", { class: "legend" }, h("span", null, h("i", { style: `background:${good}` }), "Healthy"), h("span", null, h("i", { style: `background:${warn}` }), "Problem found"), h("span", null, h("i", { style: `background:${bad}` }), "Failed")),
          chart(series, { bars: [{ key: "ok", label: "Healthy", colour: good }, { key: "warned", label: "Problem found", colour: warn }, { key: "errors", label: "Failed", colour: bad }] })),
        card("How long a run takes", h("div", { class: "legend" }, h("span", null, h("i", { class: "line", style: `background:${accent}` }), "Typical (median)"), h("span", null, h("i", { class: "line", style: `background:${warn}` }), "Slowest 5%")),
          chart(series, { lines: [{ key: "p50_ms", label: "Typical", colour: accent }, { key: "p95_ms", label: "Slowest 5%", colour: warn }], value: fmt.ms, height: 170 })),
        card("Spend", `${fmt.count(k.tokens_in)} tokens in · ${fmt.count(k.tokens_out)} out`, chart(series, { bars: [{ key: "cost", label: "Spend", colour: accent }], value: fmt.usd, height: 150 }))),
      h("div", { class: "stack" },
        h("div", { class: "card" }, h("header", null, h("h2", null, "Open issues"), h("a", { href: "#/issues", style: "color:var(--accent);font-weight:600;font-size:12.5px" }, `View all ${data.open_issues}`)),
          data.issues.length ? h("div", null, data.issues.map((issue) => h("a", { class: "issue", style: "grid-template-columns:minmax(0,1fr) auto;gap:12px", href: `#/issues` },
            h("div", { style: "min-width:0" }, h("h3", null, h("i", { class: `dot s${issue.severity}` }), h("span", null, issue.title)), h("div", { class: "meta" }, h("span", null, issue.service), h("span", null, "last " + fmt.ago(issue.last_seen_ms)))),
            h("span", { class: "tag num" }, `${fmt.count(issue.count)} runs`)))) : empty("Nothing open", "No problems found in this period.")),
        h("div", { class: "card" }, h("header", null, h("h2", null, "Agents")), h("table", { style: "margin-top:6px" }, h("thead", null, h("tr", null, h("th", { style: "position:static" }, "Agent"), h("th", { class: "r", style: "position:static" }, "Runs"), h("th", { class: "r", style: "position:static" }, "Problems"), h("th", { class: "r", style: "position:static" }, "Spend"))),
          h("tbody", null, data.services.map((row) => h("tr", { class: "link", onclick: () => { state.service = row.service; document.getElementById("service").value = row.service; go("traces"); } }, h("td", null, h("a", { href: "#/traces" }, row.service)), h("td", { class: "r num" }, fmt.count(row.traces)), h("td", { class: "r num" }, fmt.pct(row.flagged / row.traces)), h("td", { class: "r num" }, fmt.usd(row.cost))))))),
        h("div", { class: "card" }, h("header", null, h("h2", null, "Spend by model")), h("table", { style: "margin-top:6px" }, h("tbody", null, data.models.sort((a, b) => b.cost - a.cost).map((m) => h("tr", null, h("td", null, m.model, h("span", { class: "sub num" }, `${fmt.count(m.calls)} calls`)), h("td", { class: "r", style: "width:45%" }, h("div", { class: "share" }, h("i", { style: `width:${Math.max(2, (m.cost / totalCost) * 100)}%` }), h("span", { class: "num" }, m.priced ? fmt.usd(m.cost) : "no price"))))))))),
    ),
  ];
}

async function traces() {
  const f = state.filters;
  const data = await api("traces", { range: state.range, service: state.service, q: f.q, status: f.status, model: f.model, min_ms: f.min_ms, issue: state.arg.startsWith("issue=") ? decodeURIComponent(state.arg.slice(6)) : "", limit: state.limit });
  const longest = Math.max(1, ...data.traces.map((t) => t.duration_ms));
  const rerun = () => { state.limit = 100; render(); };
  const search = h("input", { type: "search", placeholder: "Search by name, agent, id or error", value: f.q, "aria-label": "Search runs" });
  search.addEventListener("input", debounce(() => { f.q = search.value; rerun(); }, 250));
  const statuses = [["all", "All"], ["flagged", "Problem found"], ["error", "Failed"], ["ok", "Healthy"]];
  const model = h("select", { "aria-label": "Model", onchange: (e) => { f.model = e.target.value; rerun(); } }, h("option", { value: "" }, "Any model"), (state.meta?.models || []).map((m) => h("option", { value: m, selected: m === f.model }, m)));
  const slow = h("select", { "aria-label": "Minimum duration", onchange: (e) => { f.min_ms = e.target.value; rerun(); } }, [["", "Any duration"], ["5000", "Over 5 s"], ["15000", "Over 15 s"], ["30000", "Over 30 s"], ["60000", "Over 1 min"]].map(([v, label]) => h("option", { value: v, selected: v === f.min_ms }, label)));
  const body = data.traces.length ? h("table", null,
    h("thead", null, h("tr", null, h("th", null, "Run"), h("th", null, "Started"), h("th", null, "Duration"), h("th", { class: "r" }, "Steps"), h("th", { class: "r" }, "Tokens"), h("th", { class: "r" }, "Cost"), h("th", null, "Found"))),
    h("tbody", null, data.traces.map((t) => h("tr", { class: "link" + (state.fresh.has(t.trace_id) ? " fresh" : ""), onclick: (event) => { if (!event.target.closest("a")) go("traces", t.trace_id); } },
      h("td", { class: "name" }, statusDot(t), h("a", { href: `#/traces/${t.trace_id}` }, shortName(t.name)), h("span", { class: "sub", style: "margin-left:18px" }, t.error_message || t.models.join(", ") || t.service)),
      h("td", { title: fmt.clock(t.start_ms, true) }, fmt.ago(t.start_ms)),
      h("td", null, h("i", { class: "bar", style: `width:${Math.max(2, (t.duration_ms / longest) * 70)}px;background:${t.error ? "var(--bad)" : "var(--accent)"}` }), h("span", { class: "num" }, fmt.ms(t.duration_ms))),
      h("td", { class: "r num", title: `${t.llm_calls} model calls, ${t.tool_calls} tool calls` }, `${t.llm_calls} · ${t.tool_calls}`),
      h("td", { class: "r num" }, fmt.count(t.input_tokens + t.output_tokens)),
      h("td", { class: "r num" }, t.unpriced && !t.cost ? "no price" : fmt.usd(t.cost)),
      h("td", null, t.findings ? h("span", { class: `tag s${t.severity}` }, `${t.findings} ${t.findings === 1 ? "finding" : "findings"}`) : ""))))) : empty("No runs match", "Try a wider time range or fewer filters.");
  state.fresh.clear();
  return [
    state.arg.startsWith("issue=") && h("div", { class: "crumbs" }, h("a", { href: "#/issues" }, "Issues"), h("span", null, "›"), h("span", null, "Runs with this issue"), h("a", { href: "#/traces" }, "Clear")),
    h("div", { class: "card" },
      h("div", { class: "filters" }, search, h("div", { class: "seg", role: "group", "aria-label": "Outcome" }, statuses.map(([value, label]) => h("button", { class: f.status === value ? "on" : "", "aria-pressed": String(f.status === value), onclick: () => { f.status = value; rerun(); } }, label))), model, slow,
        h("span", { class: "count num" }, data.more ? `first ${data.traces.length} of ${data.matched > 2000 ? "2,000+" : fmt.count(data.matched)}` : `${fmt.count(data.matched)} ${data.matched === 1 ? "run" : "runs"}`)),
      body,
      data.more && h("button", { class: "more", onclick: () => { state.limit = Math.min(500, state.limit + 100); render(); } }, state.limit >= 500 ? "Showing the first 500. Narrow the filters to see others." : "Show 100 more")),
  ];
}

async function traceDetail(id) {
  const data = await api(`traces/${id}`);
  const t = data.summary, total = Math.max(1, ...data.spans.map((x) => x.offset_us + x.duration_us));
  document.getElementById("title").textContent = shortName(t.name);
  // Order spans as a tree: each parent followed by its children, in start order.
  const children = new Map();
  const ids = new Set(data.spans.map((x) => x.span_id));
  for (const span of data.spans) { const parent = ids.has(span.parent_id) ? span.parent_id : null; children.set(parent, [...(children.get(parent) || []), span]); }
  const ordered = [], placed = new Set();
  const walk = (parent, depth) => { for (const span of children.get(parent) || []) { if (placed.has(span.span_id)) continue; placed.add(span.span_id); ordered.push([span, depth]); walk(span.span_id, depth + 1); } };
  walk(null, 0);
  // Steps that name themselves or each other as parent hang from no root. Show them at the top level rather than lose them.
  for (const span of data.spans) if (!placed.has(span.span_id)) { placed.add(span.span_id); ordered.push([span, 0]); walk(span.span_id, 1); }
  const flagged = new Map(data.findings.filter((f) => f.span_id).map((f) => [f.span_id, f]));
  if (!state.selected || !ids.has(state.selected)) state.selected = (data.findings.find((f) => f.span_id) || {}).span_id || ordered[0][0].span_id;
  const inspector = h("div", { class: "card inspect" });
  const rows = new Map();
  const select = (spanId, scroll) => {
    state.selected = spanId;
    for (const [key, row] of rows) row.classList.toggle("on", key === spanId);
    const span = data.spans.find((x) => x.span_id === spanId);
    const fact = (label, value) => value != null && value !== "" && [h("dt", null, label), h("dd", { title: String(value) }, String(value))];
    inspector.replaceChildren(
      h("header", null, h("h2", null, shortName(span.name)), h("small", null, kindName[span.kind])),
      h("div", { class: "body" },
        span.error && [h("pre", { class: "err" }, span.error), h("div", { style: "height:12px" })],
        flagged.has(spanId) && [h("div", { class: `finding s${flagged.get(spanId).severity}`, style: "cursor:default" }, h("div", null, h("b", null, flagged.get(spanId).title), h("span", null, flagged.get(spanId).detail)))],
        h("dl", null,
          fact("Started", "+" + fmt.ms(span.offset_us / 1000)), fact("Took", fmt.ms(span.duration_us / 1000)), fact("Model", span.model), fact("Tool", span.tool),
          span.kind === "llm" && [fact("Tokens in", span.input_tokens.toLocaleString("en-US") + (span.cached_tokens ? ` (${span.cached_tokens.toLocaleString("en-US")} cached)` : "")), fact("Tokens out", span.output_tokens.toLocaleString("en-US")), fact("Cost", span.cost == null ? "no price for this model" : fmt.usd(span.cost)), fact("Stopped because", span.finish)]),
        span.tool_args && [h("h4", null, "Arguments"), h("pre", null, pretty(span.tool_args))],
        span.input && [h("h4", null, "Input"), h("pre", null, pretty(span.input))],
        span.output && [h("h4", null, "Output"), h("pre", null, pretty(span.output))],
        span.attrs && [h("h4", null, "Other attributes"), h("dl", null, Object.entries(span.attrs).map(([key, value]) => fact(key, value)))]));
    if (scroll) rows.get(spanId)?.scrollIntoView({ block: "nearest", behavior: "smooth" });
  };
  const fall = h("div", { class: "fall" },
    h("div", { class: "axis" }, h("div", null, `${data.spans.length} steps`), h("div", null, [0, 0.25, 0.5, 0.75, 1].map((q) => h("span", null, fmt.ms((total * q) / 1000))))),
    ordered.map(([span, depth]) => {
      const left = (span.offset_us / total) * 100, width = Math.max(0.35, (span.duration_us / total) * 100);
      const row = pressable(h("div", { class: "row", onclick: () => select(span.span_id) },
        h("div", { class: "label", style: `padding-left:${depth * 14}px` }, h("i", { class: `k ${span.kind}` }), h("span", null, shortName(span.name)), (span.error || flagged.get(span.span_id)?.severity >= 2) && h("em", null, span.error ? "failed" : "!")),
        h("div", { class: "track" }, h("i", { class: `${span.kind}${span.error ? " err" : ""}`, style: `left:${left}%;width:${width}%` }), width < 82 && h("small", { style: left + width > 82 ? `right:${100 - left}%;padding:0 6px 0 0` : `left:${left + width}%` }, fmt.ms(span.duration_us / 1000)))));
      rows.set(span.span_id, row);
      return row;
    }));
  queueMicrotask(() => select(state.selected));
  return [
    h("div", { class: "crumbs" }, h("a", { href: "#/traces" }, "Runs"), h("span", null, "›"), h("span", { class: "num" }, t.trace_id.slice(0, 16)), h("span", null, "·"), h("span", null, t.service), h("span", null, "·"), h("span", null, fmt.clock(t.start_ms, true))),
    h("div", { class: "facts" },
      h("div", null, h("label", null, "Outcome"), h("span", { style: `color:var(${t.error ? "--bad" : t.severity >= 2 ? "--warn" : "--good"});font-family:var(--sans)` }, t.error ? "Failed" : t.severity >= 2 ? "Problem found" : "Healthy")),
      h("div", null, h("label", null, "Duration"), h("span", null, fmt.ms(t.duration_ms))),
      h("div", null, h("label", null, "Model calls"), h("span", null, t.llm_calls)),
      h("div", null, h("label", null, "Tool calls"), h("span", null, t.tool_calls)),
      h("div", null, h("label", null, "Tokens in / out"), h("span", null, `${fmt.count(t.input_tokens)} / ${fmt.count(t.output_tokens)}`)),
      h("div", null, h("label", null, "Cost"), h("span", null, t.unpriced && !t.cost ? "no price" : fmt.usd(t.cost)))),
    data.findings.map((f) => { const box = h("div", { class: `finding s${f.severity}`, style: !f.span_id && "cursor:default", onclick: () => f.span_id && select(f.span_id, true) }, h("div", null, h("b", null, `${severityWord[f.severity]}: ${f.title}`), h("span", null, f.detail))); return f.span_id ? pressable(box) : box; }),
    h("div", { class: "grid detail" }, h("div", { class: "card" }, h("header", null, h("h2", null, "Timeline"), h("div", { class: "legend" }, h("span", null, h("i", { style: "background:var(--accent)" }), "Model"), h("span", null, h("i", { style: "background:var(--tool)" }), "Tool"), h("span", null, h("i", { style: "background:var(--bad)" }), "Failed"))), fall), inspector),
  ];
}
function pretty(text) { try { return JSON.stringify(JSON.parse(text), null, 2); } catch { return text; } }

async function issues() {
  const data = await api("issues", { status: state.tab, service: state.service });
  const badge = document.getElementById("issue-count");
  badge.hidden = !data.open; badge.textContent = data.open;
  const colour = (severity) => css(severity >= 3 ? "--bad" : severity === 2 ? "--warn" : "--ink-3");
  const act = async (issue) => { await fetch("/api/issues/resolve", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ fingerprint: issue.fingerprint, resolved: !issue.resolved }) }); render(); };
  return [h("div", { class: "card" },
    h("div", { class: "tabs" }, [["open", "Open", data.open], ["resolved", "Resolved", data.resolved]].map(([key, label, count]) => h("button", { class: state.tab === key ? "on" : "", "aria-pressed": String(state.tab === key), onclick: () => { state.tab = key; render(); } }, label, h("span", null, count)))),
    data.issues.length ? data.issues.map((issue) => h("div", { class: "issue" },
      h("div", { style: "min-width:0" },
        h("h3", null, h("i", { class: `dot s${issue.severity}` }), h("span", null, issue.title)),
        h("p", null, issue.detail),
        h("div", { class: "meta" }, h("span", { class: `tag s${issue.severity}` }, severityWord[issue.severity]), h("span", null, issue.service), h("span", { class: "num" }, `${fmt.count(issue.count)} ${issue.count === 1 ? "run" : "runs"}`), h("span", null, `first ${fmt.ago(issue.first_seen_ms)}`), h("span", null, `last ${fmt.ago(issue.last_seen_ms)}`),
          h("a", { href: `#/traces/issue=${encodeURIComponent(issue.fingerprint)}` }, "See the runs"), issue.samples[0] && h("a", { href: `#/traces/${issue.samples[0]}` }, "Open the latest"))),
      trend(issue.trend, colour(issue.severity)),
      h("button", { class: "btn", onclick: () => act(issue) }, issue.resolved ? "Reopen" : "Mark resolved")))
      : empty(state.tab === "open" ? "No open issues" : "Nothing resolved yet", state.tab === "open" ? "Vigil has not found a problem in the runs it holds." : "Issues you mark resolved are listed here, and reopen by themselves if they happen again."))];
}

async function models() {
  const data = await api("overview", { range: state.range, service: state.service });
  if (!data.models.length) return [empty("No model calls in this period", "")];
  const total = data.models.reduce((sum, m) => sum + m.cost, 0) || 1;
  return [h("div", { class: "card" }, h("table", null,
    h("thead", null, h("tr", null, h("th", null, "Model"), h("th", { class: "r" }, "Calls"), h("th", { class: "r" }, "Failed"), h("th", { class: "r" }, "Tokens in"), h("th", { class: "r" }, "Tokens out"), h("th", { class: "r" }, "Typical"), h("th", { class: "r" }, "Slowest 5%"), h("th", { class: "r" }, "Per call"), h("th", { class: "r", style: "width:22%" }, "Spend"))),
    h("tbody", null, data.models.sort((a, b) => b.cost - a.cost).map((m) => h("tr", null,
      h("td", { style: "font-weight:550" }, m.model), h("td", { class: "r num" }, fmt.count(m.calls)), h("td", { class: "r num" }, fmt.pct(m.errors / m.calls)), h("td", { class: "r num" }, fmt.count(m.tokens_in)), h("td", { class: "r num" }, fmt.count(m.tokens_out)),
      h("td", { class: "r num" }, fmt.ms(m.p50_ms)), h("td", { class: "r num" }, fmt.ms(m.p95_ms)), h("td", { class: "r num" }, m.priced ? fmt.usd(m.cost / m.calls) : "—"),
      h("td", { class: "r" }, h("div", { class: "share" }, h("i", { style: `width:${Math.max(2, (m.cost / total) * 100)}%` }), h("span", { class: "num" }, m.priced ? fmt.usd(m.cost) : "no price")))))))),
    h("div", { class: "card", style: "margin-top:14px" }, h("table", null,
      h("thead", null, h("tr", null, h("th", null, "Agent"), h("th", { class: "r" }, "Runs"), h("th", { class: "r" }, "Failed"), h("th", { class: "r" }, "Problems"), h("th", { class: "r" }, "Typical run"), h("th", { class: "r" }, "Slowest 5%"), h("th", { class: "r" }, "Per run"), h("th", { class: "r", style: "width:22%" }, "Spend"))),
      h("tbody", null, data.services.sort((a, b) => b.cost - a.cost).map((r) => h("tr", null,
        h("td", { style: "font-weight:550" }, r.service), h("td", { class: "r num" }, fmt.count(r.traces)), h("td", { class: "r num" }, fmt.pct(r.errors / r.traces)), h("td", { class: "r num" }, fmt.pct(r.flagged / r.traces)),
        h("td", { class: "r num" }, fmt.ms(r.p50_ms)), h("td", { class: "r num" }, fmt.ms(r.p95_ms)), h("td", { class: "r num" }, fmt.usd(r.cost / r.traces)),
        h("td", { class: "r" }, h("div", { class: "share" }, h("i", { style: `width:${Math.max(2, (r.cost / total) * 100)}%` }), h("span", { class: "num" }, fmt.usd(r.cost))))))))),
    h("p", { style: "color:var(--ink-3);font-size:12.5px;margin-top:12px" }, "Costs use Vigil's price table. Models it has no price for are shown without a cost, never with a guess. Replace the table with a prices.json in the data folder.")];
}

// ---------- shell ----------
const pages = { overview: ["Overview", overview], traces: ["Runs", traces], issues: ["Issues", issues], models: ["Models", models] };
let drawing = 0;
async function render(quiet) {
  const ticket = ++drawing;
  const [title, page] = pages[state.page] || pages.overview;
  const detail = state.page === "traces" && state.arg && !state.arg.startsWith("issue=");
  if (!detail) document.getElementById("title").textContent = title;
  for (const link of document.querySelectorAll("#nav a")) link.classList.toggle("on", link.dataset.page === state.page);
  try {
    const nodes = detail ? await traceDetail(state.arg) : await page();
    if (ticket !== drawing) return;
    const focused = document.activeElement?.getAttribute?.("type") === "search" ? [document.activeElement.selectionStart] : null;
    // A live redraw replaces every row; whoever is tabbing through the links should not be thrown back to the top.
    const link = view.contains(document.activeElement) ? document.activeElement.getAttribute("href") : null;
    const top = scrollY;
    view.replaceChildren(...nodes.flat(Infinity).filter(Boolean));
    if (link) [...view.querySelectorAll("a")].find((a) => a.getAttribute("href") === link)?.focus({ preventScroll: true });
    if (!quiet) view.classList.remove("fade"), void view.offsetWidth, view.classList.add("fade");
    if (focused) { const input = view.querySelector('input[type="search"]'); input?.focus(); input?.setSelectionRange(focused[0], focused[0]); }
    scrollTo(0, quiet ? top : scrollY);
  } catch (error) {
    if (ticket === drawing) view.replaceChildren(empty("Could not load this page", error.message));
  }
}
function go(page, arg = "") { location.hash = `#/${page}${arg ? "/" + arg : ""}`; }
function route() {
  const [, page = "overview", ...rest] = location.hash.split("/");
  const arg = rest.join("/");
  if (page !== state.page || arg !== state.arg) { state.selected = null; scrollTo(0, 0); }
  Object.assign(state, { page, arg });
  hideTip();
  render();
}
function debounce(fn, wait) { let timer; return (...args) => { clearTimeout(timer); timer = setTimeout(() => fn(...args), wait); }; }

async function refreshMeta() {
  try {
    const meta = (state.meta = await api("meta"));
    document.getElementById("demo").hidden = !meta.demo;
    const select = document.getElementById("service");
    if (select.options.length !== meta.services.length + 1) select.replaceChildren(h("option", { value: "" }, "All agents"), ...meta.services.map((name) => h("option", { value: name, selected: name === state.service }, name)));
    document.getElementById("store").replaceChildren(
      h("div", null, h("span", null, "Runs held"), h("span", null, fmt.count(meta.traces))), h("div", null, h("span", null, "Steps"), h("span", null, fmt.count(meta.spans))), h("div", null, h("span", null, "On disk"), h("span", null, fmt.bytes(meta.disk_bytes))), h("div", null, h("span", null, "Version"), h("span", null, meta.version)));
    const open = await api("issues", { status: "open" });
    const badge = document.getElementById("issue-count");
    badge.hidden = !open.open; badge.textContent = open.open;
  } catch { /* the live indicator already says the server is away */ }
}

document.getElementById("range").addEventListener("click", (event) => {
  const range = event.target.dataset.range;
  if (!range) return;
  state.range = range; state.limit = 100;
  for (const button of event.currentTarget.children) { button.classList.toggle("on", button === event.target); button.setAttribute("aria-pressed", button === event.target); }
  render();
});
document.getElementById("service").addEventListener("change", (event) => { state.service = event.target.value; render(); });
document.getElementById("theme").addEventListener("click", () => {
  const next = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
  document.documentElement.dataset.theme = next;
  localStorage.setItem("vigil-theme", next);
  render(true);
});
// Until someone picks a theme with the button, follow the system's light or dark setting.
document.documentElement.dataset.theme = localStorage.getItem("vigil-theme") || (matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark");
addEventListener("hashchange", route);

// Live updates: the server pushes a line for every run that changes; the page redraws at most every few seconds.
const live = document.getElementById("live");
const redraw = debounce(() => { if (!(state.page === "traces" && state.arg && !state.arg.startsWith("issue=")) && !document.hidden && tip.hidden) render(true); refreshMeta(); }, 2500);
function connect() {
  const source = new EventSource("/api/stream");
  source.onopen = () => { live.classList.add("on"); live.lastElementChild.textContent = "Live"; };
  source.addEventListener("trace", (event) => { try { state.fresh.add(JSON.parse(event.data).trace_id); } catch {} redraw(); });
  source.onerror = () => { live.classList.remove("on"); live.lastElementChild.textContent = "Reconnecting"; };
}
connect();
setInterval(() => { if (!document.hidden && state.page !== "traces") render(true); }, 30000);
refreshMeta();
route();
