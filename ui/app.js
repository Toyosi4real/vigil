// Vigil's dashboard. No framework and no build step: the Rust binary serves this file as it is.
// Everything that came from a trace is written with textContent, never as HTML.

const state = { range: "24h", service: "", page: "overview", arg: "", tab: "open", filters: null, limit: 100, selected: null, meta: null, fresh: new Set(), seek: "" };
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
// A browser words a request that got no answer in its own way ("Failed to fetch", "Load failed"). Here it reads the same everywhere.
async function reach(path, options) {
  let response;
  try { response = await fetch(path, options); } catch { throw Object.assign(new Error("The server could not be reached"), { away: true }); }
  // The sign-in ran out, or its key was taken away: asked for again, this address gives the sign-in page.
  if (response.status === 401 && (response.headers.get("www-authenticate") || "").includes("vigil-read")) { location.reload(); return new Promise(() => {}); }
  return response;
}
async function api(path, params) {
  const query = new URLSearchParams(Object.entries(params || {}).filter(([, v]) => v !== "" && v != null));
  const response = await reach(`/api/${path}${query.size ? "?" + query : ""}`);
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
    if (seconds < 3600) return Math.floor(seconds / 60) + "m " + (seconds % 60) + "s";
    const minutes = Math.round(seconds / 60);
    return Math.floor(minutes / 60) + "h " + (minutes % 60) + "m";
  },
  usd(v) { return v === 0 ? "$0" : v < 0.00005 ? "<$0.0001" : v < 0.01 ? "$" + v.toFixed(4) : v < 100 ? "$" + v.toFixed(2) : "$" + Math.round(v).toLocaleString("en-US"); },
  pct(v) { return v > 0 && v < 0.0005 ? "<0.1%" : (v * 100).toFixed(v < 0.1 ? 1 : 0) + "%"; },
  bytes(b) { return b < 999.5e3 ? (b / 1e3).toFixed(0) + " kB" : b < 999.95e6 ? (b / 1e6).toFixed(1) + " MB" : (b / 1e9).toFixed(2) + " GB"; },
  ago(ms) { const sec = Math.max(0, (Date.now() - ms) / 1000); return sec < 5 ? "just now" : sec < 60 ? Math.floor(sec) + "s ago" : sec < 3600 ? Math.floor(sec / 60) + "m ago" : sec < 86400 ? Math.floor(sec / 3600) + "h ago" : Math.floor(sec / 86400) + "d ago"; },
  clock(ms, withDay) { const d = new Date(ms); const t = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }); return withDay ? d.toLocaleDateString([], { month: "short", day: "numeric" }) + " " + t : t; },
};
const kindName = { llm: "Model call", tool: "Tool call", agent: "Agent", retrieval: "Retrieval", other: "Step" };
const shortName = (name) => name.replace(/^(invoke_agent|execute_tool|chat) /, "");

// What a run cost. Where some of its model calls have no price the sum is a lower bound, and says so.
function spent(t) {
  if (!t.unpriced) return fmt.usd(t.cost);
  return t.cost ? h("span", { title: "At least this much: some of the model calls have no price", "aria-label": `at least ${fmt.usd(t.cost)}` }, fmt.usd(t.cost) + "+") : "no price";
}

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

// A run id, shortened, that copies the whole id when pressed: comparing two runs by id needs all of it.
function copyId(id) {
  const button = h("button", { class: "copyid num", type: "button", title: `${id}\nPress to copy the whole id`, "aria-label": `Copy run id ${id}` }, id.slice(0, 16));
  button.addEventListener("click", async () => {
    try { await navigator.clipboard.writeText(id); button.textContent = "Copied"; setTimeout(() => { button.textContent = id.slice(0, 16); }, 1400); }
    catch { button.textContent = id; getSelection().selectAllChildren(button); } // no clipboard here: show it all, selected
  });
  return button;
}

// The messages in a recorded input or output, each as who said it and what, or null where it is not a list of messages.
// Providers and SDKs wrap them differently: plain text, parts with a type, tool calls beside or among them.
function conversation(text) {
  let value;
  try { value = JSON.parse(text); } catch { return null; }
  if (value && Array.isArray(value.messages)) value = value.messages;
  if (!Array.isArray(value) || !value.length || !value.every((m) => m && typeof m === "object" && !Array.isArray(m) && ("role" in m || "content" in m || "parts" in m))) return null;
  const say = (part) => part == null ? "" : typeof part === "string" ? part : typeof part !== "object" ? String(part)
    : Array.isArray(part) ? part.map(say).filter(Boolean).join("\n\n")
    : typeof part.text === "string" ? part.text : part.type === "text" && typeof part.content === "string" ? part.content
    : part.function?.name ? `${part.function.name}(${say(part.function.arguments)})`
    : part.name && ("arguments" in part || "input" in part) ? `${part.name}(${say(part.arguments ?? part.input)})`
    : JSON.stringify(part, null, 2);
  return value.map((m) => [String(m.role || "assistant"), [say(m.content), say(m.parts), say(m.tool_calls)].filter(Boolean).join("\n\n") || "(nothing)"]);
}
// Messages as a conversation, with a way back to the text as it was recorded.
function messages(title, text) {
  const said = conversation(text);
  if (!said) return recorded(title, text);
  const talk = h("div", { class: "talk", tabindex: 0, role: "group", "aria-label": title }, said.map(([who, what]) => h("div", { class: `said ${who === "user" || who === "assistant" ? who : ""}` }, h("b", null, who), h("p", null, what))));
  const raw = h("pre", { hidden: true, tabindex: 0, "aria-label": `${title}, as recorded` }, pretty(text));
  const flip = h("button", { class: "linkish", type: "button", "aria-pressed": "false", onclick: () => { talk.hidden = raw.hidden; raw.hidden = !raw.hidden; flip.setAttribute("aria-pressed", String(!raw.hidden)); } }, "As recorded");
  const [heading, body] = recorded(title, text, h("div", null, talk, raw));
  heading.lastChild.before(flip);
  return [heading, body];
}

// A block of recorded text with its heading, and a button that copies it as it was recorded.
function recorded(title, text, body) {
  const button = h("button", { class: "linkish", type: "button", "aria-label": `Copy: ${title}` }, "Copy");
  button.addEventListener("click", async () => {
    try { await navigator.clipboard.writeText(text); button.textContent = "Copied"; } catch { button.textContent = "Select the text to copy it"; }
    setTimeout(() => { button.textContent = "Copy"; }, 1600);
  });
  return [h("h4", null, title, button), body || h("pre", { tabindex: 0, "aria-label": title }, pretty(text))];
}

function download(name, data) {
  const url = URL.createObjectURL(new Blob([JSON.stringify(data, null, 2)], { type: "application/json" }));
  h("a", { href: url, download: name }).click();
  setTimeout(() => URL.revokeObjectURL(url), 10000);
}

