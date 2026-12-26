"use strict";
// sessionsnap UI. Every action is one sessionsnap command sent to POST /api/run; the page only displays.

// The key arrives in the link's fragment (#t=…), which the browser never sends to the server.
// Keep it for reloads of this tab and take it out of the address bar.
function takeToken() {
  const m = location.hash.match(/^#t=([0-9a-f]+)$/);
  if (m) {
    try {
      sessionStorage.setItem("sessionsnap-token", m[1]);
    } catch {
      // Storage can be unavailable; the key still works until the tab reloads.
    }
    history.replaceState(null, "", location.pathname);
    return m[1];
  }
  try {
    return sessionStorage.getItem("sessionsnap-token") || "";
  } catch {
    return "";
  }
}
let TOKEN = takeToken();
const main = document.getElementById("main");
// `saved`: the last save's warnings (what it left out), shown until another view opens.
const state = { view: "list", snapshot: null, tab: "edit", version: null, hours: 24, saved: null };
const pending = new Map(); // snapshot name → unsaved edit ops, as `sessionsnap edit --batch` takes them
const bases = new Map(); // snapshot name → the version its pending edits were last previewed on
const rebased = new Set(); // snapshot names whose pending edits were moved onto a newer version
const expanded = new Set(); // "snapshot/workspace" keys whose tabs are shown
let dragged = null; // the tab being dragged: { ws, pos }
const opLabels = new WeakMap(); // edit op → what it does, in words, for the save bar
// Returns `op` after noting how to describe it.
function said(op, text) {
  opLabels.set(op, text);
  return op;
}

// `reconnect`: the page has no usable key; render() then offers to show it again (Reconnect).
class CommandError extends Error {
  constructor(message, exit, reconnect = false) {
    super(message);
    this.exit = exit;
    this.reconnect = reconnect;
  }
}

// The terminal the page's commands save from and restore into ("cmux" or "tmux"), for its wording;
// the server says which at start (GET /api/hello).
let TERMINAL = "cmux";
// Whether the server shows its page in the default browser (from tmux, or `ui --browser`) rather than in cmux.
let BROWSER = false;

const START_HINT = "Start it with `sessionsnap ui` (in cmux, also the palette command \"sessionsnap: Open UI\").";

// Counts commands queued or running. Calls onChange("busy") when the first is queued, "slow"
// once that has lasted `slowAfter` ms, and "idle" when the last one ends.
function pendingTracker(onChange, slowAfter) {
  let pending = 0;
  let timer = null;
  return {
    start() {
      if (pending++ === 0) {
        onChange("busy");
        timer = setTimeout(() => onChange("slow"), slowAfter);
      }
    },
    end() {
      if (--pending === 0) {
        clearTimeout(timer);
        onChange("idle");
      }
    },
  };
}
// While commands are queued or running, a bar slides under the header; after 1.5 s it also says
// "Working…", so a slow command never looks like a frozen page. Clicks meanwhile wait their turn.
const commands = pendingTracker((state) => {
  document.body.classList.toggle("busy", state !== "idle");
  document.getElementById("working").hidden = state !== "slow";
}, 1500);

// clap reads a value that starts with `-` as a flag. So an option's value goes in its
// `--opt=value` form, and the command's positionals (snapshot names, refs) go last, after a `--`
// when one starts with `-`: the only place the server allows a `--`.
function cliArgs(args) {
  // How many positionals follow each command the page sends; its options come after them.
  const positionals = { save: 1, delete: 1, edit: 1, show: 1, history: 1, diff: 2, restore: 1, apply: 1, rename: 2,
    export: 1, import: 1, "schedule add": 1, "schedule edit": 1, "schedule stop": 1, "schedule start": 1, "schedule run": 1,
    "schedule remove": 1 };
  const valued = { "-m": "--message", "--message": "--message", "--search": "--search", "--tab": "--tab",
    "--days": "--days", "--hours": "--hours", "--base": "--base", "--interval": "--interval" };
  // `schedule <sub>`: the subcommand is part of the command.
  const head = args[0] === "schedule" ? args.slice(0, 2) : args.slice(0, 1);
  const command = head.join(" ");
  const rest = args.slice(head.length);
  const n = positionals[command] || 0;
  const values = rest.slice(0, n);
  const options = [];
  for (let i = n; i < rest.length; i++) {
    const long = valued[rest[i]];
    if (long && i + 1 < rest.length) options.push(`${long}=${rest[++i]}`);
    else options.push(rest[i]);
  }
  const dashed = values.some((v) => v.startsWith("-"));
  return [...head, ...options, ...(dashed ? ["--"] : []), ...values];
}

// Returns `inTurn(task, wanted)`, which runs `task` once every task given before it has settled.
// If `wanted()` is false by then (a search a newer one replaced), it resolves to undefined
// without running.
function serializer() {
  let tail = Promise.resolve();
  return (task, wanted) => {
    const go = () => (!wanted || wanted() ? task() : undefined);
    const run = tail.then(go, go);
    tail = run.catch(() => {});
    return run;
  };
}
// The server runs one command at a time and refuses one that waits too long behind another, so
// the page sends its own one at a time.
const inTurn = serializer();

// Runs `sessionsnap <args> --json`. Resolves to { exit, code, result }; rejects on errors.
// With `wanted`, resolves to undefined without sending when it is false by the command's turn.
function sessionsnap(args, input, wanted) {
  commands.start();
  return inTurn(() => runCommand(cliArgs(args), input), wanted).finally(() => commands.end());
}

async function runCommand(args, input) {
  if (!TOKEN) {
    throw new CommandError(
      "This page has no key yet. Open it again below to get one. If that fails, open the link printed in the terminal running `sessionsnap ui`.",
      1, true);
  }
  let r;
  try {
    r = await fetch("/api/run", {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-Sessionsnap-Token": TOKEN },
      body: JSON.stringify(input === undefined ? { args } : { args, input }),
    });
  } catch {
    throw new CommandError(`The sessionsnap UI server is not running. ${START_HINT}`, 1);
  }
  if (r.status === 401) {
    throw new CommandError("The sessionsnap UI was restarted, so this page's key is old.", 1, true);
  }
  if (!r.ok) {
    // Some refusals come as JSON (409: another command is still running).
    const text = await r.text();
    let message = text;
    try {
      message = JSON.parse(text).error.message || text;
    } catch {
      // Plain text.
    }
    throw new CommandError(message, 1);
  }
  const body = await r.json();
  if (body.result && body.result.error) throw new CommandError(body.result.error.message, body.exit);
  return body;
}

// h("div", { class: "x", onclick: f }, child, "text", [more])
function h(tag, attrs, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === false || v === null || v === undefined) continue;
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k === "class") el.className = v;
    else el.setAttribute(k, v === true ? "" : v);
  }
  for (const c of children.flat(Infinity)) {
    if (c === null || c === undefined || c === false) continue;
    el.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return el;
}

// Small stroke icons (paths on a 16×16 grid).
const ICONS = {
  chevron: "M6 3.5 10.5 8 6 12.5",
  chevdown: "M3.5 6 8 10.5 12.5 6",
  back: "M10 3.5 5.5 8 10 12.5",
  close: "M4.5 4.5l7 7M11.5 4.5l-7 7",
  up: "M8 12.5v-9M4.5 7 8 3.5 11.5 7",
  down: "M8 3.5v9M4.5 9 8 12.5 11.5 9",
  pencil: "M10.5 3.5l2 2L6 12H4v-2z",
  grip: "M6 4h.01M10 4h.01M6 8h.01M10 8h.01M6 12h.01M10 12h.01",
  refresh: "M13 8a5 5 0 1 1-1.5-3.5M13 3v2.5h-2.5",
  terminal: "M3 4.5 6.5 8 3 11.5M8 11.5h5",
  claude: "M8 2v12M2 8h12M3.8 3.8l8.4 8.4M12.2 3.8l-8.4 8.4",
  codex: "M8 1.8 13.5 5v6L8 14.2 2.5 11V5zM6 6.5 7.6 8 6 9.5M8.6 9.8h1.6",
  agent: "M4 6h8v6.5H4zM8 3.5V6M8 3.5h.01M6.3 9h.01M9.7 9h.01M2.5 8.5v2M13.5 8.5v2",
  plus: "M8 3.5v9M3.5 8h9",
  trash: "M3.5 4.5h9M6.5 4.5V3h3v1.5M5 4.5l.5 8h5l.5-8",
  check: "M3.5 8.5 6.5 11.5 12.5 4.5",
  warn: "M8 2.5 14 13H2zM8 6.5v3M8 11.2h.01",
  branch: "M5 2.5v11M11 6.5a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3zM11 6.5c0 3.5-6 2.5-6 5.5",
  plug: "M6 2.5v3M10 2.5v3M4.5 5.5h7v2a3.5 3.5 0 0 1-7 0zM8 11v2.5",
  open: "M7 3.5H3.5v9h9V9M9.5 3.5h3v3M12.5 3.5 7.5 8.5",
};
function icon(name, cls = "") {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", name === "grip" ? "2.4" : "1.6");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  if (cls) svg.setAttribute("class", cls);
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  path.setAttribute("d", ICONS[name]);
  svg.append(path);
  return svg;
}
function iconButton(name, title, onclick, cls = "") {
  return h("button", { class: `icon ${cls}`, title, "aria-label": title, onclick }, icon(name));
}

