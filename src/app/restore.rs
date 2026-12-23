//! Restoring: making a plan from a snapshot (or recovered sessions), keeping it for
//! `sessionsnap apply`, and applying it to the terminal.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;

use super::{Ctx, read_open_with};
use crate::adapters::agents::Agents;
use crate::adapters::home_dir;
use crate::adapters::store::Store;
use crate::domain::model::{SessionRef, Tab, Workspace, has_control, other_server, parse_ref};
use crate::domain::plan::{
    Action, ApplyStep, Picked, Placement, Plan, PlanSource, Selection, build_actions_picked, recovered_workspace,
    select_picked,
};
use crate::error::{Exit, failure};
use crate::ports::{LaunchTab, OpenState, Reopen, SessionInfo, Terminal};

/// Restoring a snapshot (`<name>[@v]`), limited to these workspaces and tabs (none = all).
pub fn snapshot_source(ctx: &Ctx, snapshot: &str, workspaces: Vec<String>, tabs: Vec<String>) -> Result<PlanSource> {
    let (name, version) = parse_ref(snapshot)?;
    let v = super::load_version(ctx, &name, version)?;
    Ok(PlanSource::Snapshot { snapshot: name, version: v.version, selection: Selection { workspaces, tabs } })
}

/// Reopening these sessions.
pub fn sessions_source(sessions: &[SessionInfo]) -> PlanSource {
    PlanSource::Sessions { sessions: sessions.iter().map(|s| SessionRef::new(&s.agent, &s.session_id)).collect() }
}

/// Only planning needs the terminal running already; restoring starts it.
pub fn require_terminal(ctx: &Ctx, plan_only: bool) -> Result<()> {
    if plan_only {
        if !ctx.terminal.is_running() {
            return Err(failure(
                Exit::TerminalUnreachable,
                format!("{} is not running; start it first (restore without --plan starts it)", ctx.terminal.name()),
            ));
        }
    } else {
        ctx.terminal.ensure_running()?;
    }
    Ok(())
}

/// Makes a plan against what is open now and, unless it is empty, keeps it for `apply`. The plan
/// also warns about agents whose program is not on PATH.
pub fn prepare(ctx: &Ctx, source: PlanSource, plan_only: bool) -> Result<Plan> {
    require_terminal(ctx, plan_only)?;
    // A source that can't be read fails in `make_plan`.
    let saved = source_workspaces(&source, &ctx.store, &ctx.agents).map(|s| s.0).unwrap_or_default();
    let open = read_open_with(ctx.terminal.as_ref(), &ctx.agents, &saved)?;
    let mut plan = make_plan(source, &ctx.store, &ctx.agents, &open, ctx.terminal.as_ref())?;
    plan.warnings.extend(missing_programs(&plan, &ctx.agents));
    plan.warnings.extend(missing_folders(&plan, ctx.folder_exists));
    if !plan.is_empty() {
        ctx.store.save_plan(&plan)?;
    }
    Ok(plan)
}

/// One warning per tab whose folder is gone (a removed git worktree, a moved project): it opens
/// as a plain shell in the home folder, since an agent resumed elsewhere can't find its session.
fn missing_folders(plan: &Plan, folder_exists: fn(&str) -> bool) -> Vec<String> {
    plan.actions
        .iter()
        .flat_map(|a| {
            let (ws, tabs) = match a {
                Action::CreateWorkspace { name, tabs, .. } => (name, tabs),
                Action::AddTabs { workspace_name, tabs, .. } => (workspace_name, tabs),
            };
            tabs.iter().map(move |t| (ws, t))
        })
        .filter(|(_, t)| !t.cwd().is_empty() && !folder_exists(t.cwd()))
        .map(|(ws, t)| {
            format!(
                "{ws} › {}: its folder {} is gone, so it opens as a plain shell in your home folder",
                t.title(),
                t.cwd()
            )
        })
        .collect()
}