// ---------- charts ----------
// One shared time axis and one value axis per chart. `bars` stack; `lines` overlay.
function chart(series, { bars = [], lines = [], height = 190, value = fmt.count, label = "Chart" }) {
  // Drawn no wider than it is shown, with fewer times under it where they would run together: shrunk to fit, its labels could not be read.
  const width = chartRoom(), ticks = width < 460 ? 2 : 5, pad = { l: 44, r: 8, t: 8, b: 22 };
  const inner = { w: width - pad.l - pad.r, h: height - pad.t - pad.b };
  const top = Math.max(1e-9, ...series.map((p) => Math.max(bars.reduce((sum, b) => sum + p[b.key], 0), ...lines.map((l) => p[l.key]), 0)));
  const step = tickStep(top, value), rungs = Math.ceil(top / step - 1e-9), nice = step * rungs;
  const x = (i) => pad.l + (i / series.length) * inner.w;
  const y = (v) => pad.t + inner.h - (v / nice) * inner.h;
  // A screen reader gets what the picture shows in words: what is drawn, over what time, and how high each measure went.
  const peaks = [...bars, ...lines].map((m) => `${m.label}: at most ${value(Math.max(0, ...series.map((p) => p[m.key])))}`).join("; ");
  const svg = s("svg", { class: "chart", viewBox: `0 0 ${width} ${height}`, role: "img", "aria-label": `${label}, ${fmt.clock(series[0].t, true)} to ${fmt.clock(series[series.length - 1].t, true)}, in ${series.length} intervals. ${peaks}.` });
  for (let g = 0; g <= rungs; g++) {
    const v = step * g;
    svg.append(s("line", { class: "gridline", x1: pad.l, x2: width - pad.r, y1: y(v), y2: y(v) }), s("text", { x: pad.l - 8, y: y(v) + 3.5, "text-anchor": "end" }, value === fmt.ms ? roundTime(v) : value(v)));
  }
  const spanMs = series.length > 1 ? series[series.length - 1].t - series[0].t : 0;
  for (let g = 0; g <= ticks; g++) {
    const i = Math.round((g / ticks) * (series.length - 1));
    svg.append(s("text", { x: x(i + 0.5), y: height - 5, "text-anchor": g === 0 ? "start" : g === ticks ? "end" : "middle" }, fmt.clock(series[i].t, spanMs > 36 * 3600e3)));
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
// How wide a chart is on the overview: inside a card that takes the page's width, or its left column on a wide screen (see `.two`).
function chartRoom() { return Math.round(Math.min(760, Math.max(240, (innerWidth <= 1180 ? view.clientWidth : (view.clientWidth - 14) * (1.75 / 2.75)) - 34))); }
// The distance between two lines of a chart whose highest value is `top`: a round number that takes at most four to get
// there. Whole for counts, and for times round in the unit it is shown in, since a third of a minute is no one's idea of round.
function tickStep(top, value) {
  const least = top / 4;
  if (value === fmt.ms && least > 500) {
    const time = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200, 14400, 21600, 43200, 86400].find((sec) => sec * 1000 >= least);
    if (time) return time * 1000;
  }
  const power = 10 ** Math.floor(Math.log10(least));
  const step = [1, 2, 2.5, 5, 10].map((n) => n * power).find((n) => n >= least * (1 - 1e-9) && (value !== fmt.count || n >= 10 || Number.isInteger(n)));
  return value === fmt.count ? Math.max(1, step) : step;
}
const roundTime = (ms) => ms === 0 ? "0" : ms < 1 ? "<1 ms" : ms < 1000 ? `${+ms.toFixed(1)} ms` : ms < 60e3 ? `${+(ms / 1000).toFixed(1)} s` : ms < 3600e3 ? `${+(ms / 60e3).toFixed(1)} min` : `${+(ms / 3600e3).toFixed(1)} h`;
function spark(values, colour) {
  const max = Math.max(...values, 1e-9), w = 120, hgt = 38;
  const points = values.map((v, i) => [(i / (values.length - 1)) * w, hgt - 3 - (v / max) * (hgt - 8)]);
  const line = points.map((p) => p.map((n) => n.toFixed(1)).join(",")).join(" ");
  // Decoration beside a figure that is already there in text.
  return s("svg", { class: "spark", viewBox: `0 0 ${w} ${hgt}`, preserveAspectRatio: "none", "aria-hidden": "true" },
    s("polygon", { points: `0,${hgt} ${line} ${w},${hgt}`, fill: colour, opacity: 0.1 }),
    s("polyline", { points: line, fill: "none", stroke: colour, "stroke-width": 1.5, "vector-effect": "non-scaling-stroke" }));
}
function trend(values, colour) {
  const max = Math.max(...values, 1), w = 150, hgt = 34, band = w / values.length;
  const sum = values.reduce((a, b) => a + b, 0);
  const svg = s("svg", { class: "trend", viewBox: `0 0 ${w} ${hgt}`, role: "img", "aria-label": `Runs affected in each of the last ${values.length} hours: ${sum} in all, ${values[values.length - 1]} in the last hour, at most ${Math.max(...values)} in one hour.` });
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
// What was found, in a word or two, for where there is no room for its title.
const foundWord = { loop: "Loop", tool_swallowed: "Hidden tool failure", tool_retry: "Tool retried", tool_error: "Tool failed", model_retry: "Model retried", model_error: "Model failed", truncated: "Cut off", empty: "Empty answer", refused: "Refused", slow_tool: "Slow tool", cost: "Expensive", runaway: "Runaway", context: "Long prompt" };
const severityWord = ["", "Note", "Warning", "Critical"];
function statusDot(row) { return h("i", { class: `dot ${row.error ? "err" : row.severity >= 2 ? "s" + row.severity : ""}`, title: row.error ? "The run failed" : row.severity >= 2 ? "Finished, with a problem found" : "Healthy" }); }

// What an empty Vigil shows: how to send it the first run.
function firstRun() {
  const lines = `export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf\nexport OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=${location.origin}/v1/traces`;
  return h("div", { class: "card verdict quiet first" },
    h("div", { class: "eyebrow" }, "Waiting for the first run"),
    h("h2", null, "Point your agent's OpenTelemetry exporter here, and its runs appear on this page by themselves."),
    recorded("In the agent's environment", lines),
    h("p", null, "Once an ingest key exists, each request must carry it as ", h("code", null, "Authorization: Bearer <key>"), ". Keys are made on the ", h("a", { href: "#/admin" }, "Admin page"), ". To look around first, start Vigil with ", h("code", null, "--demo"), " for simulated agents."));
}

// ---------- pages ----------
async function overview() {
  const data = await api("overview", { range: state.range, service: state.service });
  const k = data.kpis, p = k.previous, series = data.series;
  for (const point of series) { point.ok = point.traces - point.errors - Math.max(0, point.flagged - point.errors); point.warned = Math.max(0, point.flagged - point.errors); }
  if (!k.traces) {
    state.meta ??= await api("meta");
    return state.meta.traces ? [empty("No runs in this period", state.service ? `${state.service} has not run in it. Try a wider time range, or all agents.` : "Try a wider time range.")] : [firstRun()];
  }
  const good = css("--good"), warn = css("--warn"), bad = css("--bad"), accent = css("--accent"), ink3 = css("--ink-3");
  const kpi = (label, value, unit, change, sparkValues, colour, runs, title) => h("a", { class: "card kpi", href: `#/traces${runs}`, title }, h("label", null, label), h("strong", null, value, unit && h("small", null, unit)), change, sparkValues && spark(sparkValues, colour));
  const enough = p.traces >= Math.max(20, k.traces * 0.1);
  const flaggedRate = k.flagged / k.traces, flaggedBefore = p.traces ? p.flagged / p.traces : 0;
  const totalCost = data.models.reduce((sum, m) => sum + m.cost, 0) || 1;
  return [
    h("div", { class: "grid kpis" },
      kpi("Runs", fmt.count(k.traces), null, delta(k.traces, p.traces, { enough }), series.map((x) => x.traces), accent, "", "See these runs"),
      kpi("Runs with a problem", fmt.pct(flaggedRate), null, delta(flaggedRate, flaggedBefore, { lowerIsBetter: true, enough }), series.map((x) => (x.traces ? x.flagged / x.traces : 0)), warn, "?status=flagged", "See the runs with a problem"),
      kpi("Failed runs", fmt.pct(k.error_rate), null, delta(k.error_rate, p.error_rate, { lowerIsBetter: true, enough }), series.map((x) => x.error_rate), bad, "?status=error", "See the runs that failed"),
      kpi("Slowest 5% take over", fmt.ms(k.p95_ms), null, delta(k.p95_ms, p.p95_ms, { lowerIsBetter: true, enough }), series.map((x) => x.p95_ms), ink3, "?sort=duration", "See the longest runs"),
      kpi("Spend", spent({ cost: k.cost, unpriced: data.models.some((m) => !m.priced && m.tokens_in + m.tokens_out > 0) }), null, delta(k.cost, p.cost, { lowerIsBetter: true, enough }), series.map((x) => x.cost), accent, "?sort=cost", "See the most expensive runs")),
    h("div", { class: "grid two" },
      h("div", { class: "stack" },
        card("Runs", h("div", { class: "legend" }, h("span", null, h("i", { style: `background:${good}` }), "Healthy"), h("span", null, h("i", { style: `background:${warn}` }), "Problem found"), h("span", null, h("i", { style: `background:${bad}` }), "Failed")),
          chart(series, { label: "Runs over time", bars: [{ key: "ok", label: "Healthy", colour: good }, { key: "warned", label: "Problem found", colour: warn }, { key: "errors", label: "Failed", colour: bad }] })),
        card("How long a run takes", h("div", { class: "legend" }, h("span", null, h("i", { class: "line", style: `background:${accent}` }), "Typical (median)"), h("span", null, h("i", { class: "line", style: `background:${warn}` }), "Slowest 5%")),
          chart(series, { label: "How long a run takes over time", lines: [{ key: "p50_ms", label: "Typical", colour: accent }, { key: "p95_ms", label: "Slowest 5%", colour: warn }], value: fmt.ms, height: 170 })),
        card("Spend", `${fmt.count(k.tokens_in)} tokens in · ${fmt.count(k.tokens_out)} out`, chart(series, { label: "Spend over time", bars: [{ key: "cost", label: "Spend", colour: accent }], value: fmt.usd, height: 150 }))),
      h("div", { class: "stack" },
        h("div", { class: "card" }, h("header", null, h("h2", null, "Open issues"), h("a", { href: "#/issues", style: "color:var(--accent);font-weight:600;font-size:12.5px" }, `View all ${data.open_issues}`)),
          data.issues.length ? h("div", null, data.issues.map((issue) => h("a", { class: "issue", style: "grid-template-columns:minmax(0,1fr) auto;gap:12px", href: `#/traces/issue=${encodeURIComponent(issue.fingerprint)}`, title: "See the runs with this issue" },
            h("div", { style: "min-width:0" }, h("h3", null, h("i", { class: `dot s${issue.severity}` }), h("span", null, issue.title)), h("div", { class: "meta" }, h("span", null, issue.service), h("span", null, "last " + fmt.ago(issue.last_seen_ms)))),
            h("span", { class: "tag num" }, `${fmt.count(issue.count)} ${issue.count === 1 ? "run" : "runs"}`)))) : empty("Nothing open", "No problems found in this period.")),
        h("div", { class: "card" }, h("header", null, h("h2", null, "Agents")), h("table", { style: "margin-top:6px" }, h("thead", null, h("tr", null, h("th", { style: "position:static" }, "Agent"), h("th", { class: "r", style: "position:static" }, "Runs"), h("th", { class: "r", style: "position:static" }, "Problems"), h("th", { class: "r", style: "position:static" }, "Spend"))),
          h("tbody", null, data.services.map((row) => h("tr", { class: "link", onclick: () => { state.service = row.service; localStorage.setItem("vigil-agent", row.service); document.getElementById("service").value = row.service; go("traces"); } }, h("td", null, h("a", { href: "#/traces" }, row.service)), h("td", { class: "r num" }, fmt.count(row.traces)), h("td", { class: "r num" }, fmt.pct(row.flagged / row.traces)), h("td", { class: "r num" }, fmt.usd(row.cost))))))),
        h("div", { class: "card" }, h("header", null, h("h2", null, "Spend by model")), h("table", { style: "margin-top:6px" }, h("tbody", null, data.models.sort((a, b) => b.cost - a.cost).map((m) => h("tr", null, h("td", null, m.model, h("span", { class: "sub num" }, `${fmt.count(m.calls)} ${m.calls === 1 ? "call" : "calls"}`)), h("td", { class: "r", style: "width:45%" }, h("div", { class: "share" }, h("i", { style: `width:${Math.max(2, (m.cost / totalCost) * 100)}%` }), h("span", { class: "num" }, m.priced ? fmt.usd(m.cost) : "no price"))))))))),
    ),
  ];
}

// The filters of the Runs page live in its address, so that a reload, a bookmark, a shared link and the back button keep them.
const statuses = [["all", "All"], ["flagged", "Problem found"], ["error", "Failed"], ["ok", "Healthy"]];
const durations = [["", "Any duration"], ["5000", "Over 5 s"], ["15000", "Over 15 s"], ["30000", "Over 30 s"], ["60000", "Over 1 min"]];
const noFilters = { q: "", status: "all", model: "", min_ms: "", sort: "" };
const sorts = { "": "Started", duration: "Duration", tokens: "Tokens", cost: "Cost" };
function readFilters(query) {
  const given = { ...noFilters, ...Object.fromEntries([...new URLSearchParams(query)].filter(([key]) => key in noFilters)) };
  // A value no control offers would filter the list with nothing on the page to show it.
  if (!statuses.some(([value]) => value === given.status)) given.status = "all";
  if (!durations.some(([value]) => value === given.min_ms)) given.min_ms = "";
  if (!(given.sort in sorts)) given.sort = "";
  return given;
}
function runsHref(arg = "") {
  const query = new URLSearchParams(Object.entries(state.filters).filter(([key, value]) => value !== noFilters[key])).toString();
  return `#/traces${arg ? "/" + arg : ""}${query ? "?" + query : ""}`;
}

async function traces() {
  const f = state.filters;
  // On a first load the list of models may not be here yet, and the filter below would offer none.
  state.meta ??= await api("meta");
  const issue = state.arg.startsWith("issue=") ? decodeURIComponent(state.arg.slice(6)) : "";
  // The runs of an issue are all of them: one last seen on Monday would otherwise list nothing under "last 24 hours", or under another agent.
  const query = { range: issue ? "10000d" : state.range, service: issue ? "" : state.service, q: f.q, status: f.status, model: f.model, min_ms: f.min_ms, sort: f.sort, issue };
  // The server gives at most 500 at a time; a longer list is read page by page, each starting where the last one ended.
  const data = await api("traces", { ...query, limit: Math.min(500, state.limit) });
  while (data.next && data.traces.length < state.limit) {
    const page = await api("traces", { ...query, limit: Math.min(500, state.limit - data.traces.length), cursor: data.next });
    data.traces.push(...page.traces);
    Object.assign(data, { more: page.more, next: page.next });
  }
  const filtered = Object.keys(noFilters).some((key) => key !== "sort" && f[key] !== noFilters[key]);
  const longest = Math.max(1, ...data.traces.map((t) => t.duration_ms));
  const rerun = () => { state.limit = 100; history.replaceState(null, "", runsHref(state.arg)); render(); };
  const search = h("input", { type: "search", "aria-keyshortcuts": "/", title: "Press / to search", placeholder: "Search by name, id, model, error or finding", value: f.q, "aria-label": "Search runs" });
  search.addEventListener("input", debounce(() => { f.q = search.value; rerun(); }, 250));
  const models = state.meta.models.includes(f.model) || !f.model ? state.meta.models : [f.model, ...state.meta.models];
  const model = h("select", { "aria-label": "Model", onchange: (e) => { f.model = e.target.value; rerun(); } }, h("option", { value: "" }, "Any model"), models.map((m) => h("option", { value: m, selected: m === f.model }, m)));
  const slow = h("select", { "aria-label": "Minimum duration", onchange: (e) => { f.min_ms = e.target.value; rerun(); } }, durations.map(([v, label]) => h("option", { value: v, selected: v === f.min_ms }, label)));
  // A heading that puts the largest first when pressed. Started, the newest first, is how the list comes.
  const sorting = (key, cls) => h("th", { class: cls, "aria-sort": f.sort === key ? "descending" : null }, h("button", { class: "sort", type: "button", title: key ? "Largest first" : "Newest first", onclick: () => { f.sort = key; rerun(); } }, sorts[key]));
  const body = data.traces.length ? h("table", { class: "runs" },
    h("thead", null, h("tr", null, h("th", null, "Run"), sorting(""), sorting("duration"), h("th", { class: "r", title: "Model calls · tool calls" }, "Steps"), sorting("tokens", "r"), sorting("cost", "r"), h("th", null, "Found"))),
    h("tbody", null, data.traces.map((t) => h("tr", { class: "link" + (state.fresh.has(t.trace_id) ? " fresh" : ""), onclick: (event) => { if (!event.target.closest("a")) go("traces", t.trace_id); } },
      h("td", { class: "name" }, statusDot(t), h("a", { href: `#/traces/${t.trace_id}` }, shortName(t.name)), h("span", { class: "sub", style: "margin-left:18px" }, t.error_message || t.models.join(", ") || t.service)),
      h("td", { title: fmt.clock(t.start_ms, true) }, fmt.ago(t.start_ms)),
      h("td", null, h("i", { class: "bar", style: `width:${Math.max(2, (t.duration_ms / longest) * 70)}px;background:${t.error ? "var(--bad)" : "var(--accent)"}` }), h("span", { class: "num" }, fmt.ms(t.duration_ms))),
      h("td", { class: "r num steps", title: `${several(t.llm_calls, "model call", "model calls")}, ${several(t.tool_calls, "tool call", "tool calls")}` }, `${t.llm_calls} · ${t.tool_calls}`),
      h("td", { class: "r num" }, fmt.count(t.input_tokens + t.output_tokens)),
      h("td", { class: "r num" }, spent(t)),
      h("td", null, t.findings ? [h("span", { class: `tag s${t.severity}` }, foundWord[t.worst] || "Problem"), t.findings > 1 && h("span", { class: "also", title: several(t.findings, "finding", "findings") }, `+${t.findings - 1}`)] : ""))))) : issue && !data.issue ? empty("This issue is gone", "No run held has it any more: the runs that had it were dropped, or its detector was changed or switched off.")
    : filtered ? [empty("No runs match", issue ? "No run with this issue passes the filters." : "Try a wider time range or fewer filters."), h("div", { class: "after" }, h("button", { class: "btn", type: "button", onclick: () => { Object.assign(f, noFilters, { sort: f.sort }); rerun(); } }, "Clear the filters"))]
    : empty("No runs in this period", state.service ? `${state.service} has not run in it. Try a wider time range, or all agents.` : "Try a wider time range.");
  if (issue) document.getElementById("title").textContent = data.issue ? data.issue.title : "Runs with this issue";
  state.fresh.clear();
  const failed = h("div");
  return [
    failed,
    issue && h("div", { class: "crumbs" }, h("a", { href: "#/issues" }, "Issues"), h("span", null, "›"),
      data.issue ? [h("span", null, h("i", { class: `dot s${data.issue.severity}` }), `${data.issue.resolved ? "Resolved" : severityWord[data.issue.severity]} · ${data.issue.service} · every run held with this issue`)] : h("span", null, "Runs with this issue"),
      h("a", { href: "#/traces" }, "Show all runs"),
      data.issue && h("button", { class: "btn act", type: "button", onclick: (event) => settle({ ...data.issue, fingerprint: issue }, event.currentTarget, failed) }, data.issue.resolved ? "Reopen" : "Mark resolved")),
    h("div", { class: "card" },
      h("div", { class: "filters" }, search, h("div", { class: "seg", role: "group", "aria-label": "Outcome" }, statuses.map(([value, label]) => h("button", { class: f.status === value ? "on" : "", "aria-pressed": String(f.status === value), onclick: () => { f.status = value; rerun(); } }, label))), model, slow,
        h("span", { class: "count num" }, data.more ? `first ${whole(data.traces.length)}${data.matched <= 2000 ? ` of ${fmt.count(data.matched)}` : data.traces.length < 2000 ? " of 2,000+" : ""}` : `${fmt.count(data.matched)} ${data.matched === 1 ? "run" : "runs"}`)),
      body,
      data.more && h("button", { class: "more", onclick: () => { state.limit += 100; render(true); } }, "Show 100 more")),
  ];
}

const cacheWords = (span) => {
  const parts = [[span.cached_tokens, "cached"], [span.cache_write_tokens, "written to cache"]].filter(([count]) => count).map(([count, what]) => `${count.toLocaleString("en-US")} ${what}`);
  return parts.length ? ` (${parts.join(", ")})` : "";
};
async function traceDetail(id) {
  const data = await api(`traces/${id}`);
  const t = data.summary, total = data.spans.reduce((end, x) => Math.max(end, x.offset_us + x.duration_us), 1);
  document.getElementById("title").textContent = shortName(t.name);
  // Order spans as a tree: each parent followed by its children, in start order.
  const children = new Map();
  const ids = new Set(data.spans.map((x) => x.span_id));
  for (const span of data.spans) { const parent = ids.has(span.parent_id) ? span.parent_id : null; if (children.has(parent)) children.get(parent).push(span); else children.set(parent, [span]); }
  const ordered = [], placed = new Set();
  // With a list of its own and not by calling itself: agents that call agents can nest deeper than a browser lets a function.
  const walk = (parent, depth) => {
    const waiting = [];
    const queue = (id, at) => { const kids = children.get(id) || []; for (let i = kids.length - 1; i >= 0; i--) waiting.push([kids[i], at]); };
    queue(parent, depth);
    while (waiting.length) {
      const [span, at] = waiting.pop();
      if (placed.has(span.span_id)) continue;
      placed.add(span.span_id); ordered.push([span, at]); queue(span.span_id, at + 1);
    }
  };
  walk(null, 0);
  // Steps that name themselves or each other as parent hang from no root. Show them at the top level rather than lose them.
  for (const span of data.spans) if (!placed.has(span.span_id)) { placed.add(span.span_id); ordered.push([span, 0]); walk(span.span_id, 1); }
  // What was found on each step, worst first. One step may have several problems.
  const flagged = new Map();
  for (const f of data.findings) if (f.span_id) flagged.set(f.span_id, [...(flagged.get(f.span_id) || []), f].sort((a, b) => b.severity - a.severity));
  if (!state.selected || !ids.has(state.selected)) state.selected = (data.findings.find((f) => f.span_id) || {}).span_id || ordered[0][0].span_id;
  const inspector = h("div", { class: "card inspect" });
  const rows = new Map();
  const select = (spanId, scroll) => {
    state.selected = spanId;
    for (const [key, row] of rows) { row.classList.toggle("on", key === spanId); row.setAttribute("aria-pressed", String(key === spanId)); }
    const span = data.spans.find((x) => x.span_id === spanId);
    const fact = (label, value) => value != null && value !== "" && [h("dt", null, label), h("dd", { title: String(value) }, String(value))];
    // What does not fit on a line beside its name gets a block of its own, where all of it can be read.
    const attrs = Object.entries(span.attrs || {}), long = (value) => value.length > 32 || value.includes("\n");
    inspector.replaceChildren(
      h("header", null, h("h2", null, shortName(span.name)), h("small", null, kindName[span.kind])),
      h("div", { class: "body" },
        span.error && [h("pre", { class: "err" }, span.error), h("div", { style: "height:12px" })],
        flagged.get(spanId)?.map((f) => h("div", { class: `finding s${f.severity}`, style: "cursor:default" }, h("div", null, h("b", null, f.title), h("span", null, f.detail)))),
        h("dl", null,
          fact("Started", "+" + fmt.ms(span.offset_us / 1000)), fact("Took", fmt.ms(span.duration_us / 1000)), fact("Model", span.model), fact("Tool", span.tool),
          span.kind === "llm" && [fact("Tokens in", span.input_tokens.toLocaleString("en-US") + cacheWords(span)), fact("Tokens out", span.output_tokens.toLocaleString("en-US")), fact("Cost", span.cost == null ? "no price for this model" : fmt.usd(span.cost)), fact("Stopped because", span.finish)]),
        span.tool_args && recorded("Arguments", span.tool_args),
        span.input && messages("Input", span.input),
        span.output && messages("Output", span.output),
        span.attrs && [h("h4", null, "Other attributes"), h("dl", null, attrs.filter(([, value]) => !long(value)).map(([key, value]) => fact(key, value))), attrs.filter(([, value]) => long(value)).map(([key, value]) => recorded(key, value))]));
    if (scroll) rows.get(spanId)?.scrollIntoView({ block: "nearest", behavior: "smooth" });
  };
  const fall = h("div", { class: "fall" },
    h("div", { class: "axis" }, h("div", null, several(data.spans.length, "step", "steps")), h("div", null, [0, 0.25, 0.5, 0.75, 1].map((q) => h("span", null, fmt.ms((total * q) / 1000))))),
    ordered.map(([span, depth]) => {
      const left = (span.offset_us / total) * 100, width = Math.max(0.35, (span.duration_us / total) * 100);
      const row = pressable(h("div", { class: "row", onclick: () => select(span.span_id) },
        h("div", { class: "label", title: shortName(span.name), style: `--depth:${Math.min(depth, 10)}` }, h("i", { class: `k ${span.kind}`, role: "img", "aria-label": kindName[span.kind] }), h("span", null, shortName(span.name)), (span.error || flagged.get(span.span_id)?.[0].severity >= 2) && h("em", { title: span.error ? null : flagged.get(span.span_id).map((f) => f.title).join("\n"), "aria-label": span.error ? null : "problem found" }, span.error ? "failed" : "!")),
        h("div", { class: "track" }, h("i", { class: `${span.kind}${span.error ? " err" : ""}`, style: `left:${left}%;width:${width}%` }), width < 82 && h("small", { style: left + width > 82 ? `right:${100 - left}%;padding:0 6px 0 0` : `left:${left + width}%` }, fmt.ms(span.duration_us / 1000)))));
      rows.set(span.span_id, row);
      return row;
    }));
  // Up and Down walk the timeline a step at a time, Home and End jump to its ends; the inspector follows.
  fall.addEventListener("keydown", (event) => {
    const list = [...rows.values()], at = list.indexOf(event.target);
    const to = { ArrowDown: at + 1, ArrowUp: at - 1, Home: 0, End: list.length - 1 }[event.key];
    if (at < 0 || to == null || event.altKey || event.ctrlKey || event.metaKey) return;
    event.preventDefault();
    const next = list[Math.max(0, Math.min(list.length - 1, to))];
    next.focus();
    next.click();
  });
  queueMicrotask(() => select(state.selected));
  return [
    h("div", { class: "crumbs" }, h("a", { href: runsHref() }, "Runs"), h("span", null, "›"), copyId(t.trace_id), h("span", null, "·"), h("span", null, t.service), h("span", null, "·"), h("span", null, fmt.clock(t.start_ms, true)),
      t.session && [h("span", null, "·"), h("a", { class: "session", href: `#/traces?q=${encodeURIComponent(t.session)}`, title: `Conversation ${t.session}` }, "All runs of this conversation")],
      h("button", { class: "btn act", type: "button", title: "Save everything recorded about this run as a JSON file", onclick: () => download(`run-${t.trace_id}.json`, data) }, "Download"),
      h("a", { class: "btn", href: `#/compare/${t.trace_id}` }, t.error || t.severity >= 2 ? "Where did it go wrong?" : "Compare with a healthy run")),
    h("div", { class: "facts" },
      h("div", null, h("label", null, "Outcome"), h("span", { style: `color:var(${t.error ? "--bad" : t.severity >= 2 ? "--warn" : "--good"});font-family:var(--sans)` }, t.error ? "Failed" : t.severity >= 2 ? "Problem found" : "Healthy")),
      h("div", null, h("label", null, "Duration"), h("span", null, fmt.ms(t.duration_ms))),
      h("div", null, h("label", null, "Model calls"), h("span", null, t.llm_calls)),
      h("div", null, h("label", null, "Tool calls"), h("span", null, t.tool_calls)),
      h("div", null, h("label", null, "Tokens in / out"), h("span", null, `${fmt.count(t.input_tokens)} / ${fmt.count(t.output_tokens)}`)),
      h("div", null, h("label", null, "Cost"), h("span", null, spent(t)))),
    data.findings.map((f) => {
      const what = h("div", { onclick: () => f.span_id && select(f.span_id, true), title: f.span_id && "Show the step" }, h("b", null, `${severityWord[f.severity]}: ${f.title}`), h("span", null, f.detail));
      return h("div", { class: `finding s${f.severity}`, style: !f.span_id && "cursor:default" }, f.span_id ? pressable(what) : what, h("a", { class: "others", href: `#/traces/issue=${encodeURIComponent(f.fingerprint)}`, title: "Every run held with this problem" }, "See the issue"));
    }),
    h("div", { class: "grid detail" }, h("div", { class: "card" }, h("header", null, h("h2", null, "Timeline"), h("div", { class: "legend" }, h("span", null, h("i", { style: "background:var(--accent)" }), "Model"), h("span", null, h("i", { style: "background:var(--tool)" }), "Tool"), h("span", null, h("i", { style: "background:var(--bad)" }), "Failed"))), fall), inspector),
  ];
}
function pretty(text) { try { return JSON.stringify(JSON.parse(text), null, 2); } catch { return text; } }

// ---------- run comparison ----------
// "Where did it go wrong?": a run beside the healthy run most like it, lined up step by step by the server.
const apart = (ms) => { const sec = Math.round(ms / 1000); return sec < 60 ? `${sec}s` : sec < 3600 ? `${Math.round(sec / 60)}m` : sec < 172800 ? `${Math.floor(sec / 3600)}h ${Math.round((sec % 3600) / 60)}m` : `${Math.round(sec / 86400)}d`; };
const several = (n, one, many) => `${n.toLocaleString("en-US")} ${n === 1 ? one : many}`;
const outcomeWord = (t) => (t.error ? "Failed" : t.severity >= 2 ? "Problem found" : "Healthy");
const stepBadge = { failed: ["s3", "failed"], truncated: ["s2", "cut off"], empty: ["s2", "empty"], refused: ["s2", "refused"], repeat: ["s2", "repeat"] };
const turnWord = (finish) => (!finish ? "" : /length|max_(output_)?tokens|context_window/i.test(finish) ? "hit the output limit" : /refusal|content.filter|safety|prohibited_content|blocklist|guardrail/i.test(finish) ? "refused" : /tool|function/i.test(finish) ? "asked for a tool" : /stop|end_turn/i.test(finish) ? "answered" : finish);

function comparePicker(id, data) {
  const paste = h("input", { type: "search", placeholder: "Paste a run id", "aria-label": "Id of the run to compare with", spellcheck: "false" });
  const submit = () => { const other = paste.value.trim().toLowerCase(); if (other) go("compare", `${id}/${encodeURIComponent(other)}`); };
  paste.addEventListener("keydown", (event) => { if (event.key === "Enter") submit(); });
  const current = data.baseline?.summary.trace_id;
  const options = data.alternatives || [];
  const pick = options.length > 1 && h("select", { "aria-label": "Healthy run to compare with", onchange: (e) => go("compare", e.target.value === options[0].trace_id ? id : `${id}/${e.target.value}`) },
    options.map((c, i) => h("option", { value: c.trace_id, selected: c.trace_id === current }, `${i === 0 ? "Best match" : "Healthy run"} · ${fmt.ago(c.start_ms)} · ${several(c.steps, "step", "steps")}, first ${c.shared_prefix} the same`)));
  return h("div", { class: "picker" }, pick, paste, h("button", { class: "btn", type: "button", onclick: submit }, "Compare"),
    current && h("a", { class: "btn", href: `#/compare/${current}/${id}`, title: "Put the other run on the left" }, "Swap sides"));
}

function compareStep(step, tone, longest) {
  if (!step) return h("div", { class: "cstep none" }, "no matching step");
  const badge = stepBadge[step.outcome] || (step.finding && ["s2", "flagged"]);
  const sub = step.error ? step.error
    : step.kind === "llm" ? [`${fmt.count(step.input_tokens)} in · ${fmt.count(step.output_tokens)} out`, step.cost != null && fmt.usd(step.cost), turnWord(step.finish)].filter(Boolean).join(" · ")
    : step.args || "arguments not recorded";
  return h("div", { class: `cstep ${tone}` },
    h("div", { class: "l1" }, h("i", { class: `k ${step.kind}` }), h("span", { class: "n" }, step.n), h("b", { title: step.name }, step.kind === "llm" ? "Model call" : step.name), badge && h("span", { class: `tag ${badge[0]}` }, badge[1]), h("span", { class: "took" }, fmt.ms(step.duration_us / 1000))),
    h("div", { class: "l2" + (step.error ? " err" : "") }, step.kind === "llm" && !step.error ? [h("span", { class: "who" }, step.name), " · ", sub] : sub),
    h("div", { class: "meter" }, h("i", { class: step.error ? "err" : step.kind, style: `width:${Math.max(1.5, (step.duration_us / longest) * 100)}%` })));
}

function compareDetail(step, whose) {
  if (!step) return h("div", { class: "cfacts none" }, h("label", null, whose), "No step here.");
  const fact = (label, value) => value != null && value !== "" && [h("dt", null, label), h("dd", { title: String(value) }, String(value))];
  return h("div", { class: "cfacts" }, h("label", null, `${whose} · step ${step.n}`),
    step.error && h("pre", { class: "err" }, step.error),
    step.finding && h("div", { class: "why" }, step.finding),
    h("dl", null, fact(step.kind === "llm" ? "Model" : step.kind === "tool" ? "Tool" : "Step", step.name), fact("Started", "+" + fmt.ms(step.offset_us / 1000)), fact("Took", fmt.ms(step.duration_us / 1000)),
      step.kind === "llm" && [fact("Tokens in", step.input_tokens.toLocaleString("en-US")), fact("Tokens out", step.output_tokens.toLocaleString("en-US")), fact("Cost", step.cost == null ? "no price for this model" : fmt.usd(step.cost)), fact("Stopped because", step.finish)]),
    step.kind !== "llm" && (step.args ? [h("h4", null, "Arguments"), h("pre", null, pretty(step.args))] : h("p", { class: "quiet" }, "The exporter did not record this call's arguments.")));
}

function compareDelta(label, mine, theirs, format, known = true) {
  const diff = mine - theirs, ratio = theirs > 0 ? mine / theirs : null;
  const even = !known || Math.abs(diff) <= Math.abs(theirs) * 0.05 || (mine === 0 && theirs === 0);
  const chip = !known ? h("b", null, "no price") : even ? h("b", null, "about the same") : h("b", { class: diff > 0 ? "up-bad" : "down-good" }, (diff > 0 ? "+" : "−") + format(Math.abs(diff)) + (ratio && (ratio >= 1.5 || ratio <= 0.67) ? ` · ${ratio >= 10 ? Math.round(ratio) : ratio.toFixed(1)}×` : ""));
  return h("div", null, h("label", null, label), h("span", null, known ? format(mine) : "no price"), h("div", { class: "delta" }, chip, known && `against ${format(theirs)}`));
}

async function comparison(arg) {
  const [id, picked] = arg.split("/");
  const data = await api(`compare/${id}`, { with: picked ? decodeURIComponent(picked) : "" });
  const mine = data.subject, theirs = data.baseline, t = mine.summary;
  const troubled = t.error || t.severity >= 2;
  document.getElementById("title").textContent = troubled ? "Where did it go wrong?" : "Run comparison";
  const crumbs = h("div", { class: "crumbs" }, h("a", { href: runsHref() }, "Runs"), h("span", null, "›"), h("a", { href: `#/traces/${t.trace_id}`, class: "num" }, t.trace_id.slice(0, 16)), h("span", null, "›"), h("span", null, "Compare"), h("span", null, "·"), h("span", null, t.service));
  if (data.status !== "ok") {
    return [crumbs, h("div", { class: "card verdict quiet" },
      h("div", { class: "eyebrow" }, data.status === "no_baseline" ? "No healthy run to compare with" : "Not enough was recorded to compare"),
      h("h2", null, data.message),
      h("div", { class: "basis" }, h("p", null, data.status === "no_baseline" ? "Vigil only compares a run with a healthy run of the same agent doing the same job. To compare with any other run, give its id." : "A comparison needs model calls or tool calls on both runs."), comparePicker(id, data)))];
  }
  const b = theirs.summary, rows = data.rows, split = data.divergence, other = theirs.healthy ? "the healthy run" : "the other run";
  const longest = Math.max(1, ...mine.steps.map((x) => x.duration_us), ...theirs.steps.map((x) => x.duration_us));
  const went = (tail) => tail.steps === 0 ? "Nothing more: it had already finished." : [several(tail.model_calls, "model call", "model calls"), several(tail.tool_calls, "tool call", "tool calls") + (tail.failed ? ` (${tail.failed} failed)` : ""), `${fmt.count(tail.tokens)} tokens`, fmt.ms(tail.duration_us / 1000)].join(" · ");
  const chosen = data.chosen === "auto"
    ? `Compared with the healthy run of ${t.service} most like this one: it started ${apart(data.selection.apart_ms)} ${data.selection.earlier ? "earlier" : "later"} and ${data.selection.shared_prefix ? `begins with the same ${several(data.selection.shared_prefix, "step", "steps")}` : "has no first step in common"}. ${several(data.selection.considered, "healthy run", "healthy runs")} nearest in time ${data.selection.considered === 1 ? "was" : "were"} weighed.`
    : `Compared with a run chosen by id${theirs.healthy ? "" : ", which is not a healthy run"}.`;
  const verdict = h("div", { class: `card verdict ${split ? "" : "calm"}` },
    split
      ? [h("div", { class: "eyebrow" }, h("i", { class: "dot err" }), `First divergence · row ${split.row + 1} of ${rows.length}`, rows[split.row].a != null && h("span", null, `step ${mine.steps[rows[split.row].a].n} of this run`)),
        h("h2", null, split.headline),
        h("div", { class: "since" }, h("div", null, h("label", null, "From there, this run"), h("span", null, went(split.after.subject))), h("div", null, h("label", null, `From there, ${other}`), h("span", null, went(split.after.baseline))))]
      : [h("div", { class: "eyebrow" }, h("i", { class: "dot" }), "No divergence"),
        h("h2", null, `Both runs took the same ${several(rows.length, "step", "steps")} with the same outcomes.`),
        data.widest && h("div", { class: "since" }, h("div", { style: "grid-column:1/-1" }, h("label", null, "Where the time differs most"), h("span", null, `Row ${data.widest.row + 1} took ${fmt.ms(data.widest.subject_us / 1000)} here and ${fmt.ms(data.widest.baseline_us / 1000)} in ${other}.`)))],
    h("div", { class: "basis" }, h("p", null, chosen), comparePicker(id, data)));

  const open = new Set(split ? [split.row] : []);
  const list = h("div", { class: "cmp" });
  const mark = { same: "=", differs: "≠", replaced: "≠", extra: "+", missing: "−" };
  const says = { same: "The same step with the same outcome", differs: "The same step, with a different result", replaced: "A different step in the same place", extra: "Only this run has this step", missing: `Only ${other} has this step` };
  const unfolded = new Set();
  const folds = { same: "that are the same in both runs", extra: "that only this run has", missing: `that only ${other} has` };
  // `at` is the row the keyboard is on, which the new list must give back: the old one is thrown away.
  const draw = (at) => {
    const out = [];
    for (let i = 0; i < rows.length; i++) {
      const parting = split && i === split.row;
      if (parting) out.push(h("div", { class: "split" }, "The runs part here"));
      // A long stretch of one kind folds down to its first and last two rows. The row where the runs part always shows.
      let end = i + 1;
      while (!parting && folds[rows[i].kind] && end < rows.length && rows[end].kind === rows[i].kind && !(split && end === split.row)) end++;
      if (end - i > 8 && !unfolded.has(i)) {
        const start = i;
        out.push(line(i), line(i + 1), h("button", { class: "fold", type: "button", onclick: () => { unfolded.add(start); draw(start + 2); } }, `Show ${end - i - 4} more steps ${folds[rows[i].kind]}`), line(end - 2), line(end - 1));
      } else {
        for (let n = i; n < end; n++) out.push(line(n));
      }
      i = end - 1;
    }
    list.replaceChildren(...out.flat());
    if (at != null) list.querySelector(`[data-row="${at}"]`)?.focus({ preventScroll: true });
  };
  const line = (at) => {
    const row = rows[at], x = row.a != null ? mine.steps[row.a] : null, y = row.b != null ? theirs.steps[row.b] : null;
    const first = split && at === split.row, differs = row.kind !== "same";
    const el = pressable(h("div", { class: `cmp-row${first ? " first" : ""}${open.has(at) ? " open" : ""}`, "data-row": at, "aria-expanded": String(open.has(at)), title: says[row.kind], onclick: () => { open.has(at) ? open.delete(at) : open.add(at); draw(at); } },
      compareStep(x, differs ? (first ? "off" : "drift") : "", longest),
      h("div", { class: "join" }, h("i", { class: differs ? (first ? "d" : "w") : "" }, mark[row.kind])),
      compareStep(y, differs ? "ref" : "", longest)));
    return open.has(at) ? [el, h("div", { class: "cmp-detail" }, compareDetail(x, "This run"), h("div", null), compareDetail(y, theirs.healthy ? "Healthy run" : "Other run"))] : [el];
  };
  draw();
  const head = (label, summary, steps) => h("div", null, statusDot(summary), h("b", null, label), h("span", { class: "tag" }, outcomeWord(summary)), h("span", { class: "meta" }, `${several(steps.length, "step", "steps")} · ${fmt.ago(summary.start_ms)}`), h("a", { href: `#/traces/${summary.trace_id}`, title: summary.trace_id }, "Open run"));
  return [
    crumbs, verdict,
    h("div", { class: "facts four" },
      compareDelta("Cost", t.cost, b.cost, fmt.usd, !((t.unpriced && !t.cost) || (b.unpriced && !b.cost))),
      compareDelta("Duration", t.duration_ms, b.duration_ms, fmt.ms),
      compareDelta("Tokens in and out", t.input_tokens + t.output_tokens, b.input_tokens + b.output_tokens, fmt.count),
      compareDelta("Model and tool calls", t.llm_calls + t.tool_calls, b.llm_calls + b.tool_calls, (n) => String(Math.round(n)))),
    h("div", { class: "card" },
      h("header", null, h("h2", null, "Step by step"), h("div", { class: "legend" }, h("span", null, h("i", { style: "background:var(--accent)" }), "Model"), h("span", null, h("i", { style: "background:var(--tool)" }), "Tool"), h("span", null, `${data.same} of ${rows.length} rows the same`))),
      h("div", { class: "cmp-head" }, head("This run", t, mine.steps), h("div", null), head(theirs.healthy ? "Healthy run" : "Other run", b, theirs.steps)),
      list),
    data.notes.length > 0 && h("ul", { class: "notes" }, data.notes.map((note) => h("li", null, note))),
  ];
}

// Marks an issue resolved, or open again. What goes wrong is put into `failed`.
async function settle(issue, button, failed) {
  // Marked busy and not disabled, which would take the keyboard's focus off it.
  if (button.getAttribute("aria-disabled")) return;
  button.setAttribute("aria-disabled", "true");
  try {
    const response = await reach("/api/issues/resolve", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ fingerprint: issue.fingerprint, resolved: !issue.resolved }) });
    if (!response.ok) throw new Error((await response.json().catch(() => ({}))).error || `${response.status} from the server`);
    render();
    refreshMeta(); // the sidebar counts the open issues of every agent
  } catch (error) {
    button.removeAttribute("aria-disabled");
    failed.replaceChildren(h("div", { class: "note err", role: "alert", style: "margin-bottom:12px" }, h("b", null, `Could not ${issue.resolved ? "reopen" : "mark as resolved"}: ${issue.title}`), `${error.message}. Nothing was changed.`));
  }
}

