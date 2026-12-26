mod common;

use common::setup;
use sessionsnap::error::Exit;
use sessionsnap::testing::{A, FakeScheduler};

#[test]
fn a_save_from_tmux_says_so_and_a_cmux_one_does_not() {
    let env = setup();
    env.run(&["save", "cm"]).unwrap();
    let v = env.run(&["show", "cm", "--json"]).unwrap();
    assert!(v.json["version"]["source"].get("terminal").is_none(), "cmux is the default, not written");
    env.fake.name.set("tmux");
    env.run(&["save", "tm"]).unwrap();
    let v = env.run(&["show", "tm", "--json"]).unwrap();
    assert_eq!(v.json["version"]["source"]["terminal"], "tmux");
}

#[test]
fn a_schedule_keeps_saving_from_the_terminal_it_was_added_in() {
    let env = setup();
    env.fake.name.set("tmux");
    env.run(&["schedule", "add", "work", "--interval", "10m"]).unwrap();
    env.run(&["schedule", "edit", "work", "--interval", "1h"]).unwrap();
    assert_eq!(FakeScheduler::log(env.dir.path()), ["install work 600 tmux", "install work 3600 tmux"]);
    env.fake.state.borrow_mut().workspaces.clear();
    let o = env.run(&["schedule", "run", "work"]).unwrap();
    assert_eq!(o.exit, Exit::NothingToDo);
    assert_eq!(o.json["reason"], "tmux shows no workspaces");
}

#[test]
fn the_terminal_option_takes_only_known_terminals() {
    use clap::Parser;
    use sessionsnap::interfaces::cli::Cli;
    let parse = |t: &str| Cli::try_parse_from(["sessionsnap", "--terminal", t, "list"]);
    assert_eq!(parse("tmux").unwrap().terminal.as_deref(), Some("tmux"));
    assert!(parse("iterm").is_err());
}

#[test]
fn an_agent_found_in_a_tabs_processes_is_saved_and_a_hostile_flag_never_reaches_a_command() {
    use sessionsnap::ports::TabProcess;
    use sessionsnap::testing::open_ws;
    let env = setup();
    env.fake.name.set("tmux");
    let mut ws = open_ws("$1", "work", "/w/a", &[("fix", "/w/a", None)]);
    let argv = ["/usr/local/bin/claude", "--model", "x; rm -rf ~", "--resume", A];
    ws.tabs[0].processes =
        vec![TabProcess { argv: argv.map(String::from).to_vec(), started: std::time::SystemTime::now() }];
    *env.fake.state.borrow_mut() = Default::default();
    env.fake.state.borrow_mut().live = true;
    env.fake.state.borrow_mut().workspaces = vec![ws];
    env.run(&["save", "tm"]).unwrap();
    let shown = env.run(&["show", "tm", "--json"]).unwrap().json;
    let tab = &shown["version"]["workspaces"][0]["tabs"][0];
    assert_eq!((tab["agent"].as_str(), tab["sessionId"].as_str()), (Some("claude"), Some(A)));
    assert!(!shown.to_string().contains("rm -rf"), "{shown}");
    // Nothing open: the restore opens it, and its command never holds the hostile value.
    env.fake.state.borrow_mut().workspaces.clear();
    env.run(&["restore", "tm", "--yes"]).unwrap();
    let launched = env.fake.launched.borrow();
    assert_eq!(launched.len(), 1);
    let command = launched[0].command.as_deref().unwrap();
    assert!(command.contains(A) && !command.contains("rm -rf"), "{command}");
}

#[test]
fn a_save_with_nothing_running_writes_nothing() {
    let env = setup();
    env.fake.name.set("tmux");
    *env.fake.state.borrow_mut() = Default::default(); // not live, nothing open
    let e = env.run(&["save", "x"]).unwrap_err();
    assert_eq!(sessionsnap::error::exit_of(&e), Exit::NothingToDo);
    assert_eq!(e.to_string(), "tmux is not running");
    assert_eq!(env.run(&["list", "--json"]).unwrap().json["snapshots"].as_array().unwrap().len(), 0);
}

#[test]
fn a_schedule_never_saves_from_another_terminal() {
    let env = setup();
    env.run(&["schedule", "add", "work", "--interval", "10m"]).unwrap(); // added in cmux
    env.fake.name.set("tmux");
    let o = env.run(&["schedule", "run", "work"]).unwrap();
    assert_eq!(o.exit, Exit::NothingToDo);
    assert!(o.json["reason"].as_str().unwrap().contains("--terminal cmux schedule run work"), "{}", o.json);
    let listed = env.run(&["schedule", "list"]).unwrap().json;
    assert_eq!(listed["schedules"][0]["lastRun"]["result"], "skipped");
    assert_eq!(listed["schedules"][0]["latestVersion"], 1, "nothing saved from tmux");
}

#[test]
fn saving_some_workspaces_notes_only_their_own_tabs() {
    use sessionsnap::ports::TabProcess;
    use sessionsnap::testing::open_ws;
    let env = setup();
    env.fake.name.set("tmux");
    let claude = || vec![TabProcess { argv: vec!["claude".into()], started: std::time::SystemTime::now() }];
    let mut a = open_ws("$1", "one", "/w/x", &[("a", "/w/x", None)]);
    let mut b = open_ws("$2", "two", "/w/x", &[("b", "/w/x", None)]);
    a.tabs[0].processes = claude();
    b.tabs[0].processes = claude();
    env.fake.state.borrow_mut().workspaces = vec![a, b];
    let all = env.run(&["save", "all", "--json"]).unwrap().json;
    let notes = all["warnings"].to_string();
    assert!(notes.contains("one › a") && notes.contains("two › b"), "{notes}");
    let one = env.run(&["save", "only", "-w", "one", "--json"]).unwrap().json;
    let notes = one["warnings"].to_string();
    assert!(notes.contains("one › a") && !notes.contains("two › b"), "{notes}");
}

/// tmux split windows: saved with the workspace, recreated as panes when the whole workspace is
/// restored, unchanged by a resize, and dropped by an edit that moves its tabs.
#[test]
fn split_windows_are_saved_and_restored_as_panes() {
    use sessionsnap::domain::model::Window;
    let window = |tabs: usize, layout: &str| Window { tabs, layout: layout.into() };
    let env = setup();
    env.fake.name.set("tmux");
    env.fake.state.borrow_mut().workspaces[0].windows = vec![window(2, "aaaa,80x24,0,0{40x24,0,0,1,39x24,41,0,2}")];
    env.fake.state.borrow_mut().workspaces[1].windows = vec![window(1, "bbbb,80x24,0,0,3")];
    env.run(&["save", "s"]).unwrap();
    let shown = env.run(&["show", "s", "--json"]).unwrap().json;
    assert_eq!(shown["version"]["workspaces"][0]["windows"][0]["tabs"], 2);
    assert!(shown["version"]["workspaces"][1].get("windows").is_none(), "no split, nothing saved");

    // Dragging the divider changes only the sizes: not a new version.
    env.fake.state.borrow_mut().workspaces[0].windows = vec![window(2, "cccc,80x24,0,0{20x24,0,0,1,59x24,21,0,2}")];
    assert_eq!(env.run(&["save", "s"]).unwrap().exit, Exit::NothingToDo);

    env.fake.state.borrow_mut().workspaces.remove(0);
    let plan = env.run(&["restore", "s", "--plan"]).unwrap().json;
    assert_eq!(plan["plan"]["actions"][0]["windows"][0]["tabs"], 2, "{plan}");
    env.run(&["apply", plan["plan"]["planId"].as_str().unwrap()]).unwrap();
    let launched: Vec<(bool, Option<String>)> =
        env.fake.launched.borrow().iter().map(|t| (t.split, t.layout.clone())).collect();
    assert_eq!(launched, [(false, None), (true, Some("aaaa,80x24,0,0{40x24,0,0,1,39x24,41,0,2}".into()))]);

    // Moving a tab out leaves the window's panes unknown: one window per tab again.
    env.run(&["tab", "s", "Alpha#1", "--move", "Beta"]).unwrap();
    let shown = env.run(&["show", "s", "--json"]).unwrap().json;
    assert!(shown["version"]["workspaces"].as_array().unwrap().iter().all(|w| w.get("windows").is_none()));
}