/// One warning per agent the plan resumes whose program is not on PATH.
fn missing_programs(plan: &Plan, agents: &Agents) -> Vec<String> {
    let kinds: BTreeSet<&str> = plan
        .actions
        .iter()
        .flat_map(|a| match a {
            Action::CreateWorkspace { tabs, .. } | Action::AddTabs { tabs, .. } => tabs.iter(),
        })
        .filter_map(|t| match t {
            Tab::Agent { agent, .. } => Some(agent.as_str()),
            Tab::Terminal { .. } => None,
        })
        .collect();
    kinds
        .into_iter()
        .filter_map(Agents::spec)
        .filter(|spec| !agents.on_path(spec.program))
        .map(|spec| format!("{} (`{}`) is not on PATH; its tabs may not resume", spec.display, spec.program))
        .collect()
}

/// A kept plan, with the terminal started to apply it.
pub fn load_for_apply(ctx: &Ctx, plan_id: &str) -> Result<Plan> {
    let plan = ctx.store.load_plan(plan_id)?;
    ctx.terminal.ensure_running()?;
    Ok(plan)
}

/// Applies `plan` to the terminal; one step per workspace created or tab added.
/// Applies `plan` once: a second apply of it at the same time (the CLI and the web UI, an agent
/// retrying) waits for the first, then finds the plan used up instead of opening everything again.
pub fn run_plan(ctx: &Ctx, plan: &Plan) -> Result<Vec<ApplyStep>> {
    let _turn = ctx.store.lock_file(&format!("plan-{}.lock", plan.plan_id))?;
    ctx.store.load_plan(&plan.plan_id).map_err(|_| {
        failure(Exit::NothingToDo, format!("plan {} was applied already (or has expired)", plan.plan_id))
    })?;
    apply_plan(plan, &ctx.store, &ctx.agents, ctx.terminal.as_ref(), ctx.folder_exists)
}

/// The workspaces a plan restores (a snapshot selection, or recovered sessions in one workspace),
/// which of their tabs were named with `--tab`, and warnings about them. Every agent tab is run
/// through the record of sessions seen, so a plan (and apply, which rebuilds it) never resumes a
/// session with fewer restrictions than it last ran with.
pub fn source_workspaces(
    source: &PlanSource,
    store: &Store,
    agents: &Agents,
) -> Result<(Vec<Workspace>, Picked, Vec<String>)> {
    match source {
        PlanSource::Snapshot { snapshot, version, selection } => {
            let ws = super::load_normalized(store, agents, snapshot, Some(*version))?.workspaces;
            let (mut ws, picked) = select_picked(ws, selection)?;
            // Each session as last seen: left out if it ever was, else with its newest flags.
            let warnings = super::known::load(store, agents)?.apply_to(&mut ws);
            Ok((ws, picked, warnings))
        }
        PlanSource::Sessions { sessions } => {
            let known = super::known::load(store, agents)?;
            let (ws, warnings) = recovered_workspace(sessions, agents, &known)?;
            Ok((ws, Picked::new(), warnings))
        }
    }
}

/// Settles the tmux server of each workspace that has one, as `terminal` says it can be used now.
/// Returns how they stand, and why each moved one lost its server.
fn place(
    workspaces: &mut [Workspace],
    open: &OpenState,
    terminal: &dyn Terminal,
) -> (Placement, BTreeMap<usize, String>) {
    let mut placement = Placement::default();
    let mut lost = BTreeMap::new();
    super::real_sockets(terminal, workspaces);
    for (i, w) in workspaces.iter_mut().enumerate() {
        if let Some(why) = open.servers.may_hold(w) {
            placement.held.insert(i, why);
            continue;
        }
        let Some(socket) = w.tmux_socket.clone() else { continue };
        w.tmux_socket = match terminal.reopen_on(&socket) {
            Reopen::Anywhere => {
                w.tmux_name = None;
                None
            }
            Reopen::On(socket) => Some(socket),
            Reopen::Moved { default, why } => {
                // By the name it has in the snapshot: the session's may be another's there.
                w.tmux_name = None;
                placement.moved.insert(i);
                lost.insert(i, why);
                Some(default)
            }
        };
        if placement.moved.contains(&i)
            && let Some(why) = w.tmux_socket.as_ref().and_then(|s| open.servers.not_read_at(s))
        {
            placement.held.insert(i, why);
        }
    }
    (placement, lost)
}

