// RAL-84: sign in to the viewer the way the operator does, in a real headless Chrome: open the
// one-time code's address, press "Sign in", and see whether the board loads. curl-driven tests
// send whatever headers they're written with, so they missed RAL-83, where Chrome's own
// `Origin: null` under a no-referrer policy made the button fail every time.
//
// Usage: node tests/browser/sign-in.mjs <code URL> <chrome command...>
// Prints one JSON line: what the code page showed, and what pressing the button led to.
// Needs Node 22 or later, for the global WebSocket. Speaks the Chrome DevTools Protocol directly,
// so nothing is installed.

import { spawn, spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";

const [, , url, ...chrome] = process.argv;
if (!url || !chrome.length) {
  console.error("usage: node sign-in.mjs <code URL> <chrome command...>");
  process.exit(2);
}

const windowSize = process.env.RALLY_BROWSER_WINDOW || "1500,1000";
if (!/^[0-9]{2,5},[0-9]{2,5}$/.test(windowSize)) {
  console.error("RALLY_BROWSER_WINDOW is width,height in pixels, such as 800,1000");
  process.exit(2);
}
const profile = mkdtempSync(join(tmpdir(), "rally-browser-"));
// The app is found wherever `flatpak` appears, so a wrapper in front of it (as RAL-160's tests use)
// still has its sandboxed profile cleaned up.
const flatpakAt = chrome.findIndex((arg) => basename(arg) === "flatpak");
const flatpakApp = flatpakAt >= 0
  ? chrome.slice(flatpakAt).find((arg) => /^[\w-]+(\.[\w-]+){2,}$/.test(arg))
  : null;
const sandboxed = flatpakApp && process.env.XDG_RUNTIME_DIR
  ? join(process.env.XDG_RUNTIME_DIR, ".flatpak", flatpakApp, "tmp", basename(profile))
  : null;
const chromeArgs = [
  "--headless=new",
  "--no-first-run",
  "--no-default-browser-check",
  "--disable-gpu",
  // No component downloads: each run's updater left a .crx and a fetcher folder in /tmp, which
  // under flatpak is the sandbox's, in the runtime directory, and isn't the profile, so nothing
  // removed them (1,971 entries, 188 MB, by 2026-11-13; RAL-150). Flatpak's wrapper sets TMPDIR
  // to /tmp, so they can't be sent to the profile instead.
  "--disable-component-update",
  "--disable-default-apps",
  // A desktop window, as the operator views it (RAL-92), rather than headless's 800x600; a test
  // can ask for another with RALLY_BROWSER_WINDOW, as "width,height" (RAL-111).
  "--window-size=" + windowSize,
  "--remote-debugging-port=0",
  "--user-data-dir=" + profile,
  "about:blank",
];

// RAL-160: Chrome's standard error is kept, the last 4 KB of it, and given with every failure, so
// a browser that dies says why. Under load on Murph headless Chrome twice aborted at start inside
// flatpak's zypak spawn helper (an assertion in libsystemd's bus code), and its words were lost.
const STDERR_KEPT = 4096;
let browser = null;
let stderrTail = "";
// A crash at start that was tried once more: its status and what Chrome said.
let firstAbort = null;
// When that crash at start was seen, in milliseconds, to tie its core to this run (RAL-183).
let firstCrashMs = null;
// When this run began, to the second, for coredumpctl's --since (RAL-179).
const startedAt = Math.floor(Date.now() / 1000);

function launch() {
  stderrTail = "";
  const child = spawn(chrome[0], [...chrome.slice(1), ...chromeArgs], {
    stdio: ["ignore", "ignore", "pipe"],
  });
  child.stderr.on("data", (chunk) => {
    stderrTail = (stderrTail + chunk).slice(-STDERR_KEPT);
  });
  return child;
}

// Under `flatpak run <app>`, killing the launcher leaves the sandboxed Chrome running, and the
// sandbox keeps its own /tmp, so a profile made under it lives in the runtime directory instead.
// Each run used to leave a whole headless Chrome and a 170 MB profile behind there, until that
// small tmpfs filled and Chrome couldn't start (2026-11-06). So ask Chrome to close itself, over
// its DevTools endpoint, and remove the profile from wherever the sandbox put it.
let browserEndpoint = null;

// Every process of this run's Chrome, found by its profile's name, which no other run shares.
const profileName = basename(profile);
const running = () => spawnSync("pgrep", ["-f", "--", profileName]).stdout.toString().trim() !== "";
const signal = (name) => spawnSync("pkill", ["-" + name, "-f", "--", profileName]);
const pause = (ms) => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);

