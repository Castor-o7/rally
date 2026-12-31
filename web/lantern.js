// Rally's main screen, the Lantern (RAL-282), and behind it the Board, every story by name (RAL-283). It only draws what /api/status calls `lantern`; what's true is
// worked out there. Recorded text is written by agents, so everything goes in through textContent.
"use strict";

// The tables' addresses moved to the details page, and links to them still come here.
const toDetails = () => { if (location.hash.length > 1) location.replace("/details" + location.hash); };
toDetails();
window.addEventListener("hashchange", toDetails);

const SVG = "http://www.w3.org/2000/svg";
const STALE_MS = 3 * 60 * 1000;
const WORDS = { verified: "Verified", in_review: "In review", claimed: "Claimed", sent_back: "Sent back", ready: "Ready" };
const STRIPED = ["claimed", "in_review", "sent_back"];
const onBoard = location.pathname === "/board";
const byId = (id) => document.getElementById(id);

// A story's title without the test it ends with, "Done when: …", which its own page shows (RAL-313).
function nameOf(title) {
  const text = String(title || "");
  return text.replace(/[\s.;,:]*\bdone when:[\s\S]*$/i, "") || text;
}

function h(tag, className, ...kids) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  node.append(...kids.filter((kid) => kid !== null && kid !== undefined));
  return node;
}
function s(tag, attributes, ...kids) {
  const node = document.createElementNS(SVG, tag);
  for (const [name, value] of Object.entries(attributes)) node.setAttribute(name, value);
  node.append(...kids);
  return node;
}

function lasted(ms) {
  const minutes = Math.floor(Math.max(0, Date.now() - ms) / 60000);
  if (minutes < 1) return "under a minute";
  if (minutes < 120) return minutes + " min";
  return minutes < 2880 ? Math.floor(minutes / 60) + " h" : Math.floor(minutes / 1440) + " days";
}
// A name or a time that moves to the next line whole, and breaks only if it's wider than the line.
const keep = (text) => h("span", "keep", text);
// Words around a time that keep themselves current. `before` is text, or a list with names in it.
function timed(before, ms, after, className) {
  const node = h("small", className || "");
  const time = ms ? keep("") : null;
  node.append(...[before, time].flat().filter((part) => part));
  node.timed = () => { if (time) time.textContent = lasted(ms) + after; };
  node.dataset.timed = "";
  node.timed();
  return node;
}

let status = null;
let problem = false;
let drawn = "";
let asksDrawn = "";
// `crypto.randomUUID` isn't there on a page read over plain http from another device.
const newKey = () => [...crypto.getRandomValues(new Uint8Array(16))].map((byte) => byte.toString(16).padStart(2, "0")).join("");
const drafts = new Map(); // Each open answer's text and key, by the item's record number.

const fillOf = (state) => state === "verified" ? "var(--s-verified)" : STRIPED.includes(state) ? "url(#h-" + state + ")" : "none";
const colourOf = (state) => WORDS[state] ? "var(--s-" + state + ")" : "var(--text-3)";

// Claimed is a flat tint, in review is hatched and sent back is crossed, so they differ without their colours.
function patterns() {
  const defs = s("defs", {});
  for (const state of STRIPED) {
    const pattern = s("pattern", { id: "h-" + state, width: 5, height: 5, patternUnits: "userSpaceOnUse", patternTransform: "rotate(45)" },
      s("rect", { width: 5, height: 5, fill: colourOf(state), "fill-opacity": state === "claimed" ? 0.4 : 0.15 }));
    if (state !== "claimed") pattern.append(s("rect", { width: 1.5, height: 5, fill: colourOf(state) }));
    if (state === "sent_back") pattern.append(s("rect", { width: 5, height: 1.5, fill: colourOf(state) }));
    defs.append(pattern);
  }
  return defs;
}