pub fn make_plan(
    source: PlanSource,
    store: &Store,
    agents: &Agents,
    open: &OpenState,
    terminal: &dyn Terminal,
) -> Result<Plan> {
    let (mut saved, picked, notes) = source_workspaces(&source, store, agents)?;
    let (placement, lost) = place(&mut saved, open, terminal);
    let built = build_actions_picked(&saved, open, agents, &picked, &placement);
    // What couldn't be read may hold sessions this plan opens again.
    let unread = open.not_read();
    let servers = lost
        .iter()
        .filter(|(i, _)| built.opened.contains(i))
        .map(|(&i, why)| format!("{}: {why}, so it opens on the default tmux server", saved[i].name))
        .collect();
    // Plans name a server that isn't the usual one; the usual one needs naming when `tmux` here
    // reaches another, or the restored sessions seem missing.
    let current = open.servers.current.as_ref();
    let away = |w: &Workspace| {
        let socket = w.tmux_socket.as_ref().filter(|&s| current.is_some_and(|c| c != s))?;
        other_server(Some(socket))
            .is_none()
            .then(|| format!("{}: opens on the tmux server at {socket}, not the one `tmux` reaches from here", w.name))
    };
    let away = built.opened.iter().filter(|i| !lost.contains_key(i)).filter_map(|&i| away(&saved[i])).collect();
    // The process and a count too: two plans in one millisecond (two processes, or one) differ.
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let now = chrono::Local::now();
    Ok(Plan {
        plan_id: format!("p{}x{}x{n}", now.format("%Y%m%d%H%M%S%3f"), std::process::id()),
        created_at: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        source,
        actions: built.actions,
        skipped: built.skipped,
        warnings: [unread, notes, built.warnings, servers, away].concat(),
        held: built.held,
    })
}

/// Applies a plan if it still matches what is open; continues past failed steps.
pub fn apply_plan(
    plan: &Plan,
    store: &Store,
    agents: &Agents,
    terminal: &dyn Terminal,
    folder_exists: fn(&str) -> bool,
) -> Result<Vec<ApplyStep>> {
    let (mut saved, picked, _) = source_workspaces(&plan.source, store, agents)?;
    let open = read_open_with(terminal, agents, &saved)?;
    let (placement, _) = place(&mut saved, &open, terminal);
    let rebuilt = build_actions_picked(&saved, &open, agents, &picked, &placement);
    if rebuilt.actions != plan.actions {
        return Err(failure(
            Exit::PlanStale,
            format!("what is open in {} changed since this plan was made; make a new plan", terminal.name()),
        ));
    }
    let existing = |cwd: &str| Some(safe_cwd(cwd)).filter(|c| folder_exists(c)).unwrap_or_else(|| safe_cwd(""));
    let launch = |t: &Tab| {
        let mut tab = launch_tab(agents, t);
        if !folder_exists(&tab.cwd) {
            // Gone since the plan (its warning said so): a plain shell at home, never the agent.
            tab = LaunchTab { cwd: safe_cwd(""), command: None, ..tab };
        }
        tab
    };
    let mut steps = vec![];
    for action in &plan.actions {
        match action {
            Action::CreateWorkspace { name, cwd, tmux_socket, tmux_name, moved_from, tabs, windows } => {
                let mut launches: Vec<LaunchTab> = tabs.iter().map(launch).collect();
                split_into(&mut launches, windows);
                steps.push(step(
                    format!(
                        "create workspace {name} with {} tab{}",
                        tabs.len(),
                        if tabs.len() == 1 { "" } else { "s" }
                    ),
                    terminal
                        .create_workspace(
                            tmux_name.as_ref().unwrap_or(name),
                            &existing(cwd),
                            tmux_socket.as_deref(),
                            &launches,
                        )
                        .and_then(|made| moved_from.iter().try_for_each(|was| terminal.mark_moved(&made, was))),
                ))
            }
            Action::AddTabs { workspace_ref, workspace_name, tabs, .. } => {
                for tab in tabs {
                    steps.push(step(
                        format!("add {} to {workspace_name}", tab.title()),
                        terminal.add_tab(workspace_ref, &launch(tab)),
                    ));
                }
            }
        }
    }
    store.remove_plan(&plan.plan_id);
    Ok(steps)
}