function toast(message, kind = "info") {
  const t = document.getElementById("toast");
  t.textContent = message;
  t.className = `toast ${kind}`;
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => { t.className = `toast ${kind} hidden`; }, kind === "error" ? 7000 : 3500);
}

// Runs an action and shows its error instead of throwing.
async function guard(fn) {
  try {
    await fn();
  } catch (e) {
    toast(e.message, "error");
  }
}

// A button that shows a spinner and ignores clicks while its action runs.
function actionButton(label, fn, attrs = {}) {
  const b = h("button", attrs, label);
  b.addEventListener("click", async () => {
    if (b.classList.contains("busy")) return;
    b.classList.add("busy");
    b.disabled = true;
    try {
      await guard(fn);
    } finally {
      b.classList.remove("busy");
      b.disabled = false;
    }
  });
  return b;
}

function when(iso) { return iso ? new Date(iso).toLocaleString() : ""; }
// "just now", "5m ago", "3h ago", "2d ago", else a short date.
function ago(iso) {
  if (!iso) return "";
  const t = new Date(iso);
  const s = (Date.now() - t.getTime()) / 1000;
  if (s < 45) return "just now";
  if (s < 3600) return `${Math.round(s / 60)}m ago`;
  if (s < 86400) return `${Math.round(s / 3600)}h ago`;
  if (s < 7 * 86400) return `${Math.round(s / 86400)}d ago`;
  return t.toLocaleDateString(undefined, { month: "short", day: "numeric", year: t.getFullYear() === new Date().getFullYear() ? undefined : "numeric" });
}
function time(iso) { return h("span", { title: when(iso) }, ago(iso)); }
function plural(n, word) { return `${n} ${word}${n === 1 ? "" : "s"}`; }
// "/Users/me/x" → "~/x"
function tilde(p) { return (p || "").replace(/^\/Users\/[^/]+(?=\/|$)/, "~"); }
// A folder for display: `~` for the home folder, cut at the start when it is too long (the `path`
// class), so the project folder at its end stays in view; the marks keep "~/" at the start.
function pathText(p) { return `\u200e${tilde(p)}\u200e`; }
// The tmux server a workspace is on, when it isn't the usual one: " · tmux server <socket>".
function onServer(w) {
  const socket = w.tmuxSocket;
  return !socket || /^(\/private)?\/tmp\/tmux-\d+\/default$/.test(socket) ? "" : ` · tmux server ${tilde(socket)}`;
}
// A tab's folder relative to its workspace's: "" when the same.
function relPath(cwd, base) {
  if (!cwd || cwd === base) return "";
  const rel = base && cwd.startsWith(`${base}/`) ? cwd.slice(base.length + 1) : tilde(cwd);
  const tree = rel.match(/(?:^|\/)\.claude\/worktrees\/([^/]+)$/);
  return tree ? `worktree · ${tree[1]}` : rel;
}
function opsOf(name) {
  if (!pending.has(name)) pending.set(name, []);
  return pending.get(name);
}

// The agents sessionsnap knows (`sessionsnap agents`), by kind; loaded once.
let agentInfo = null;
async function loadAgents() {
  if (agentInfo) return agentInfo;
  try {
    const r = await sessionsnap(["agents"]);
    agentInfo = Object.fromEntries(r.result.agents.map((a) => [a.kind, a]));
  } catch (e) {
    if (e.reconnect) throw e;
    return {}; // names fall back to kinds; try again next time
  }
  return agentInfo;
}
function agentName(kind) { return (agentInfo && agentInfo[kind] && agentInfo[kind].name) || kind; }
// Claude Code and Codex have their own icons; every other agent shares one.
function agentIcon(kind) { return kind === "claude" || kind === "codex" ? kind : "agent"; }
// A word as the shell would need it, like the resume command quotes it.
function shellWord(w) {
  return /^[A-Za-z0-9_./:@%+,=-]+$/.test(w) && !/^[=~]/.test(w) ? w : `'${w.replace(/'/g, `'"'"'`)}'`;
}
function kindOf(t) {
  if (t.type === "agent") {
    const flags = t.args && t.args.length ? ` · flags: ${t.args.map(shellWord).join(" ")}` : "";
    // Flags left out with a reason: the tab restores as a plain shell.
    const leftOut = t.leftOut ? ` · flags left out: ${t.leftOut}` : "";
    return `${agentName(t.agent)} session${flags}${leftOut}`;
  }
  return t.command ? `Runs: ${t.command}` : "Shell";
}
function kindIcon(t) {
  const name = t.type === "agent" ? agentIcon(t.agent) : "terminal";
  return h("span", { class: `kind ${name === "terminal" ? "" : name}`, title: kindOf(t) }, icon(name));
}
// A generic agent's name, shown with its tab (Claude Code and Codex have their own icons).
function agentLabel(t) {
  return t.type === "agent" && agentIcon(t.agent) === "agent" ? h("span", { class: "faint small ellipsis" }, agentName(t.agent)) : null;
}

// A shell tab's command, shown as text: it runs on restore, and the snapshot may come from elsewhere.
function runsLabel(t) {
  return t.type !== "agent" && t.command ? h("span", { class: "mono muted ellipsis", title: t.command }, `runs: ${t.command}`) : null;
}

function go(view, extra = {}) {
  Object.assign(state, { view, saved: null }, extra);
  render();
}

let renderSeq = 0;
async function render() {
  const seq = ++renderSeq;
  for (const b of document.querySelectorAll("nav button")) {
    b.classList.toggle("active", b.dataset.view === (state.view === "snapshot" ? "list" : state.view));
  }
  const view = { list: viewList, snapshot: viewSnapshot, recent: viewRecent }[state.view];
  let content;
  try {
    content = await view();
  } catch (e) {
    content = e.reconnect ? reconnectView(e.message) : errorView(e.message);
  }
  // A newer render started meanwhile: its result wins.
  if (seq === renderSeq) main.replaceChildren(content);
}

function errorView(message) {
  return h("div", { class: "status" },
    icon("warn", "icon-lg"),
    h("p", { class: "error" }, message),
    h("button", { onclick: render }, "Try again"));
}

// Asks the running server to show this page with its key (POST /api/show needs none), in cmux or
// the default browser (`place`; null: where it shows pages). The server points this tab, or a new
// one, at the keyed link; the hashchange handler then re-renders. The key never comes back here.
function reconnectView(message) {
  const status = h("p", { class: "muted small" });
  const reconnect = (place) => async () => {
    status.className = "muted small";
    status.textContent = "Asking the sessionsnap UI to show this page…";
    try {
      let r;
      try {
        r = await fetch("/api/show", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(place ? { in: place } : {}) });
      } catch {
        throw new Error("The sessionsnap UI server is not running.");
      }
      if (r.status === 429) {
        status.className = "error small";
        status.textContent = await r.text();
        return;
      }
      if (!r.ok) throw new Error(await r.text());
      const { shown, keyed } = await r.json();
      if (keyed === false) {
        // The key never goes on a command line; when it could not be handed over another way, the
        // server printed the keyed link in its own terminal instead.
        status.className = "error small";
        status.textContent = `${shown === "browser" ? "The browser" : "cmux"} showed the page but could not hand it its key. Open the link printed in the terminal running \`sessionsnap ui\`, or try again.`;
        return;
      }
      status.textContent = shown === "reused" ? "Reconnecting…"
        : shown === "browser" ? "Opened the sessionsnap UI in a new tab of your default browser."
          : `Opened the sessionsnap UI in a new cmux ${shown === "dock" ? "Dock " : ""}tab.`;
    } catch (e) {
      status.className = "error small";
      status.textContent = `${e.message} ${START_HINT}`;
    }
  };
  // A cmux server shows pages in cmux or the browser; the one it uses by default comes first.
  const places = BROWSER ? [["browser", "Open in browser"], ["cmux", "Open in cmux"]]
    : [["cmux", "Open in cmux"], ["browser", "Open in browser"]];
  const buttons = TERMINAL === "cmux"
    ? places.map(([place, label], i) => actionButton(label, reconnect(place), i === 0 ? { class: "primary" } : {}))
    : [actionButton("Reconnect", reconnect(null), { class: "primary" })];
  return h("div", { class: "status" },
    icon("plug", "icon-lg"),
    h("h2", {}, "Not connected"),
    h("p", { class: "muted" }, message),
    h("div", { class: "row" }, buttons),
    status);
}