// The middle of the ring: how far along the work is, or the story being pointed at.
function middle(data, story) {
  const box = byId("middle");
  if (!box) return;
  if (story) {
    const team = story.team && story.state !== "ready" ? h("p", "dim", String(story.team)) : null;
    box.replaceChildren(h("p", "dim", story.id), h("p", "title", nameOf(story.title) || "No title"),
      h("p", "", WORDS[story.state] || "State not known"), team || "");
    return;
  }
  if (data.phase === "unknown") {
    box.replaceChildren(h("p", "title", "Ledger not readable"), h("p", "dim", String(data.reason || "No reason given.")));
    return;
  }
  if (data.phase === "none") {
    const { running, not_started: starting } = data.watchman;
    const off = !starting && running === false;
    box.replaceChildren(h("p", "title", "No open rally"),
      h("p", off ? "wrong" : "dim", starting ? "Watchman is starting" : off ? "Watchman isn't running" : "Watchman"),
      h("p", "dim", off ? "Run rally in a terminal to start it, then give the Watchman the work."
        : starting ? "Once it has started, give it the work in its terminal." : "Give the Watchman the work in its terminal."));
    return;
  }
  if (!data.total) {
    if (left(data).length) box.replaceChildren(h("p", "title", "No stories were started"), planned(data, 3));
    else box.replaceChildren(h("p", "title", "No stories"), h("p", "dim", data.phase === "open" ? "None recorded yet." : "This rally closed without any."));
    return;
  }
  const watch = data.watchman;
  const off = data.phase !== "closed" && !watch.not_started && watch.running === false;
  const doing = data.phase === "closed" ? "Rally closed"
    : watch.not_started ? "Watchman is starting"
    : off ? "Watchman isn't running"
      : "Watchman: " + (watch.waiting ? watch.waiting + " in review" : "none in review");
  box.replaceChildren(h("p", "count", String(data.checked)), h("p", "dim", "of " + data.total + (data.incomplete ? " or more" : "") + " verified"),
    h("p", "watch" + (off ? " wrong" : ""), doing),
    off ? h("p", "dim", "Run rally in a terminal to start it.") : "",
    left(data).length ? h("p", "dim", plannedLine(data)) : "");
}

// What a closed rally had planned that nobody started. It's beside the count, never in it.
const left = (data) => data.planned_not_started || [];
const plannedLine = (data) => left(data).length + " planned, not started";
function planned(data, most) {
  const names = left(data).slice(0, most).map((story) => h("li", "", String(nameOf(story.title) || story.id)));
  const more = left(data).length - names.length;
  const box = h("div", "", h("p", "dim", plannedLine(data)), h("ul", "", ...names, more ? h("li", "dim", "and " + more + " more") : null));
  box.className = "planned";
  return box;
}

// The ring, on its own: it needs only the goals and their stories, and nothing else on the page needs it.
const RING = 380;
function drawRing(data) {
  const c = RING / 2, half = 9, r = c - half - 8;
  const P = (a, q) => [c + q * Math.sin(a), c - q * Math.cos(a)];
  const picture = s("svg", { viewBox: `0 0 ${RING} ${RING}`, role: "group",
    "aria-label": data.total ? `${data.checked} of ${data.total} stories verified. Arrow keys move between stories.` : "No stories" });
  picture.append(patterns());
  if (!data.total) {
    picture.append(s("circle", { class: "empty", cx: c, cy: c, r }));
    return { picture, segments: [] };
  }
  const goals = data.goals;
  const gap = goals.length > 1 ? Math.min(0.07, 1.2 / goals.length) : 0;
  const step = (2 * Math.PI - goals.length * gap) / data.total;
  const between = Math.min(0.014, step * 0.22);
  const segments = [];
  // One story alone is a whole ring, which an arc can't draw, so it stops just short.
  const arc = (a, b, i, o) => {
    const long = b - a > Math.PI ? 1 : 0;
    return `M${P(a, o)}A${o} ${o} 0 ${long} 1 ${P(b, o)}L${P(b, i)}A${i} ${i} 0 ${long} 0 ${P(a, i)}Z`;
  };
  let a = 0;
  goals.forEach((goal, index) => {
    a += gap / 2;
    const from = a;
    for (const story of goal.stories) {
      const segment = s("path", { class: "seg", d: arc(a + between / 2, a + step - between / 2, r - half, r + half),
        fill: fillOf(story.state), stroke: colourOf(story.state),
        tabindex: segments.length ? -1 : 0, role: "link", "data-id": story.id, "pointer-events": "all",
        "aria-label": `${story.id}, ${nameOf(story.title) || "no title"}: ${WORDS[story.state] || "state not known"}${story.team ? ", " + story.team : ""}` });
      segment.story = story;
      segments.push(segment);
      picture.append(segment);
      a += step;
    }
    // The leg's number, as the list under the ring has it, where its stretch has room.
    if (named(goals) && goals.length <= 24) {
      const [x, y] = P((from + a) / 2, r - half - 12);
      picture.append(s("text", { class: "goal", x, y, "text-anchor": "middle", "dominant-baseline": "central", "aria-hidden": "true" }, String(index + 1)));
    }
    a += gap / 2;
  });
  return { picture, segments };
}

// A lone goal nobody named goes by its stories' prefix, which says nothing the ring doesn't.
const named = (goals) => goals.length > 1 || goals.some((goal) => !goal.stories.every((story) => story.id.startsWith(String(goal.name || "") + "-")));
function drawLegs(goals) {
  return h("ul", "legs", ...goals.map((goal, index) => h("li", "", h("span", "n", String(index + 1)), h("span", "name", String(goal.name || "")),
    h("span", "of", goal.stories.filter((story) => story.state === "verified").length + " / " + goal.stories.length))));
}