/// A window whose panes changed places (side by side to stacked) is a change; a window count that
/// can't be right (an edited file) restores one window per tab instead of failing.
#[test]
fn a_rearranged_split_is_saved_and_a_bad_window_count_is_ignored() {
    use sessionsnap::domain::model::Window;
    let env = setup();
    env.fake.name.set("tmux");
    let side = r#"{"V":2,"L":{"t":"h","w":160,"h":48,"x":0,"y":0,"c":[{"t":"p","w":80,"h":48,"x":0,"y":0,"i":0},{"t":"p","w":79,"h":48,"x":81,"y":0,"i":1}]}}"#;
    let stacked = side.replace(r#""t":"h""#, r#""t":"v""#);
    env.fake.state.borrow_mut().workspaces[0].windows = vec![Window { tabs: 2, layout: side.into() }];
    env.run(&["save", "s"]).unwrap();
    env.fake.state.borrow_mut().workspaces[0].windows = vec![Window { tabs: 2, layout: stacked.clone() }];
    assert_eq!(env.run(&["save", "s"]).unwrap().json["version"], 2, "orientation changed");
    let shown = env.run(&["show", "s", "--json"]).unwrap().json;
    assert_eq!(shown["version"]["workspaces"][0]["windows"][0]["layout"], stacked.as_str());

    // A count that overflows when added up.
    env.fake.state.borrow_mut().workspaces[0].windows =
        vec![Window { tabs: usize::MAX, layout: side.into() }, Window { tabs: 3, layout: side.into() }];
    env.run(&["save", "s"]).unwrap();
    env.fake.state.borrow_mut().workspaces.remove(0);
    let plan = env.run(&["restore", "s", "--plan"]).unwrap().json;
    assert!(plan["plan"]["actions"][0].get("windows").is_none(), "{plan}");
    env.run(&["apply", plan["plan"]["planId"].as_str().unwrap()]).unwrap();
    assert!(env.fake.launched.borrow().iter().all(|t| !t.split && t.layout.is_none()));
}

/// Pi hides its flags from the terminal: they come from the record its sessionsnap extension adds
/// to the session, and without a record the session is saved without flags, with a warning.
#[test]
fn pi_flags_come_from_its_own_record() {
    use sessionsnap::ports::{AgentRef, OpenTab};
    use sessionsnap::testing::{A, B, write_pi_session};
    let env = setup();
    let recorded = write_pi_session(&env.dir.path().join("pi"), "/w/p", A, "first");
    write_pi_session(&env.dir.path().join("pi"), "/w/q", B, "second");
    let mut text = std::fs::read_to_string(&recorded).unwrap();
    text.push_str(r#"{"type":"custom","id":"c1","customType":"sessionsnap.launch","data":{"args":["--tools","read","--offline"]}}"#);
    text.push('\n');
    std::fs::write(&recorded, text).unwrap();
    let pi_tab = |id: &str| OpenTab {
        reference: None,
        title: "pi".into(),
        cwd: "/w/p".into(),
        // What a terminal reports for Pi: no flags (or the wrong ones).
        agent: Some(AgentRef { kind: "pi".into(), session_id: id.into(), args: vec![], alt_session_id: None }),
        processes: vec![],
    };
    env.fake.state.borrow_mut().workspaces[1].tabs = vec![pi_tab(A), pi_tab(B)];
    let saved = env.run(&["save", "s"]).unwrap();
    let warnings = saved.json["warnings"].to_string();
    assert!(warnings.contains("run `sessionsnap install-pi`") && !warnings.contains(A), "{warnings}");
    // With the extension installed, the fix is to restart Pi, not to install it again.
    sessionsnap::adapters::agents::pi::install_extension(&env.dir.path().join("extensions")).unwrap();
    let again = env.run(&["save", "s2"]).unwrap().json["warnings"].to_string();
    assert!(again.contains("restart Pi") && !again.contains("install-pi"), "{again}");
    let shown = env.run(&["show", "s", "--json"]).unwrap().json;
    let tabs = &shown["version"]["workspaces"][1]["tabs"];
    assert_eq!(tabs[0]["args"], serde_json::json!(["--tools", "read", "--offline"]));
    assert!(tabs[1].get("args").is_none(), "{}", tabs[1]);
    env.fake.state.borrow_mut().workspaces.remove(1);
    let plan = env.run(&["restore", "s", "--plan"]).unwrap().json;
    env.run(&["apply", plan["plan"]["planId"].as_str().unwrap()]).unwrap();
    let commands: Vec<Option<String>> = env.fake.launched.borrow().iter().map(|t| t.command.clone()).collect();
    assert!(commands.contains(&Some(format!("pi --session {A} --tools read --offline"))), "{commands:?}");
    assert!(commands.contains(&Some(format!("pi --session {B}"))), "{commands:?}");
}

const DEFAULT: &str = "/tmp/tmux-501/default";
const PIPE: &str = "/run/pipe/s.sock";

/// tmux with these sessions open, as (ID, name, socket, agent session), plain `tmux` using `DEFAULT`.
fn open_sessions(env: &common::Env, sessions: &[(&str, &str, &str, Option<&str>)]) {
    use sessionsnap::testing::open_ws;
    env.fake.name.set("tmux");
    let mut state = env.fake.state.borrow_mut();
    state.live = !sessions.is_empty();
    state.servers.current = Some(DEFAULT.into());
    state.servers.current_runs = sessions.iter().any(|s| s.2 == DEFAULT);
    state.workspaces = sessions
        .iter()
        .map(|&(id, name, socket, agent)| {
            let mut w = open_ws(id, name, "/w/a", &[("t", "/w/a", agent)]);
            w.tmux_socket = Some(socket.into());
            if let Some((plain, _)) = name.split_once(" (") {
                w.tmux_name = Some(plain.into());
            }
            w
        })
        .collect();
}

/// The (name, socket) of what is open.
fn on_servers(env: &common::Env) -> Vec<(String, Option<String>)> {
    env.fake.state.borrow().workspaces.iter().map(|w| (w.name.clone(), w.tmux_socket.clone())).collect()
}

#[test]
fn a_session_on_another_server_is_saved_shown_and_restored_there() {
    let env = setup();
    open_sessions(&env, &[("$0", "main", DEFAULT, None), ("$1", "job", PIPE, Some(A))]);
    let open = env.run(&["open", "--json"]).unwrap();
    assert_eq!(open.json["workspaces"][1]["tmuxSocket"], PIPE);
    assert!(open.json.get("warnings").is_none());
    assert_eq!(open.text, format!("main (1 tabs)\njob (1 tabs)  tmux server {PIPE}"));
    env.run(&["save", "work"]).unwrap();
    let shown = env.run(&["show", "work", "--json"]).unwrap();
    assert_eq!(shown.json["version"]["workspaces"][1]["tmuxSocket"], PIPE);
    assert!(shown.text.contains(PIPE) && !shown.text.contains(DEFAULT), "{}", shown.text);
    assert_eq!(env.run(&["save", "work"]).unwrap().exit, Exit::NothingToDo, "nothing changed");

    open_sessions(&env, &[]);
    let plan = env.run(&["restore", "work", "--plan", "--json"]).unwrap();
    assert_eq!(plan.json["plan"]["actions"][1]["tmuxSocket"], PIPE);
    assert!(plan.text.contains(&format!("job (1 tab) on tmux server {PIPE}")), "{}", plan.text);
    env.run(&["restore", "work", "--yes"]).unwrap();
    let want = [("main".to_string(), Some(DEFAULT.to_string())), ("job".to_string(), Some(PIPE.to_string()))];
    assert_eq!(on_servers(&env), want);
    assert_eq!(env.run(&["restore", "work"]).unwrap().exit, Exit::NothingToDo, "restored once");
}

#[test]
fn one_name_on_two_servers_stays_two_sessions() {
    let env = setup();
    open_sessions(&env, &[("$0", "main", DEFAULT, None), ("$1", "main (2)", PIPE, Some(A))]);
    env.run(&["save", "work"]).unwrap();
    // From inside the other server its session has the plain name: still the same two.
    open_sessions(&env, &[("$0", "main (2)", DEFAULT, None), ("$1", "main", PIPE, Some(A))]);
    env.fake.state.borrow_mut().servers.current = Some(PIPE.into());
    assert_eq!(env.run(&["save", "work"]).unwrap().exit, Exit::NothingToDo);
    // One of them alone replaces its own workspace, not its namesake.
    env.fake.state.borrow_mut().workspaces[1].git_branch = Some("fix".into());
    env.run(&["save", "work", "-w", "main"]).unwrap();
    let saved = env.run(&["show", "work", "--json"]).unwrap().json["version"]["workspaces"].clone();
    let row = |i: usize| (saved[i]["name"].as_str(), saved[i]["tmuxSocket"].as_str(), saved[i]["tmuxName"].as_str());
    assert_eq!(row(0), (Some("main"), Some(DEFAULT), None));
    assert_eq!(saved.as_array().unwrap().len(), 2);
    assert_eq!((saved[0]["gitBranch"].as_str(), saved[1]["gitBranch"].as_str()), (None, Some("fix")));
    assert_eq!(row(1), (Some("main (2)"), Some(PIPE), Some("main")));
    // Each opens under its own name.
    open_sessions(&env, &[]);
    env.run(&["restore", "work", "--yes"]).unwrap();
    let want = [("main".to_string(), Some(DEFAULT.to_string())), ("main".to_string(), Some(PIPE.to_string()))];
    assert_eq!(on_servers(&env), want);
}

#[test]
fn a_server_that_cannot_be_read_is_named_and_its_sessions_are_not_opened_twice() {
    use sessionsnap::ports::OpenWarning;
    let env = setup();
    open_sessions(&env, &[("$0", "main", DEFAULT, None), ("$1", "job", PIPE, Some(A))]);
    env.run(&["save", "work"]).unwrap();
    let unreadable = |sessions: &[(&str, &str, &str, Option<&str>)]| {
        open_sessions(&env, sessions);
        let mut state = env.fake.state.borrow_mut();
        state.servers.unreadable = vec![PIPE.into()];
        state.warnings = vec![OpenWarning { workspace: None, message: "left out the server".into() }];
    };
    unreadable(&[("$0", "main", DEFAULT, None)]);
    let open = env.run(&["open"]).unwrap();
    assert_eq!(open.json["warnings"], serde_json::json!(["left out the server"]));
    assert!(open.text.ends_with("! left out the server"), "{}", open.text);
    let o = env.run(&["restore", "work", "--yes"]).unwrap();
    assert_eq!(o.exit, Exit::NothingToDo, "{}", o.text);
    assert!(!o.text.contains("everything is already open"), "{}", o.text);
    let warnings = o.json["plan"]["warnings"].to_string();
    assert!(warnings.contains("left out the server") && warnings.contains("job: its tmux server runs"), "{warnings}");
    // A save keeps them as they were, and a new session takes no kept name.
    unreadable(&[("$0", "main", DEFAULT, None)]);
    assert_eq!(env.run(&["save", "work"]).unwrap().exit, Exit::NothingToDo);
    unreadable(&[("$0", "main", DEFAULT, None), ("$2", "job", DEFAULT, None)]);
    let o = env.run(&["save", "work"]).unwrap();
    assert!(o.json["warnings"].to_string().contains("job: its tmux server can't be read, so it stays as it was"));
    let saved = env.run(&["show", "work", "--json"]).unwrap().json["version"]["workspaces"].clone();
    let names: Vec<_> =
        saved.as_array().unwrap().iter().map(|w| (w["name"].as_str().unwrap(), &w["tmuxSocket"])).collect();
    assert_eq!(names, [("main", &DEFAULT.into()), ("job", &PIPE.into()), ("job (2)", &DEFAULT.into())]);
    assert_eq!(saved[1]["tabs"][0]["sessionId"], A);
    unreadable(&[]);
    let e = env.run(&["save", "work"]).unwrap_err();
    assert_eq!(e.to_string(), "no tmux session can be read: left out the server");
}

#[test]
fn a_session_whose_server_is_lost_never_joins_a_namesake() {
    let env = setup();
    open_sessions(&env, &[("$1", "main", "/tmp/gone/s", Some(A))]);
    env.run(&["save", "work"]).unwrap();
    open_sessions(&env, &[("$0", "main", DEFAULT, None)]);
    let o = env.run(&["restore", "work", "--plan"]).unwrap();
    env.run(&["restore", "work", "--yes"]).unwrap();
    assert_eq!(o.json["plan"]["actions"][0]["action"], "create-workspace");
    let warnings = o.json["plan"]["warnings"].to_string();
    assert!(warnings.contains("main: its folder is gone, so it opens on the default tmux server"), "{warnings}");
    assert_eq!(on_servers(&env)[1].1.as_deref(), Some(DEFAULT));
}

/// Opened on the default server because its own socket's folder is gone, it is still the session the
/// snapshot has: later saves keep what was edited, and later restores don't open another.
#[test]
fn a_session_that_moved_to_the_default_server_stays_the_same_one() {
    let env = setup();
    open_sessions(&env, &[("$1@17.60", "job", "/tmp/gone/s", Some(A)), ("$0@18", "main", DEFAULT, None)]);
    env.run(&["save", "work"]).unwrap();
    env.run(&["ws", "work", "job", "--color", "#ff0000"]).unwrap();
    // `job` is another session on the default server, so the moved one gets a number there.
    open_sessions(&env, &[("$0@18", "main", DEFAULT, None), ("$1@18", "job", DEFAULT, None)]);
    let plan = env.run(&["restore", "work", "--plan"]).unwrap().json;
    assert_eq!(plan["plan"]["actions"][0]["movedFrom"], "job $1@17.60", "{plan}");
    env.run(&["restore", "work", "--yes"]).unwrap();
    assert_eq!(on_servers(&env).len(), 3);
    {
        // Its agent ended, and it is `job-2` to tmux.
        let mut state = env.fake.state.borrow_mut();
        state.workspaces[2].name = "job-2".into();
        state.workspaces[2].tabs[0].agent = None;
    }
    let again = env.run(&["restore", "work", "--plan"]).unwrap().json;
    assert_eq!(again["plan"]["actions"][0]["action"], "add-tabs", "into the one it opened: {again}");
    env.run(&["save", "work", "-w", "job-2"]).unwrap();
    assert_eq!(names(&env, "work"), ["job", "main"], "one `job`");
    let shown = env.run(&["show", "work", "--json"]).unwrap().json;
    let job = &shown["version"]["workspaces"][0];
    assert_eq!((job["color"].as_str(), job["tmuxSocket"].as_str()), (Some("#ff0000"), Some(DEFAULT)), "{job}");
    assert_eq!(job["tmuxName"], "job-2");
    env.run(&["save", "work"]).unwrap();
    let shown = env.run(&["show", "work", "--json"]).unwrap().json;
    let color = |name: &str| {
        let all = shown["version"]["workspaces"].as_array().unwrap();
        all.iter().find(|w| w["name"] == name).unwrap_or_else(|| panic!("{shown}"))["color"].clone()
    };
    assert_eq!((color("job"), color("job (2)")), ("#ff0000".into(), serde_json::Value::Null));
}

/// What says that a session is the moved one: its name in the snapshot too, not once it is open on
/// its own server again, and only for what is being saved.
#[test]
fn a_moved_session_is_not_taken_for_another() {
    let env = setup();
    let gone = "/tmp/gone/s";
    let shown = |snapshot: &str| -> Vec<(String, serde_json::Value, String)> {
        let v = env.run(&["show", snapshot, "--json"]).unwrap().json;
        let of = |w: &serde_json::Value| {
            (w["name"].as_str().unwrap().into(), w["color"].clone(), w["tmuxSocket"].as_str().unwrap().into())
        };
        v["version"]["workspaces"].as_array().unwrap().iter().map(of).collect()
    };
    // Two copies of one session: each is its own.
    open_sessions(&env, &[("$1@17.60", "job", gone, None)]);
    env.run(&["save", "n"]).unwrap();
    env.run(&["save", "q"]).unwrap();
    env.run(&["ws", "n", "job", "--rename", "jobB", "--color", "red"]).unwrap();
    env.run(&["ws", "n", "--from", "n@1:job"]).unwrap();
    let main = ("$0@18", "main", DEFAULT, None);
    open_sessions(&env, &[main]);
    env.run(&["restore", "n", "--yes"]).unwrap();
    assert_eq!(on_servers(&env).len(), 3);
    let both = env.fake.state.borrow().workspaces.clone();
    env.fake.state.borrow_mut().workspaces.retain(|w| w.name != "jobB");
    let plan = env.run(&["restore", "n", "--plan"]).unwrap().json;
    assert_eq!(plan["plan"]["actions"][0]["name"], "jobB", "closed: {plan}");
    env.fake.state.borrow_mut().workspaces = both;
    // Saving another session alone leaves it as it was.
    env.run(&["save", "q", "-w", "main"]).unwrap();
    assert_eq!(shown("q")[0], ("job".into(), serde_json::Value::Null, gone.into()));
    env.run(&["save", "n"]).unwrap();
    let colors: Vec<_> = shown("n").into_iter().map(|(name, color, _)| (name, color)).collect();
    assert!(colors.contains(&("jobB".into(), "red".into())), "{colors:?}");
    assert!(colors.contains(&("job".into(), serde_json::Value::Null)), "{colors:?}");
    // Its own server is back with it: that one is `job`.
    env.run(&["ws", "q", "job", "--color", "blue"]).unwrap();
    let mut back = sessionsnap::testing::open_ws("$0@30.70", "job", "/w/a", &[("t", "/w/a", None)]);
    back.tmux_socket = Some(gone.into());
    {
        let mut state = env.fake.state.borrow_mut();
        state.workspaces.retain(|w| w.name != "jobB");
        state.workspaces[1].name = "job (2)".into();
        state.workspaces[1].tmux_name = Some("job".into());
        state.workspaces.push(back);
    }
    env.run(&["save", "q"]).unwrap();
    assert!(shown("q").contains(&("job".into(), "blue".into(), gone.into())), "{:?}", shown("q"));
}

#[test]
fn a_moved_session_renamed_by_hand_is_saved_by_its_new_name() {
    let env = setup();
    open_sessions(&env, &[("$1@17.60", "job", "/tmp/gone/s", None)]);
    env.run(&["save", "n"]).unwrap();
    open_sessions(&env, &[("$0@18", "main", DEFAULT, None)]);
    env.run(&["restore", "n", "--yes"]).unwrap();
    env.fake.state.borrow_mut().workspaces[1].name = "work".into();
    env.run(&["save", "n", "-w", "work"]).unwrap();
    assert_eq!(names(&env, "n"), ["work"]);
}

/// `job`, moved to the default server and called `called` there now.
fn moved_job(env: &common::Env, called: &str) {
    open_sessions(env, &[("$1@17.60", "job", "/tmp/gone/s", None), ("$0@17", "work", DEFAULT, None)]);
    env.run(&["save", "n"]).unwrap();
    env.run(&["ws", "n", "job", "--color", "red"]).unwrap();
    open_sessions(env, &[("$0@17", "work", DEFAULT, None)]);
    env.run(&["restore", "n", "--yes"]).unwrap();
    env.fake.state.borrow_mut().workspaces[1].name = called.into();
}

#[test]
fn a_moved_session_gets_no_name_that_another_has() {
    let env = setup();
    moved_job(&env, "job2");
    env.run(&["save", "n", "-w", "job2"]).unwrap();
    assert_eq!(names(&env, "n"), ["job2", "work"], "only `job-2` is a number");
    let env = setup();
    moved_job(&env, "Work (2)");
    env.fake.state.borrow_mut().workspaces[1].tmux_name = Some("Work".into());
    env.run(&["save", "n", "-w", "Work (2)"]).unwrap();
    assert_eq!(names(&env, "n"), ["job", "work"], "two of one name can't be told apart");
}

#[test]
fn a_moved_session_is_in_the_snapshot_already() {
    let env = setup();
    moved_job(&env, "job");
    // The web page tells by `movedFrom`: the name it was saved by, and its ID.
    let open = env.run(&["open", "--json"]).unwrap().json;
    assert_eq!(open["workspaces"][1]["movedFrom"], "job $1@17.60", "{open}");
    assert!(open["workspaces"][0].get("movedFrom").is_none());
    let e = env.run(&["ws", "n", "--add-live", "job"]).unwrap_err();
    assert_eq!(sessionsnap::error::exit_of(&e), Exit::Refused);
    assert_eq!(names(&env, "n"), ["job", "work"]);
}

/// The moved session's own server runs again, but can't be read: what was saved from it stays.
#[test]
fn a_moved_session_does_not_replace_one_on_a_server_that_cannot_be_read() {
    let env = setup();
    moved_job(&env, "job");
    env.fake.state.borrow_mut().servers.unreadable = vec!["/tmp/gone/s".into()];
    env.run(&["save", "n"]).unwrap();
    let v = env.run(&["show", "n", "--json"]).unwrap().json;
    let job = v["version"]["workspaces"].as_array().unwrap().iter().find(|w| w["name"] == "job").unwrap().clone();
    assert_eq!((job["tmuxSocket"].as_str(), job["color"].as_str()), (Some("/tmp/gone/s"), Some("red")));
}

/// `Main` and `main` are two sessions to tmux, also once one of them is closed.
#[test]
fn sessions_that_differ_in_letter_case_stay_two() {
    let colors = |env: &common::Env| -> Vec<(String, Option<String>)> {
        let v = env.run(&["show", "n", "--json"]).unwrap().json;
        let of = |w: &serde_json::Value| (w["name"].as_str().unwrap().into(), w["color"].as_str().map(String::from));
        v["version"]["workspaces"].as_array().unwrap().iter().map(of).collect()
    };
    let saved = |name: &str, color: Option<&str>| (name.to_string(), color.map(String::from));
    // Both saved; tmux restarted, and only the second is open.
    let env = setup();
    open_sessions(&env, &[("$0@17", "Main", DEFAULT, None), ("$1@17", "main (2)", DEFAULT, None)]);
    env.run(&["save", "n"]).unwrap();
    env.run(&["ws", "n", "Main", "--color", "red"]).unwrap();
    open_sessions(&env, &[("$0@30", "main", DEFAULT, None)]);
    env.fake.state.borrow_mut().workspaces[0].git_branch = Some("fix".into());
    env.run(&["save", "n", "-w", "main"]).unwrap();
    assert_eq!(colors(&env), [saved("Main", Some("red")), saved("main (2)", None)]);
    let plan = env.run(&["restore", "n", "--plan"]).unwrap().json;
    assert_eq!(plan["plan"]["actions"][0]["action"], "create-workspace", "{plan}");
    // A third spelling: the open one is one of the two saved, not both.
    let env = setup();
    open_sessions(&env, &[("$0@17", "MAIN", DEFAULT, None), ("$1@17", "Main (2)", DEFAULT, None)]);
    env.run(&["save", "n"]).unwrap();
    env.run(&["ws", "n", "Main (2)", "--color", "red"]).unwrap();
    open_sessions(&env, &[("$0@30", "main", DEFAULT, None)]);
    env.run(&["save", "n", "-w", "main"]).unwrap();
    assert_eq!(colors(&env), [saved("main", None), saved("Main (2)", Some("red"))]);
    let plan = env.run(&["restore", "n", "--plan"]).unwrap().json;
    assert_eq!(plan["plan"]["actions"][0]["action"], "create-workspace", "{plan}");
    // Both open again, on a new server.
    let env = setup();
    open_sessions(&env, &[("$0@17", "Main", DEFAULT, None)]);
    env.run(&["save", "n"]).unwrap();
    env.run(&["ws", "n", "Main", "--color", "red"]).unwrap();
    open_sessions(&env, &[("$0@30", "main", DEFAULT, None), ("$1@30", "Main (2)", DEFAULT, None)]);
    env.fake.state.borrow_mut().workspaces[1].tmux_name = Some("Main".into());
    env.run(&["save", "n", "-w", "main"]).unwrap();
    assert_eq!(colors(&env), [saved("Main", Some("red")), saved("main (2)", None)]);
    // Closed, and another opened on the same server.
    let env = setup();
    open_sessions(&env, &[("$0@17", "Main", DEFAULT, None)]);
    env.run(&["save", "n"]).unwrap();
    env.run(&["ws", "n", "Main", "--color", "red"]).unwrap();
    open_sessions(&env, &[("$1@17", "main", DEFAULT, None)]);
    env.run(&["save", "n", "-w", "main"]).unwrap();
    assert_eq!(colors(&env), [saved("Main", Some("red")), saved("main (2)", None)]);
}

/// Renamed from `Alpha` to `ALPHA`: one workspace, by its new name, whichever way it is saved.
#[test]
fn a_rename_in_letter_case_only_is_saved() {
    let env = setup();
    env.run(&["save", "cmux"]).unwrap();
    env.fake.state.borrow_mut().workspaces[0].name = "ALPHA".into();
    env.run(&["save", "cmux", "-w", "ALPHA"]).unwrap();
    assert_eq!(names(&env, "cmux")[0], "ALPHA");
    for args in [&["save", "tm", "-w", "ALPHA"][..], &["save", "tm"]] {
        open_sessions(&env, &[("$0@17", "Alpha", DEFAULT, None)]);
        env.run(&["save", "tm"]).unwrap();
        assert_eq!(names(&env, "tm"), ["Alpha"]);
        // With the ID it had, or another since a restore.
        for id in ["$0@17", "$3@21"] {
            open_sessions(&env, &[(id, "ALPHA", DEFAULT, None)]);
            env.run(args).unwrap();
            assert_eq!(names(&env, "tm"), ["ALPHA"], "{args:?}");
            env.run(&["ws", "tm", "ALPHA", "--rename", "Alpha"]).unwrap();
        }
    }
}

/// 0.2.1 leaves out what it doesn't know when it edits a version: the server, and the session's own
/// name. The ID still names one session of one server.
#[test]
fn a_version_edited_by_an_older_sessionsnap_finds_its_session() {
    let env = setup();
    let both = [("$0@17", "main", DEFAULT, None), ("$0@17.60", "main (2)", PIPE, None)];
    open_sessions(&env, &both);
    env.run(&["save", "work"]).unwrap();
    for f in std::fs::read_dir(env.dir.path().join("store/snapshots/work")).unwrap() {
        let path = f.unwrap().path();
        let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&path).unwrap()) else {
            continue;
        };
        for w in v["workspaces"].as_array_mut().into_iter().flatten() {
            w.as_object_mut().unwrap().retain(|k, _| k != "tmuxSocket" && k != "tmuxName");
        }
        std::fs::write(&path, v.to_string()).unwrap();
    }
    let o = env.run(&["restore", "work", "--plan"]).unwrap();
    assert_eq!(o.exit, Exit::NothingToDo, "{}", o.text);
    // A save finds it too, also when the number is gone from what is open.
    env.run(&["ws", "work", "main (2)", "--color", "#ff0000"]).unwrap();
    open_sessions(&env, &[("$0@17.60", "main", PIPE, None)]);
    env.run(&["save", "work", "-w", "main"]).unwrap();
    assert_eq!(names(&env, "work"), ["main", "main (2)"]);
    let v = env.run(&["show", "work"]).unwrap().json;
    let w = &v["version"]["workspaces"][1];
    assert_eq!((&w["tmuxSocket"], &w["color"]), (&PIPE.into(), &"#ff0000".into()), "{w}");
    assert_eq!(v["version"]["workspaces"][0]["cmuxWorkspaceId"], "$0@17", "the default one's stays: {v}");
}