// ---- Snapshots ----

// Snapshots named `--x` date from before such names were refused. The server won't pass that
// name from the page (it would read as an option), so the list leaves them to the CLI.
function listable(snapshots) {
  const shown = snapshots.filter((s) => !s.name.startsWith("--"));
  return { shown, hidden: snapshots.length - shown.length };
}

async function viewList() {
  const { result } = await sessionsnap(["list"]);
  const { shown, hidden } = listable(result.snapshots);
  const name = h("input", { class: "grow", placeholder: "Name, e.g. main", "aria-label": "Snapshot name" });
  const save = actionButton("Save open tabs", async () => {
    const n = name.value.trim();
    if (!n) {
      name.focus();
      return toast("Give the snapshot a name.", "error");
    }
    const r = await sessionsnap(["save", n]);
    // The CLI may store it under an existing name that differs only in case.
    const saved = r.result.snapshot;
    toast(r.exit === 3 ? `${saved}: nothing changed since the last version` : `Saved ${saved} v${r.result.version}`);
    go("snapshot", { snapshot: saved, tab: "edit", version: null, saved: r.result.warnings });
  }, { class: "primary" });
  name.addEventListener("keydown", (e) => { if (e.key === "Enter") save.click(); });
  // The file is read here and sent as input: the server never opens a file the page names.
  const file = h("input", { type: "file", accept: ".json,application/json", hidden: "" });
  file.addEventListener("change", () => guard(async () => {
    const chosen = file.files[0];
    file.value = "";
    if (!chosen) return;
    const r = await sessionsnap(["import", "-"], await chosen.text());
    toast(r.exit === 3 ? `${r.result.snapshot}: nothing changed since v${r.result.version}`
      : `Imported ${r.result.snapshot} v${r.result.version}`);
    go("snapshot", { snapshot: r.result.snapshot, tab: "edit", version: null });
  }));
  const importFile = h("button", { title: "Save a snapshot exported on another machine (a .json file)",
    onclick: () => file.click() }, "Import…");
  const open = (s) => go("snapshot", { snapshot: s.name, tab: "edit", version: null });
  // Automatic snapshots (saved on a schedule) are listed apart from the ones saved by hand.
  const auto = shown.filter((s) => s.schedule);
  const manual = shown.filter((s) => !s.schedule);
  const autoName = h("input", { class: "name", placeholder: "Name, e.g. work-auto", "aria-label": "Automatic snapshot name" });
  const every = intervalInput("30m");
  const addAuto = actionButton("Save automatically", async () => {
    const n = autoName.value.trim();
    if (!n) {
      autoName.focus();
      return toast("Give the automatic snapshot a name.", "error");
    }
    const r = await sessionsnap(["schedule", "add", n, "--interval", intervalOf(every)]);
    const first = r.result.firstSave;
    toast(`Saving ${n} every ${r.result.schedule.interval}` +
      (first.reason ? ` (first save skipped: ${first.reason})` : ""));
    if (first.warnings?.length) go("snapshot", { snapshot: n, tab: "edit", version: null, saved: first.warnings });
    else render();
  }, { title: `Save what is open in ${TERMINAL} now and every interval (launchd on macOS, systemd on Linux)` });
  autoName.addEventListener("keydown", (e) => { if (e.key === "Enter") addAuto.click(); });
  const list = (items) => h("ul", { class: "list" }, items.map((s) => {
        const pend = opsOf(s.name).length;
        const li = h("li", { class: "item clickable", tabindex: "0", role: "button", onclick: () => open(s),
          onkeydown: (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); open(s); } } },
        h("div", { class: "grow" },
          h("div", { class: "meta" },
            h("strong", { class: "ellipsis" }, s.name),
            h("span", { class: "pill" }, `v${s.latestVersion}`),
            pend ? h("span", { class: "pill accent" }, `${pend} unsaved`) : null,
            s.schedule ? h("span", { class: "pill" }, `every ${s.schedule.interval}`) : null,
            s.schedule && !s.schedule.running ? h("span", { class: "pill warn" }, "stopped") : null,
            s.error ? h("span", { class: "pill warn" }, "unreadable") : null,
            h("span", { class: "grow" }),
            s.error ? null : h("span", { class: "muted small" }, time(s.createdAt))),
          s.error
            ? h("div", { class: "error small" }, s.error)
            : h("div", { class: "muted small" }, `${plural(s.workspaces, "workspace")} · ${plural(s.tabs, "tab")}`),
          s.message ? h("div", { class: "faint small ellipsis" }, s.message) : null),
        icon("chevron", "chev"));
        return li;
      }));
  return h("section", { class: "stack" },
    h("div", { class: "row" }, name, save, importFile, file),
    shown.length === 0
      ? h("div", { class: "empty" }, h("strong", {}, "No snapshots yet"),
        `Name one above to save the workspaces and tabs open in ${TERMINAL} now.`)
      : null,
    auto.length && manual.length ? h("h2", { class: "section-title" }, "Manual") : null,
    manual.length ? list(manual) : null,
    h("h2", { class: "section-title" }, "Automatic"),
    auto.length ? list(auto) : null,
    h("div", { class: "row wrap" }, autoName, h("span", { class: "muted small" }, "every"), every, addAuto),
    auto.length ? null : h("p", { class: "muted small" },
      `An automatic snapshot is saved from what is open in ${TERMINAL} every interval, even when this page is closed. Only changes make a new version.`),
    hidden ? h("p", { class: "muted small" },
      `${plural(hidden, "snapshot")} with a name starting with "--" ${hidden === 1 ? "is" : "are"} not shown here. Use the CLI: sessionsnap list, then sessionsnap show -- <name>.`) : null);
}

async function viewSnapshot() {
  const name = state.snapshot;
  // The header and tabs come first, so a body that fails still leaves History, Restore and Discard.
  const body = h("div", {});
  const schedules = (await sessionsnap(["schedule", "list"])).result.schedules;
  const sched = schedules.find((s) => s.name.toLowerCase() === name.toLowerCase());
  const title = editable(name, (to) => guard(async () => {
    if (opsOf(name).length) {
      render();
      return toast("Save or discard your edits first.", "error");
    }
    const r = await sessionsnap(["rename", name, to]);
    pending.delete(name);
    toast(`Renamed ${r.result.from} to ${r.result.to}`);
    go("snapshot", { snapshot: r.result.to });
  }));
  const rename = iconButton("pencil", "Rename snapshot", () => title.startEdit());
  const runNow = actionButton("Run now", async () => {
    if (opsOf(name).length) return toast("Save or discard your edits first.", "error");
    const r = await sessionsnap(["schedule", "run", name]);
    toast(r.result.skipped ? `Skipped: ${r.result.reason}`
      : r.exit === 3 ? "Nothing changed since the last version." : `Saved v${r.result.version}: ${r.result.message}`);
    state.saved = r.result.warnings;
    render();
  }, { title: `Save what is open in ${TERMINAL} now, as the schedule does` });
  const exportFile = actionButton("Export", async () => {
    if (opsOf(name).length) return toast("Save or discard your edits first.", "error");
    const v = (await sessionsnap(["export", name])).result;
    const url = URL.createObjectURL(new Blob([`${JSON.stringify(v, null, 2)}\n`], { type: "application/json" }));
    const a = h("a", { href: url, download: `${v.snapshot}-v${v.version}.json` });
    document.body.append(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 10000);
    toast(`Exported ${v.snapshot} v${v.version}: only the snapshot, not the agents' session history`);
  }, { title: "Download the latest version as a file, to import on another machine" });
  const update = sched ? runNow : actionButton("Update", async () => {
    if (opsOf(name).length) return toast("Save or discard your edits first.", "error");
    const r = await sessionsnap(["save", name]);
    toast(r.exit === 3 ? "Nothing changed since the last version." : `Saved v${r.result.version}: ${r.result.message}`);
    state.saved = r.result.warnings;
    render();
  }, { title: `Save what is open in ${TERMINAL} now as a new version` });
  const del = h("button", { class: "icon remove", title: "Delete snapshot", "aria-label": "Delete snapshot" }, icon("trash"));
  del.addEventListener("click", () => guard(async () => {
    if (!del.classList.contains("armed")) {
      del.classList.add("armed");
      del.classList.remove("icon");
      del.classList.add("danger");
      // A long name is cut short, so the full question is its name and tooltip.
      del.replaceChildren(h("span", { class: "ellipsis" }, `Delete ${name}?`));
      del.title = `Delete ${name}?`;
      del.setAttribute("aria-label", `Delete ${name}?`);
      clearTimeout(del.timer);
      del.timer = setTimeout(() => {
        del.classList.remove("armed", "danger");
        del.classList.add("icon");
        del.replaceChildren(icon("trash"));
        del.title = "Delete snapshot";
        del.setAttribute("aria-label", "Delete snapshot");
      }, 4000);
      return;
    }
    clearTimeout(del.timer);
    await sessionsnap(["delete", name, "--yes"]);
    pending.delete(name);
    toast(`Deleted ${name}`);
    go("list");
  }));
  const dirty = opsOf(name).length > 0;
  const tabs = h("div", { class: "seg full", role: "tablist" },
    [["edit", "Workspaces"], ["history", "History"], ["restore", "Restore"]].map(([key, label]) =>
      h("button", { class: key === state.tab ? "active" : "", role: "tab", "aria-selected": String(key === state.tab),
        onclick: () => go("snapshot", { tab: key, version: null }) },
      label, key === "edit" && dirty ? h("span", { class: "dot", title: "Unsaved edits" }) : null)));
  const renderBody = { edit: renderEdit, history: renderHistory, restore: renderRestore }[state.tab];
  try {
    body.replaceChildren(await renderBody(name));
  } catch (e) {
    if (e.reconnect) throw e;
    body.replaceChildren(h("div", { class: "banner warn" }, icon("warn"), h("span", {}, e.message)));
  }
  return h("section", { class: "stack" },
    h("div", {},
      h("div", { class: "crumb" }, h("button", { class: "link", onclick: () => go("list") }, icon("back"), "Snapshots")),
      h("div", { class: "page-title" }, h("h1", {}, title), rename, h("span", { class: "grow" }), exportFile, update, del)),
    warningList(state.saved),
    sched ? schedulePanel(sched) : null,
    tabs,
    body);
}