async function issues() {
  const data = await api("issues", { status: state.tab, service: state.service });
  const colour = (severity) => css(severity >= 3 ? "--bad" : severity === 2 ? "--warn" : "--ink-3");
  // A change that did not go through is said so, in place: the list must not look as if it had.
  const failed = h("div");
  const act = (issue, button) => settle(issue, button, failed);
  // Narrows the list as it is typed, without asking the server again. What is typed stays through a live redraw.
  const rows = new Map();
  const none = h("div", { hidden: true }, empty("No issue matches", "Nothing in this list has that in its title, error or agent."));
  const narrow = () => {
    const words = state.seek.trim().toLowerCase();
    for (const [issue, row] of rows) row.hidden = !`${issue.title} ${issue.detail} ${issue.service} ${severityWord[issue.severity]}`.toLowerCase().includes(words);
    none.hidden = !rows.size || [...rows.values()].some((row) => !row.hidden);
  };
  const seek = h("input", { type: "search", placeholder: "Filter by title, error or agent", "aria-label": "Filter issues", value: state.seek });
  seek.addEventListener("input", () => { state.seek = seek.value; narrow(); });
  queueMicrotask(narrow);
  return [failed, h("div", { class: "card" },
    h("div", { class: "tabs" }, [["open", "Open", data.open], ["resolved", "Resolved", data.resolved]].map(([key, label, count]) => h("button", { class: state.tab === key ? "on" : "", "aria-pressed": String(state.tab === key), onclick: () => { state.tab = key; render(); } }, label, h("span", null, count))), (data.issues.length > 5 || state.seek) && seek),
    data.issues.length ? [none, data.issues.map((issue) => { const row = h("div", { class: "issue" },
      h("div", { style: "min-width:0" },
        h("h3", null, h("i", { class: `dot s${issue.severity}` }), h("span", null, issue.title)),
        h("p", null, issue.detail),
        h("div", { class: "meta" }, h("span", { class: `tag s${issue.severity}` }, severityWord[issue.severity]), h("span", null, issue.service), h("span", { class: "num" }, `${fmt.count(issue.count)} ${issue.count === 1 ? "run" : "runs"}`), h("span", null, `first ${fmt.ago(issue.first_seen_ms)}`), h("span", null, `last ${fmt.ago(issue.last_seen_ms)}`),
          h("a", { href: `#/traces/issue=${encodeURIComponent(issue.fingerprint)}` }, "See the runs"), issue.samples[0] && h("a", { href: `#/traces/${issue.samples[0]}` }, "Open the latest"), issue.samples[0] && h("a", { href: `#/compare/${issue.samples[0]}` }, "Where did it go wrong?"))),
      trend(issue.trend, colour(issue.severity)),
      h("button", { class: "btn", type: "button", "data-key": issue.fingerprint, onclick: (event) => act(issue, event.currentTarget) }, issue.resolved ? "Reopen" : "Mark resolved")); rows.set(issue, row); return row; })]
      : empty(state.tab === "open" ? "No open issues" : "Nothing resolved yet", state.tab === "open" ? "Vigil has not found a problem in the runs it holds." : "Issues you mark resolved are listed here, and reopen by themselves if they happen again."))];
}