/// A version 0.2.1 saved, on the server plain `tmux` used: no socket, and an ID without the server's
/// process.
#[test]
fn a_version_without_sockets_works_as_it_did() {
    let env = setup();
    open_sessions(&env, &[("$0@17", "main", DEFAULT, None), ("$1@17", "job", DEFAULT, Some(A))]);
    env.run(&["save", "work"]).unwrap();
    let strip = |dir: &std::path::Path| {
        for f in std::fs::read_dir(dir.join("snapshots/work")).unwrap() {
            let path = f.unwrap().path();
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
            for w in v["workspaces"].as_array_mut().into_iter().flatten() {
                w.as_object_mut().unwrap().remove("tmuxSocket").expect("saved with its server");
            }
            std::fs::write(&path, v.to_string()).unwrap();
        }
    };
    strip(&env.dir.path().join("store"));
    let plan = |env: &common::Env| env.run(&["restore", "work", "--plan"]).unwrap();
    assert_eq!(env.run(&["save", "work"]).unwrap().exit, Exit::NothingToDo, "the server alone is not a change");
    assert_eq!(plan(&env).exit, Exit::NothingToDo, "open here");
    // Saved inside another server: found there by its ID, from anywhere.
    open_sessions(&env, &[("$0@17.60", "main", PIPE, None), ("$1@17.60", "job", PIPE, None)]);
    assert_eq!(plan(&env).json["plan"]["actions"][0]["workspaceName"], "job", "{}", plan(&env).text);
    // Another session of a server started in the same second has its number, but not its name.
    open_sessions(&env, &[("$0@17.60", "other", PIPE, None)]);
    assert_eq!(plan(&env).json["plan"]["actions"][0]["name"], "main");
    // A namesake on another server is not it.
    open_sessions(&env, &[("$5@99.60", "main", PIPE, None)]);
    env.run(&["restore", "work", "--yes"]).unwrap();
    assert_eq!(on_servers(&env)[1..], [("main".to_string(), None), ("job".to_string(), None)], "where tmux picks");
}

