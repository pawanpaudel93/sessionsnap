// Checks how the web page sends commands (app.js): `cliArgs` turns a command into arguments, and
// values that start with `-` must reach clap as values, never as flags; `serializer` sends them
// one at a time.
//   node scripts/test-web-args.mjs
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";

const src = readFileSync(new URL("../src/interfaces/web/assets/app.js", import.meta.url), "utf8");
const fn = src.match(/^function cliArgs\(args\) \{\n[\s\S]*?\n\}\n/m);
assert.ok(fn, "app.js has no top-level function cliArgs");
const cliArgs = new Function(`${fn[0]}; return cliArgs;`)();

const cases = [
  [["list"], ["list"]],
  [["save", "work"], ["save", "work"]],
  [["save", "-x"], ["save", "--", "-x"]],
  [["delete", "-x", "--yes"], ["delete", "--yes", "--", "-x"]],
  [["show", "-x@2"], ["show", "--", "-x@2"]],
  [["diff", "-x@1", "-x@2"], ["diff", "--", "-x@1", "-x@2"]],
  [["edit", "-x", "--batch", "-", "-m", "- fixed"], ["edit", "--batch", "-", "--message=- fixed", "--", "-x"]],
  [["edit", "work", "--batch", "-", "--base", "3"], ["edit", "--batch", "-", "--base=3", "work"]],
  [["sessions", "--search", "-foo", "--days", "365"], ["sessions", "--search=-foo", "--days=365"]],
  [["restore", "-x", "--plan", "--tab", "-w#1"], ["restore", "--plan", "--tab=-w#1", "--", "-x"]],
  [["apply", "p1"], ["apply", "p1"]],
  [["rename", "-x", "y"], ["rename", "--", "-x", "y"]],
  [["export", "-x"], ["export", "--", "-x"]],
  [["import", "-"], ["import", "--", "-"]],
  [["schedule", "list"], ["schedule", "list"]],
  [["schedule", "add", "work", "--interval", "30m"], ["schedule", "add", "--interval=30m", "work"]],
  [["schedule", "edit", "-x", "--interval", "2h"], ["schedule", "edit", "--interval=2h", "--", "-x"]],
  [["schedule", "stop", "-x"], ["schedule", "stop", "--", "-x"]],
];
for (const [input, want] of cases) {
  assert.deepEqual(cliArgs(input), want, JSON.stringify(input));
}
console.log(`web page arguments: ${cases.length} cases ok`);

// `serializer` in app.js: the page's commands run one after another, even when one fails.
const ser = src.match(/^function serializer\(\) \{\n[\s\S]*?\n\}\n/m);
assert.ok(ser, "app.js has no top-level function serializer");
const inTurn = new Function(`${ser[0]}; return serializer();`)();
const log = [];
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const task = (name, ms, fail) => async () => {
  log.push(`start ${name}`);
  await sleep(ms);
  log.push(`end ${name}`);
  if (fail) throw new Error(name);
  return name;
};
const results = await Promise.allSettled([inTurn(task("a", 30)), inTurn(task("b", 5, true)), inTurn(task("c", 1))]);
assert.deepEqual(log, ["start a", "end a", "start b", "end b", "start c", "end c"]);
assert.deepEqual(results.map((r) => r.status), ["fulfilled", "rejected", "fulfilled"]);
assert.equal(results[2].value, "c");
console.log("web page commands: one at a time");

// `listable` in app.js: snapshots named `--x` (made before such names were refused) are left out
// of the page's list, since the server won't pass that name.
const lst = src.match(/^function listable\(snapshots\) \{\n[\s\S]*?\n\}\n/m);
assert.ok(lst, "app.js has no top-level function listable");
const listable = new Function(`${lst[0]}; return listable;`)();
assert.deepEqual(listable([{ name: "work" }, { name: "--x" }, { name: "-y" }]),
  { shown: [{ name: "work" }, { name: "-y" }], hidden: 1 });