async function models() {
  const data = await api("overview", { range: state.range, service: state.service });
  if (!data.models.length) return [empty("No model calls in this period", "")];
  const total = data.models.reduce((sum, m) => sum + m.cost, 0) || 1;
  return [h("div", { class: "card" }, h("table", null,
    h("thead", null, h("tr", null, h("th", null, "Model"), h("th", { class: "r" }, "Calls"), h("th", { class: "r" }, "Failed"), h("th", { class: "r" }, "Tokens in"), h("th", { class: "r" }, "Tokens out"), h("th", { class: "r" }, "Typical"), h("th", { class: "r" }, "Slowest 5%"), h("th", { class: "r" }, "Per call"), h("th", { class: "r", style: "width:22%" }, "Spend"))),
    h("tbody", null, data.models.sort((a, b) => b.cost - a.cost).map((m) => h("tr", null,
      h("td", { style: "font-weight:550" }, h("a", { class: "through", href: `#/traces?model=${encodeURIComponent(m.model)}`, title: "See the runs that called this model" }, m.model)), h("td", { class: "r num" }, fmt.count(m.calls)), h("td", { class: "r num" }, fmt.pct(m.errors / m.calls)), h("td", { class: "r num" }, fmt.count(m.tokens_in)), h("td", { class: "r num" }, fmt.count(m.tokens_out)),
      h("td", { class: "r num" }, fmt.ms(m.p50_ms)), h("td", { class: "r num" }, fmt.ms(m.p95_ms)), h("td", { class: "r num" }, m.priced ? fmt.usd(m.cost / m.calls) : "—"),
      h("td", { class: "r" }, h("div", { class: "share" }, h("i", { style: `width:${Math.max(2, (m.cost / total) * 100)}%` }), h("span", { class: "num" }, m.priced ? fmt.usd(m.cost) : "no price")))))))),
    h("div", { class: "card", style: "margin-top:14px" }, h("table", null,
      h("thead", null, h("tr", null, h("th", null, "Agent"), h("th", { class: "r" }, "Runs"), h("th", { class: "r" }, "Failed"), h("th", { class: "r" }, "Problems"), h("th", { class: "r" }, "Typical run"), h("th", { class: "r" }, "Slowest 5%"), h("th", { class: "r" }, "Per run"), h("th", { class: "r", style: "width:22%" }, "Spend"))),
      h("tbody", null, data.services.sort((a, b) => b.cost - a.cost).map((r) => h("tr", null,
        h("td", { style: "font-weight:550" }, r.service), h("td", { class: "r num" }, fmt.count(r.traces)), h("td", { class: "r num" }, fmt.pct(r.errors / r.traces)), h("td", { class: "r num" }, fmt.pct(r.flagged / r.traces)),
        h("td", { class: "r num" }, fmt.ms(r.p50_ms)), h("td", { class: "r num" }, fmt.ms(r.p95_ms)), h("td", { class: "r num" }, fmt.usd(r.cost / r.traces)),
        h("td", { class: "r" }, h("div", { class: "share" }, h("i", { style: `width:${Math.max(2, (r.cost / total) * 100)}%` }), h("span", { class: "num" }, fmt.usd(r.cost))))))))),
    h("p", { style: "color:var(--ink-3);font-size:12.5px;margin-top:12px" }, "Costs use Vigil's price table. Models it has no price for are shown without a cost, never with a guess. ", h("a", { href: "#/admin", style: "color:var(--accent);font-weight:600" }, "Change prices on the Admin page"), ".")];
}