// The same stories as a table, under their legs (RAL-349). The ring is the default; the choice is this browser's.
// What this browser remembers (RAL-352): in a cookie, since the viewer takes a new port at each start, and local
// storage is kept for each port. The viewer doesn't read it, and it holds nothing private: cookies go to every
// port of 127.0.0.1. It lasts a year from the last change. A browser that keeps none starts at the default.
function remembered(name) {
  try {
    const kept = document.cookie.split("; ").find((pair) => pair.startsWith(name + "="));
    return kept ? kept.slice(name.length + 1) : null;
  } catch (error) { return null; }
}
function remember(name, value) {
  try {
    document.cookie = name + "=" + (value || "") + "; Path=/; SameSite=Strict; Max-Age=" + (value ? 31536000 : 0);
  } catch (error) { /* Not kept, and it still works until the page is closed. */ }
}
const VIEW = "rally-lantern-view";
let asTable = remembered(VIEW) === "table";
function viewSwitch() {
  const choice = (name, table) => {
    const button = h("button", "", name);
    button.type = "button";
    button.dataset.id = "view-" + name;
    button.setAttribute("aria-pressed", String(asTable === table));
    button.addEventListener("click", () => {
      asTable = table;
      remember(VIEW, table ? "table" : null);
      draw(true);
    });
    return button;
  };
  const box = h("div", "switch", choice("Ring", false), choice("Table", true));
  box.setAttribute("role", "group");
  box.setAttribute("aria-label", "Show progress as");
  return box;
}

function drawStories(goals) {
  const heads = ["Story", "Title", "Team", "State"].map((name) => h("th", "", name));
  const table = h("table", "", h("thead", "", h("tr", "", ...heads)), ...goals.map((goal) => {
    const verified = goal.stories.filter((story) => story.state === "verified").length;
    const head = h("th", "leg", String(goal.name || ""), h("span", "", verified + " / " + goal.stories.length));
    head.colSpan = 4;
    return h("tbody", "", named(goals) ? h("tr", "", head) : null, ...goal.stories.map((story) => {
      const link = h("a", "", String(nameOf(story.title) || "No title"));
      link.href = "/details#/story/" + encodeURIComponent(story.id);
      link.dataset.id = story.id;
      const word = WORDS[story.state] || "State not known";
      return h("tr", "", h("td", "id", story.id), h("td", "name", link),
        h("td", "who", story.state === "ready" ? "" : String(story.team || "")),
        h("td", "is", dot(colourOf(story.state)), story.state === "ready" ? timed(word, null, "") : timed(word + " ", story.at_ms, " ago")));
    }));
  }));
  table.id = "stories";
  return table;
}

function wireRing(data, segments) {
  const rest = () => middle(data, document.activeElement && document.activeElement.story || null);
  segments.forEach((segment, index) => {
    const open = () => { location.href = "/details#/story/" + encodeURIComponent(segment.story.id); };
    segment.addEventListener("mouseenter", () => middle(data, segment.story));
    segment.addEventListener("mouseleave", rest);
    segment.addEventListener("focus", () => middle(data, segment.story));
    segment.addEventListener("blur", () => middle(data, null));
    // A tap shows the story first; the second opens it.
    let ready = false;
    segment.addEventListener("pointerdown", (event) => { ready = event.pointerType === "mouse" || document.activeElement === segment; });
    segment.addEventListener("click", () => { if (ready) open(); else segment.focus(); });
    segment.addEventListener("keydown", (event) => {
      const move = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[event.key];
      if (event.key === "Enter") open();
      if (!move) return;
      event.preventDefault();
      const next = segments[(index + move + segments.length) % segments.length];
      segment.setAttribute("tabindex", -1);
      next.setAttribute("tabindex", 0);
      next.focus();
    });
  });
}

function teamWords(team) {
  if (team.running === false) return timed("Not running", null, "", "wrong");
  if (team.waiting_for_you && team.not_begun) return timed("Not begun, may need input: rally attach " + team.name, null, "", "you");
  if (team.waiting_for_you) return timed("Needs input, ", team.waiting_for_you, ": rally attach " + team.name, "you");
  const stopped = team.stopped;
  if (stopped && stopped.on_you) return timed("Waiting for the operator, ", stopped.at_ms, "", "you");
  if (team.not_started) return timed("Waiting for the Watchman to start it", null, "");
  if (stopped) return timed(stopped.on ? ["Waiting for ", keep(stopped.on + ","), " "] : "Waiting, ", stopped.at_ms, "");
  if (!["claimed", "sent_back", "in_review"].includes(team.state)) return timed("Idle", null, "");
  return timed(WORDS[team.state] + " ", team.at_ms, " ago");
}

function dot(colour) {
  const mark = h("i", "dot");
  mark.style.background = colour;
  return mark;
}
function pane(name, count, ...kids) {
  return h("section", "pane", h("h2", "", name, count === null ? null : h("span", "", String(count))), ...kids);
}