// RAL-150: whatever happened, no Chrome of this run is left. The launcher's exit doesn't say the
// sandboxed Chrome has gone, and Browser.close can take longer than any wait under load, so each
// process is found by its profile and asked to stop, then killed, and checked gone.
function reap() {
  if (browser) browser.kill("SIGTERM");
  for (const [name, wait] of [["TERM", 3000], ["KILL", 3000]]) {
    if (!running()) return;
    signal(name);
    for (let waited = 0; waited < wait && running(); waited += 100) pause(100);
  }
}

let finished = false;
function finish(code, value) {
  if (finished) return;
  finished = true;
  // Where the profile was, so a test can check nothing of it survives the run (RAL-97).
  if (value !== undefined) {
    const said = { ...value, profiles: [profile, sandboxed].filter(Boolean) };
    // What Chrome said, with any failure (RAL-160); and an abort at start that was retried, always.
    if (code !== 0 && said.chrome_stderr === undefined) said.chrome_stderr = stderrTail;
    if (firstAbort) said.retried_after_abort = firstAbort;
    if (code !== 0 && exitSeen && said.exit === undefined) said.exit = exitSeen;
    console.log(JSON.stringify(said));
  }
  // This run's Chrome processes as it ends, by their profile, so a core can be told as this run's.
  const ours = ourPids();
  let cleaned = false;
  const done = (closed) => {
    if (cleaned) return;
    cleaned = true;
    reap();
    for (const dir of [profile, sandboxed]) {
      if (dir) try { rmSync(dir, { recursive: true, force: true }); } catch { /* still held */ }
    }
    // RAL-179: Chrome's exit as it was closed came through the launcher; a crash there is said,
    // and its core waited for a moment, since systemd writes it after the process has gone.
    const crashed = closed && isCrash(closed.code, closed.signal);
    if (crashed) {
      process.stderr.write(`sign-in.mjs: Chrome ${crashWord(closed)} at teardown `
        + `(${closed.signal || closed.code}) at ${exitFacts(browser).at}, after the run had its answer; `
        + `the result stands; the end of what it said: ${JSON.stringify(stderrTail.slice(-600))} (RAL-179)\n`);
    }
    sayCores(ours, crashed ? 3000 : 0);
    process.exit(code);
  };
  if (!browser || !browserEndpoint || browser.exitCode !== null) return done();
  // The launcher exits once Chrome has closed, so remove the profile only then, or Chrome writes
  // it back while shutting down; give up waiting after a few seconds.
  browser.once("exit", (exitCode, exitSignal) => done({ code: exitCode, signal: exitSignal }));
  setTimeout(done, 5000);
  try {
    const closer = new WebSocket(browserEndpoint);
    closer.onopen = () => closer.send(JSON.stringify({ id: 1, method: "Browser.close" }));
  } catch { /* the timeout still cleans up */ }
}
// A start has 45 s to sign in. RAL-205: the retry after a crash at start gets a fresh 45 s, since
// under load a slow crashed start would otherwise eat into the retry's time. A run still ends
// within two budgets, by construction: the retry's timer is set only while the first is pending
// (had it fired, finish would have exited), so the retry's deadline is under 90 s from the start,
// and there's only one retry. So no separate cap is kept.
const BUDGET_MS = 45000;
const timedOut = () => finish(1, { error: "timed out" });
let timer = setTimeout(timedOut, BUDGET_MS);
// A step that throws, such as a fetch refused or a reply without a result, still ends in finish,
// so its cleanup runs (RAL-150); before, node exited at once and left Chrome running.
process.on("uncaughtException", (error) => finish(1, { error: "the script failed: " + error }));
process.on("unhandledRejection", (error) => finish(1, { error: "the script failed: " + error }));
for (const name of ["SIGINT", "SIGTERM", "SIGHUP"]) {
  process.on(name, () => finish(1, { error: "stopped by " + name }));
}
// A failure that ends the run here: finish cleans up and exits, and nothing after it runs.
const fail = (value) => {
  finish(1, value);
  return new Promise(() => {});
};
// RAL-160, RAL-179: a crash at start is an abort (134, SIGABRT) or a segfault (139, SIGSEGV), both
// seen inside flatpak's zypak spawn helper on Murph. Under flatpak the launcher exits with 128 plus
// the signal; run directly, Chrome dies by the signal itself.
const isAbort = (code, signal) => code === 134 || signal === "SIGABRT";
const isCrash = (code, signal) => isAbort(code, signal) || code === 139 || signal === "SIGSEGV";
const crashWord = ({ code, signal }) => (isAbort(code, signal) ? "aborted" : "crashed");