// ---------- admin ----------
// Settings that change how Vigil behaves. Every section saves by itself, so an edit in one is not lost when another is saved.
const adminUi = { key: sessionStorage.getItem("vigil-admin-key") || "", timer: 0 };
function useAdminKey(key) {
  adminUi.key = key;
  if (key) sessionStorage.setItem("vigil-admin-key", key); else sessionStorage.removeItem("vigil-admin-key");
}
async function adminCall(method, path, body) {
  const headers = { "x-vigil-page": "1" }; // what tells this page from another that made the browser send its cookie
  if (adminUi.key) headers.authorization = `Bearer ${adminUi.key}`;
  if (body !== undefined) headers["content-type"] = "application/json";
  const response = await reach(`/api/admin/${path}`, { method, headers, body: body === undefined ? undefined : JSON.stringify(body) });
  const data = await response.json().catch(() => ({}));
  if (!response.ok) throw Object.assign(new Error(data.error || `${response.status} from the server`), { status: response.status });
  return data;
}
const whole = (n) => Math.round(n).toLocaleString("en-US");
const uptime = (sec) => sec < 60 ? `${sec}s` : sec < 3600 ? `${Math.floor(sec / 60)}m ${sec % 60}s` : sec < 86400 ? `${Math.floor(sec / 3600)}h ${Math.floor((sec % 3600) / 60)}m` : `${Math.floor(sec / 86400)}d ${Math.floor((sec % 86400) / 3600)}h`;
const note = (kind, ...content) => h("div", { class: `note ${kind}`, role: kind === "err" ? "alert" : "status" }, ...content);
const field = (label, control, hint) => h("label", { class: "field" }, h("span", null, label), h("div", { class: "control" }, control), hint && h("small", null, hint));
const numberBox = (value, props) => h("input", { type: "number", inputmode: "decimal", value: value == null ? "" : String(value), ...props });
// Runs `work` while the button is disabled, and puts whatever goes wrong into `out` in words.
async function during(button, out, work) {
  const held = document.activeElement === button;
  button.disabled = true;
  try { await work(); } catch (error) { out.replaceChildren(note("err", error.message)); } finally {
    button.disabled = false;
    // Disabling a button takes the keyboard off it. It goes back, unless it has been moved elsewhere meanwhile.
    if (held && document.activeElement === document.body) button.focus({ preventScroll: true });
  }
}
// A button for something that cannot be undone: the first press asks, the second within a few seconds does it. The second
// half of a double-click comes before anyone can have read the question, and does not count.
function twice(label, sure, act, cls = "btn") {
  const button = h("button", { class: cls, type: "button" }, label);
  let armed = 0, asked = 0;
  button.addEventListener("click", () => {
    if (armed && Date.now() - asked < 500) return;
    if (armed) { clearTimeout(armed); armed = 0; button.textContent = label; button.classList.remove("danger"); return void act(button); }
    button.textContent = sure; button.classList.add("danger"); asked = Date.now();
    armed = setTimeout(() => { armed = 0; button.textContent = label; button.classList.remove("danger"); }, 4000);
  });
  return button;
}
function removalText(removal, verb) {
  if (!removal.runs) return `No runs ${verb}.`;
  const agents = Object.entries(removal.agents).sort((a, b) => b[1] - a[1]).map(([name, count]) => `${name} ${whole(count)}`).join(" · ");
  return `${several(removal.runs, "run", "runs")} (${several(removal.spans, "step", "steps")}) ${verb}, started between ${fmt.clock(removal.oldest_ms, true)} and ${fmt.clock(removal.newest_ms, true)}: ${agents}. ${several(removal.runs_left, "run", "runs")} would be left.`;
}

function adminLock(message) {
  const key = h("input", { type: "password", placeholder: "Admin key", "aria-label": "Admin key", autocomplete: "off", spellcheck: "false" });
  const unlock = () => { useAdminKey(key.value.trim()); render(); };
  key.addEventListener("keydown", (event) => { if (event.key === "Enter") unlock(); });
  return h("div", { class: "card verdict quiet lock" },
    h("div", { class: "eyebrow" }, "Admin key needed"),
    h("h2", null, "Enter your admin key to see and change the settings."),
    h("div", { class: "basis" }, h("p", null, "It is the key that was made for you on this page, or else the value of VIGIL_ADMIN_KEY on the server. It is kept for this browser tab only and sent with each admin request."),
      h("div", { class: "picker" }, key, h("button", { class: "btn primary", type: "button", onclick: unlock }, "Unlock"))),
    adminUi.key && note("err", message));
}

function adminStatus(state) {
  const st = state.status, intake = st.intake;
  return [
    h("div", { class: "facts flat" },
      h("div", null, h("label", null, "Version"), h("span", null, st.version), h("small", null, st.demo ? "simulated traffic on" : "live traffic only")),
      h("div", null, h("label", null, "Up for"), h("span", null, uptime(st.uptime_s)), h("small", null, `since ${fmt.clock(st.now_ms - st.uptime_s * 1000, true)}`)),
      h("div", null, h("label", null, "Ingest, last minute"), h("span", null, `${fmt.count(intake.spans_last_minute)} steps`), h("small", null, `in ${several(intake.batches_last_minute, "batch", "batches")}`)),
      h("div", null, h("label", null, "Storage"), h("span", null, fmt.bytes(st.disk_bytes)), h("small", null, `${several(st.segments, "log segment", "log segments")}`)),
      h("div", null, h("label", null, "Runs held"), h("span", null, fmt.count(st.runs)), h("small", null, `${fmt.count(st.spans)} steps`)),
      h("div", null, h("label", null, "Formats"), h("span", null, `v${st.settings_format} · v${st.log_format}`), h("small", null, "settings file · log file"))),
    h("dl", { class: "plain" },
      h("dt", null, "Data folder"), h("dd", { class: "num", title: st.data_dir }, st.data_dir),
      h("dt", null, "Loaded at start"), h("dd", null, `${several(st.recovered.spans, "step", "steps")} read back from the log` + (st.recovered.torn_bytes ? `, ${whole(st.recovered.torn_bytes)} bytes of an unfinished write dropped` : "") + (st.recovered.damaged_segments ? `, ${several(st.recovered.damaged_segments, "damaged segment", "damaged segments")} partly skipped` : "")),
      h("dt", null, "In memory"), h("dd", null, st.in_memory < st.runs ? `the steps of the ${several(st.in_memory, "run", "runs")} that reported last; those of older runs are read from the log when opened` : "the steps of every run held"),
      h("dt", null, "Taken in since start"), h("dd", null, `${several(intake.spans_total, "step", "steps")} in ${several(intake.batches_total, "batch", "batches")}`),
      h("dt", null, "Ingest refused"), h("dd", null, intake.refused_total ? `${several(intake.refused_total, "request", "requests")} with a missing or wrong key since start` : "none since start"),
      h("dt", null, "Admin access"), h("dd", null, state.access.admin_key ? [state.access.your_key ? `You are ${state.access.you}. ` : "You are using the key all admins share. ", adminUi.key && h("button", { class: "linkish", type: "button", onclick: () => { useAdminKey(""); render(); } }, "Lock this tab")] : `Open to this machine only. Make an admin key below, or set ${state.access.key_variable} on the server, to require one; Vigil will not listen on a network address before that.`)),
  ];
}