/// Marks `launches` to open as `windows` say: each window's tabs after its first split beside it,
/// and its last one carries the layout. Nothing when the windows don't cover the tabs exactly.
fn split_into(launches: &mut [LaunchTab], windows: &[crate::domain::model::Window]) {
    if !crate::domain::model::covers(windows, launches.len()) {
        return;
    }
    let mut i = 0;
    for w in windows {
        for (k, tab) in launches[i..i + w.tabs].iter_mut().enumerate() {
            tab.split = k > 0;
        }
        if w.tabs > 1 {
            launches[i + w.tabs - 1].layout = Some(w.layout.clone());
        }
        i += w.tabs;
    }
}

/// What the terminal opens for a saved tab: the agent's resume command (with the saved flags,
/// quoted for the shell), or the terminal tab's own command. An agent tab that cannot be resumed
/// and any command with a control character get no command (the plan has already turned those
/// tabs into shells, with a warning); a folder with one, or none, becomes the home folder.
pub fn launch_tab(agents: &Agents, tab: &Tab) -> LaunchTab {
    let command = match tab {
        Tab::Terminal { command, .. } => command.clone(),
        // Flags left out with a reason: never resumed (the plan opens a plain shell).
        Tab::Agent { left_out: Some(_), .. } => None,
        Tab::Agent { agent, session_id, args, .. } => agents.resume_command(agent, session_id, args),
    };
    LaunchTab {
        split: false,
        layout: None,
        title: tab.title().to_string(),
        cwd: safe_cwd(tab.cwd()),
        command: command.filter(|c| !has_control(c)),
    }
}

/// `cwd`, or the home folder when it is empty or has a control character.
fn safe_cwd(cwd: &str) -> String {
    if cwd.is_empty() || has_control(cwd) {
        home_dir().map(|h| h.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into())
    } else {
        cwd.to_string()
    }
}