// RAL-179: a Chrome that crashes as it's closed, after the run has its answer, fails nothing and
// was seen nowhere (the lamplighter found one only in coredumpctl, 2026-11-14 05:29:59). So, at the
// end, this run's crashed Chrome is said on standard error: from the launcher's exit, if Chrome's
// own exit came through it; and from coredumpctl, each Chrome core dumped since this run began,
// said as this run's when its pid was one of this run's processes, and otherwise as perhaps a run
// alongside. Observed only: it never changes the run's result.
const coredumpctl = process.env.RALLY_BROWSER_COREDUMPCTL || "coredumpctl";
function chromeCores() {
  const out = spawnSync(coredumpctl, ["list", "--json=short", "--no-pager", "-q", `--since=@${startedAt}`], {
    encoding: "utf8", timeout: 3000,
  });
  if (out.status !== 0 || !out.stdout) return [];
  try {
    return JSON.parse(out.stdout).filter((core) => /chrom/.test(basename(String(core.exe || ""))));
  } catch { return []; }
}
const signalNames = { 6: "SIGABRT", 11: "SIGSEGV", 4: "SIGILL", 7: "SIGBUS", 5: "SIGTRAP" };
function sayCores(ours, wait) {
  let cores = chromeCores();
  for (let waited = 0; !cores.length && waited < wait; waited += 250) {
    pause(250);
    cores = chromeCores();
  }
  for (const core of cores) {
    const at = new Date(Number(core.time) / 1000).toISOString().replace(/\.\d+Z$/, "Z");
    // RAL-183: a crash at start has gone before any pid of it can be taken, so a core within 2 s of
    // this run's own crash at start is said as that one's, by time; a pid can't say it.
    const nearOwnCrash = firstCrashMs !== null
      && Math.abs(Number(core.time) / 1000 - firstCrashMs) <= 2000;
    const whose = ours.has(Number(core.pid))
      ? "one of this run's processes"
      : nearOwnCrash
        ? "within 2 s of this run's own crash at start, so most likely that one"
        : "not one of this run's processes, so perhaps a run alongside";
    process.stderr.write(`sign-in.mjs: a Chrome core was dumped at ${at}, pid ${core.pid} (${whose}), `
      + `${signalNames[core.sig] || "signal " + core.sig}, ${core.exe} (RAL-179)\n`);
  }
}
const ourPids = () => new Set(spawnSync("pgrep", ["-f", "--", profileName]).stdout.toString()
  .split(/\s+/).filter(Boolean).map(Number));

// What the machine looked like when Chrome exited, so a failure can be tied to its own records
// (the lamplighter, RAL-160): the time to the second, which coredumpctl lists a crash by; the pid
// this script held, which under flatpak is the launcher's, not Chrome's; the load; and whether the
// document portal's mount was there, whose loss broke the browser tests on 2026-11-13.
function exitFacts(child) {
  const read = (path) => { try { return readFileSync(path, "utf8"); } catch { return ""; } };
  const uid = typeof process.getuid === "function" ? process.getuid() : null;
  const docMount = uid === null ? null
    : read("/proc/self/mountinfo").split("\n").filter((line) => line.includes(` /run/user/${uid}/doc `)).length;
  return {
    at: new Date().toISOString().replace(/\.\d+Z$/, "Z"),
    pid: child ? child.pid : null,
    pid_is: flatpakApp ? "the flatpak launcher; Chrome's own pid is inside the sandbox" : "Chrome",
    loadavg: read("/proc/loadavg").split(" ").slice(0, 3).join(" ") || null,
    doc_portal_mounted: docMount === null ? null : docMount > 0,
  };
}
// The facts of the exit that ended the run, if Chrome's exit did.
let exitSeen = null;