function diskMeter(state) {
  const r = state.retention, limit = r.limits.max_disk_mb * 1024 * 1024, share = Math.min(1, r.disk_bytes / limit);
  return [
    h("div", { class: "usage" }, h("i", { class: share > 0.9 ? "hot" : "", style: `width:${Math.max(0.5, share * 100)}%` })),
    h("div", { class: "usage-text" }, h("span", null, h("b", { class: "num" }, fmt.bytes(r.disk_bytes)), ` of ${whole(r.limits.max_disk_mb)} MB on disk in ${several(r.segments, "segment", "segments")}`),
      h("span", null, r.oldest_run_ms ? `${fmt.count(r.runs)} runs held, the oldest from ${fmt.ago(r.oldest_run_ms)}` : "no runs held")),
  ];
}

function adminRetention(state, apply, flash) {
  const lim = state.retention.limits, source = state.retention.source;
  const inDays = lim.max_age_hours != null && lim.max_age_hours % 24 === 0;
  const ageValue = numberBox(lim.max_age_hours == null ? 30 : inDays ? lim.max_age_hours / 24 : lim.max_age_hours, { min: 1, step: 1, "aria-label": "Age limit" });
  const ageUnit = h("select", { "aria-label": "Age limit unit" }, [["none", "No age limit"], ["hours", "hours"], ["days", "days"]].map(([value, label]) => h("option", { value, selected: value === (lim.max_age_hours == null ? "none" : inDays ? "days" : "hours") }, label)));
  const sync = () => { ageValue.disabled = ageUnit.value === "none"; };
  ageUnit.addEventListener("change", sync); sync();
  const runs = numberBox(lim.max_runs, { min: 1, step: 1 }), disk = numberBox(lim.max_disk_mb, { min: 1, step: 1 });
  const out = h("div", { class: "result" }, flash && note("ok", flash));
  const read = () => {
    const wanted = { max_age_hours: ageUnit.value === "none" ? null : Number(ageValue.value) * (ageUnit.value === "days" ? 24 : 1), max_runs: Number(runs.value), max_disk_mb: Number(disk.value) };
    for (const [name, value] of [["The age limit", wanted.max_age_hours ?? 1], ["The number of runs", wanted.max_runs], ["The log size", wanted.max_disk_mb]]) if (!Number.isInteger(value) || value < 1) throw new Error(`${name} must be a whole number, 1 or more.`);
    return wanted;
  };
  const preview = h("button", { class: "btn", type: "button", onclick: () => during(preview, out, async () => {
    const found = await adminCall("POST", "retention/preview", read());
    out.replaceChildren(note("info", h("b", null, "If saved now"), removalText(found.removal, "would be dropped"),
      found.segments_removed ? ` ${several(found.segments_removed, "log segment", "log segments")} (${fmt.bytes(found.bytes_removed)}) would be deleted from disk.` : " No log segment would be deleted yet."));
  }) }, "Preview");
  const save = h("button", { class: "btn primary", type: "button", onclick: () => during(save, out, async () => apply(await adminCall("PUT", "retention", read()), "retention", "Saved. These limits are in force now and after a restart.")) }, "Save");

  // Prune now: a one-off removal, previewed first.
  let mode = "older";
  const pruneValue = numberBox(7, { min: 1, step: 1, "aria-label": "Amount" });
  const pruneUnit = h("select", { "aria-label": "Unit" }, h("option", { value: "hours" }, "hours"), h("option", { value: "days", selected: true }, "days"));
  const pruneOut = h("div", { class: "result" });
  const spec = () => {
    const amount = Number(pruneValue.value);
    if (!Number.isInteger(amount) || amount < 1) throw new Error("Give a whole number, 1 or more.");
    return mode === "older" ? { older_than_hours: amount * (pruneUnit.value === "days" ? 24 : 1) } : { keep_newest: amount };
  };
  const modes = h("div", { class: "seg", role: "group", "aria-label": "What to remove" }, [["older", "Runs older than"], ["keep", "All but the newest"]].map(([value, label]) => h("button", { type: "button", class: value === mode ? "on" : "", "aria-pressed": String(value === mode), onclick: (event) => {
    mode = value; pruneUnit.hidden = mode !== "older"; runsWord.hidden = mode === "older"; pruneOut.replaceChildren();
    for (const button of event.currentTarget.parentNode.children) { button.classList.toggle("on", button === event.currentTarget); button.setAttribute("aria-pressed", String(button === event.currentTarget)); }
  } }, label)));
  const runsWord = h("span", { class: "unit", hidden: true }, "runs");
  const look = h("button", { class: "btn", type: "button", onclick: () => during(look, pruneOut, async () => {
    const wanted = spec(), found = await adminCall("POST", "prune/preview", wanted);
    const go = h("button", { class: "btn danger", type: "button", onclick: () => during(go, pruneOut, async () => {
      const done = await adminCall("POST", "prune", wanted);
      apply(done.state, "retention", null);
      document.getElementById("prune-result")?.replaceChildren(note("ok", done.removal.runs ? `Removed ${several(done.removal.runs, "run", "runs")} (${several(done.removal.spans, "step", "steps")}). ` : "No runs were over the line. ", `The log went from ${fmt.bytes(done.disk_before)} to ${fmt.bytes(done.disk_after)}.`));
    }) }, found.removal.runs ? `Remove ${several(found.removal.runs, "run", "runs")} for good` : "Rewrite the log anyway");
    pruneOut.replaceChildren(note("warn", h("b", null, "Preview"), removalText(found.removal, "would be removed for good"), ` The log, ${fmt.bytes(found.disk_bytes)} now, is rewritten to hold only the runs that are left. This cannot be undone.`, h("div", { class: "actions" }, go)));
  }) }, "Preview");
  pruneOut.id = "prune-result";
  return [
    h("div", { id: "admin-disk" }, diskMeter(state)),
    h("div", { class: "fields" },
      field("Keep runs for", [ageValue, ageUnit], "Runs that started longer ago are dropped."),
      field("Keep at most", [runs, h("span", { class: "unit" }, "runs")], source.max_runs === "saved" ? "The oldest go first." : "From --max-traces until saved here."),
      field("Let the log grow to", [disk, h("span", { class: "unit" }, "MB")], source.max_disk_mb === "saved" ? "The oldest segments are deleted past this." : "From --max-disk-mb until saved here.")),
    h("p", { class: "hint" }, `Runs over a limit are dropped at once, and with a segment go the runs that are only in it. Disk space comes back a segment (${Math.round(state.retention.segment_bytes / 1048576)} MB) at a time: a segment is deleted once everything in it is older than the age limit, or when the log passes its size limit. To free the space now, prune.`),
    h("div", { class: "actions" }, preview, save), out,
    h("div", { class: "subsection" }, h("h3", null, "Prune now"), h("p", { class: "hint" }, "Removes runs once and for good, without changing the limits above."),
      h("div", { class: "inline" }, modes, pruneValue, pruneUnit, runsWord, look), pruneOut),
  ];
}

function adminDetectors(state, apply, flash) {
  const d = state.detectors, draft = { ...d.limits }, inputs = new Map();
  const out = h("div", { class: "result" }, flash && note("ok", flash));
  const rows = d.list.map((detector) => {
    const on = h("input", { type: "checkbox", class: "switch", role: "switch", checked: draft[detector.switch], "aria-label": `${detector.name} detector` });
    const limit = detector.limit && numberBox(draft[detector.limit.field], { min: detector.limit.min, max: detector.limit.max, step: detector.limit.field === "cost_usd" ? "any" : 1, "aria-label": `${detector.name} limit` });
    const row = h("div", { class: "setting" + (draft[detector.switch] ? "" : " off") }, on,
      h("div", { class: "what" }, h("b", null, detector.name), h("span", null, detector.about)),
      limit ? h("div", { class: "control" }, limit, h("span", { class: "unit" }, detector.limit.unit)) : h("div", { class: "control quiet" }, "no limit to set"));
    on.addEventListener("change", () => row.classList.toggle("off", !on.checked));
    inputs.set(detector.id, { on, limit, detector });
    return row;
  });
  const read = () => {
    const wanted = { ...draft };
    for (const { on, limit, detector } of inputs.values()) {
      wanted[detector.switch] = on.checked;
      if (!limit) continue;
      const value = Number(limit.value);
      if (limit.value.trim() === "" || !Number.isFinite(value)) throw new Error(`${detector.name}: give a number.`);
      if (detector.limit.field !== "cost_usd" && !Number.isInteger(value)) throw new Error(`${detector.name}: the limit must be a whole number of ${detector.limit.unit}.`);
      wanted[detector.limit.field] = value;
    }
    return wanted;
  };
  const fill = (values) => { for (const { on, limit, detector } of inputs.values()) { on.checked = values[detector.switch]; on.dispatchEvent(new Event("change")); if (limit) limit.value = values[detector.limit.field]; } };
  const preview = h("button", { class: "btn", type: "button", onclick: () => during(preview, out, async () => {
    const found = await adminCall("POST", "detectors/preview", read());
    const change = (now, then) => now === then ? h("span", { class: "quiet" }, "no change") : h("b", { class: then > now ? "rise" : "ebb" }, `${then > now ? "+" : "−"}${whole(Math.abs(then - now))}`);
    const runLinks = (ids) => ids.map((id) => h("a", { class: "num", href: `#/traces/${id}` }, id.slice(0, 8)));
    out.replaceChildren(h("div", { class: "preview" },
      h("header", null, h("b", null, `What this would have flagged in the last ${found.hours} hours`), h("span", null, `${several(found.runs, "run", "runs")} held from that time, judged again with these settings. Nothing is saved yet.`)),
      h("table", { class: "small" },
        h("thead", null, h("tr", null, h("th", null, "Detector"), h("th", { class: "r" }, "Runs flagged now"), h("th", { class: "r" }, "With these settings"), h("th", { class: "r" }, "Change"))),
        h("tbody", null, found.detectors.map((row) => h("tr", null, h("td", null, d.list.find((x) => x.id === row.id).name), h("td", { class: "r num" }, whole(row.now)), h("td", { class: "r num" }, whole(row.proposed)), h("td", { class: "r num" }, change(row.now, row.proposed)))),
          h("tr", { class: "total" }, h("td", null, "Runs with a warning or worse"), h("td", { class: "r num" }, whole(found.flagged_now)), h("td", { class: "r num" }, whole(found.flagged_proposed)), h("td", { class: "r num" }, change(found.flagged_now, found.flagged_proposed))))),
      found.newly_flagged.length > 0 && h("p", { class: "samples" }, "Would be flagged for the first time: ", runLinks(found.newly_flagged)),
      found.no_longer_flagged.length > 0 && h("p", { class: "samples" }, "Would no longer be flagged: ", runLinks(found.no_longer_flagged))));
  }) }, "Preview the last 24 hours");
  const save = h("button", { class: "btn primary", type: "button", onclick: () => during(save, out, async () => apply(await adminCall("PUT", "detectors", read()), "detectors", "Saved. Every run held was judged again with these settings, and new runs will be too.")) }, "Save");
  const defaults = h("button", { class: "btn", type: "button", onclick: () => { fill(d.defaults); out.replaceChildren(note("info", "The defaults are filled in above. Preview or save to apply them.")); } }, "Fill in the defaults");
  return [h("div", { class: "settings" }, rows), h("div", { class: "actions" }, preview, save, defaults), out];
}