assert.deepEqual(listable([]), { shown: [], hidden: 0 });
console.log("web page list: leaves out names starting with --");

// `notSaved` in app.js: the open workspaces that "Add workspace" offers.
const nts = src.match(/^function notSaved\(open, workspaces, current\) \{\n[\s\S]*?\n\}\n/m);
assert.ok(nts, "app.js has no top-level function notSaved");
{
  const notSaved = new Function(`${nts[0]}; return notSaved;`)();
  const [pipe, usual] = ["/p/s", "/tmp/tmux-1/default"];
  const saved = [{ name: "job", tmuxSocket: pipe, cmuxWorkspaceId: "$0@1.2" }];
  const own = { name: "job", tmuxSocket: pipe };
  const moved = { name: "job", tmuxSocket: usual, movedFrom: "job $0@1.2" };
  const other = { name: "job", tmuxSocket: usual };
  assert.deepEqual(notSaved([moved], saved), [], "a restore moved it: it is saved");
  assert.deepEqual(notSaved([own, moved], saved), [moved], "back on its own server: the moved one is another");
  assert.deepEqual(notSaved([own, other], saved), [other], "another server's session of that name");
  assert.deepEqual(notSaved([own, other], [{ name: "job" }], usual), [own], "saved without a server: it is on the usual one");
  const old = [{ name: "job", cmuxWorkspaceId: "$0@1" }];
  const inside = { name: "job (2)", tmuxName: "job", tmuxSocket: pipe, id: "$0@1.2" };
  assert.deepEqual(notSaved([inside, { ...inside, id: "$0@12.2" }], old, usual), [{ ...inside, id: "$0@12.2" }],
    "saved by 0.2.1 from inside another server: its ID tells");
  const own1 = { name: "job", tmuxSocket: usual, id: "$0@1" };
  assert.deepEqual(notSaved([own1, inside], old, usual), [inside], "the one that 0.2.1 saved is open: this is another");
  assert.deepEqual(notSaved([{ name: "a" }, { name: "b" }], [{ name: "a" }]), [{ name: "b" }], "cmux");
}
console.log("web page: offers the open workspaces that are not saved");

// A task whose `wanted()` is false by its turn (a search a newer one replaced) never runs.
{
  const inTurn2 = new Function(`${ser[0]}; return serializer();`)();
  const ran = [];
  let latest = 0;
  const search = (q) => {
    const mine = ++latest;
    return inTurn2(async () => { ran.push(q); await sleep(5); return q; }, () => mine === latest);
  };
  const first = inTurn2(async () => { await sleep(20); return "save"; });
  const results = await Promise.all([first, search("a"), search("au"), search("auth")]);
  assert.deepEqual(ran, ["auth"]);
  assert.deepEqual(results, ["save", undefined, undefined, "auth"]);
  console.log("web page commands: a replaced search is skipped");
}

// `pendingTracker` in app.js: "busy" while commands are queued or running, "slow" once that has
// lasted `slowAfter` ms, "idle" when the last one ends.
{
  const trk = src.match(/^function pendingTracker\(onChange, slowAfter\) \{\n[\s\S]*?\n\}\n/m);
  assert.ok(trk, "app.js has no top-level function pendingTracker");
  const pendingTracker = new Function(`${trk[0]}; return pendingTracker;`)();
  const states = [];
  const t = pendingTracker((s) => states.push(s), 30);
  t.start();
  t.start();
  t.end();
  await sleep(10);
  assert.deepEqual(states, ["busy"], "a quick command never says it is slow");
  await sleep(40);
  assert.deepEqual(states, ["busy", "slow"]);
  t.end();
  assert.deepEqual(states, ["busy", "slow", "idle"]);
  t.start();
  t.end();
  await sleep(50);
  assert.deepEqual(states, ["busy", "slow", "idle", "busy", "idle"], "the slow timer is cleared");
  console.log("web page commands: a slow command shows as working");
}