// One start: Chrome launched, its DevTools endpoint found, a page connected, and the code page
// loaded. If Chrome exits first, it throws that exit, so an abort at start can be told apart.
async function startOnce() {
  browserEndpoint = null;
  const child = launch();
  browser = child;
  const died = new Promise((_, reject) => {
    child.once("exit", (code, signal) => {
      exitSeen = exitFacts(child);
      reject(Object.assign(new Error("exited"), { exit: { code, signal } }));
    });
  });
  died.catch(() => {});
  const guard = (promise) => Promise.race([promise, died]);

  // Chrome says where its DevTools endpoint is on standard error.
  const endpoint = await guard(new Promise((resolve) => {
    let text = "";
    child.stderr.on("data", (chunk) => {
      text += chunk;
      const match = /DevTools listening on (ws:\/\/[^\s]+)/.exec(text);
      if (match) {
        browserEndpoint = match[1];
        resolve(new URL(match[1]));
      }
    });
  }));

  const target = await guard((async () =>
    (await fetch(`http://${endpoint.host}/json/new?about:blank`, { method: "PUT" })).json())());
  const socket = new WebSocket(target.webSocketDebuggerUrl);
  await guard(new Promise((resolve, reject) => { socket.onopen = resolve; socket.onerror = reject; }));
  let id = 0;
  const pending = new Map();
  const loads = [];
  socket.onmessage = (event) => {
    const message = JSON.parse(event.data);
    if (message.id && pending.has(message.id)) {
      pending.get(message.id)(message);
      pending.delete(message.id);
    } else if (message.method === "Page.loadEventFired") {
      loads.splice(0).forEach((resolve) => resolve());
    } else if (message.method === "Runtime.bindingCalled" && message.params.name === "sendInput") {
      // RAL-334: a probe presses real keys: sendInput(JSON of [method, params]), then `inputDone` is called.
      const [method, params] = JSON.parse(message.params.payload);
      if (method.startsWith("Input.")) send(method, params).then(() => evaluate("inputDone()"));
    }
  };
  const send = (method, params = {}) => new Promise((resolve) => {
    const n = ++id;
    pending.set(n, resolve);
    socket.send(JSON.stringify({ id: n, method, params }));
  });
  const loaded = () => new Promise((resolve) => loads.push(resolve));
  const evaluate = async (expression) => {
    const reply = await send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
    return reply.result.result.value;
  };

  await guard(send("Page.enable"));
  await guard(send("Runtime.enable"));
  await guard(send("Runtime.addBinding", { name: "sendInput" }));
  // Chrome won't make a window narrower than 500 pixels, so a phone's width, such as 390, is
  // emulated as a mobile viewport instead (RAL-125).
  const [windowWidth, windowHeight] = windowSize.split(",").map(Number);
  if (windowWidth < 500) {
    await guard(send("Emulation.setDeviceMetricsOverride",
      { width: windowWidth, height: windowHeight, deviceScaleFactor: 1, mobile: true }));
  }
  const load = loaded();
  await guard(send("Page.navigate", { url }));
  await guard(load);
  return { send, loaded, evaluate };
}

// RAL-160: an abort at start (exit 134, or SIGABRT, before the code page has loaded) is tried once
// more, and said: on standard error now, and as `retried_after_abort` in what's printed. RAL-179:
// a segfault at start (139, or SIGSEGV) as well. Once only: a second crash, or any other exit,
// fails with what Chrome said each time, so a Chrome that crashes every time still fails.
// Nothing more is papered over.
const exitStatus = ({ code, signal }) => signal || code;
let page;
try {
  page = await startOnce();
} catch (error) {
  if (!error.exit) throw error;
  firstCrashMs = Date.now();
  const first = { status: exitStatus(error.exit), ...exitSeen, chrome_stderr: stderrTail };
  if (!isCrash(error.exit.code, error.exit.signal)) {
    await fail({ error: `the browser exited with ${first.status} before the page loaded` });
  }
  reap();
  for (const dir of [profile, sandboxed]) {
    if (dir) try { rmSync(dir, { recursive: true, force: true }); } catch { /* still held */ }
  }
  firstAbort = first;
  process.stderr.write(`sign-in.mjs: Chrome ${crashWord(error.exit)} at start (${first.status}) at ${first.at}, pid ${first.pid} `
    + `(${first.pid_is}), load ${first.loadavg}, document portal mounted: ${first.doc_portal_mounted}; `
    + `trying once more (RAL-160). What it said:\n${first.chrome_stderr}\n`);
  clearTimeout(timer);
  timer = setTimeout(timedOut, BUDGET_MS);
  try {
    page = await startOnce();
  } catch (again) {
    if (!again.exit) throw again;
    const status = exitStatus(again.exit);
    await fail({
      error: isCrash(again.exit.code, again.exit.signal)
        ? `Chrome ${isAbort(error.exit.code, error.exit.signal) && isAbort(again.exit.code, again.exit.signal)
          ? "aborted" : "crashed"} at start twice (${first.status}, then ${status})`
        : `the browser exited with ${status} before the page loaded, after a crash at start`,
    });
  }
}
const { send, loaded, evaluate } = page;
// From here, the browser exiting is a failure, with what it said.
browser.on("exit", (code, signal) => {
  exitSeen = exitFacts(browser);
  finish(1, { error: "the browser exited with " + (signal || code) });
});
if (browser.exitCode !== null) await fail({ error: "the browser exited with " + browser.exitCode });