function adminAlerts(state, apply, flash) {
  const a = state.alerts;
  const out = h("div", { class: "result" }, flash && note("ok", flash));
  const url = h("input", { type: "text", inputmode: "url", value: a.url || "", placeholder: "https://hooks.example.com/alerts", spellcheck: "false", autocomplete: "off", "aria-label": "Address new critical issues are sent to" });
  const save = h("button", { class: "btn primary", type: "button", onclick: () => during(save, out, async () => {
    if (!url.value.trim()) throw new Error(a.url ? "Give an address, or press Turn off." : "Give the address to send to.");
    apply(await adminCall("PUT", "alerts", { url: url.value.trim() }), "alerts", "Saved. New critical issues will be sent there from now on. Send a test to see that it arrives.");
  }) }, a.url ? "Save" : "Turn on");
  url.addEventListener("keydown", (event) => { if (event.key === "Enter") save.click(); });
  const test = h("button", { class: "btn", type: "button", onclick: () => during(test, out, async () => {
    await adminCall("POST", "alerts/test");
    out.replaceChildren(note("ok", "The test message was accepted."));
  }) }, "Send a test");
  const off = twice("Turn off", "Press again to turn off", (button) => during(button, out, async () => apply(await adminCall("DELETE", "alerts"), "alerts", "Alerts are off. Nothing is sent any more.")));
  return [
    h("p", { class: "hint" }, "When a critical issue appears that was not open before, Vigil posts it as JSON to this address, once, after it has stood for ten seconds. It sends the issue's title, agent, error and run id to that address and nothing anywhere else. ", a.url ? "" : "Alerts are off until you give one."),
    h("div", { class: "inline grow" }, url, save, a.url && test, a.url && off), out,
    a.url && h("div", { id: "admin-alerts" }, alertStatus(state)),
  ];
}
function alertStatus(state) {
  const { last, waiting } = state.alerts;
  const held = waiting ? ` ${several(waiting, "issue is", "issues are")} waiting to be sent.` : "";
  if (!last) return [h("p", { class: "hint" }, "Nothing has been sent since the server started or the address was set.", held)];
  if (last.error) return [note("err", h("b", null, `The last alert did not get through, ${fmt.ago(last.at_ms)}`), `${last.error}. It is tried again, less and less often, for as long as the issue is open.`)];
  return [h("p", { class: "hint" }, `Last sent ${fmt.ago(last.at_ms)}: ${several(last.issues, "issue", "issues")}.`, held)];
}

function adminPrices(state, apply, flash) {
  const p = state.prices;
  const rows = p.table.map((row) => ({ ...row }));
  const out = h("div", { class: "result" }, flash && note("ok", flash));
  const body = h("tbody");
  const originWord = { "built-in": "built in", changed: "changed", added: "added", new: "new" };
  const money = (row, name, label, placeholder) => { const box = numberBox(row[name], { min: 0, step: "any", placeholder, "aria-label": `${label} price` }); box.addEventListener("input", () => { row[name] = box.value; }); return box; };
  const draw = (focus) => {
    body.replaceChildren(...rows.map((row, index) => {
      const prefix = h("input", { type: "text", class: "num", value: row.prefix, spellcheck: "false", placeholder: "model name or prefix", "aria-label": "Model prefix" });
      prefix.addEventListener("input", () => { row.prefix = prefix.value; });
      if (focus === index) queueMicrotask(() => prefix.value ? prefix.closest("tr").querySelector('input[type="number"]').focus() : prefix.focus());
      return h("tr", null, h("td", null, prefix), h("td", { class: "r" }, money(row, "input", "Input")), h("td", { class: "r" }, money(row, "output", "Output")), h("td", { class: "r" }, money(row, "cache_read", "Cached input", "10% of input")), h("td", { class: "r" }, money(row, "cache_write", "Cache write", "125% of input")),
        h("td", null, h("span", { class: `tag ${row.origin === "built-in" ? "" : "s2"}` }, originWord[row.origin])),
        h("td", { class: "r" }, h("button", { class: "linkish", type: "button", "aria-label": `Remove ${row.prefix || "this row"}`, onclick: () => { rows.splice(index, 1); draw(); } }, "Remove")));
    }));
  };
  const add = (prefix = "") => { rows.push({ prefix, input: "", output: "", cache_read: null, cache_write: null, origin: "new" }); draw(rows.length - 1); };
  const read = () => rows.map((row) => {
    const prefix = String(row.prefix).trim();
    const amount = (value, what) => { const n = Number(value); if (String(value ?? "").trim() === "" || !Number.isFinite(n) || n < 0) throw new Error(`${prefix || "A row"}: give the ${what} price as a number, 0 or more.`); return n; };
    if (!prefix) throw new Error("Every row needs a model name or prefix.");
    const price = { prefix, input: amount(row.input, "input"), output: amount(row.output, "output") };
    if (row.cache_read != null && String(row.cache_read).trim() !== "") price.cache_read = amount(row.cache_read, "cached input");
    if (row.cache_write != null && String(row.cache_write).trim() !== "") price.cache_write = amount(row.cache_write, "cache write");
    return price;
  });
  draw();
  const save = h("button", { class: "btn primary", type: "button", onclick: () => during(save, out, async () => apply(await adminCall("PUT", "prices", { prices: read() }), "prices", "Saved. Every run held was priced again from this table.")) }, "Save prices");
  const reset = twice("Reset to the built-in table", "Press again to reset", (button) => during(button, out, async () => apply(await adminCall("DELETE", "prices"), "prices", "Back to the built-in table. Every run held was priced again.")));
  return [
    h("p", { class: "hint" }, "US dollars per million tokens. A model is priced by the longest prefix its name starts with; a model no row matches is shown as unpriced, never guessed. ", p.custom ? "This table is saved as prices.json in the data folder." : "This is the built-in table."),
    p.unpriced.length > 0 && note("warn", h("b", null, "Seen in traffic without a price"), h("div", { class: "unpriced" }, p.unpriced.map((m) => h("div", null, h("span", { class: "num" }, m.model), h("span", { class: "quiet" }, `${several(m.calls, "call", "calls")} · ${fmt.count(m.tokens_in)} tokens in · ${fmt.count(m.tokens_out)} out`), h("button", { class: "btn", type: "button", onclick: () => add(m.model) }, "Add a price"))))),
    h("div", { class: "scroll" }, h("table", { class: "small prices" }, h("thead", null, h("tr", null, h("th", null, "Model name starts with"), h("th", { class: "r" }, "Input"), h("th", { class: "r" }, "Output"), h("th", { class: "r" }, "Cached input"), h("th", { class: "r" }, "Cache write"), h("th", null, ""), h("th", null, ""))), body)),
    h("div", { class: "actions" }, h("button", { class: "btn", type: "button", onclick: () => add() }, "Add a model"), save, p.custom && reset), out,
  ];
}

// What is shown once when a key has been made: the key, a button that copies it, and what to do with it.
function newKey(made, ...advice) {
  const secret = h("code", { class: "secret num", tabindex: 0 }, made.key);
  const copy = h("button", { class: "btn", type: "button", onclick: async () => { try { await navigator.clipboard.writeText(made.key); copy.textContent = "Copied"; } catch { getSelection().selectAllChildren(secret); copy.textContent = "Selected: copy it now"; } } }, "Copy");
  return h("div", { class: "note ok keybox", role: "status" }, h("b", null, `Key for ${made.name}`), h("div", { class: "inline" }, secret, copy),
    h("span", null, "This is the only time the key is shown. Vigil keeps a hash of it, not the key. "), advice);
}
function keyTable(keys, prefix, you, revoke) {
  return h("div", { class: "scroll" }, h("table", { class: "small" }, h("thead", null, h("tr", null, h("th", null, "Name"), h("th", null, "Key"), h("th", null, "Created"), h("th", null, "Last used"), h("th", null, ""))),
    h("tbody", null, keys.map((key) => h("tr", null, h("td", { style: "font-weight:550" }, key.name, key.id === you && h("span", { class: "tag", style: "margin-left:8px" }, "you")), h("td", { class: "num" }, `${prefix}…${key.hint}`), h("td", { title: fmt.clock(key.created_ms, true) }, fmt.ago(key.created_ms)), h("td", null, key.last_used_ms ? fmt.ago(key.last_used_ms) : "not since start"),
      h("td", { class: "r" }, twice("Revoke", "Press again to revoke", (button) => revoke(key, button), "linkish")))))));
}

function adminPeople(state, apply, flash) {
  const access = state.access;
  const out = h("div", { class: "result" }, flash);
  const name = h("input", { type: "text", placeholder: "Whose key this will be, e.g. Ada Obi", maxlength: 60, "aria-label": "Name of the person" });
  const create = h("button", { class: "btn primary", type: "button", onclick: () => during(create, out, async () => {
    if (!name.value.trim()) throw new Error("Give the person's name: it is what the audit trail will say.");
    const made = await adminCall("POST", "people", { name: name.value.trim() });
    // From the first key on this page asks for one, so the tab it was made in goes on with that.
    const first = !access.admin_key;
    if (first) useAdminKey(made.key);
    apply(first ? await adminCall("GET", "state") : made.state, "people", newKey(made, h("span", null, `${first ? "This page asks for an admin key from now on, and this tab is using the new one. " : ""}It opens the Admin page, and where a read key is required it signs in to the dashboard too.`)));
  }) }, "Create key");
  name.addEventListener("keydown", (event) => { if (event.key === "Enter") create.click(); });
  const revoke = (key, button) => during(button, out, async () => {
    const next = await adminCall("DELETE", `people/${key.id}`);
    if (key.id === access.your_key) { useAdminKey(""); return render(); }
    apply(next, "people", note("ok", `Revoked ${key.name}'s key. It is refused from now on, and whoever signed in with it is signed out.`));
  });
  return [
    !access.admin_key ? note("warn", h("b", null, "The audit trail cannot say who made a change"), "Anyone using this machine can change the settings without a key. Give each person a key of their own; from the first one on, this page asks for a key.")
      : access.shared_key ? h("p", { class: "hint" }, "Each change is listed in the audit trail under the name on the key it was made with. The value of VIGIL_ADMIN_KEY works too, but is listed as the shared admin key, whoever used it.")
        : h("p", { class: "hint" }, "Each change is listed in the audit trail under the name on the key it was made with. If every key is lost, start Vigil with VIGIL_ADMIN_KEY set and make new ones."),
    access.people.length > 0 && keyTable(access.people, "vga_", access.your_key, revoke),
    h("div", { class: "inline grow" }, name, create), out,
  ];
}

function adminKeys(state, apply, flash) {
  const ingest = state.ingest;
  const out = h("div", { class: "result" }, flash);
  const name = h("input", { type: "text", placeholder: "What will use this key, e.g. production exporter", maxlength: 60, "aria-label": "Name for the new key" });
  const create = h("button", { class: "btn primary", type: "button", onclick: () => during(create, out, async () => {
    if (!name.value.trim()) throw new Error("Give the key a name, so you can tell it from the others later.");
    const made = await adminCall("POST", "keys", { name: name.value.trim() });
    apply(made.state, "keys", newKey(made, h("span", null, "Send it as "), h("code", null, "Authorization: Bearer <key>"), h("span", null, " or "), h("code", null, "x-vigil-key: <key>"), h("span", null, ".")));
  }) }, "Create key");
  name.addEventListener("keydown", (event) => { if (event.key === "Enter") create.click(); });
  return [
    ingest.open
      ? note("warn", h("b", null, "Ingest is open"), "No ingest key exists, so anyone who can reach this server can send traces. Create a key and ingest will require one from then on.")
      : note("info", h("b", null, "Ingest requires a key"), ingest.keys.length ? `Every export, over HTTP or gRPC, must carry ${ingest.keys.length === 1 ? "the key" : `one of the ${ingest.keys.length} keys`} below` + (ingest.flag_key ? ", or the key the server was started with." : ".") : "Every export, over HTTP or gRPC, must carry the key the server was started with (--key or VIGIL_INGEST_KEY). Keys created here work beside it."),
    ingest.keys.length > 0 && keyTable(ingest.keys, "vgl_", null, (key, button) => during(button, out, async () => apply(await adminCall("DELETE", `keys/${key.id}`), "keys", note("ok", `Revoked ${key.name}. Requests that carry it are refused from now on.`)))),
    h("div", { class: "inline grow" }, name, create), out,
  ];
}

function adminAudit(state) {
  const words = { "detectors.update": "Detectors changed", "retention.update": "Retention changed", "retention.prune": "Pruned", "prices.update": "Prices changed", "prices.reset": "Prices reset", "alerts.update": "Alerts changed", "key.create": "Ingest key created", "key.revoke": "Ingest key revoked", "admin.create": "Admin key created", "admin.revoke": "Admin key revoked" };
  if (!state.audit.length) return [h("div", { class: "empty" }, h("b", null, "No changes yet"), "Every change made on this page is listed here, and kept in audit.jsonl in the data folder.")];
  return [h("div", { class: "scroll" }, h("table", { class: "small audit" }, h("thead", null, h("tr", null, h("th", null, "When"), h("th", null, "Who"), h("th", null, "Change"), h("th", null, "Detail"))),
    h("tbody", null, state.audit.map((entry) => h("tr", null, h("td", { class: "num", title: new Date(entry.at_ms).toISOString() }, fmt.clock(entry.at_ms, true)), h("td", { class: entry.by ? "who" : "who quiet", title: entry.by ? null : "No admin key was asked for" }, entry.by || "not recorded"), h("td", { style: "font-weight:550" }, words[entry.action] || entry.action), h("td", { class: "wrap" }, entry.detail))))))];
}