// What a role is told and is doing (RAL-367), as `rally role` says it. Read only.
const clock = (ms) => new Date(ms).toLocaleTimeString("en-GB", { hour: "2-digit", minute: "2-digit" });
const day = (ms) => new Date(ms).toLocaleDateString("en-GB", { day: "numeric", month: "long" });
const at = (ms) => day(ms) === day(Date.now()) ? clock(ms) : day(ms) + ", " + clock(ms);
const roleOf = (who) => { const roles = status.lantern && status.lantern.roles; return roles && roles.all[who.trim().toLowerCase()]; };
const doing = (now) => now.note || (now.story ? now.status + " on " + now.story : now.status);
let roleOpen = null;

// A role's name, which opens what's on record for it; only a name when nothing could be read.
function roleName(who, words) {
  if (!roleOf(who)) return words;
  const button = h("button", "role", words);
  button.type = "button";
  button.dataset.role = who.trim().toLowerCase();
  button.setAttribute("aria-haspopup", "dialog");
  button.addEventListener("click", () => { roleOpen = button.dataset.role; drawRole(); byId("role").showModal(); });
  return button;
}

function drawRole() {
  const role = roleOpen && roleOf(roleOpen), box = byId("role");
  if (!role) { if (box.open) box.close(); return; }
  const here = status.lantern.roles.here;
  const name = { watchman: "The Watchman", lamplighter: "The Lamplighter" }[roleOpen] || roleOpen;
  const title = h("h2", "", name + (role.agent ? " (" + role.agent + ")" : ""));
  title.id = "role-name";
  const close = h("button", "", "Close");
  close.type = "button";
  close.addEventListener("click", () => box.close());
  const told = role.instructions.map((one) => h("li", "",
    h("small", "", day(one.at_ms) + (one.project && one.project !== here ? ", in " + one.project : "")),
    h("q", "", String(one.words)), one.relayed_by ? h("small", "", "(passed on by " + one.relayed_by + ")") : null));
  const more = role.since_total - role.since.length;
  const since = role.since.map((row) => h("li", "", String(row.what), " ", h("small", "", "(" + at(row.at_ms) + ")")));
  const focused = box.contains(document.activeElement);
  box.replaceChildren(h("header", "", title, close), h("p", "", String(role.purpose)),
    h("h3", "", "Your instructions"), told.length ? h("ul", "told", ...told) : h("p", "", "None on record."),
    ...(role.now ? [h("h3", "", "Now, as of " + at(role.now.at_ms)), h("p", "", String(doing(role.now)))]
      : [h("h3", "", "In hand"), h("p", "", "Nothing noted yet.")]),
    ...(since.length ? [h("h3", "", "Since then"),
      h("ul", "", more > 0 ? h("li", "", more + " earlier things") : null, ...since)] : []));
  if (focused) close.focus();
}

// The two roles that aren't teams, each with what it's doing.
function drawRoles() {
  const line = (who, name) => {
    const role = roleOf(who);
    return role && h("p", "", roleName(who, name), role.now ? h("span", "", String(doing(role.now))) : null,
      role.now ? h("small", "", "as of " + at(role.now.at_ms)) : h("small", "", "Nothing noted yet"));
  };
  const lines = [line("watchman", "Watchman"), line("lamplighter", "Lamplighter")].filter(Boolean);
  if (!lines.length) return null;
  const box = h("div", "", ...lines);
  box.id = "roles";
  return box;
}

function drawTeams(data) {
  const list = h("ul", "", ...data.teams.map((team) => {
    const off = team.running === false;
    const item = h("li", "team" + (off ? " off" : ""), h("b", "", roleName(String(team.name), String(team.name))),
      team.story ? h("p", "", h("span", "id", String(team.story)), String(nameOf(team.title) || "")) : h("p", "", "—"),
      h("div", "state", dot(off ? "var(--error)" : colourOf(team.state)), teamWords(team)));
    if (team.stopped && team.stopped.note) item.title = String(team.stopped.note);
    return item;
  }));
  list.id = "teams";
  list.setAttribute("aria-label", "Teams");
  const head = h("div", "columns-head", h("span", "", "Team"), h("span", "", "Story"), h("span", "", "State"));
  head.setAttribute("aria-hidden", "true");
  return pane("Teams", data.teams.length, head, list);
}

// The Board's columns: what each holds, and whose word it is.
const COLUMNS = [
  ["Ready", ["ready"]], ["Claimed or sent back", ["sent_back", "claimed"]],
  ["In review", ["in_review"]], ["Verified", ["verified"]],
];

// The ring's fill for a state, as a swatch.
function mark(state) {
  return s("svg", { class: "mark", viewBox: "0 0 10 10", "aria-hidden": "true" },
    s("rect", { x: 0.5, y: 0.5, width: 9, height: 9, rx: 1.5, fill: fillOf(state), stroke: colourOf(state), "stroke-width": 1 }));
}