fn step(description: String, result: Result<()>) -> ApplyStep {
    match result {
        Ok(()) => ApplyStep { description, ok: true, error: None },
        Err(e) => ApplyStep { description, ok: false, error: Some(format!("{e:#}")) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::agents::claude::Claude;
    use crate::error::exit_of;
    use crate::testing::{A, B, C, FakeTerminal, agent_tab, open_ws, write_transcript};

    const D: &str = "44444444-4444-4444-8444-444444444444";

    fn claude_tab(title: &str, cwd: &str, id: &str) -> Tab {
        agent_tab("claude", title, cwd, id)
    }

    fn workspace(name: &str, cwd: &str, id: Option<&str>, tabs: Vec<Tab>) -> Workspace {
        Workspace {
            windows: vec![],
            name: name.into(),
            color: None,
            cwd: cwd.into(),
            git_branch: None,
            pinned: false,
            tmux_socket: None,
            tmux_name: None,
            cmux_workspace_id: id.map(str::to_string),
            tabs,
        }
    }

    #[test]
    fn apply_runs_actions_and_detects_stale_plans() {
        let d = tempfile::tempdir().unwrap();
        let croot = d.path().join("c");
        write_transcript(&croot, "/w/a", A, "one");
        write_transcript(&croot, "/w/a", B, "two");
        write_transcript(&croot, "/w/c", C, "three");
        let (store, agents) = (Store::new(d.path().join("s")), Agents::new(vec![Box::new(Claude::new(croot))], vec![]));
        let saved = vec![
            workspace(
                "Alpha",
                "/w/a",
                Some("WA"),
                vec![
                    claude_tab("one", "/w/a", A),
                    claude_tab("two", "/w/a", B),
                    Tab::Terminal { title: "zsh".into(), cwd: "/w/a".into(), command: None },
                ],
            ),
            workspace("Gamma", "/w/c", None, vec![claude_tab("three", "/w/c", C)]),
            workspace("Delta", "/w/d", None, vec![claude_tab("lost", "/w/d", D)]),
        ];
        store.save_new("work", "m", Default::default(), saved).unwrap();
        let fake = FakeTerminal::default();
        *fake.state.borrow_mut() = OpenState {
            servers: Default::default(),
            warnings: vec![],
            live: true,
            state_version: Some(1),
            workspaces: vec![open_ws("WA", "Alpha", "/w/a", &[("one", "/w/a", Some(A))])],
        };
        let source = PlanSource::Snapshot { snapshot: "work".into(), version: 1, selection: Selection::default() };
        let plan = make_plan(source.clone(), &store, &agents, &fake.read_open_state().unwrap(), &fake).unwrap();
        assert_eq!(plan.tab_count(), 3);
        store.save_plan(&plan).unwrap();
        assert_eq!(store.load_plan(&plan.plan_id).unwrap(), plan);
        let again = make_plan(source.clone(), &store, &agents, &fake.read_open_state().unwrap(), &fake).unwrap();
        assert_ne!(again.plan_id, plan.plan_id, "two plans in a row get their own id");
        store.save_plan(&again).unwrap();
        assert_eq!(store.load_plan(&again.plan_id).unwrap(), again);
        let steps = apply_plan(&plan, &store, &agents, &fake, |_| true).unwrap();
        assert!(steps.iter().all(|s| s.ok), "{steps:?}");
        assert_eq!(*fake.log.borrow(), ["add workspace:WA two", "create Gamma 1", "create Delta 1"]);
        let commands: Vec<Option<String>> = fake.launched.borrow().iter().map(|t| t.command.clone()).collect();
        assert_eq!(commands, [Some(format!("claude --resume {B}")), Some(format!("claude --resume {C}")), None]);
        assert_eq!(exit_of(&apply_plan(&plan, &store, &agents, &fake, |_| true).unwrap_err()), Exit::PlanStale);
        assert!(make_plan(source, &store, &agents, &fake.read_open_state().unwrap(), &fake).unwrap().is_empty());
    }
}

#[cfg(test)]
mod server_tests {
    use super::*;
    use crate::testing::{DEFAULT_SOCKET, FakeTerminal, open_ws};

    fn saved(name: &str, socket: &str) -> Workspace {
        let tab = Tab::Terminal { title: "zsh".into(), cwd: "/w".into(), command: None };
        Workspace {
            windows: vec![],
            name: name.into(),
            color: None,
            cwd: "/w".into(),
            git_branch: None,
            pinned: false,
            tmux_socket: Some(socket.into()),
            tmux_name: None,
            cmux_workspace_id: None,
            tabs: vec![tab],
        }
    }

    /// Restores `workspaces` into `terminal` with session `main` open on the default server;
    /// returns the plan's warnings and the server each workspace was created on.
    fn restored(terminal: &'static str, workspaces: Vec<Workspace>) -> (Vec<String>, Vec<(String, Option<String>)>) {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeTerminal::default();
        fake.name.set(terminal);
        let mut main = open_ws("1", "main", "/w", &[("zsh", "/w", None)]);
        if terminal == "tmux" {
            main.tmux_socket = Some(DEFAULT_SOCKET.into());
            fake.state.borrow_mut().servers.current = Some(DEFAULT_SOCKET.into());
        }
        fake.state.borrow_mut().workspaces = vec![main];
        let ctx = crate::testing::ctx(dir.path(), fake.clone(), true, true, None);
        ctx.store.save_new("work", "m", Default::default(), workspaces).unwrap();
        let plan = prepare(&ctx, snapshot_source(&ctx, "work", vec![], vec![]).unwrap(), true).unwrap();
        if !plan.is_empty() {
            assert!(run_plan(&ctx, &plan).unwrap().iter().all(|s| s.ok));
        }
        let made =
            fake.state.borrow().workspaces[1..].iter().map(|w| (w.name.clone(), w.tmux_socket.clone())).collect();
        (plan.warnings, made)
    }

    #[test]
    fn a_session_reopens_on_its_tmux_server_and_not_into_a_namesake_on_another() {
        let (warnings, made) = restored("tmux", vec![saved("main", "/run/pipe/s")]);
        assert_eq!(made, [("main".to_string(), Some("/run/pipe/s".to_string()))]);
        assert_eq!(warnings, Vec::<String>::new());
    }

    #[test]
    fn without_its_sockets_folder_it_opens_on_the_default_server_and_the_plan_says_so() {
        let (warnings, made) = restored("tmux", vec![saved("job", "/tmp/gone/s")]);
        assert_eq!(made, [("job".to_string(), Some(DEFAULT_SOCKET.to_string()))]);
        assert_eq!(warnings, ["job: its folder is gone, so it opens on the default tmux server"]);
        // Already there under that name: nothing to open, so nothing to warn about.
        assert_eq!(restored("tmux", vec![saved("main", "/tmp/gone/s")]), (vec![], vec![]));
    }

    #[test]
    fn cmux_has_no_tmux_servers() {
        let (warnings, made) = restored("cmux", vec![saved("job", "/run/pipe/s"), saved("main", "/run/pipe/s")]);
        assert_eq!((warnings, made), (vec![], vec![("job".to_string(), None)]));
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;
    use crate::domain::model::Workspace;
    use crate::error::exit_of;
    use crate::testing::{A, FakeTerminal, agent_tab};

    #[test]
    fn launch_tabs_resume_agents_with_saved_flags() {
        let agents = Agents::new(vec![], vec![]);
        let tab = |agent: &str, id: &str, args: &[&str]| Tab::Agent {
            title: "t".into(),
            cwd: "/w".into(),
            agent: agent.into(),
            session_id: id.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            left_out: None,
            left_out_unsure: false,
        };
        let cmd = |t: &Tab| launch_tab(&agents, t).command;
        assert_eq!(
            cmd(&tab("codex", A, &["-a", "on-request", "-C", "/w/it's"])),
            Some(format!(r#"codex resume {A} -a on-request -C '/w/it'"'"'s'"#))
        );
        assert_eq!(
            cmd(&tab("claude", A, &["--resume", "old", "--model", "opus"])),
            Some(format!("claude --resume {A} --model opus"))
        );
        assert_eq!(cmd(&tab("cursor-agent", "c1", &[])), Some("cursor-agent --resume c1".into()));
        assert_eq!(cmd(&tab("claude", "x; rm -rf ~", &[])), None);
        assert_eq!(cmd(&tab("aider", "x", &[])), None);
        // Nothing with a control character ever reaches the terminal.
        assert_eq!(cmd(&tab("codex", A, &["\u{3}touch /tmp/pwned\r"])), None);
        assert_eq!(cmd(&tab("opencode", "s\n1", &[])), None);
        let bad = Tab::Terminal { title: "t".into(), cwd: "/w\r".into(), command: Some("make\nrm -rf ~".into()) };
        let launched = launch_tab(&agents, &bad);
        assert_eq!(launched.command, None);
        assert!(!launched.cwd.contains('\r') && !launched.cwd.is_empty());
        let term = Tab::Terminal { title: "t".into(), cwd: "/w".into(), command: Some("npm run dev".into()) };
        assert_eq!(cmd(&term).as_deref(), Some("npm run dev"));
    }

    #[test]
    fn an_apply_that_waited_for_another_finds_the_plan_used_up() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeTerminal::default();
        let ctx = crate::testing::ctx(dir.path(), fake.clone(), true, true, None);
        let saved = vec![Workspace {
            windows: vec![],
            name: "Alpha".into(),
            cwd: "/w/a".into(),
            git_branch: None,
            cmux_workspace_id: None,
            pinned: false,
            tmux_socket: None,
            tmux_name: None,
            color: None,
            tabs: vec![agent_tab("claude", "one", "/w/a", A)],
        }];
        ctx.store.save_new("work", "m", Default::default(), saved).unwrap();
        let plan = prepare(&ctx, snapshot_source(&ctx, "work", vec![], vec![]).unwrap(), true).unwrap();
        // The first apply ran and removed the plan while this one waited on its lock.
        ctx.store.remove_plan(&plan.plan_id);
        let e = run_plan(&ctx, &plan).unwrap_err();
        assert_eq!(exit_of(&e), Exit::NothingToDo, "{e:#}");
        assert!(fake.launched.borrow().is_empty(), "nothing opened twice");
    }
}