// An interval field: any number and unit (30s, 10m, 2h, 1d), with common ones to pick from.
function intervalInput(value) {
  const id = `intervals-${++intervalInput.n}`;
  const input = h("input", { class: "interval", value, list: id, "aria-label": "Interval, e.g. 30m, 2h, 1d",
    title: "A number and a unit: s, m, h or d (at least 1m)" });
  return h("span", { class: "interval-wrap" }, input,
    h("datalist", { id }, ["5m", "15m", "30m", "1h", "2h", "6h", "1d"].map((v) => h("option", { value: v }))));
}
intervalInput.n = 0;
// The interval field inside `intervalInput`'s wrapper.
function intervalOf(wrap) { return wrap.querySelector("input").value.trim(); }

// An automatic snapshot's schedule: running or stopped, its last run, and its controls.
function schedulePanel(s) {
  const name = s.name;
  const every = intervalInput(s.interval);
  const change = actionButton("Change", async () => {
    const r = await sessionsnap(["schedule", "edit", name, "--interval", intervalOf(every)]);
    toast(`${name} is saved every ${r.result.schedule.interval}${s.running ? "" : " once started"}`);
    render();
  }, { class: "ghost" });
  const toggle = actionButton(s.running ? "Stop" : "Start", async () => {
    await sessionsnap(["schedule", s.running ? "stop" : "start", name]);
    toast(s.running ? `Stopped ${name}` : `Saving ${name} every ${s.interval} again`);
    render();
  }, { title: s.running ? "Pause: no saves until started again" : "Resume saving every interval" });
  const manual = actionButton("Make manual", async () => {
    await sessionsnap(["schedule", "remove", name]);
    toast(`${name} is no longer saved automatically; its versions are kept`);
    render();
  }, { class: "ghost", title: "Stop saving it automatically; its versions are kept" });
  const last = s.lastRun;
  const lastText = !last ? "Not run yet"
    : [`Last run: ${last.result}`, last.version ? ` v${last.version}` : "", last.reason ? ` (${last.reason})` : ""].join("");
  return h("div", { class: "schedule-panel" },
    h("div", { class: "meta" },
      h("span", { class: `pill ${s.running ? "accent" : "warn"}` }, s.running ? "Running" : "Stopped"),
      h("span", { class: "muted small" }, `Saved automatically every ${s.interval}, ` +
        (s.keep === 0 ? "keeping every version" : `keeping the newest ${s.keep} versions`)),
      h("span", { class: "grow" }),
      h("span", { class: last && last.result === "failed" ? "error small" : "muted small" }, lastText,
        last ? " · " : null, last ? time(last.at) : null)),
    h("div", { class: "row wrap" }, h("span", { class: "muted small" }, "Every"), every, change,
      h("span", { class: "grow" }), toggle, manual));
}

// ---- Editor: ops are previewed with `edit --dry-run` and saved together as one version ----

async function renderEdit(name) {
  await loadAgents();
  const ops = opsOf(name);
  let workspaces;
  let warnings;
  let moved = null;
  if (!ops.length) rebased.delete(name);
  if (ops.length) {
    try {
      let baseVersion;
      ({ workspaces, warnings, baseVersion } = (await sessionsnap(["edit", name, "--batch", "-", "--dry-run"], JSON.stringify(ops))).result);
      bases.set(name, baseVersion);
      if (rebased.has(name)) {
        moved = h("div", { class: "banner caution" }, icon("warn"), h("span", {},
          `A newer version of ${name} was saved while you edited, so your edits are now shown on v${baseVersion}. Check them, then save.`));
      }
    } catch (e) {
      if (e.reconnect) throw e;
      // The snapshot changed outside this page and the queued edits no longer apply.
      return h("div", { class: "stack" },
        h("div", { class: "banner warn" }, icon("warn"), h("span", {}, `Your unsaved edits no longer apply: ${e.message}`)),
        h("button", { onclick: () => { pending.delete(name); render(); } }, "Discard edits"));
    }
  } else {
    const r = await sessionsnap(["show", name]);
    workspaces = r.result.version.workspaces;
    warnings = r.result.warnings;
  }
  const keys = workspaces.map((w) => `${name}/${w.name}`);
  // Small snapshots start open.
  if (workspaces.length <= 2 && !keys.some((k) => expanded.has(k))) keys.forEach((k) => expanded.add(k));
  const allOpen = keys.length > 0 && keys.every((k) => expanded.has(k));
  const tabCount = workspaces.reduce((n, w) => n + w.tabs.length, 0);
  return h("div", {},
    moved,
    warnings.length ? h("ul", { class: "banner caution warnings" }, warnings.map((w) => h("li", {}, w))) : null,
    h("div", { class: "toolbar" },
      h("span", { class: "muted small" }, `${plural(workspaces.length, "workspace")} · ${plural(tabCount, "tab")}`),
      h("button", { class: "link small", onclick: () => {
        for (const k of keys) allOpen ? expanded.delete(k) : expanded.add(k);
        render();
      } }, allOpen ? "Collapse all" : "Expand all")),
    h("div", { class: "hint" }, "Double-click a name to rename · drag tabs, or use their buttons, to reorder or move"),
    h("div", { class: "ws-list" }, workspaces.map((w, wi) => editWorkspace(name, w, wi, workspaces.map((x) => x.name)))),
    addWorkspace(name, workspaces),
    saveBar(name));
}

// Adds ops for the open snapshot; keeps them only if sessionsnap accepts them.
const opGroups = new WeakMap(); // op → the ops added with it, which Undo removes together
async function pushOp(...ops) {
  const list = opsOf(state.snapshot);
  for (const op of ops) opGroups.set(op, ops);
  list.push(...ops);
  try {
    await sessionsnap(["edit", state.snapshot, "--batch", "-", "--dry-run"], JSON.stringify(list));
  } catch (e) {
    list.splice(list.length - ops.length, ops.length);
    toast(e.message, "error");
    // Re-render so a rename input that was refused goes back to its name.
  }
  render();
}