function card(story, goal, team) {
  const link = h("a", "", String(nameOf(story.title) || story.id));
  link.href = "/details#/story/" + encodeURIComponent(story.id);
  const facts = [story.title ? story.id : null, story.state === "ready" ? null : story.team].filter(Boolean)
    .flatMap((fact, i) => [i ? " · " : null, keep(String(fact))]);
  const on = team && team.story === story.id ? team : null;
  const stuck = on && (on.running === false || on.not_started || on.waiting_for_you || on.stopped);
  const item = h("li", "", dot(colourOf(story.state)), h("div", "", link, h("small", "", ...facts),
    stuck ? teamWords(on) : story.state === "sent_back" ? timed("Sent back ", story.at_ms, " ago", "back")
      : story.state === "ready" ? null : timed("", story.at_ms, " ago")));
  item.title = goal;
  item.dataset.story = story.id;
  return item;
}

// The columns opened in full. What's being worked on is never folded.
const whole = new Set();
const FOLDED = 12;

function drawBoard(data) {
  const box = h("div");
  box.id = "board";
  if (!data.total) {
    const centre = h("div");
    centre.id = "middle";
    box.append(centre);
    return box;
  }
  const all = data.goals.flatMap((goal) => goal.stories.map((story) => ({ story, goal: String(goal.name || "") })));
  const progress = h("div", "", patternsOnly(), ...["verified", "in_review", "sent_back", "claimed", "ready"].map((state) => {
    const count = all.filter(({ story }) => story.state === state).length;
    const part = s("svg", { "aria-hidden": "true" }, s("rect", { width: "100%", height: "100%", fill: colourOf(state) }));
    part.style.flexGrow = count;
    return count ? part : null;
  }));
  progress.id = "progress";
  box.append(progress, h("p", "", h("b", "", String(data.checked)), " of " + data.total + (data.incomplete ? " or more" : "") + " verified"));
  const teamOf = (story) => (data.teams || []).find((team) => team.story === story.id);
  const known = COLUMNS.flatMap(([, states]) => states);
  const columns = COLUMNS.map(([name, states]) => [name, all.filter(({ story }) => states.includes(story.state))]);
  const others = all.filter(({ story }) => !known.includes(story.state));
  if (others.length) columns.push(["State not known", others]);
  const board = h("div", "", ...columns.map(([name, list]) => {
    // What has waited longest is first, and what was verified last is.
    const newest = name === "Verified" ? -1 : 1;
    // Ready stories keep the order they were numbered in.
    if (name !== "Ready") list.sort((a, b) => ((a.story.at_ms || 0) - (b.story.at_ms || 0)) * newest);
    const folds = ["Verified", "Ready"].includes(name) && list.length > FOLDED + 3;
    const shown = folds && !whole.has(name) ? list.slice(0, FOLDED) : list;
    const stories = h("ul", "", ...shown.map(({ story, goal }) => card(story, goal, teamOf(story))));
    let more = null;
    if (folds) {
      more = h("button", "", whole.has(name) ? "Show fewer" : "Show all " + list.length);
      more.type = "button";
      more.dataset.more = name;
      more.addEventListener("click", () => {
        if (!whole.delete(name)) whole.add(name);
        draw(true);
        document.querySelector(`[data-more="${name}"]`).focus();
      });
    }
    const section = pane(name, list.length, stories, more);
    if (!list.length) section.classList.add("none");
    return section;
  }));
  board.id = "columns";
  if (data.total > 40) board.className = "many";
  box.append(board);
  // Below the columns, since it can be long.
  if (left(data).length) box.append(planned(data, 10));
  return box;
}

function patternsOnly() {
  const holder = s("svg", { width: 0, height: 0, "aria-hidden": "true" }, patterns());
  holder.classList.add("defs");
  return holder;
}

function lampDot(kind) {
  return h("i", "dot " + ({ lit: "ok", low: "low", wrong: "bad" }[kind] || ""));
}

// Whether what's on the screen is too old to speak for now.
function isStale() {
  const read = status && status.lantern && status.lantern.read_at_ms;
  return problem || !read || Date.now() - read > STALE_MS;
}