async function admin() {
  clearInterval(adminUi.timer);
  let state;
  try { state = await adminCall("GET", "state"); } catch (error) {
    if (error.status === 401) return [adminLock(error.message)];
    if (error.status === 403) return [empty("The admin page cannot be used from this address", error.message)];
    throw error;
  }
  const parts = {};
  // Redraws the sections a change touched, with what the server now says. The others keep whatever is being typed in them.
  const apply = (next, name, flash) => { state = next; for (const part of new Set(["status", "audit", name])) parts[part].draw(next, part === name ? flash : null); refreshMeta(); };
  const section = (key, title, sub, build) => {
    const body = h("div", { class: "body" });
    const draw = (now, flash) => body.replaceChildren(...[build(now, apply, flash)].flat(Infinity).filter(Boolean));
    parts[key] = { draw, body };
    draw(state);
    return h("section", { class: "card admin-card", "aria-label": title }, h("header", null, h("h2", null, title), h("small", null, sub)), body);
  };
  const nodes = [
    section("status", "Status", "refreshed every few seconds", adminStatus),
    section("retention", "Retention", "how long and how much is kept", adminRetention),
    section("detectors", "Detectors", "what counts as a problem", adminDetectors),
    section("alerts", "Alerts", "who hears of a new critical issue", adminAlerts),
    section("prices", "Model prices", "what a model call costs", adminPrices),
    section("keys", "Ingest keys", "who may send traces", adminKeys),
    section("people", "Admin keys", "who may change these settings", adminPeople),
    section("audit", "Audit trail", "who changed what, the latest 50", adminAudit),
  ];
  adminUi.timer = setInterval(async () => {
    if (!parts.status.body.isConnected) return clearInterval(adminUi.timer);
    if (document.hidden) return;
    try { const now = await adminCall("GET", "state"); parts.status.draw(now); parts.audit.draw(now); document.getElementById("admin-disk")?.replaceChildren(...diskMeter(now)); document.getElementById("admin-alerts")?.replaceChildren(...alertStatus(now)); } catch { /* the live indicator already says the server is away */ }
  }, 5000);
  return [h("div", { class: "stack admin" }, nodes)];
}

// ---------- shell ----------
const pages = { overview: ["Overview", overview], traces: ["Runs", traces], issues: ["Issues", issues], models: ["Models", models], admin: ["Admin", admin] };
let drawing = 0, drawn = false;
// A redraw replaces everything on the page. Whoever is on it with the keyboard is put back on the same control, and what
// they have typed but not yet searched for stays in the box.
function keepFocus(was, quiet) {
  const key = (el) => el.dataset.key || el.getAttribute("href") || el.getAttribute("aria-label") || el.textContent;
  const like = () => [...view.querySelectorAll(was.tagName)], same = (el) => key(el) === key(was), alike = (el) => el.textContent === was.textContent;
  const at = like().filter(same).indexOf(was), place = like().filter(alike).indexOf(was);
  return () => {
    // Gone, because pressing it moved its row to another list: the one now in its place. Never on a live redraw, where
    // the next press would land on a row nobody chose.
    const next = like().filter(same)[at] || (!quiet && was.tagName === "BUTTON" && like().filter(alike).slice(0, place + 1).pop());
    if (!next) return;
    next.focus({ preventScroll: true });
    if (was.type === "search" && ["traces", "issues"].includes(state.page)) { next.value = was.value; next.setSelectionRange(was.selectionStart, was.selectionEnd); }
  };
}
async function render(quiet) {
  const ticket = ++drawing;
  const [title, page] = pages[state.page] || pages.overview;
  const detail = state.page === "traces" && state.arg && !state.arg.startsWith("issue=");
  const comparing = state.page === "compare" && state.arg;
  if (!detail && !comparing && !state.arg.startsWith("issue=")) document.getElementById("title").textContent = title;
  document.body.dataset.page = detail ? "run" : comparing ? "compare" : state.arg.startsWith("issue=") ? "issue" : pages[state.page] ? state.page : "overview";
  for (const link of document.querySelectorAll("#nav a")) { const on = link.dataset.page === (comparing ? "traces" : state.arg.startsWith("issue=") ? "issues" : pages[state.page] ? state.page : "overview"); link.classList.toggle("on", on); on ? (link.setAttribute("aria-current", "page"), follow(link)) : link.removeAttribute("aria-current"); }
  try {
    const nodes = detail ? await traceDetail(state.arg) : comparing ? await comparison(state.arg) : await page();
    if (ticket !== drawing) return;
    const refocus = view.contains(document.activeElement) ? keepFocus(document.activeElement, quiet) : null;
    const top = scrollY;
    view.replaceChildren(...nodes.flat(Infinity).filter(Boolean));
    refocus?.();
    if (!quiet) view.classList.remove("fade"), void view.offsetWidth, view.classList.add("fade");
    scrollTo(0, quiet ? top : scrollY);
    // The tab and the history entry are named after the page, so several Vigil tabs can be told apart.
    document.title = `${document.getElementById("title").textContent} · Vigil`;
    drawn = true;
  } catch (error) {
    // A live redraw that fails leaves the page as it was: figures a few seconds old are worth more than an error.
    if (ticket !== drawing || (quiet && drawn)) return;
    drawn = false;
    view.replaceChildren(h("div", { role: "alert" }, empty("Could not load this page", `${error.message}.${error.away ? " The page comes back by itself once the server answers." : ""}`), h("div", { style: "text-align:center" }, h("button", { class: "btn", type: "button", onclick: () => render() }, "Try again"))));
  }
}
// On a phone the pages are a strip that is wider than the screen: the one that is open is brought into it.
function follow(link) {
  const side = document.querySelector(".side");
  if (side.scrollWidth > side.clientWidth) side.scrollTo({ left: link.offsetLeft - (side.clientWidth - link.offsetWidth) / 2 });
}
function go(page, arg = "") { location.hash = `#/${page}${arg ? "/" + arg : ""}`; }
function route() {
  const [path, query = ""] = location.hash.split("?");
  const [, page = "overview", ...rest] = path.split("/");
  const arg = rest.join("/");
  if (page === "traces" && (!arg || arg.startsWith("issue="))) state.filters = readFilters(query);
  if (page !== state.page || arg !== state.arg) { state.selected = null; scrollTo(0, 0); }
  Object.assign(state, { page, arg });
  hideTip();
  render();
}
// At most once every `wait` ms however often it is asked, and always once more after the last time.
function throttle(fn, wait) { let timer = 0; return () => { timer ||= setTimeout(() => { timer = 0; fn(); }, wait); }; }
function debounce(fn, wait) { let timer; return (...args) => { clearTimeout(timer); timer = setTimeout(() => fn(...args), wait); }; }

async function refreshMeta() {
  try {
    const meta = (state.meta = await api("meta"));
    document.getElementById("demo").hidden = !meta.demo;
    document.getElementById("sign-out").hidden = !meta.read_key;
    // Said on every page for as long as it lasts: until the disk works again, runs may be lost at the next restart.
    const box = document.getElementById("trouble");
    if (box.dataset.said !== (meta.log_trouble || "")) {
      box.dataset.said = meta.log_trouble || "";
      box.replaceChildren(...(meta.log_trouble ? [note("err", h("b", null, "Vigil has trouble with its log on disk"), `The server ${meta.log_trouble}. Runs that arrive now may be refused, or lost at the next restart. Check the disk the data folder is on.`)] : []));
    }
    const select = document.getElementById("service");
    // An agent remembered from an earlier visit may have no runs held any more; a filter nobody can see or clear helps no one.
    if (state.service && !meta.services.includes(state.service)) { state.service = ""; localStorage.removeItem("vigil-agent"); select.value = ""; if (state.page !== "admin") render(true); }
    if ([...select.options].slice(1).map((option) => option.value).join("\n") !== meta.services.join("\n")) select.replaceChildren(h("option", { value: "" }, "All agents"), ...meta.services.map((name) => h("option", { value: name, selected: name === state.service }, name)));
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
  localStorage.setItem("vigil-range", range);
  showRange();
  render();
});
function showRange() { for (const button of document.getElementById("range").children) { const on = button.dataset.range === state.range; button.classList.toggle("on", on); button.setAttribute("aria-pressed", String(on)); } }
document.getElementById("service").addEventListener("change", (event) => { state.service = event.target.value; localStorage.setItem("vigil-agent", state.service); render(); });
// The time range and the agent chosen last time hold across a reload, as the theme does.
if (document.querySelector(`#range [data-range="${CSS.escape(localStorage.getItem("vigil-range") || "")}"]`)) state.range = localStorage.getItem("vigil-range");
state.service = localStorage.getItem("vigil-agent") || "";
showRange();
document.getElementById("theme").addEventListener("click", () => {
  const next = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
  document.documentElement.dataset.theme = next;
  localStorage.setItem("vigil-theme", next);
  // Charts take their colours as they are drawn. The Admin page has none, and redrawing it would lose what is being typed there.
  if (state.page !== "admin") render(true);
});
document.getElementById("sign-out").addEventListener("click", async (event) => {
  const button = event.currentTarget;
  button.disabled = true;
  // The admin key goes with it: whoever sits down here next should find neither.
  try { await reach("/api/sign-out", { method: "POST" }); useAdminKey(""); location.reload(); } catch { button.disabled = false; }
});
state.filters = readFilters("");
addEventListener("hashchange", route);
// "/" goes to the search box, as on most sites with one. Not while something is being typed.
addEventListener("keydown", (event) => {
  if (event.key !== "/" || event.ctrlKey || event.metaKey || event.altKey || event.target.closest("input, select, textarea")) return;
  const box = view.querySelector(':is(.filters, .tabs) input[type="search"]');
  if (box) { event.preventDefault(); box.select(); box.focus(); }
});
// The address after the # is the page, so the link past the sidebar moves the focus itself instead of changing it.
document.querySelector(".skip").addEventListener("click", (event) => { event.preventDefault(); view.focus(); });

// Turning a phone, or resizing the window, changes how much room the charts have.
let room = chartRoom();
addEventListener("resize", debounce(() => { if (chartRoom() !== room) { room = chartRoom(); if (state.page === "overview") render(true); } }, 150));

// Live updates: the server pushes a line for every run that changes; the page redraws at most every few seconds, and that often
// however busy the server is: waiting for a pause between runs would mean never redrawing at all under steady traffic.
const live = document.getElementById("live");
const redraw = throttle(() => { if (!(state.page === "traces" && state.arg && !state.arg.startsWith("issue=")) && state.page !== "compare" && state.page !== "admin" && !document.hidden && tip.hidden) render(true); refreshMeta(); }, 2500);
// More steps of the run being looked at: a long run is sent in pieces, and its page follows it, on the same step.
const grown = throttle(() => { if (state.page === "traces" && state.arg && !state.arg.startsWith("issue=") && !document.hidden && getSelection().isCollapsed) render(true); }, 1500);
// Brings the page up to date after a time in which nothing was heard. The Admin page looks after itself, and may hold unsaved edits.
function catchUp() { if (state.page !== "admin" || !drawn) render(true); refreshMeta(); }
let missed = false;
function connect() {
  const source = new EventSource("/api/stream");
  source.onopen = () => { live.classList.add("on"); live.lastElementChild.textContent = "Live"; if (missed) catchUp(); missed = false; };
  source.addEventListener("trace", (event) => {
    try {
      const id = JSON.parse(event.data).trace_id;
      // Only the list of runs marks the new ones, and it forgets them once shown; collected elsewhere they would pile up for days.
      if (state.page === "traces" && !document.hidden) state.fresh.add(id);
      if (state.page === "traces" && state.arg.toLowerCase() === id) grown();
    } catch {}
    redraw();
  });
  source.onerror = () => {
    live.classList.remove("on"); live.lastElementChild.textContent = "Reconnecting"; missed = true;
    // The browser tries again by itself after a dropped connection, but gives up for good on an error page, such as a proxy's while the server restarts.
    if (source.readyState === EventSource.CLOSED) { setTimeout(connect, 3000); refreshMeta(); }
  };
}
connect();
// A tab in the background is not redrawn. Coming back to it after more than a moment shows how things are now.
let left = 0;
document.addEventListener("visibilitychange", () => { if (document.hidden) left = Date.now(); else if (Date.now() - left > 2500) catchUp(); });
setInterval(() => { if (!document.hidden && state.page !== "traces" && state.page !== "compare" && state.page !== "admin") render(true); }, 30000);
refreshMeta();
route();