// Text that becomes an input on double-click (or via .startEdit()); calls onsave(text) on Enter
// or when focus leaves, and puts the text back on Escape.
function editable(text, onsave, cls = "") {
  const span = h("span", { class: `editable ellipsis ${cls}`, title: `${text} (double-click to rename)` }, text);
  span.startEdit = () => {
    const input = h("input", { class: "rename", value: text, "aria-label": "New name" });
    let done = false;
    const finish = (save) => {
      if (done) return;
      done = true;
      const value = input.value.trim();
      if (save && value && value !== text) onsave(value);
      else input.replaceWith(span);
    };
    input.addEventListener("keydown", (e) => {
      if (e.key === "Enter") finish(true);
      if (e.key === "Escape") finish(false);
    });
    input.addEventListener("blur", () => finish(true));
    input.addEventListener("click", (e) => e.stopPropagation());
    span.replaceWith(input);
    input.focus();
    input.select();
  };
  span.addEventListener("dblclick", (e) => {
    e.stopPropagation();
    span.startEdit();
  });
  return span;
}

function editWorkspace(name, w, wi, names) {
  const count = names.length;
  const key = `${name}/${w.name}`;
  const open = expanded.has(key);
  const toggle = () => {
    open ? expanded.delete(key) : expanded.add(key);
    render();
  };
  const title = editable(w.name, (to) => {
    if (expanded.delete(key)) expanded.add(`${name}/${to}`);
    pushOp(said({ op: "ws-rename", ws: w.name, to }, `Renamed workspace ${w.name} to ${to}`));
  }, "name");
  const head = h("div", { class: "ws-head" },
    h("button", { class: `icon toggle ${open ? "open" : ""}`, title: open ? "Hide tabs" : "Show tabs",
      "aria-label": open ? "Hide tabs" : "Show tabs", "aria-expanded": String(open), onclick: toggle }, icon("chevron")),
    h("div", { class: "titles" },
      h("div", { class: "row" }, title, h("span", { class: "pill" }, w.tabs.length)),
      h("div", { class: "sub" },
        h("span", { class: "mono muted ellipsis path", title: w.cwd }, pathText(w.cwd)),
        onServer(w) ? h("span", { class: "mono faint ellipsis", title: w.tmuxSocket }, onServer(w)) : null,
        w.gitBranch ? h("span", { class: "branch mono faint ellipsis", title: `git branch ${w.gitBranch}` }, icon("branch"), w.gitBranch) : null)),
    h("div", { class: "actions" },
      iconButton("pencil", "Rename workspace", () => title.startEdit()),
      h("button", { class: "icon", title: "Move up", "aria-label": "Move up", disabled: wi === 0,
        onclick: () => pushOp(said({ op: "ws-index", ws: w.name, index: wi }, `Moved workspace ${w.name} up`)) }, icon("up")),
      h("button", { class: "icon", title: "Move down", "aria-label": "Move down", disabled: wi === count - 1,
        onclick: () => pushOp(said({ op: "ws-index", ws: w.name, index: wi + 2 }, `Moved workspace ${w.name} down`)) }, icon("down")),
      iconButton("close", "Remove workspace from the snapshot", () => pushOp(said({ op: "ws-remove", ws: w.name }, `Removed workspace ${w.name}`)), "remove")));
  head.addEventListener("click", (e) => {
    if (e.target === head || e.target.closest(".titles") && !e.target.closest(".editable, input")) toggle();
  });
  const card = h("div", { class: "ws" }, head,
    open ? h("div", { class: "ws-body" },
      h("ol", {}, w.tabs.map((t, ti) => editTab(w, t, ti + 1, names))),
      addTabRow(w)) : null);
  card.addEventListener("dragover", (e) => {
    if (!dragged) return;
    e.preventDefault();
    card.classList.add("drop-target");
  });
  card.addEventListener("dragleave", (e) => {
    if (!card.contains(e.relatedTarget)) card.classList.remove("drop-target");
  });
  card.addEventListener("drop", (e) => {
    e.preventDefault();
    card.classList.remove("drop-target");
    if (dragged && dragged.ws !== w.name) {
      pushOp(said({ op: "tab-move", tab: `${dragged.ws}#${dragged.pos}`, to: w.name }, `Moved ${dragged.title} to ${w.name}`));
    }
  });
  return card;
}

// `names`: every workspace's, for "Move to…". The buttons do what dragging does, by keyboard or touch.
function editTab(w, t, pos, names) {
  const ref = `${w.name}#${pos}`;
  const title = editable(t.title, (to) => pushOp(said({ op: "tab-rename", tab: ref, to }, `Renamed tab ${t.title} to ${to}`)));
  const where = relPath(t.cwd, w.cwd);
  const li = h("li", { class: "tab", draggable: "true" },
    h("span", { class: "grip", title: "Drag to move" }, icon("grip")),
    kindIcon(t),
    h("div", { class: "title" }, title,
      agentLabel(t),
      runsLabel(t),
      where ? h("span", { class: "mono faint ellipsis path", title: t.cwd }, `\u200e${where}\u200e`) : null),
    h("div", { class: "actions" },
      iconButton("open", "Restore this tab", () => {
        // Unsaved edits move tabs around; restore reads the saved version.
        if (opsOf(state.snapshot).length) return toast("Save or discard your edits first.", "error");
        go("snapshot", { tab: "restore", version: null, pick: ref });
      }),
      iconButton("pencil", "Rename tab", () => title.startEdit()),
      h("button", { class: "icon", title: `Move ${t.title} up`, "aria-label": `Move ${t.title} up`, disabled: pos === 1,
        onclick: () => pushOp(said({ op: "tab-index", tab: ref, index: pos - 1 }, `Moved ${t.title} to position ${pos - 1}`)) }, icon("up")),
      h("button", { class: "icon", title: `Move ${t.title} down`, "aria-label": `Move ${t.title} down`, disabled: pos === w.tabs.length,
        onclick: () => pushOp(said({ op: "tab-index", tab: ref, index: pos + 1 }, `Moved ${t.title} to position ${pos + 1}`)) }, icon("down")),
      names.length > 1 ? h("select", { class: "move-to", title: `Move ${t.title} to another workspace`,
        "aria-label": `Move ${t.title} to another workspace`,
        onchange: (e) => pushOp(said({ op: "tab-move", tab: ref, to: e.target.value }, `Moved ${t.title} to ${e.target.value}`)) },
      h("option", { value: "", selected: true, disabled: true }, "Move to…"),
      names.filter((n) => n !== w.name).map((n) => h("option", { value: n }, n))) : null,
      iconButton("close", "Remove tab from the snapshot", () => pushOp(said({ op: "tab-remove", tab: ref }, `Removed tab ${t.title}`)), "remove")));
  li.addEventListener("dragstart", (e) => {
    dragged = { ws: w.name, pos, title: t.title };
    e.dataTransfer.setData("text/plain", ref);
    e.dataTransfer.effectAllowed = "move";
    li.classList.add("dragging");
  });
  li.addEventListener("dragend", () => {
    dragged = null;
    li.classList.remove("dragging");
  });
  li.addEventListener("dragover", (e) => {
    if (!dragged) return;
    e.preventDefault();
    e.stopPropagation();
    li.classList.add("drop-target");
  });
  li.addEventListener("dragleave", () => li.classList.remove("drop-target"));
  li.addEventListener("drop", (e) => {
    e.preventDefault();
    e.stopPropagation();
    li.classList.remove("drop-target");
    li.closest(".ws")?.classList.remove("drop-target");
    const from = dragged;
    if (!from) return;
    if (from.ws === w.name) {
      if (from.pos !== pos) pushOp(said({ op: "tab-index", tab: `${from.ws}#${from.pos}`, index: pos }, `Moved ${from.title} to position ${pos}`));
    } else {
      // tab-move appends to the target workspace; then move it to where it was dropped.
      pushOp(
        said({ op: "tab-move", tab: `${from.ws}#${from.pos}`, to: w.name }, `Moved ${from.title} to ${w.name}`),
        { op: "tab-index", tab: `${w.name}#${w.tabs.length + 1}`, index: pos },
      );
    }
  });
  return li;
}

// A search box over a list: `load(query, wanted)` returns [{ label, sub, pick }]. It passes
// `wanted` to its commands, which a newer search then skips; it returns null when one was skipped.
function picker(placeholder, load, { immediate = false, emptyNote = "Nothing to add." } = {}) {
  const results = h("ul", {});
  const input = h("input", { placeholder, "aria-label": placeholder });
  const show = (items) => {
    results.replaceChildren(...(items.length
      ? items.map((it) => h("li", {}, h("button", { class: "pick", onclick: it.pick },
        h("span", { class: "ellipsis" }, it.label),
        it.sub ? h("span", { class: "muted small ellipsis" }, it.sub) : null)))
      : [h("li", { class: "note" }, input.value.trim() ? "No matches." : emptyNote)]),
      ...(items.notes || []).map((n) => h("li", { class: "note" }, n)));
  };
  // `load` returns null for "nothing typed yet": the list then stays empty.
  // Only the newest search shows its results; one that finishes later is dropped.
  let latest = 0;
  const run = () => guard(async () => {
    const mine = ++latest;
    const items = await load(input.value.trim(), () => mine === latest);
    if (mine !== latest) return;
    if (items) show(items);
    else results.replaceChildren();
  });
  input.addEventListener("input", () => {
    clearTimeout(input.timer);
    input.timer = setTimeout(run, 250);
  });
  input.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown") results.querySelector("button")?.focus();
  });
  const el = h("div", { class: "picker" }, input, results);
  el.focusInput = () => input.focus();
  if (immediate) run();
  return el;
}