let staleDrawn = false; // Whether the Lamplighter was last drawn as not known.
function drawLamplighter(data) {
  staleDrawn = isStale();
  const box = byId("lamplighter");
  const parts = data.parts, lamp = data.lamplighter;
  if (!parts || !lamp) return box.replaceChildren();
  // Nobody knows what runs now, so nothing is said to.
  if (isStale()) {
    // A tab left open may not reconnect after Rally stops or starts again (RAL-336), so it says what to
    // type rather than wait.
    const lost = problem
      ? h("small", "", "Rally may have stopped or restarted. Run ", h("code", "", "rally view"),
          " to open the dashboard.")
      : "";
    return box.replaceChildren(lampDot("unknown"),
      h("div", "", h("span", "", problem ? "Can't reach Rally" : "Status unknown"), lost));
  }
  const open = data.phase === "open";
  const down = open ? data.teams.filter((team) => team.running === false) : [];
  const waiting = open ? data.teams.filter((team) => team.not_started) : [];
  const asking = [...(open ? data.teams : []).filter((team) => team.waiting_for_you),
    ...(lamp.waiting_for_you ? [{ name: "lamplighter", not_begun: lamp.not_begun }] : [])];
  const watch = data.watchman || {};
  const wrong = parts.ok === false || lamp.running === false || watch.running === false || down.length > 0;
  const flame = parts.ok === null && lamp.check === "unknown" ? "unknown"
    : parts.ok && !wrong && !parts.unsent && lamp.check === "fresh" && lamp.running !== false && !lamp.not_started ? "lit" : "low";
  const words = lamp.running === false ? "Lamplighter isn't running"
    : parts.ok === false ? (parts.shown ? parts.shown[0] : parts.stopped.join(", ") + " stopped")
      : watch.running === false ? "Watchman isn't running"
      : down.length ? (down.length === 1 ? down[0].name + " isn't running" : down.length + " teams aren't running")
      : watch.not_started ? "Watchman is starting"
      : lamp.not_started === "starting" ? "Lamplighter is starting"
      : lamp.not_started ? "Lamplighter: not started yet"
      : asking.length ? (asking.length === 1 ? asking[0].name + (asking[0].not_begun ? " hasn't begun" : " needs input") : asking.length + " agents need input")
      : waiting.length ? "Teams not started yet"
      : parts.unsent ? parts.unsent[0]
      : parts.ok ? "All services running" : "Lamplighter";
  // The team's own line says how to see it; the Lamplighter has none.
  const attach = asking.length && !wrong && lamp.waiting_for_you ? h("small", "", "rally attach lamplighter") : null;
  // Rally can't see whether that's the trust question, a sign-in or something else.
  const check = attach || (parts.shown && lamp.running !== false ? h("small", "", parts.shown[1])
    : lamp.not_started === "waiting" ? h("small", "", "The Watchman may be waiting for input")
    : lamp.not_started ? null
    : parts.unsent && words === parts.unsent[0] ? h("small", "", parts.unsent[1])
    : lamp.check === "unknown" ? timed(parts.ok === null ? "Not known" : lamp.running === false ? "Run rally in a terminal" : "No Lamplighter check yet", null, "")
    : timed("Lamplighter check ", lamp.at_ms, lamp.check === "late" ? " ago, late" : " ago", lamp.check === "late" ? "wrong" : ""));
  box.replaceChildren(lampDot(wrong ? "wrong" : flame),
    h("div", "", h("span", wrong ? "wrong" : "", words), check || ""));
}

// Why words already written can't be sent now, or null.
function whyNot(ask, can) {
  if (ask.gone) {
    const items = (status.ledger && status.ledger.inbox && status.ledger.inbox.items) || [];
    const closed = items.some((item) => item.seq === ask.seq && item.closed);
    return (closed ? "This item was closed before the answer was sent." : "This item is no longer listed.") + " The answer wasn't sent; the text is kept here.";
  }
  if (can && ask.answerable) return null;
  const reason = status.answers && status.answers.reason;
  return "Can't be answered here now" + (reason ? ": " + reason : "") + ". The text is kept.";
}

