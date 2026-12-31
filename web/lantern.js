// Rally's main screen, the Lantern (RAL-282), and behind it the Board, every story by name (RAL-283). It only draws what /api/status calls `lantern`; what's true is
// worked out there. Recorded text is written by agents, so everything goes in through textContent.
"use strict";

// The tables' addresses moved to the details page, and links to them still come here.
const toDetails = () => { if (location.hash.length > 1) location.replace("/details" + location.hash); };
toDetails();
window.addEventListener("hashchange", toDetails);

const SVG = "http://www.w3.org/2000/svg";
const STALE_MS = 3 * 60 * 1000;
const WORDS = {
  verified: "Checked, not by its own team", in_review: "Handed in, waiting for a check", claimed: "Being built",
  sent_back: "Sent back to be fixed", ready: "Not started",
};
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

const narrow = () => window.matchMedia("(max-width: 900px)").matches;
const fillOf = (state) => state === "verified" ? "var(--verified)" : STRIPED.includes(state) ? "url(#h-" + state + ")" : "none";
const colourOf = (state) => WORDS[state] ? "var(--" + state + ")" : "var(--dim)";

function patterns() {
  const defs = s("defs", {});
  for (const state of STRIPED) {
    // One way, the other, and crossed, so the three differ without their colours.
    const turn = state === "in_review" ? "rotate(-45)" : "rotate(45)";
    const pattern = s("pattern", { id: "h-" + state, width: 7, height: 7, patternUnits: "userSpaceOnUse", patternTransform: turn },
      s("rect", { width: 7, height: 7, fill: colourOf(state), "fill-opacity": 0.13 }),
      s("rect", { width: state === "sent_back" ? 1.8 : 2.6, height: 7, fill: colourOf(state) }));
    if (state === "sent_back") pattern.append(s("rect", { width: 7, height: 1.8, fill: colourOf(state) }));
    defs.append(pattern);
  }
  defs.append(s("filter", { id: "blur", x: "-60%", y: "-60%", width: "220%", height: "220%" }, s("feGaussianBlur", { stdDeviation: 9 })));
  return defs;
}