// "+ Agent session" (search across agents with a history) or "+ Shell" in the workspace's folder.
function addTabRow(w) {
  const slot = h("div", {});
  const sessions = h("button", { class: "ghost", onclick: () => {
    if (slot.firstChild) return slot.replaceChildren();
    const p = picker("Search agent sessions by title, prompt or folder", async (q, wanted) => {
      if (!q) return null;
      const r = await sessionsnap(["sessions", "--search", q, "--days", "365"], undefined, wanted);
      if (!r) return null;
      return r.result.sessions.slice(0, 30).map(({ session: s, open }) => ({
        label: s.title || s.firstPrompt || s.sessionId,
        sub: `${agentName(s.agent)} · ${tilde(s.cwd)}${open ? ` · open in ${TERMINAL}` : ""}`,
        pick: () => pushOp(said({ op: "tab-add-session", ws: w.name, sessionId: s.sessionId, agent: s.agent },
          `Added ${s.title || `a ${agentName(s.agent)} session`} to ${w.name}`)),
      }));
    });
    slot.replaceChildren(p);
    p.focusInput();
  } }, icon("plus"), "Agent session");
  const shell = h("button", { class: "ghost", onclick: () => pushOp(said({ op: "tab-add-terminal", ws: w.name, cwd: w.cwd }, `Added a shell to ${w.name}`)) },
    icon("plus"), "Shell");
  return h("div", {}, h("div", { class: "add-row" }, sessions, shell), slot);
}

// Those of the workspaces `open` in the terminal that a snapshot with `workspaces` doesn't have.
// `current`: the socket of the server plain `tmux` uses.
function notSaved(open, workspaces, current) {
  const have = new Set(workspaces.map((w) => w.name));
  // tmux: a session is told by its server and its own name there, not the number it gets here.
  const session = (w) => JSON.stringify([w.tmuxSocket, w.tmuxName || w.name]);
  const sessions = new Set(workspaces.filter((w) => w.tmuxSocket).map(session));
  // Saved without a server (0.2.1 or older): by its name, on the server plain `tmux` uses, or on
  // the one its ID tells.
  const older = (w) => workspaces.some((s) => !s.tmuxSocket && [w.name, w.tmuxName].includes(s.name)
    && (w.tmuxSocket === current || (s.cmuxWorkspaceId && w.id?.startsWith(`${s.cmuxWorkspaceId}.`)
      && !open.some((o) => o.id === s.cmuxWorkspaceId))));
  // Moved to the default server by a restore: it carries the name and ID of the one saved here,
  // unless that one is open on its own server again.
  const now = new Set(open.map(session));
  const moved = new Set(workspaces.filter((w) => !now.has(session(w))).map((w) => `${w.name} ${w.cmuxWorkspaceId}`));
  const has = (w) => moved.has(w.movedFrom) || older(w) || (w.tmuxSocket ? sessions.has(session(w)) : have.has(w.name));
  return open.filter((w) => !has(w));
}

// "+ Add workspace": one open in the terminal now, or one copied from another snapshot.
function addWorkspace(name, workspaces) {
  const have = new Set(workspaces.map((w) => w.name));
  const wrap = h("div", {});
  const closed = () => h("button", { class: "add-ws", onclick: () => wrap.replaceChildren(panel()) }, icon("plus"), "Add workspace");
  const panel = () => {
    const slot = h("div", {});
    const fromOpen = () => {
      const p = picker(`Filter workspaces open in ${TERMINAL}`, async (q, wanted) => {
        const r = await sessionsnap(["open"], undefined, wanted);
        if (!r) return null;
        const found = notSaved(r.result.workspaces, workspaces, r.result.currentTmuxSocket)
          .filter((w) => !q || w.name.toLowerCase().includes(q.toLowerCase()))
          .map((w) => ({ label: w.name, sub: `${plural(w.tabs.length, "tab")}${onServer(w)}`, pick: () => pushOp(said({ op: "ws-add-live", ws: w.name, id: w.id }, `Added workspace ${w.name} from ${TERMINAL}`)) }));
        // A tmux server that can't be read: what it has is missing here.
        return Object.assign(found, { notes: r.result.warnings });
      }, { immediate: true, emptyNote: `Every workspace open in ${TERMINAL} is already in this snapshot.` });
      slot.replaceChildren(p);
      p.focusInput();
    };
    const fromSnapshot = () => {
      const p = picker("Filter workspaces in other snapshots", async (q, wanted) => {
        const r = await sessionsnap(["list"], undefined, wanted);
        if (!r) return null;
        const items = [];
        for (const s of listable(r.result.snapshots).shown.filter((x) => x.name !== name)) {
          // A newer filter skips the rest of this load.
          const v = await sessionsnap(["show", s.name], undefined, wanted);
          if (!v) return null;
          for (const w of v.result.version.workspaces) {
            if (have.has(w.name)) continue;
            if (q && !`${s.name} ${w.name}`.toLowerCase().includes(q.toLowerCase())) continue;
            items.push({ label: w.name, sub: `from ${s.name} · ${plural(w.tabs.length, "tab")}`,
              pick: () => pushOp(said({ op: "ws-from", from: s.name, ws: w.name }, `Added workspace ${w.name} from ${s.name}`)) });
          }
        }
        return items;
      }, { immediate: true, emptyNote: "No other snapshot has a workspace this one lacks." });
      slot.replaceChildren(p);
      p.focusInput();
    };
    const seg = h("div", { class: "seg" },
      h("button", { onclick: (e) => { mark(e); fromOpen(); } }, `Open in ${TERMINAL}`),
      h("button", { onclick: (e) => { mark(e); fromSnapshot(); } }, "From another snapshot"));
    function mark(e) {
      for (const b of seg.children) b.classList.toggle("active", b === e.currentTarget);
    }
    return h("div", { class: "add-ws-panel" },
      h("div", { class: "row" }, h("strong", { class: "grow" }, "Add workspace"),
        iconButton("close", "Cancel", () => wrap.replaceChildren(closed()))),
      h("div", { class: "row", id: "add-ws-from" }, seg),
      slot);
  };
  wrap.append(closed());
  return wrap;
}

function saveBar(name) {
  const ops = opsOf(name);
  if (ops.length === 0) return null;
  const message = h("input", { class: "grow", placeholder: "Describe the change (optional)", "aria-label": "Version message" });
  const save = actionButton("Save version", async () => {
    const args = ["edit", name, "--batch", "-"];
    // Save only onto the version that was previewed.
    if (bases.has(name)) args.push("--base", String(bases.get(name)));
    if (message.value.trim()) args.push("-m", message.value.trim());
    let r;
    try {
      r = await sessionsnap(args, JSON.stringify(ops));
    } catch (e) {
      // Exit 6: a newer version was saved since the preview. Preview the edits on it instead.
      if (e.exit !== 6) throw e;
      bases.delete(name);
      rebased.add(name);
      return render();
    }
    pending.delete(name);
    rebased.delete(name);
    toast(r.exit === 3 ? "No changes to save." : `Saved v${r.result.version}: ${r.result.message}`);
    render();
  }, { class: "primary" });
  message.addEventListener("keydown", (e) => { if (e.key === "Enter") save.click(); });
  // Two clicks, like Delete: the edits are not kept anywhere else.
  const discard = h("button", { class: "ghost", onclick: () => {
    if (!discard.classList.contains("armed")) {
      discard.classList.add("armed", "danger");
      discard.textContent = `Discard ${plural(ops.length, "change")}?`;
      discard.timer = setTimeout(() => {
        discard.classList.remove("armed", "danger");
        discard.textContent = "Discard";
      }, 4000);
      return;
    }
    clearTimeout(discard.timer);
    pending.delete(name);
    render();
  } }, "Discard");
  const undo = h("button", { class: "ghost", title: "Undo the last change", onclick: () => {
    const group = opGroups.get(ops[ops.length - 1]) || [];
    ops.splice(ops.length - Math.max(group.length, 1));
    render();
  } }, "Undo");
  // Ops added together (a drag between workspaces is two) share one line.
  const lines = [...new Set(ops.map((op) => opLabels.get(op) || op.op))];
  const list = h("ul", { class: "changes-list small muted hidden" }, lines.map((l) => h("li", {}, l)));
  const toggle = h("button", { class: "changes-toggle", "aria-expanded": "false", title: "Show the changes", onclick: () => {
    const open = list.classList.toggle("hidden") === false;
    toggle.setAttribute("aria-expanded", String(open));
    toggle.replaceChildren(icon(open ? "chevdown" : "chevron"), plural(ops.length, "unsaved change"));
  } }, icon("chevron"), plural(ops.length, "unsaved change"));
  return h("div", { class: "savebar" },
    h("div", { class: "row" }, h("div", { class: "grow" }, toggle), undo, discard, save),
    list,
    h("div", { class: "row" }, message));
}