function answerBox(ask, stop) {
  const draft = drafts.get(ask.seq);
  if (!draft) {
    const open = h("button", ask.answer ? "" : "primary", ask.answer ? "Change" : "Answer");
    open.type = "button";
    open.addEventListener("click", () => {
      // `replaces` is the answer on the screen now, so nobody replaces one they haven't seen.
      drafts.set(ask.seq, { text: ask.answer ? String(ask.answer.text || "") : "", key: newKey(), said: "",
        first: ask.answer ? String(ask.answer.text || "") : "",
        replaces: ask.answer ? ask.answer.seq : undefined });
      drawAsks(true);
      const box = document.querySelector(`[data-answer="${ask.seq}"]`);
      if (box) box.focus();
    });
    return open;
  }
  const text = h("textarea");
  text.maxLength = 2000;
  text.value = draft.text;
  text.readOnly = Boolean(draft.sending || ask.gone);
  text.dataset.answer = ask.seq;
  text.setAttribute("aria-label", "Answer");
  text.setAttribute("aria-describedby", "keys-" + ask.seq);
  text.enterKeyHint = "send";
  const send = h("button", "primary", draft.sending ? "Sending…" : "Send");
  send.type = "submit";
  send.disabled = Boolean(draft.sending || stop) || !draft.text.trim();
  const cancel = h("button", "", ask.gone ? "Discard" : "Cancel");
  cancel.type = "button";
  cancel.disabled = Boolean(draft.sending);
  cancel.addEventListener("click", () => { drafts.delete(ask.seq); drawAsks(true); });
  text.addEventListener("input", () => {
    // Other words are another answer, so a retry of them mustn't be taken for the first.
    draft.text = text.value;
    draft.key = newKey();
    send.disabled = Boolean(stop) || !draft.text.trim();
  });
  const said = h("small", stop ? "wrong" : "", stop || draft.said);
  said.setAttribute("role", "status");
  const keys = h("small", "keys", "Enter to send, Shift+Enter for a new line");
  keys.id = "keys-" + ask.seq;
  const form = h("form", "", text, ask.gone ? null : keys, ask.gone ? null : send, cancel, said);
  text.addEventListener("keydown", (event) => {
    // An Enter that ends a word being composed isn't for the form: Safari says so only by the code 229.
    if (event.key !== "Enter" || event.shiftKey || event.isComposing || event.keyCode === 229) return;
    event.preventDefault();
    // One held down, or the second of two quick ones, was meant for the answer already sent: it mustn't send
    // again, nor replace somebody else's answer that has only just been shown.
    if (event.repeat || Date.now() < (draft.enterAfter || 0)) return;
    form.requestSubmit();
  });
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (draft.sending || stop || !draft.text.trim()) return;
    draft.sending = true;
    draft.said = "";
    drawAsks(true);
    try {
      const reply = await fetch("/api/answer", { method: "POST",
        headers: { "content-type": "application/json", "x-rally-tick": status.tick.token },
        body: JSON.stringify({ item: ask.seq, answer: draft.text.trim(), key: draft.key, replaces: draft.replaces }) });
      const body = await reply.json().catch(() => ({}));
      if (reply.ok) {
        drafts.delete(ask.seq);
      } else {
        draft.said = String(body.error || "Rally refused it.");
        if (body.answer) {
          // Shown here, so sending again is a choice to replace it.
          draft.said += " Current answer: “" + String(body.answer.text || "") + "”. Send again to replace it.";
          draft.replaces = body.answer.seq;
          draft.key = newKey();
        }
      }
    } catch (error) {
      draft.said = "Rally didn't reply. Press Send again: it's recorded only once.";
    }
    draft.sending = false;
    draft.enterAfter = Date.now() + 700;
    drawAsks(true);
    refresh();
  });
  return form;
}

// What the person answered, and only what Rally knows of its delivery.
function answered(answer) {
  const note = answer.delivery_note ? ": " + answer.delivery_note : "";
  const went = answer.delivery === "sent" ? "Sent " : answer.delivery === "waiting" ? "Recorded, not sent yet" + note : "Recorded" + (note || ", but it can't be sent");
  return [h("p", "mine", String(answer.text || "")),
    answer.delivery === "sent" ? timed(went, answer.at_ms, " ago") : h("small", "wrong", went)];
}

function drawAsks(force) {
  const asks = (status.lantern && status.lantern.asks) || [];
  const can = Boolean(status.answers && status.answers.available && status.tick && status.tick.token);
  const now = JSON.stringify([asks, can]);
  if (now === asksDrawn && !force) return false;
  const was = document.activeElement && document.activeElement.dataset ? document.activeElement.dataset.answer : null;
  asksDrawn = now;
  const cards = [...asks];
  for (const [seq, draft] of drafts) {
    const place = asks.findIndex((ask) => ask.seq === seq);
    if (place >= 0) {
      Object.assign(draft, { ask: asks[place], place });
    } else if (draft.ask && draft.text.trim() && draft.text !== draft.first) {
      // The item has gone, but the person's words stay until they discard them.
      cards.splice(draft.place, 0, { ...draft.ask, gone: true });
    } else if (!draft.sending) {
      drafts.delete(seq);
    }
  }
  const box = byId("asks");
  const hidden = box.hidden;
  box.hidden = cards.length === 0;
  box.replaceChildren(h("h2", "", "Operator inbox", h("span", "", String(cards.length))), ...cards.map((ask) => {
    const done = ask.answer && typeof ask.answer === "object";
    const kind = done ? "Answered" : { question: "Question", notice: "Notice" }[ask.kind] || "Action";
    const link = h("a", "", "Details");
    link.href = "/details#/inbox/" + ask.seq;
    const urgent = ask.urgent && !done;
    return h("article", "ask" + (urgent ? " urgent" : ""),
      h("b", "", urgent ? h("span", "badge urgent", "Urgent") : null, h("span", "badge", kind), keep(String(ask.from || "Unknown"))),
      h("p", "", String(ask.text || "")), ask.ask ? h("p", "what", String(ask.ask)) : null,
      ...(done ? answered(ask.answer) : []),
      drafts.has(ask.seq) || (ask.answerable && can) ? answerBox(ask, whyNot(ask, can)) : h("small", "", link));
  }));
  const again = was && document.querySelector(`[data-answer="${was}"]`);
  if (again) { again.focus(); again.setSelectionRange(again.value.length, again.value.length); }
  return hidden !== box.hidden;
}