function eye(watchman) {
  const off = watchman.running === false;
  return s("svg", { viewBox: "0 0 72 40", "aria-hidden": "true", class: off ? "off" : watchman.waiting ? "look" : "" },
    s("path", { class: "eye", d: "M2 20Q36 -8 70 20Q36 48 2 20Z" }),
    s("circle", { class: "pupil", cx: 36, cy: 20, r: 9 }));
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
    box.replaceChildren(h("p", "title", "Can't read Rally's record"), h("p", "dim", String(data.reason || "No reason was given.")));
    return;
  }
  if (data.phase === "none") {
    const { running, not_started: starting } = data.watchman;
    const off = !starting && running === false;
    box.replaceChildren(eye(data.watchman), h("p", "dim", starting ? "Watchman is starting" : off ? "Watchman isn't running" : "Watchman"),
      h("p", "title", "No rally yet"),
      h("p", "dim", off ? "Type rally in a terminal to start it. Then tell the Watchman what you want built."
        : starting ? "Once it's up, tell it what you want built." : "Tell the Watchman, in its terminal, what you want built."));
    return;
  }
  if (!data.total) {
    box.replaceChildren(eye(data.watchman), h("p", "dim", "Watchman"), h("p", "title", "No stories yet"),
      h("p", "dim", data.phase === "open" ? "They appear here as the Watchman adds them." : "This rally closed without any."));
    if (left(data).length) box.replaceChildren(eye(data.watchman), h("p", "dim", "Watchman"), h("p", "title", "Nothing was started"), planned(data, 3));
    return;
  }
  const watch = data.watchman;
  let watched = h("p", "dim", "Watchman");
  const doing = data.phase === "closed" ? "Tell the Watchman what's next"
    : watch.not_started ? "Watchman is starting"
    : watch.running === false ? "Watchman isn't running"
      : watch.waiting ? watch.waiting + " to check" : "Nothing to check";
  if (data.phase === "closed" || watch.not_started || watch.running === false) watched = null;
  box.replaceChildren(h("p", "count", String(data.checked)), h("p", "dim", "of " + data.total + (data.incomplete ? " or more" : "") + " checked"),
    eye(watch), watched || "", h("p", "", doing),
    watch.running === false && data.phase !== "closed" ? h("p", "dim", "Type rally in a terminal to start it.") : "",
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

function drawRing(data, width, height, small) {
  const cx = width / 2, cy = height / 2;
  const r = small ? width / 2 - 24 : Math.min(224, height / 2 - 110, width / 2 - 210);
  const half = small ? 13 : 15;
  const P = (a, q) => [cx + q * Math.sin(a), cy - q * Math.cos(a)];
  const picture = s("svg", { viewBox: `0 0 ${width} ${height}`, role: "group",
    "aria-label": data.total ? `${data.checked} of ${data.total} stories checked. Arrow keys move between stories.` : "No stories" });
  const defs = patterns();
  picture.append(defs);
  const at = new Map();
  if (!data.total) {
    picture.append(s("circle", { class: "empty", cx, cy, r }));
    return { picture, at, cx, cy, r, P, segments: [] };
  }
  const goals = data.goals;
  const gap = goals.length > 1 ? Math.min(0.13, 1.2 / goals.length) : 0;
  const step = (2 * Math.PI - goals.length * gap) / data.total;
  const between = Math.min(0.022, step * 0.22);
  const segments = [];
  // One story alone is a whole ring, which an arc can't draw, so it stops just short.
  const arc = (a, b, i, o) => {
    const long = b - a > Math.PI ? 1 : 0;
    return `M${P(a, o)}A${o} ${o} 0 ${long} 1 ${P(b, o)}L${P(b, i)}A${i} ${i} 0 ${long} 0 ${P(a, i)}Z`;
  };
  let a = -Math.PI * 0.64;
  goals.forEach((goal, index) => {
    a += gap / 2;
    const from = a;
    for (const story of goal.stories) {
      const [b, c] = [a + between / 2, a + step - between / 2];
      const shape = arc(b, c, r - half, r + half);
      if (story.state === "verified") picture.append(s("path", { d: shape, fill: "var(--verified)", filter: "url(#blur)", opacity: "var(--shine)" }));
      const segment = s("path", { class: "seg", d: shape, fill: fillOf(story.state), stroke: colourOf(story.state),
        tabindex: segments.length ? -1 : 0, role: "link", "data-id": story.id, "pointer-events": "all",
        "aria-label": `${story.id}, ${nameOf(story.title) || "no title"}: ${WORDS[story.state] || "state not known"}${story.team ? ", " + story.team : ""}` });
      segment.story = story;
      if (data.total > 60) segment.style.strokeWidth = "0.8";
      segments.push(segment);
      picture.append(segment);
      at.set(story.id, (b + c) / 2);
      a += step;
    }
    const mid = (from + a) / 2;
    const low = Math.cos(mid) < -0.2;
    const q = low ? r - half - 9 : r - half - 19;
    const done = goal.stories.filter((story) => story.state === "verified").length;
    const count = `  ${done} of ${goal.stories.length}`;
    // Written along the inside of its own stretch, so it's cut to fit, and left out where it can't.
    const span = Math.min(a - from + gap / 2, Math.PI * 0.9);
    const room = Math.floor(span * q / (small ? 6.6 : 7.2)) - count.length;
    const name = String(goal.name || "");
    // A lone goal nobody named goes by its stories' prefix, and its count is already in the middle.
    const named = goals.length > 1 || !goal.stories.every((story) => story.id.startsWith(name + "-"));
    if (named && room >= 4) {
      const [start, end] = [mid - span / 2, mid + span / 2];
      const [one, two] = low ? [P(end, q), P(start, q)] : [P(start, q), P(end, q)];
      defs.append(s("path", { id: "goal-" + index, d: `M${one}A${q} ${q} 0 0 ${low ? 0 : 1} ${two}` }));
      const words = (name.length > room ? name.slice(0, room - 1).trimEnd() + "…" : name) + count;
      const path = s("textPath", { href: "#goal-" + index, startOffset: "50%", "text-anchor": "middle" }, words);
      picture.append(s("text", { class: "goal" }, path));
    }
    a += gap / 2;
  });
  return { picture, at, cx, cy, r, P, segments };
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
  if (team.waiting_for_you && team.not_begun) return timed("Hasn't begun, may be asking you: rally attach " + team.name, null, "", "you");
  if (team.waiting_for_you) return timed("Waiting for you, ", team.waiting_for_you, ": rally attach " + team.name, "you");
  const stopped = team.stopped;
  if (stopped && stopped.on_you) return timed("Waiting for you, ", stopped.at_ms, "", "you");
  if (team.not_started) return timed("Waiting for the Watchman to start it", null, "");
  if (stopped) return timed(stopped.on ? ["Waiting for ", keep(stopped.on + ","), " "] : "Waiting, ", stopped.at_ms, "");
  const before = { claimed: "Building, ", sent_back: "Sent back ", in_review: "Handed in " }[team.state];
  if (!before) return timed("Free", null, "");
  return timed(before, team.at_ms, team.state === "claimed" ? "" : " ago");
}

// Where each team goes: on the side its story is on, in the same order down the page, so that no two
// threads cross, and pushed apart until none overlap.
function placeTeams(teams, ring, height) {
  const sides = { left: [], right: [] };
  const idle = [];
  for (const team of teams) {
    const angle = team.story ? ring.at.get(team.story) : undefined;
    if (angle === undefined) { idle.push({ team, y: height }); continue; }
    sides[Math.sin(angle) >= 0 ? "right" : "left"].push({ team, angle, y: ring.cy - (ring.r + 60) * Math.cos(angle) });
  }
  const most = Math.max(Math.ceil(teams.length / 2), 1);
  for (const [from, to] of [["left", "right"], ["right", "left"]]) {
    while (sides[from].length > most) {
      // The one nearest the top or bottom crosses over with the shortest thread.
      const near = sides[from].reduce((best, spot) => Math.abs(Math.sin(spot.angle)) < Math.abs(Math.sin(best.angle)) ? spot : best);
      sides[from].splice(sides[from].indexOf(near), 1);
      sides[to].push(near);
    }
  }
  for (const spot of idle) sides[sides.left.length <= sides.right.length ? "left" : "right"].push(spot);
  for (const side of ["left", "right"]) {
    const list = sides[side].sort((a, b) => a.y - b.y);
    const top = 36, bottom = height - 36;
    const apart = Math.min(92, (bottom - top) / Math.max(list.length - 1, 1));
    // With nobody on a story, they stand evenly beside the ring.
    if (idle.length === teams.length) list.forEach((spot, i) => { spot.y = ring.cy + (i - (list.length - 1) / 2) * apart; });
    list.forEach((spot, i) => { spot.y = Math.max(spot.y, top + i * apart, i ? list[i - 1].y + apart : top); });
    for (let i = list.length - 1; i >= 0; i--) list[i].y = Math.min(list[i].y, bottom - (list.length - 1 - i) * apart);
    const reach = ring.r + 74;
    for (const spot of list) {
      const dy = spot.y - ring.cy;
      const out = Math.max(Math.sqrt(Math.max(0, reach * reach - dy * dy)), 96);
      spot.x = ring.cx + (side === "right" ? out : -out);
      spot.side = side;
    }
  }
  return [...sides.left, ...sides.right];
}

// From a story to its team. Where they're far apart it goes round the outside, each in its own lane,
// so that it never crosses the ring.
function thread(ring, angle, x, y, lane) {
  const start = ring.P(angle, ring.r + 17);
  let turn = Math.atan2(x - ring.cx, ring.cy - y) - angle;
  while (turn > Math.PI) turn -= 2 * Math.PI;
  while (turn < -Math.PI) turn += 2 * Math.PI;
  if (Math.abs(turn) < 0.5) return `M${start}Q${ring.P(angle, ring.r + 56)} ${x} ${y}`;
  const q = ring.r + 24 + (lane % 9) * 4;
  const ease = Math.sign(turn) * 0.1;
  return `M${start}Q${ring.P(angle, q)} ${ring.P(angle + ease, q)}`
    + `A${q} ${q} 0 ${Math.abs(turn) - 0.2 > Math.PI ? 1 : 0} ${turn > 0 ? 1 : 0} ${ring.P(angle + turn - ease, q)}`
    + `Q${ring.P(angle + turn, q)} ${x} ${y}`;
}

function drawTeams(data, ring, width, height, small) {
  const list = h("ul", data.teams.length > 8 ? "many" : "");
  list.id = "teams";
  list.setAttribute("aria-label", "Teams");
  const spots = small ? data.teams.map((team) => ({ team })) : placeTeams(data.teams, ring, height);
  let lane = 0;
  for (const { team, angle, x, y, side } of spots) {
    const off = team.running === false;
    const colour = off ? "var(--wrong)" : colourOf(team.state);
    const item = h("li", "team" + (side ? " " + side : "") + (off ? " off" : ""), h("b", "", String(team.name)),
      team.story ? h("p", "", String(nameOf(team.title) || team.story)) : null, teamWords(team));
    if (team.stopped && team.stopped.note) item.title = String(team.stopped.note);
    item.style.setProperty("--state", colour);
    if (!small) {
      item.style.top = y + "px";
      item.style.width = Math.min(230, (side === "right" ? width - x : x) - 24) + "px";
      if (side === "right") item.style.left = x + 22 + "px"; else item.style.right = width - x + 22 + "px";
      if (angle !== undefined) {
        ring.picture.append(s("path", { class: "thread", stroke: colour, d: thread(ring, angle, x, y, lane++) }));
      }
      if (team.story && !off && !team.not_started) ring.picture.append(s("circle", { class: "halo", cx: x, cy: y, r: 19, fill: colour, filter: "url(#blur)" }));
      const orb = s("circle", { class: "orb", cx: x, cy: y, r: 10, stroke: colour });
      if (off) orb.setAttribute("stroke-dasharray", "4 3");
      ring.picture.append(orb);
      if (off) ring.picture.append(s("path", { d: `M${x - 3.5} ${y - 3.5}l7 7m0 -7l-7 7`, stroke: colour, "stroke-width": 2 }));
      else if (team.stopped || team.waiting_for_you) ring.picture.append(s("path", { d: `M${x - 3} ${y - 4}v8M${x + 3} ${y - 4}v8`, stroke: colour, "stroke-width": 2 }));
    }
    list.append(item);
  }
  return list;
}

// The Board's columns: what each holds, and whose word it is.
const COLUMNS = [
  ["Not started", ["ready"]], ["Being built", ["sent_back", "claimed"]],
  ["Waiting for a check", ["in_review"]], ["Checked", ["verified"]],
];

function mark(state) {
  return s("svg", { class: "mark", viewBox: "0 0 22 12", "aria-hidden": "true" },
    s("rect", { x: 1, y: 1, width: 20, height: 10, rx: 2, fill: fillOf(state), stroke: colourOf(state), "stroke-width": 1.2 }));
}

function card(story, goal, team) {
  const link = h("a", "", String(nameOf(story.title) || story.id));
  link.href = "/details#/story/" + encodeURIComponent(story.id);
  const facts = [story.title ? story.id : null, story.state === "ready" ? null : story.team].filter(Boolean)
    .flatMap((fact, i) => [i ? " · " : null, keep(String(fact))]);
  const on = team && team.story === story.id ? team : null;
  const stuck = on && (on.running === false || on.not_started || on.waiting_for_you || on.stopped);
  const item = h("li", "", mark(story.state), h("div", "", link, h("small", "", ...facts),
    stuck ? teamWords(on) : story.state === "sent_back" ? timed("Sent back ", story.at_ms, " ago", "back")
      : story.state === "ready" ? null : timed("", story.at_ms, story.state === "claimed" ? "" : " ago")));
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
    const part = s("svg", { "aria-hidden": "true" }, s("rect", { width: "100%", height: "100%", fill: fillOf(state), stroke: colourOf(state), "stroke-width": 2 }));
    part.style.flexGrow = count;
    return count ? part : null;
  }));
  progress.id = "progress";
  box.append(progress, h("p", "", h("b", "", String(data.checked)), " of " + data.total + (data.incomplete ? " or more" : "") + " checked"));
  const teamOf = (story) => (data.teams || []).find((team) => team.story === story.id);
  const known = COLUMNS.flatMap(([, states]) => states);
  const columns = COLUMNS.map(([name, states]) => [name, all.filter(({ story }) => states.includes(story.state))]);
  const others = all.filter(({ story }) => !known.includes(story.state));
  if (others.length) columns.push(["State not known", others]);
  const board = h("div", "", ...columns.map(([name, list]) => {
    // What has waited longest is first, and what was checked last is.
    const newest = name === "Checked" ? -1 : 1;
    // Those not started keep the order they were numbered in.
    if (name !== "Not started") list.sort((a, b) => ((a.story.at_ms || 0) - (b.story.at_ms || 0)) * newest);
    const folds = ["Checked", "Not started"].includes(name) && list.length > FOLDED + 3;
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
    return h("section", list.length ? "" : "none", h("h2", "", name, h("span", "", String(list.length))), stories, more);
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

function flameOf(kind) {
  return s("svg", { viewBox: "0 0 18 26", role: "img", "aria-label": "Lamplighter" },
    s("path", { class: "flame " + kind, d: "M9 1C14 8 17 12 17 17a8 8 0 0 1-16 0C1 12 6 9 9 1Z" }));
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
      ? h("small", "", "Rally may have stopped or started again. Type ", h("code", "", "rally view"),
          " to open the dashboard.")
      : "";
    return box.replaceChildren(flameOf("unknown"),
      h("div", "", h("span", "", problem ? "Can't reach Rally" : "Not known now"), lost));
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
      : asking.length ? (asking.length === 1 ? asking[0].name + (asking[0].not_begun ? " hasn't begun" : " is waiting for you") : asking.length + " agents are waiting for you")
      : waiting.length ? "Teams not started yet"
      : parts.unsent ? parts.unsent[0]
      : parts.ok ? "Everything is running" : "Lamplighter";
  // The team's own line says how to see it; the Lamplighter has none.
  const attach = asking.length && !wrong && lamp.waiting_for_you ? h("small", "", "rally attach lamplighter") : null;
  // Rally can't see whether that's the trust question, a sign-in or something else.
  const check = attach || (parts.shown && lamp.running !== false ? h("small", "", parts.shown[1])
    : lamp.not_started === "waiting" ? h("small", "", "The Watchman's window may be asking you something first")
    : lamp.not_started ? null
    : parts.unsent && words === parts.unsent[0] ? h("small", "", parts.unsent[1])
    : lamp.check === "unknown" ? timed(parts.ok === null ? "Not known" : lamp.running === false ? "Type rally in a terminal" : "Lamplighter hasn't looked yet", null, "")
    : timed("Lamplighter looked ", lamp.at_ms, lamp.check === "late" ? " ago, late" : " ago", lamp.check === "late" ? "wrong" : ""));
  box.replaceChildren(flameOf(flame),
    h("div", "", h("span", wrong ? "wrong" : "", words), check || ""));
}

// Why words already written can't be sent now, or null.
function whyNot(ask, can) {
  if (ask.gone) {
    const items = (status.ledger && status.ledger.inbox && status.ledger.inbox.items) || [];
    const closed = items.some((item) => item.seq === ask.seq && item.closed);
    return (closed ? "This was closed while you were writing." : "This is no longer in Rally's list.") + " These words weren't sent; they're kept here.";
  }
  if (can && ask.answerable) return null;
  const reason = status.answers && status.answers.reason;
  return "This can't be answered from here now" + (reason ? ": " + reason : "") + ". Your words are kept.";
}

function answerBox(ask, stop) {
  const draft = drafts.get(ask.seq);
  if (!draft) {
    const open = h("button", ask.answer ? "quiet" : "", ask.answer ? "Change" : "Answer");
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
  text.setAttribute("aria-label", "Your answer");
  text.setAttribute("aria-describedby", "keys-" + ask.seq);
  text.enterKeyHint = "send";
  const send = h("button", "", draft.sending ? "Sending…" : "Send");
  send.type = "submit";
  send.disabled = Boolean(draft.sending || stop) || !draft.text.trim();
  const cancel = h("button", "quiet", ask.gone ? "Discard" : "Cancel");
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
  const keys = h("small", "keys", "Enter sends, Shift+Enter makes a new line");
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
          draft.said += " It says: “" + String(body.answer.text || "") + "”. Send again to replace it.";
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
  box.replaceChildren(...cards.map((ask) => {
    const done = ask.answer && typeof ask.answer === "object";
    const says = done ? "asked you" : { question: "asks you", notice: "tells you" }[ask.kind] || "needs you";
    const link = h("a", "", "Details");
    link.href = "/details#/inbox/" + ask.seq;
    return h("article", "ask" + (done || ask.kind === "notice" ? " notice" : ask.urgent ? " urgent" : ""),
      h("b", "", ask.urgent && !done ? "Urgent: " : null, keep(String(ask.from || "Someone")), " " + says),
      h("p", "", String(ask.text || "")), ask.ask ? h("p", "", String(ask.ask)) : null,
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
  if (drawAsks(false)) force = true; // The sky's width changed with it.
  if (now === drawn && !force) return;
  drawn = now;
  byId("name").replaceChildren(String(data.name || "Rally"),
    data.phase === "closed" ? timed("Closed ", data.closed_at_ms, " ago") : "");
  document.title = (data.name ? data.name + " · " : "") + "Rally";
  drawLamplighter(data);
  if (onBoard) {
    const focus = document.activeElement && document.activeElement.closest("[data-story]");
    byId("sky").replaceChildren(drawBoard(data));
    middle(data, null);
    const again = focus && [...document.querySelectorAll("[data-story]")].find((item) => item.dataset.story === focus.dataset.story);
    if (again) again.querySelector("a").focus();
    byId("key").className = data.total ? "" : "none";
    return;
  }
  const focused = document.activeElement && document.activeElement.dataset ? document.activeElement.dataset.id : null;
  const sky = byId("sky"), small = narrow();
  const width = small ? Math.min(460, document.documentElement.clientWidth - 32) : sky.clientWidth;
  const height = small ? width : sky.clientHeight;
  const ring = drawRing(data, width, height, small);
  const centre = h("div");
  centre.id = "middle";
  // Clear of the goals' names along the inside of the ring.
  centre.style.width = Math.min(250, 1.5 * (ring.r - 42)) + "px";
  if (ring.r < 185) centre.className = "tight";
  const teams = data.teams && data.teams.length ? drawTeams(data, ring, width, height, small) : null;
  if (small) {
    const holder = h("div", "", ring.picture, centre);
    holder.id = "ring";
    centre.style.left = centre.style.top = "50%";
    sky.replaceChildren(holder, ...(teams ? [teams] : []));
  } else {
    centre.style.left = ring.cx + "px";
    centre.style.top = ring.cy + "px";
    sky.replaceChildren(ring.picture, centre, ...(teams ? [teams] : []));
  }
  middle(data, null);
  wireRing(data, ring.segments);
  const again = focused && ring.segments.find((segment) => segment.dataset.id === focused);
  if (again) again.focus();
  byId("key").className = data.total ? "" : "none";
}

function drawKey() {
  const means = (state, words) => h("span", "", mark(state), words);
  byId("key").replaceChildren(means("verified", "Checked, not by its own team"), means("claimed", "Being built"),
    means("in_review", "Waiting for a check"), means("sent_back", "Sent back to be fixed"), means("ready", "Not started"));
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

let resizing = 0;
window.addEventListener("resize", () => { clearTimeout(resizing); resizing = setTimeout(() => draw(true), 120); });
document.body.classList.toggle("board", onBoard);
document.querySelectorAll("nav a").forEach((link) => {
  if (new URL(link.href).pathname === location.pathname) link.setAttribute("aria-current", "page");
});
drawKey();
// Which reading this is comes first: taken after the status, a change between the two would be missed.
checkFresh().then(refresh);
setInterval(refresh, 30000);
setInterval(checkFresh, 3000);
setInterval(tick, 1000);