#[test]
fn a_scheduled_save_keeps_the_default_servers_sessions_while_it_is_down() {
    let env = setup();
    open_sessions(&env, &[("$0", "main", DEFAULT, None), ("$1", "job", PIPE, None)]);
    env.run(&["schedule", "add", "work", "--interval", "10m"]).unwrap();
    // After a reboot, only the pipeline's server is up yet: nothing changed, though `main` isn't open.
    open_sessions(&env, &[("$1", "job", PIPE, None)]);
    let run = || env.run(&["schedule", "run", "work"]).unwrap();
    assert_eq!(run().exit, Exit::NothingToDo);
    // What the others open and close is saved, with the default one's sessions as they were.
    open_sessions(&env, &[("$2", "more", PIPE, None), ("$3", "main", PIPE, None)]);
    let o = run();
    assert_eq!(o.exit, Exit::Ok, "{}", o.json);
    assert!(o.json.to_string().contains("main: its tmux server isn't running, so it stays as it was"), "{}", o.json);
    assert_eq!(names(&env, "work"), ["main", "more", "main (2)"]);
    assert_eq!(run().exit, Exit::NothingToDo, "again: nothing changed");
    // By hand, only what is open is saved.
    env.run(&["save", "hand", "--from", "work"]).unwrap();
    env.run(&["save", "hand"]).unwrap();
    assert_eq!(names(&env, "hand").len(), 2);
    open_sessions(&env, &[("$1", "job", PIPE, None)]);
    run();
    // It runs but can't be read: saved, with its sessions as they were.
    env.fake.state.borrow_mut().servers.unreadable = vec![DEFAULT.into()];
    env.fake.state.borrow_mut().workspaces[0].git_branch = Some("fix".into());
    assert_eq!(env.run(&["schedule", "run", "work"]).unwrap().exit, Exit::Ok);
    assert_eq!(names(&env, "work"), ["main", "job"]);
    env.fake.state.borrow_mut().servers.unreadable.clear();
    // An empty default server is up: its sessions were closed.
    env.fake.state.borrow_mut().servers.current_runs = true;
    env.run(&["schedule", "run", "work"]).unwrap();
    assert_eq!(names(&env, "work"), ["job"]);
    // One that never had a session on the default server doesn't wait for it.
    env.run(&["schedule", "add", "pipe", "--interval", "10m"]).unwrap();
    open_sessions(&env, &[("$1", "job", PIPE, None), ("$2", "more", PIPE, None)]);
    env.run(&["schedule", "run", "pipe"]).unwrap();
    let v = env.run(&["show", "pipe", "--json"]).unwrap().json;
    assert_eq!(v["version"]["workspaces"].as_array().unwrap().len(), 2);
}