// ---- History ----

function describeChange(c) {
  switch (c.change) {
    case "workspace-added": return ["add", `Workspace ${c.workspace}`];
    case "workspace-removed": return ["del", `Workspace ${c.workspace}`];
    case "workspace-renamed": return ["mod", `Workspace ${c.from} → ${c.to}`];
    case "workspace-changed": return ["mod", `Workspace ${c.workspace}`, `${c.what.join(", ")} changed`];
    case "tab-added": return ["add", `${c.title}`, c.workspace];
    case "tab-removed": return ["del", `${c.title}`, c.workspace];
    case "tab-moved": return ["mod", `${c.title}`, `${c.from} → ${c.to}`];
    case "tab-renamed": return ["mod", `${c.from} → ${c.to}`, c.workspace];
    default: return ["mod", JSON.stringify(c)];
  }
}
const SIGNS = { add: "+", del: "−", mod: "~" };

async function renderHistory(name) {
  const { result } = await sessionsnap(["history", name]);
  const versions = [...result.versions].reverse();
  const picked = []; // up to two version numbers, in the order ticked
  const out = h("div", {});
  const label = h("span", { class: "muted small grow" });
  const compare = actionButton("Compare", async () => {
    const [a, b] = [...picked].sort((x, y) => x - y);
    const d = await sessionsnap(["diff", `${name}@${a}`, `${name}@${b}`]);
    out.replaceChildren(h("div", { class: "diff" },
      h("h2", {}, `v${a} → v${b}`, h("span", { class: "muted small" }, `  ${d.result.summary}`)),
      d.result.changes.length === 0
        ? h("p", { class: "muted" }, "No differences.")
        : h("ul", {}, d.result.changes.map((c) => {
          const [kind, text, sub] = describeChange(c);
          return h("li", { class: kind }, h("span", { class: "sign" }, SIGNS[kind]),
            h("div", { class: "grow" }, h("div", {}, text), sub ? h("div", { class: "muted small" }, sub) : null));
        }))));
  });
  const rows = new Map();
  const sync = () => {
    compare.disabled = picked.length !== 2;
    const sorted = [...picked].sort((x, y) => x - y);
    label.textContent = picked.length === 2 ? `v${sorted[0]} → v${sorted[1]}` : picked.length === 1 ? "Pick one more version" : "Pick two versions to compare";
    for (const [v, { li, box }] of rows) {
      box.checked = picked.includes(v);
      li.classList.toggle("picked", box.checked);
    }
  };
  // Pre-pick the two newest readable ones, the comparison people want most.
  const readable = versions.filter((v) => !v.error);
  if (readable.length >= 2) picked.push(readable[1].version, readable[0].version);
  const list = h("ul", { class: "list versions" }, versions.map((v, i) => {
    // A version whose file cannot be read (another format) is shown with the reason only.
    if (v.error) {
      return h("li", { class: "item" }, h("div", { class: "grow" },
        h("div", { class: "meta" }, h("strong", {}, `v${v.version}`), h("span", { class: "pill warn" }, "unreadable")),
        h("div", { class: "error small" }, v.error)));
    }
    const box = h("input", { type: "checkbox", "aria-label": `Compare v${v.version}` });
    box.addEventListener("change", () => {
      const at = picked.indexOf(v.version);
      if (box.checked && at < 0) {
        picked.push(v.version);
        if (picked.length > 2) picked.shift();
      } else if (!box.checked && at >= 0) {
        picked.splice(at, 1);
      }
      sync();
    });
    const li = h("li", { class: "item" },
      h("label", { class: "row grow" }, box,
        h("div", { class: "grow" },
          h("div", { class: "meta" }, h("strong", {}, `v${v.version}`), i === 0 ? h("span", { class: "pill accent" }, "latest") : null,
            h("span", { class: "grow" }), h("span", { class: "muted small" }, time(v.createdAt))),
          h("div", {}, v.message || h("span", { class: "faint" }, "No message")),
          h("div", { class: "muted small" }, `${plural(v.workspaces, "workspace")} · ${plural(v.tabs, "tab")}`))),
      h("button", { class: "ghost small", title: `Restore tabs from v${v.version}`,
        onclick: () => go("snapshot", { tab: "restore", version: i === 0 ? null : v.version }) }, "Restore…"));
    rows.set(v.version, { li, box });
    return li;
  }));
  sync();
  return h("div", { class: "stack" },
    versions.length > 1 ? h("div", { class: "row" }, label, compare) : null,
    list,
    out);
}

// ---- Restore ----

async function renderRestore(name) {
  await loadAgents();
  const ref = state.version ? `${name}@${state.version}` : name;
  // A tab picked with "Restore this tab" (`Workspace#n`): only it is ticked, and its plan shown.
  const pick = state.pick;
  state.pick = null;
  const { result } = await sessionsnap(["show", ref]);
  if (pick) {
    const w = result.version.workspaces.find((x) => pick.startsWith(`${x.name}#`));
    if (w) expanded.add(`restore/${ref}/${w.name}`);
  }
  const boxes = []; // { ws, pos, box }
  const out = h("div", {});
  const count = h("span", { class: "muted small grow" });
  const all = h("input", { type: "checkbox", checked: true, "aria-label": "Select all" });
  const sync = () => {
    const n = boxes.filter((b) => b.box.checked).length;
    count.textContent = `${n} of ${plural(boxes.length, "tab")} selected`;
    all.checked = n === boxes.length;
    all.indeterminate = n > 0 && n < boxes.length;
    preview.disabled = n === 0;
    out.replaceChildren(); // an earlier plan no longer matches the selection
  };
  const wsBoxes = [];
  const tree = result.version.workspaces.map((w) => {
    const key = `restore/${ref}/${w.name}`;
    const wsBox = h("input", { type: "checkbox", checked: true, "aria-label": `All tabs of ${w.name}` });
    const tabBoxes = w.tabs.map((t, i) => {
      const box = h("input", { type: "checkbox", checked: !pick || pick === `${w.name}#${i + 1}`,
        "aria-label": `Restore ${t.title}` });
      boxes.push({ ws: w.name, pos: i + 1, box });
      box.addEventListener("change", () => {
        syncWs();
        sync();
      });
      return box;
    });
    const syncWs = () => {
      wsBox.checked = tabBoxes.every((b) => b.checked);
      wsBox.indeterminate = !wsBox.checked && tabBoxes.some((b) => b.checked);
    };
    wsBoxes.push(syncWs);
    wsBox.addEventListener("change", () => {
      for (const b of tabBoxes) b.checked = wsBox.checked;
      wsBox.indeterminate = false;
      sync();
    });
    const bodyEl = h("ol", { class: expanded.has(key) ? "ws-body" : "ws-body hidden" }, w.tabs.map((t, i) =>
      h("li", { class: "tab" }, h("label", { class: "grow" }, tabBoxes[i], kindIcon(t), h("span", { class: "ellipsis" }, t.title), agentLabel(t), runsLabel(t)))));
    // Says what a click does, like the editor's toggle.
    const label = (open) => {
      const text = open ? "Hide tabs" : "Show tabs";
      toggle.title = text;
      toggle.setAttribute("aria-label", text);
      toggle.setAttribute("aria-expanded", String(open));
      toggle.classList.toggle("open", open);
    };
    const toggle = h("button", { class: "icon toggle", onclick: () => {
      const open = !expanded.has(key);
      open ? expanded.add(key) : expanded.delete(key);
      label(open);
      bodyEl.classList.toggle("hidden", !open);
    } }, icon("chevron"));
    label(expanded.has(key));
    return h("div", { class: "ws" },
      h("div", { class: "ws-head" }, toggle,
        h("label", { class: "grow" }, wsBox, h("span", { class: "name ellipsis", title: onServer(w) ? w.tmuxSocket : null }, w.name, onServer(w))),
        h("span", { class: "pill" }, w.tabs.length)),
      bodyEl);
  });
  all.addEventListener("change", () => {
    for (const b of boxes) b.box.checked = all.checked;
    wsBoxes.forEach((f) => f());
    sync();
  });
  const preview = actionButton("Preview restore", async () => {
    const chosen = boxes.filter((b) => b.box.checked);
    if (chosen.length === 0) return toast("Pick at least one tab.", "error");
    const args = ["restore", ref, "--plan"];
    // Named tabs are added to open workspaces even when they are shells; all ticked is a full restore.
    if (pick || chosen.length < boxes.length) {
      for (const b of chosen) args.push("--tab", `${b.ws}#${b.pos}`);
    }
    await showPlan(out, args);
  }, { class: "primary" });
  wsBoxes.forEach((f) => f());
  sync();
  if (pick && boxes.some((b) => b.box.checked)) setTimeout(() => preview.click(), 0);
  return h("div", { class: "stack" },
    state.version
      ? h("div", { class: "banner" }, h("span", { class: "grow" }, `Restoring from v${state.version}, an older version.`),
        h("button", { class: "link", onclick: () => go("snapshot", { tab: "restore", version: null }) }, "Use latest"))
      : null,
    h("p", { class: "hint" }, `Only tabs that are not already open in ${TERMINAL} will open. Nothing is closed. `,
      "Open a workspace to pick single tabs: a tab you pick is added to its workspace if that is open, shells included."),
    h("div", { class: "row tree" }, h("label", {}, all, count)),
    h("div", { class: "tree" }, tree),
    h("div", { class: "footer-actions" }, preview),
    out);
}