function draw(force) {
  if (!status) return;
  const data = status.lantern || { phase: "unknown", reason: "This viewer is older than its page." };
  const { read_at_ms: _, ...rest } = data;
  const now = JSON.stringify(rest);
  drawAsks(false);
  if (now === drawn && !force) return;
  drawn = now;
  byId("name").replaceChildren(String(data.name || ""),
    data.phase === "closed" ? timed("Closed ", data.closed_at_ms, " ago") : "");
  document.title = (data.name ? data.name + " · " : "") + "Rally";
  drawLamplighter(data);
  drawKey(data);
  if (onBoard) {
    const focus = document.activeElement && document.activeElement.closest("[data-story]");
    byId("sky").replaceChildren(drawBoard(data));
    middle(data, null);
    const again = focus && [...document.querySelectorAll("[data-story]")].find((item) => item.dataset.story === focus.dataset.story);
    if (again) again.querySelector("a").focus();
    return;
  }
  const focused = document.activeElement && document.activeElement.dataset ? document.activeElement.dataset.id : null;
  // With no stories there's nothing to put in a table, so the ring's own words stand and there's no switch.
  const table = asTable && data.total > 0;
  const ring = table ? null : drawRing(data);
  const centre = h("div");
  centre.id = "middle";
  const holder = h("div", "", ring ? ring.picture : patternsOnly(), centre);
  holder.id = table ? "summary" : "ring";
  const teams = data.teams && data.teams.length ? drawTeams(data) : null;
  const page = h("div", table || !teams ? "alone" : "",
    pane("Progress", null, data.total ? viewSwitch() : null, holder,
      table ? drawStories(data.goals) : data.total && named(data.goals) ? drawLegs(data.goals) : null), teams);
  page.id = "lantern";
  const held = document.activeElement && document.activeElement.dataset ? document.activeElement.dataset.role : null;
  const roles = drawRoles();
  byId("sky").replaceChildren(...[roles, page].filter(Boolean));
  if (held) focusRole(held);
  if (byId("role").open) drawRole();
  middle(data, null);
  if (ring) wireRing(data, ring.segments);
  const again = focused && [...page.querySelectorAll("[data-id]")].find((item) => item.dataset.id === focused);
  if (again) again.focus();
}

// The names are drawn again while the statement is open, so the browser can't give the focus back by itself.
function focusRole(who) {
  const button = [...document.querySelectorAll("[data-role]")].find((one) => one.dataset.role === who);
  if (button) button.focus();
}
byId("role").addEventListener("close", () => { focusRole(roleOpen); roleOpen = null; });

// How many stories are in each state, and what each fill in the ring means.
function drawKey(data) {
  const all = (data.goals || []).flatMap((goal) => goal.stories);
  byId("key").className = data.total ? "" : "none";
  byId("key").replaceChildren(...["ready", "claimed", "in_review", "sent_back", "verified"].map((state) =>
    h("span", "", mark(state), h("b", "", String(all.filter((story) => story.state === state).length)), WORDS[state])),
    h("span", "", h("b", "", String(data.total || 0)), "Total"));
}

function tick() {
  document.querySelectorAll("[data-timed]").forEach((node) => node.timed());
  const data = status && status.lantern;
  const read = data && data.read_at_ms;
  const stale = isStale();
  if (data && stale !== staleDrawn) drawLamplighter(data);
  const live = byId("live");
  const words = problem ? "Can't reach Rally" + (read ? ", as it was " + lasted(read) + " ago" : "")
    : !read ? (status ? "Not live" : "Loading") : stale ? "Not live, as it was " + lasted(read) + " ago" : "Live";
  if (live.textContent !== words) live.textContent = words;
  live.className = stale ? "stale" : "";
  document.body.classList.toggle("stale", stale);
}

async function refresh() {
  try {
    const reply = await fetch("/api/status", { cache: "no-store" });
    if (!reply.ok) throw new Error("status " + reply.status);
    status = await reply.json();
    problem = false;
  } catch (error) {
    problem = true;
    tick();
    return;
  }
  const code = document.querySelector('meta[name="rally-page-code"]').content;
  const writing = [...drafts.values()].some((draft) => draft.text);
  if (status.page_code && status.page_code !== code && !writing) return location.reload();
  draw(false);
  tick();
}

let seen = null;
async function checkFresh() {
  try {
    const reply = await fetch("/api/fresh", { cache: "no-store" });
    if (!reply.ok) return;
    const { generation } = await reply.json();
    const moved = seen !== null && generation !== seen;
    seen = generation;
    if (moved) await refresh();
  } catch (error) { /* The 30-second refresh says when the viewer can't be reached. */ }
}

byId("main").classList.toggle("on-board", onBoard);
document.querySelectorAll("nav a").forEach((link) => {
  if (new URL(link.href).pathname === location.pathname) link.setAttribute("aria-current", "page");
});
// Which reading this is comes first: taken after the status, a change between the two would be missed.
checkFresh().then(refresh);
setInterval(refresh, 30000);
setInterval(checkFresh, 3000);
setInterval(tick, 1000);