/// Takes from every version of `snapshot` what 0.2.1 didn't save: the socket and the server's process.
fn as_saved_by_0_2_1(env: &common::Env, snapshot: &str) {
    for f in std::fs::read_dir(env.dir.path().join("store/snapshots").join(snapshot)).unwrap() {
        let path = f.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        for w in v["workspaces"].as_array_mut().into_iter().flatten() {
            let id = w["cmuxWorkspaceId"].as_str().unwrap().split('.').next().unwrap().to_string();
            w["cmuxWorkspaceId"] = id.into();
            w.as_object_mut().unwrap().remove("tmuxSocket").unwrap();
            w.as_object_mut().unwrap().remove("tmuxName");
        }
        std::fs::write(&path, v.to_string()).unwrap();
    }
}

/// Saved by 0.2.1 from inside another server: no socket, but its ID says that it is open there.
#[test]
fn a_scheduled_save_by_an_older_version_inside_another_server_goes_on() {
    let env = setup();
    open_sessions(&env, &[("$0@17.60", "job", PIPE, None)]);
    env.run(&["schedule", "add", "work", "--interval", "10m"]).unwrap();
    as_saved_by_0_2_1(&env, "work");
    open_sessions(&env, &[("$0@17.60", "job", PIPE, None), ("$1@17.60", "more", PIPE, None)]);
    let o = env.run(&["schedule", "run", "work"]).unwrap();
    assert_eq!(o.exit, Exit::Ok);
    assert!(!o.json.to_string().contains("can't be read"), "it is open: {}", o.json);
    assert_eq!(names(&env, "work"), ["job", "more"], "each once");
}

/// Both servers started in one second, so what 0.2.1 saved of `main` fits the ID of `job` too.
#[test]
fn a_scheduled_save_tells_servers_started_together_apart() {
    let env = setup();
    open_sessions(&env, &[("$0@17", "main", DEFAULT, None)]);
    env.run(&["schedule", "add", "work", "--interval", "10m"]).unwrap();
    as_saved_by_0_2_1(&env, "work");
    open_sessions(&env, &[("$0@17.60", "job", PIPE, None)]);
    env.run(&["schedule", "run", "work"]).unwrap();
    assert_eq!(names(&env, "work"), ["main", "job"]);
}

/// Both servers started in one second, and each has a first session called `main`.
#[test]
fn a_session_0_2_1_saved_is_not_its_twin_on_another_server() {
    let env = setup();
    let default = ("$0@17", "main", DEFAULT, Some(A));
    open_sessions(&env, &[default]);
    env.run(&["save", "work"]).unwrap();
    as_saved_by_0_2_1(&env, "work");
    let started = || env.fake.state.borrow_mut().servers.starts = vec![(DEFAULT.into(), 17), (PIPE.into(), 17)];
    open_sessions(&env, &[("$1@17", "other", DEFAULT, None), ("$0@17.60", "main", PIPE, None)]);
    started();
    let plan = env.run(&["restore", "work", "--plan"]).unwrap().json;
    assert_eq!(plan["plan"]["actions"][0]["action"], "create-workspace", "{plan}");
    open_sessions(&env, &[default, ("$0@17.60", "main (2)", PIPE, None)]);
    started();
    env.run(&["save", "work", "-w", "main (2)"]).unwrap();
    assert_eq!(names(&env, "work"), ["main", "main (2)"]);
    let v = env.run(&["show", "work"]).unwrap().json;
    assert_eq!(v["version"]["workspaces"][0]["tabs"][0]["sessionId"], A, "{v}");
    assert_eq!(env.run(&["save", "work"]).unwrap().exit, Exit::NothingToDo);
}