// Shows in `out` the plan `args` make. A plan that has gone stale by the time it is applied (exit 6:
// what is open changed since) is made again, with `notice` saying so, and nothing opens until the
// new one is applied.
async function showPlan(out, args, notice) {
  const remake = () => showPlan(out, args,
    `What is open in ${TERMINAL} changed since that plan was made, so here is a new one.`);
  const plan = renderPlan(await sessionsnap(args), remake);
  out.replaceChildren(...(notice ? [h("div", { class: "banner caution" }, icon("warn"), h("span", {}, notice))] : []), plan);
  out.scrollIntoView({ behavior: "smooth", block: "nearest" });
}

// `remake` makes a new plan when this one has gone stale.
function renderPlan(r, remake) {
  const plan = r.result.plan;
  if (r.exit === 3 || plan.actions.length === 0) {
    if (!plan.held && !plan.warnings.length) return h("div", { class: "banner ok" }, icon("check"), "Nothing to restore: everything is already open.");
    return h("div", { class: "plan" },
      h("div", { class: `banner ${plan.held ? "caution" : "ok"}` }, icon(plan.held ? "warn" : "check"),
        plan.held ? "Nothing to restore: some of it may still be open where sessionsnap can't look." : "Nothing to restore: everything is already open."),
      ...planNotes(plan));
  }
  const tabs = plan.actions.reduce((n, a) => n + a.tabs.length, 0);
  const apply = actionButton(`Open ${plural(tabs, "tab")}`, async () => {
    let a;
    try {
      a = await sessionsnap(["apply", plan.planId]);
    } catch (e) {
      // Opening it now could add a tab twice or miss one: show the new plan instead.
      if (e.exit === 6 && remake) return remake();
      throw e;
    }
    apply.replaceWith(renderSteps(a.result));
  }, { class: "primary" });
  return h("div", { class: "plan" },
    h("h2", {}, "This will open"),
    h("div", {}, plan.actions.map((a) => h("div", { class: "group" },
      h("div", { class: "row" }, icon(a.action === "create-workspace" ? "plus" : "chevron"),
        a.action === "create-workspace" ? h("span", {}, "New workspace ", h("strong", {}, a.name), onServer(a)) : h("span", {}, "Add to ", h("strong", {}, a.workspaceName), onServer(a))),
      h("ul", {}, a.tabs.map((t) => h("li", { class: "ellipsis" }, t.title, t.type !== "agent" && t.command ? h("span", { class: "mono" }, `  runs: ${t.command}`) : null)))))),
    ...planNotes(plan),
    h("div", { class: "row" }, h("span", { class: "grow" }), apply));
}

// What a plan leaves out, and what to know before applying it.
function planNotes(plan) {
  return [
    plan.skipped.length
      ? h("details", {}, h("summary", {}, `${plan.skipped.length} already open or skipped`),
        h("ul", { class: "muted small" }, plan.skipped.map((s) => h("li", {}, s))))
      : null,
    warningList(plan.warnings),
  ];
}

function warningList(warnings) {
  return warnings?.length ? h("ul", { class: "banner caution warnings" }, warnings.map((w) => h("li", {}, w))) : null;
}

function renderSteps(result) {
  return h("div", { class: "stack" },
    h("div", { class: `banner ${result.failed ? "warn" : "ok"}` }, icon(result.failed ? "warn" : "check"),
      result.failed ? `${plural(result.failed, "step")} failed.` : "Restored."),
    h("ul", { class: "steps small" }, result.steps.map((s) =>
      h("li", { class: s.ok ? "" : "error" }, icon(s.ok ? "check" : "close"), h("span", {}, s.description, s.error ? `: ${s.error}` : "")))));
}

// ---- Recent ----

async function viewRecent() {
  await loadAgents();
  const hours = state.hours;
  const r = await sessionsnap(["recent", "--hours", String(hours)]);
  const out = h("div", {});
  const pick = h("select", { "aria-label": "Period", onchange: (e) => go("recent", { hours: Number(e.target.value) }) },
    [24, 72, 168].map((n) => h("option", { value: n, selected: n === hours }, n === 24 ? "Last 24 hours" : `Last ${n / 24} days`)));
  const sessions = r.result.sessions;
  return h("section", { class: "stack" },
    h("div", { class: "row" }, h("div", { class: "grow" }, h("h1", {}, `Not open in ${TERMINAL}`),
      h("p", { class: "muted small" }, "Agent sessions you used recently that have no tab now.")), pick),
    warningList(r.result.warnings),
    sessions.length === 0
      ? h("div", { class: "empty" }, h("strong", {}, "Nothing missing"), `Every recent agent session has a tab in ${TERMINAL}.`)
      : h("div", { class: "stack" },
        h("ul", { class: "list" }, sessions.map((s) => h("li", { class: "item" },
          kindIcon({ type: "agent", agent: s.agent }),
          h("div", { class: "grow" },
            h("div", { class: "meta" }, h("span", { class: "ellipsis grow" }, s.title || s.firstPrompt || s.sessionId),
              h("span", { class: "muted small" }, time(s.modified))),
            h("div", { class: "row" }, h("span", { class: "faint small" }, agentName(s.agent)),
              h("span", { class: "mono muted ellipsis path", title: s.cwd }, pathText(s.cwd))))))),
        h("div", { class: "footer-actions" }, actionButton(`Preview restoring ${plural(sessions.length, "session")}`,
          () => showPlan(out, ["recent", "--hours", String(hours), "--plan"]), { class: "primary" })),
        out));
}

for (const b of document.querySelectorAll("nav button")) b.addEventListener("click", () => go(b.dataset.view));
const refresh = document.getElementById("refresh");
refresh.append(icon("refresh"));
refresh.addEventListener("click", render);
// Coming back to the page shows fresh data, unless the user is in the middle of typing.
document.addEventListener("visibilitychange", () => {
  // Restore keeps the user's ticks, so it is left alone.
  const restoring = state.view === "snapshot" && state.tab === "restore";
  if (document.visibilityState === "visible" && !restoring && !document.activeElement?.matches("input, select")) render();
});
// Unsaved edits live only in this page.
window.addEventListener("beforeunload", (e) => {
  if (![...pending.values()].some((ops) => ops.length)) return;
  e.preventDefault();
  e.returnValue = ""; // older WebKit asks only when this is set
});
// `sessionsnap ui` and Reconnect point an open tab at the key by changing only the fragment.
window.addEventListener("hashchange", () => {
  TOKEN = takeToken();
  render();
});
// Learn the terminal first (a quick local call); render either way.
fetch("/api/hello")
  .then((r) => r.json())
  .then((hello) => {
    if (hello.terminal === "tmux" || hello.terminal === "cmux") TERMINAL = hello.terminal;
    BROWSER = hello.browser === true;
  })
  .catch(() => {})
  .finally(render);