const codePage = await evaluate(`({
  path: location.pathname + location.search.replace(/code=[0-9a-f]+/, "code=…"),
  button: Boolean(document.querySelector('form[method="post"] button[type="submit"]')),
  referrer: (document.querySelector('meta[name="referrer"]') || {}).content || null,
})`);
if (!codePage.button) await fail({ codePage, error: "no Sign in button" });

let load = loaded();
await evaluate(`document.querySelector('form[method="post"] button[type="submit"]').click(); true`);
await load;
const after = await evaluate(`(async () => {
  const response = await fetch("/api/status", { cache: "no-store" });
  return {
    path: location.pathname,
    text: document.body.innerText.slice(0, 200),
    status: response.status,
  };
})()`);
// The board is the details page since RAL-282; a test of another page names it in RALLY_BROWSER_PAGE.
if (process.env.RALLY_BROWSER_PROBE) {
  const details = loaded();
  await send("Page.navigate", { url: new URL(process.env.RALLY_BROWSER_PAGE || "/details", url).href });
  await details;
}
// A test can look further at the signed-in board: RALLY_BROWSER_PROBE names a file holding one
// JavaScript expression, which may be async, evaluated in the page; its value is printed as `probe`.
// With RALLY_BROWSER_SCHEMES, a comma-separated list such as "light,dark", the probe runs once under
// each emulated prefers-color-scheme as well, printed as `probes` by scheme (RAL-91).
let probe;
let probes;
// RAL-190: the board draws from the page's own fetch of /api/status, which the load event doesn't wait
// for, so a probe begun at once could read a board not yet drawn. On Murph the first draw beat the
// probe by about 20 ms; on a loaded hosted runner it lost (PR #275: the ages probe read no ages, then
// five 2.5 s later). The page was right: it can't show ages before it has read any. So before any
// probe, wait up to 20 s for the page's first answer to be shown, a drawn board (`drawnAt`, set once
// `show` has drawn) or its own warning that it couldn't read or draw one, and say which.
let firstDraw;
if (process.env.RALLY_BROWSER_PROBE) {
  firstDraw = await evaluate(`(async () => {
    if (typeof drawnAt === "undefined") return "not the board";
    const until = Date.now() + 20000;
    while (drawnAt === null && freshnessProblem === null && Date.now() < until) {
      await new Promise((r) => setTimeout(r, 50));
    }
    return drawnAt !== null ? "drawn" : freshnessProblem !== null ? "the page's warning: " + freshnessProblem : "none within 20 s";
  })()`);
}
if (process.env.RALLY_BROWSER_PROBE) {
  const { readFileSync } = await import("node:fs");
  const expression = readFileSync(process.env.RALLY_BROWSER_PROBE, "utf8");
  probe = await evaluate(expression);
  if (process.env.RALLY_BROWSER_SCHEMES) {
    probes = {};
    for (const scheme of process.env.RALLY_BROWSER_SCHEMES.split(",")) {
      await send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: scheme }] });
      probes[scheme] = await evaluate(expression);
    }
  }
}
// RAL-193: what a page keeps across a reload, such as a folded panel: RALLY_BROWSER_RELOAD_PROBE names a
// file holding one more expression, evaluated after the page is reloaded, printed as `reloaded`.
let reloaded;
if (process.env.RALLY_BROWSER_RELOAD_PROBE) {
  const { readFileSync } = await import("node:fs");
  const expression = readFileSync(process.env.RALLY_BROWSER_RELOAD_PROBE, "utf8");
  const reload = loaded();
  await send("Page.reload", { ignoreCache: true });
  await reload;
  reloaded = await evaluate(expression);
}
// RAL-352: what a browser keeps when the viewer comes back on another port, as it does at each start:
// RALLY_BROWSER_MOVED_URL is a code's address on that port, which this same browser signs in at, and
// RALLY_BROWSER_MOVED_PROBE a file holding an expression evaluated there on RALLY_BROWSER_PAGE, printed as `moved`.
let moved;
if (process.env.RALLY_BROWSER_MOVED_URL) {
  const there = process.env.RALLY_BROWSER_MOVED_URL;
  for (const step of [
    () => send("Page.navigate", { url: there }),
    () => evaluate(`document.querySelector('form[method="post"] button[type="submit"]').click(); true`),
    () => send("Page.navigate", { url: new URL(process.env.RALLY_BROWSER_PAGE || "/details", there).href }),
  ]) {
    const next = loaded();
    await step();
    await next;
  }
  moved = await evaluate(readFileSync(process.env.RALLY_BROWSER_MOVED_PROBE, "utf8"));
}
clearTimeout(timer);
finish(0, { codePage, after, firstDraw, probe, probes, reloaded, moved });