/// Closed and opened again on the same server, it is the one 0.2.1 saved, in any letter case.
#[test]
fn a_session_0_2_1_saved_and_opened_again_is_the_same_one() {
    let env = setup();
    open_sessions(&env, &[("$0@17", "Main", DEFAULT, None), ("$1@17", "main (2)", DEFAULT, None)]);
    env.run(&["save", "work"]).unwrap();
    as_saved_by_0_2_1(&env, "work");
    env.run(&["ws", "work", "main (2)", "--color", "red"]).unwrap();
    env.run(&["save", "one", "--from", "work"]).unwrap();
    let started = || env.fake.state.borrow_mut().servers.starts = vec![(DEFAULT.into(), 17)];
    open_sessions(&env, &[("$0@17", "Main", DEFAULT, None), ("$2@17", "main (2)", DEFAULT, None)]);
    started();
    env.run(&["save", "work", "-w", "main (2)"]).unwrap();
    env.run(&["save", "one"]).unwrap();
    for name in ["work", "one"] {
        assert_eq!(names(&env, name), ["Main", "main (2)"]);
        let v = env.run(&["show", name]).unwrap().json;
        assert_eq!(v["version"]["workspaces"][1]["color"], "red", "{name}: {v}");
    }
    open_sessions(&env, &[("$3@17", "job", DEFAULT, None)]);
    env.run(&["save", "case"]).unwrap();
    as_saved_by_0_2_1(&env, "case");
    open_sessions(&env, &[("$4@17", "Job", DEFAULT, None)]);
    started();
    env.run(&["save", "case", "-w", "Job"]).unwrap();
    assert_eq!(names(&env, "case"), ["Job"]);
}

#[test]
fn renaming_a_numbered_session_renames_it_on_its_server() {
    let env = setup();
    open_sessions(&env, &[("$0", "main", DEFAULT, None), ("$1", "main (2)", PIPE, None)]);
    env.run(&["save", "work"]).unwrap();
    env.run_with_input(&["edit", "work", "--batch", "-"], r#"[{"op":"ws-rename","ws":"main (2)","to":"pipeline"}]"#)
        .unwrap();
    open_sessions(&env, &[]);
    env.run(&["restore", "work", "--yes"]).unwrap();
    assert_eq!(on_servers(&env)[1], ("pipeline".to_string(), Some(PIPE.to_string())));
}

/// The names of the workspaces in the newest version of `snapshot`.
fn names(env: &common::Env, snapshot: &str) -> Vec<String> {
    let v = env.run(&["show", snapshot, "--json"]).unwrap().json;
    v["version"]["workspaces"].as_array().unwrap().iter().map(|w| w["name"].as_str().unwrap().to_string()).collect()
}

/// Servers left out by choice, not found because the search failed, or without their socket: none
/// of that means their sessions are closed.
#[test]
fn a_session_on_a_server_that_was_not_read_is_not_opened_again() {
    use sessionsnap::ports::{Servers, Unread};
    let current = || Servers { current: Some(DEFAULT.into()), current_runs: true, ..Default::default() };
    let cases = [
        (
            Servers { only_current: true, not_asked: vec![PIPE.into()], ..current() },
            "SESSIONSNAP_TMUX_SERVERS leaves it out",
            false,
        ),
        (Servers { unknown: true, ..current() }, "tmux's servers could not be looked for", true),
        (
            Servers { unread: vec![Unread { pid: 60, started: 17, sockets: vec![PIPE.into()] }], ..current() },
            "job › login fix: its tmux server runs but can't be read",
            true,
        ),
    ];
    for (servers, why, kept) in cases {
        let env = setup();
        open_sessions(&env, &[("$0@16", "main", DEFAULT, None), ("$1@17.60", "job", PIPE, Some(A))]);
        env.run(&["save", "work"]).unwrap();
        open_sessions(&env, &[("$0@16", "main", DEFAULT, None)]);
        env.fake.state.borrow_mut().servers = servers;
        let o = env.run(&["restore", "work", "--yes"]).unwrap();
        assert_eq!((o.exit, on_servers(&env).len()), (Exit::NothingToDo, 1), "{}", o.text);
        assert_eq!(o.json["plan"]["held"], true);
        assert!(o.json["plan"]["skipped"].to_string().contains(why), "{}", o.json);
        assert!(!o.text.contains("everything is already open"), "{}", o.text);
        assert_eq!(o.json["plan"]["warnings"].as_array().unwrap().len(), 1, "`main`'s server was read");
        // Left out by choice, a save has only what it was asked for.
        env.run(&["save", "work"]).unwrap();
        assert_eq!(names(&env, "work").len(), if kept { 2 } else { 1 }, "{why}");
    }
}

#[test]
fn an_agent_running_on_a_server_that_was_not_read_is_open() {
    use sessionsnap::ports::TabProcess;
    let env = setup();
    open_sessions(&env, &[("$1", "job", PIPE, Some(A))]);
    env.run(&["save", "work"]).unwrap();
    assert!(env.run(&["restore", "work", "--plan"]).unwrap().json["plan"].get("held").is_none());
    open_sessions(&env, &[("$0", "main", DEFAULT, None)]);
    let argv = ["claude", "--resume", A].map(String::from).to_vec();
    env.fake.state.borrow_mut().servers.processes = vec![TabProcess { argv, started: std::time::SystemTime::now() }];
    let o = env.run(&["restore", "work", "--yes"]).unwrap();
    assert_eq!(on_servers(&env).len(), 1, "{}", o.text);
    let listed = env.run(&["sessions", "--json"]).unwrap().json["sessions"].clone();
    let open: Vec<_> = listed.as_array().unwrap().iter().filter(|s| s["open"] == true).collect();
    assert_eq!((open.len(), &open[0]["session"]["sessionId"]), (1, &A.into()));
    let warning = sessionsnap::ports::OpenWarning { workspace: None, message: "left out a server".into() };
    env.fake.state.borrow_mut().warnings = vec![warning];
    let o = env.run(&["sessions"]).unwrap();
    assert_eq!(o.json["warnings"], serde_json::json!(["left out a server"]));
    assert!(o.text.ends_with("\n! left out a server"), "{}", o.text);
}

#[test]
fn an_agent_resumed_on_another_server_does_not_take_the_rest_there() {
    use sessionsnap::testing::B;
    let env = setup();
    open_sessions(&env, &[("$1", "job", PIPE, Some(A))]);
    let more = sessionsnap::testing::open_ws("x", "x", "/w/b", &[("b", "/w/b", Some(B))]).tabs;
    env.fake.state.borrow_mut().workspaces[0].tabs.extend(more);
    env.run(&["save", "work"]).unwrap();
    open_sessions(&env, &[("$0", "main", DEFAULT, Some(A))]);
    let plan = env.run(&["restore", "work", "--plan"]).unwrap().json;
    let actions = plan["plan"]["actions"].as_array().unwrap();
    assert_eq!((actions.len(), &actions[0]["action"]), (1, &"create-workspace".into()), "{plan}");
    assert_eq!((&actions[0]["tmuxSocket"], &actions[0]["tabs"][0]["sessionId"]), (&PIPE.into(), &B.into()), "{plan}");
}

#[test]
fn a_moved_session_takes_its_own_name_and_the_next_save_tells_them_apart() {
    let env = setup();
    open_sessions(&env, &[("$0", "main", DEFAULT, None), ("$1", "main (2)", "/tmp/gone/s", Some(A))]);
    env.run(&["save", "work"]).unwrap();
    open_sessions(&env, &[("$0", "main", DEFAULT, None)]);
    env.run(&["restore", "work", "--yes"]).unwrap();
    let on_default = |name: &str| (name.to_string(), Some(DEFAULT.to_string()));
    assert_eq!(on_servers(&env), [on_default("main"), on_default("main (2)")], "not a second `main` there");
    env.run(&["save", "work"]).unwrap();
    assert_eq!(names(&env, "work"), ["main", "main (2)"]);
    assert_eq!(env.run(&["restore", "work", "--yes"]).unwrap().exit, Exit::NothingToDo);
    assert_eq!(env.run(&["save", "work"]).unwrap().exit, Exit::NothingToDo);
}

#[test]
fn opening_on_the_usual_server_from_inside_another_is_said() {
    let env = setup();
    open_sessions(&env, &[("$0", "main", DEFAULT, None), ("$1", "job", PIPE, None)]);
    env.run(&["save", "work"]).unwrap();
    let warnings = |current: &str| {
        open_sessions(&env, &[]);
        env.fake.state.borrow_mut().servers.current = Some(current.into());
        env.run(&["restore", "work", "--plan"]).unwrap().json["plan"]["warnings"].clone()
    };
    let said = format!("main: opens on the tmux server at {DEFAULT}, not the one `tmux` reaches from here");
    assert_eq!(warnings(PIPE), serde_json::json!([said]));
    assert_eq!(warnings(DEFAULT), serde_json::json!([]), "`job` names its server in its own line");
}

#[test]
fn a_plan_with_two_sessions_of_one_name_applies_from_inside_either_server() {
    use sessionsnap::testing::B;
    let env = setup();
    let open = |inside: bool, agent: Option<&str>| {
        let (a, b) = if inside { ("main (2)", "main") } else { ("main", "main (2)") };
        open_sessions(&env, &[("$0", a, DEFAULT, Some(B)), ("$1", b, PIPE, agent)]);
    };
    open(false, Some(A));
    env.run(&["save", "work"]).unwrap();
    open(false, None);
    let plan = env.run(&["restore", "work", "--plan"]).unwrap().json;
    assert_eq!(plan["plan"]["actions"][0]["action"], "add-tabs", "{plan}");
    open(true, None);
    env.run(&["apply", plan["plan"]["planId"].as_str().unwrap()]).unwrap();
    assert_eq!(env.fake.launched.borrow().len(), 1);
}

#[test]
fn what_could_not_be_read_is_said_even_when_there_is_nothing_else_to_say() {
    use sessionsnap::ports::OpenWarning;
    let env = setup();
    open_sessions(&env, &[("$0", "main", DEFAULT, Some(A))]);
    env.run(&["save", "work"]).unwrap();
    assert!(env.run(&["save", "work"]).unwrap().json.get("warnings").is_none());
    assert!(env.run(&["recent"]).unwrap().json.get("warnings").is_none());
    env.fake.state.borrow_mut().warnings = vec![OpenWarning { workspace: None, message: "left out the server".into() }];
    for args in [&["save", "work"][..], &["recent"]] {
        let o = env.run(args).unwrap();
        assert_eq!(o.json["warnings"], serde_json::json!(["left out the server"]), "{args:?}");
        assert!(o.text.ends_with("! left out the server"), "{}", o.text);
    }
    // The workspace asked for may be on that server.
    let edit = r#"[{"op":"ws-add-live","ws":"job"}]"#;
    for e in [
        env.run(&["save", "work", "-w", "job"]).unwrap_err(),
        env.run_with_input(&["edit", "work", "--batch", "-"], edit).unwrap_err(),
    ] {
        assert!(e.to_string().ends_with("(left out the server)"), "{e}");
        assert_eq!(sessionsnap::error::exit_of(&e), Exit::NotFound);
    }
}

/// The default socket deleted (a `/tmp` cleaner) holds only what was on that server.
#[test]
fn recovered_sessions_and_imports_open_whatever_happened_to_the_default_server() {
    let env = setup();
    open_sessions(&env, &[("$1@17", "job", DEFAULT, Some(A))]);
    env.run(&["save", "work"]).unwrap();
    let file = env.dir.path().join("work.json");
    env.run(&["export", "work", "-o", file.to_str().unwrap()]).unwrap();
    env.run(&["import", file.to_str().unwrap(), "--as", "moved"]).unwrap();
    open_sessions(&env, &[]);
    env.fake.state.borrow_mut().servers.unreadable = vec![DEFAULT.into()];
    for args in [&["recent", "--plan"][..], &["restore", "moved", "--plan"]] {
        let plan = env.run(args).unwrap().json;
        assert_eq!(plan["plan"]["actions"].as_array().unwrap().len(), 1, "{args:?}: {plan}");
    }
    let plan = env.run(&["restore", "work", "--plan"]).unwrap().json;
    assert_eq!((&plan["plan"]["held"], plan["plan"]["actions"].as_array().unwrap().len()), (&true.into(), 0));
}

#[test]
fn restore_and_full_saves_ask_the_servers_of_what_was_saved() {
    let env = setup();
    open_sessions(&env, &[("$0", "main", DEFAULT, None), ("$1", "job", PIPE, Some(A))]);
    env.run(&["save", "work"]).unwrap();
    let asked = |args: &[&str]| {
        env.fake.asked.borrow_mut().clear();
        env.run(args).unwrap();
        env.fake.asked.borrow().clone()
    };
    let saved = [PIPE.to_string(), DEFAULT.to_string()];
    assert_eq!(asked(&["restore", "work", "--plan"]), [&saved[..]]);
    assert_eq!(asked(&["save", "work"]), [&saved[..]]);
    assert_eq!(asked(&["save", "work", "-w", "main"]), [&saved[..]]);
    open_sessions(&env, &[]);
    let plan = env.run(&["restore", "work", "--plan"]).unwrap().json;
    assert_eq!(asked(&["apply", plan["plan"]["planId"].as_str().unwrap()]), [&saved[..]]);
}

#[test]
fn a_moved_session_waits_when_the_default_server_was_not_read() {
    let env = setup();
    open_sessions(&env, &[("$1@17.60", "job", "/tmp/gone/s", Some(A))]);
    env.run(&["save", "work"]).unwrap();
    open_sessions(&env, &[]);
    for unread in [true, false] {
        let mut state = env.fake.state.borrow_mut();
        state.servers.unreadable = if unread { vec![DEFAULT.into()] } else { vec![] };
        state.servers.only_current = !unread;
        state.servers.not_asked = if unread { vec![] } else { vec![DEFAULT.into()] };
        drop(state);
        let plan = env.run(&["restore", "work", "--plan"]).unwrap().json;
        assert_eq!((&plan["plan"]["held"], plan["plan"]["actions"].as_array().unwrap().len()), (&true.into(), 0));
    }
}

/// 0.2.1 saved no server: its missing agents go back to the server plain `tmux` uses.
#[test]
fn an_old_versions_missing_agent_does_not_follow_another_to_its_server() {
    use sessionsnap::testing::B;
    let env = setup();
    open_sessions(&env, &[("$1", "work", DEFAULT, Some(A))]);
    let more = sessionsnap::testing::open_ws("x", "x", "/w/b", &[("b", "/w/b", Some(B))]).tabs;
    env.fake.state.borrow_mut().workspaces[0].tabs.extend(more);
    env.fake.state.borrow_mut().workspaces[0].tmux_socket = None;
    env.run(&["save", "old"]).unwrap();
    open_sessions(&env, &[("$0", "job", PIPE, Some(A))]);
    let plan = env.run(&["restore", "old", "--plan"]).unwrap().json;
    let actions = plan["plan"]["actions"].as_array().unwrap();
    assert_eq!((actions.len(), &actions[0]["action"]), (1, &"create-workspace".into()), "{plan}");
}

#[test]
fn an_added_session_is_told_from_its_namesake_on_another_server() {
    let env = setup();
    open_sessions(&env, &[("$1", "main", PIPE, Some(A))]);
    env.run(&["save", "work"]).unwrap();
    // The default server has a `main` of its own now, so the saved one is shown with a number.
    open_sessions(&env, &[("$0", "main", DEFAULT, None), ("$1", "main (2)", PIPE, Some(A))]);
    let add = |ws: &str| {
        let ops = format!(r#"[{{"op":"ws-add-live","ws":"{ws}"}}]"#);
        env.run_with_input(&["edit", "work", "--batch", "-"], &ops)
    };
    assert_eq!(sessionsnap::error::exit_of(&add("main (2)").unwrap_err()), Exit::Refused, "it has that one");
    add("main").unwrap();
    assert_eq!(names(&env, "work"), ["main", "main (2)"]);
    let v = env.run(&["show", "work", "--json"]).unwrap().json;
    let second = &v["version"]["workspaces"][1];
    assert_eq!((&second["tmuxSocket"], &second["tmuxName"]), (&DEFAULT.into(), &"main".into()));
    assert_eq!(env.run(&["open"]).unwrap().json["workspaces"][1]["tmuxName"], "main");
}

/// The web page adds the session that was picked, or none: a name can be another's by then.
#[test]
fn a_picked_session_that_closed_is_not_swapped_for_its_namesake() {
    let env = setup();
    let [lab, pipe] = [("$1", "main (2)", "/w/lab/s", None), ("$2", "main (3)", PIPE, Some(A))];
    let main = ("$0", "main", DEFAULT, None);
    open_sessions(&env, &[main, lab, pipe]);
    env.run(&["save", "work", "-w", "main"]).unwrap();
    let open = env.run(&["open"]).unwrap().json;
    assert_eq!(open["currentTmuxSocket"], DEFAULT, "{open}");
    let picked = &open["workspaces"][1];
    let ops = serde_json::json!([{"op": "ws-add-live", "ws": picked["name"], "id": picked["id"]}]).to_string();
    let add = || env.run_with_input(&["edit", "work", "--batch", "-"], &ops);
    open_sessions(&env, &[main, ("$2", "main (2)", PIPE, Some(A))]);
    let e = add().unwrap_err();
    assert_eq!(sessionsnap::error::exit_of(&e), Exit::NotFound, "{e}");
    assert_eq!(names(&env, "work"), ["main"]);
    open_sessions(&env, &[main, ("$2", "main (2)", PIPE, Some(A)), ("$1", "main (3)", "/w/lab/s", None)]);
    add().unwrap();
    let v = env.run(&["show", "work"]).unwrap().json;
    assert_eq!(v["version"]["workspaces"][1]["tmuxSocket"], "/w/lab/s", "{v}");
}

#[test]
fn the_first_save_of_a_schedule_says_what_it_left_out() {
    use sessionsnap::ports::OpenWarning;
    let env = setup();
    open_sessions(&env, &[("$0", "main", DEFAULT, None)]);
    env.fake.state.borrow_mut().warnings = vec![OpenWarning { workspace: None, message: "left out the server".into() }];
    let o = env.run(&["schedule", "add", "work", "--interval", "10m"]).unwrap();
    assert_eq!(o.json["firstSave"]["warnings"], serde_json::json!(["left out the server"]));
    assert!(o.text.ends_with("! left out the server"), "{}", o.text);
}

/// An import has no IDs: the first save after restoring it records them, in cmux too.
#[test]
fn the_save_after_an_import_is_a_change() {
    let env = setup();
    env.run(&["save", "work"]).unwrap();
    let file = env.dir.path().join("work.json");
    env.run(&["export", "work", "-o", file.to_str().unwrap()]).unwrap();
    env.run(&["import", file.to_str().unwrap(), "--as", "moved"]).unwrap();
    assert_eq!(env.run(&["save", "moved"]).unwrap().json["version"], 2);
    // Only one of the two says where it was: not a difference to show.
    open_sessions(&env, &[("$0", "main", DEFAULT, None)]);
    env.run(&["save", "tm"]).unwrap();
    std::fs::remove_file(&file).unwrap();
    env.run(&["export", "tm", "-o", file.to_str().unwrap()]).unwrap();
    env.run(&["import", file.to_str().unwrap(), "--as", "tm2"]).unwrap();
    assert_eq!(env.run(&["diff", "tm", "tm2"]).unwrap().json["changes"], serde_json::json!([]));
}

/// sessionsnap or the server in a container: the server answers, but its processes can't be seen.
#[test]
fn agents_that_cannot_be_seen_are_neither_lost_nor_resumed_twice() {
    let env = setup();
    open_sessions(&env, &[("$1@17.60", "job", PIPE, Some(A))]);
    env.run(&["save", "work"]).unwrap();
    open_sessions(&env, &[("$1@17.60", "job", PIPE, None)]);
    env.fake.state.borrow_mut().servers.unseen = vec![PIPE.into()];
    let plan = env.run(&["restore", "work", "--plan"]).unwrap().json;
    assert_eq!((&plan["plan"]["held"], &plan["plan"]["actions"]), (&true.into(), &serde_json::json!([])));
    assert!(plan["plan"]["warnings"][0].as_str().unwrap().contains("what runs in it can't be seen"), "{plan}");
    for args in [&["save", "work"][..], &["save", "work", "-w", "job"]] {
        let e = env.run(args).unwrap();
        assert_eq!((e.exit, e.json["changed"].as_bool()), (Exit::NothingToDo, Some(false)), "{}", e.json);
    }
    // Picked by hand, it opens, with a warning.
    let plan = env.run(&["restore", "work", "--tab", "job#1", "--plan"]).unwrap().json;
    assert_eq!(plan["plan"]["actions"].as_array().unwrap().len(), 1);
    assert!(plan["plan"]["warnings"][0].as_str().unwrap().ends_with("it may run there already, which can't be seen"));
    // It closed, which can be seen.
    open_sessions(&env, &[]);
    env.fake.state.borrow_mut().servers.unseen = vec![];
    let plan = env.run(&["restore", "work", "--plan"]).unwrap().json;
    assert_eq!(plan["plan"]["actions"][0]["action"], "create-workspace");
}

/// 0.2.1's own server is the one plain `tmux` uses, so its ID alone is enough: the names may differ.
#[test]
fn a_session_0_2_1_saved_is_found_by_its_id_whatever_it_is_called() {
    let env = setup();
    let old = |sessions: &[(&'static str, &'static str, &'static str, Option<&'static str>)]| {
        open_sessions(&env, sessions);
        env.fake.state.borrow_mut().workspaces.iter_mut().for_each(|w| w.tmux_socket = None);
    };
    old(&[("$0@17", "job", DEFAULT, Some(A)), ("$1@17", "Work", DEFAULT, None), ("$2@17", "work", DEFAULT, None)]);
    env.run(&["save", "old"]).unwrap();
    open_sessions(
        &env,
        &[("$0@17", "renamed", DEFAULT, None), ("$1@17", "Work", DEFAULT, None), ("$2@17", "work", DEFAULT, None)],
    );
    let plan = env.run(&["restore", "old", "--plan"]).unwrap().json;
    let actions = plan["plan"]["actions"].as_array().unwrap();
    assert_eq!((actions.len(), &actions[0]["action"]), (1, &"add-tabs".into()), "{plan}");
    assert_eq!(actions[0]["workspaceName"], "renamed");
}

/// Its folder was moved and replaced by a link while the server ran.
#[test]
fn a_saved_socket_is_compared_by_its_path_now() {
    let env = setup();
    open_sessions(&env, &[("$1@17.60", "job", "/link/s", Some(A))]);
    env.run(&["save", "work"]).unwrap();
    open_sessions(&env, &[("$0@17", "main", DEFAULT, None)]);
    env.fake.state.borrow_mut().servers.unreadable = vec!["/run/s".into()];
    let plan = env.run(&["restore", "work", "--plan"]).unwrap().json;
    assert_eq!((&plan["plan"]["held"], &plan["plan"]["actions"]), (&true.into(), &serde_json::json!([])));
    env.run(&["save", "work"]).unwrap();
    assert_eq!(names(&env, "work"), ["job", "main"]);
}

/// Its server lost its socket to a new one, which has a session of that name too.
#[test]
fn a_save_says_which_session_a_namesake_replaces() {
    let env = setup();
    open_sessions(&env, &[("$0@17", "main", DEFAULT, Some(A)), ("$1@17", "job", DEFAULT, None)]);
    env.run(&["save", "work"]).unwrap();
    open_sessions(&env, &[("$0@90", "main", DEFAULT, None)]);
    let unread = sessionsnap::ports::Unread { pid: 50, started: 17, sockets: vec![DEFAULT.into()] };
    env.fake.state.borrow_mut().servers.unread = vec![unread];
    let saved = env.run(&["save", "work"]).unwrap();
    assert_eq!(names(&env, "work").len(), 2);
    let said = |what: &str| saved.json["warnings"].as_array().unwrap().iter().any(|w| w.as_str() == Some(what));
    assert!(said("job: its tmux server can't be read, so it stays as it was"), "{}", saved.json);
    let replaced = "main: a new session has its name, so it is saved instead; the old one may still run on the server that can't be read";
    assert!(said(replaced), "{}", saved.json);
}

#[test]
fn what_is_added_or_scheduled_says_what_was_not_read() {
    use sessionsnap::ports::OpenWarning;
    let env = setup();
    open_sessions(&env, &[("$0", "main", DEFAULT, None), ("$1", "job", DEFAULT, None)]);
    env.run(&["save", "work", "-w", "main"]).unwrap();
    env.fake.state.borrow_mut().warnings = vec![OpenWarning { workspace: None, message: "left out the server".into() }];
    let ops = r#"[{"op":"ws-add-live","ws":"job"}]"#;
    let added = env.run_with_input(&["edit", "work", "--batch", "-", "--dry-run"], ops).unwrap().json;
    assert!(added["warnings"].as_array().unwrap().contains(&"left out the server".into()), "{added}");
    env.run(&["schedule", "add", "auto", "--interval", "10m"]).unwrap();
    env.run(&["schedule", "remove", "auto"]).unwrap();
    let again = env.run(&["schedule", "add", "auto", "--interval", "10m"]).unwrap();
    assert_eq!(again.json["firstSave"]["saved"], false);
    assert_eq!(again.json["firstSave"]["warnings"], serde_json::json!(["left out the server"]));
    assert!(again.text.contains("! left out the server"));
}
