use anyhow::Result;

use crate::domain::model::{Tab, Workspace, find_by_name, has_control, unique_name};
use crate::ports::{AgentCatalog, OpenState, OpenTab, OpenWorkspace, Servers};

/// Turns open workspaces (all, or those named in `only`) into snapshot workspaces, with notes on
/// what was left out. Agent tabs take their title from the agent's session history when it has
/// one, else the tab's title.
pub fn capture(open: &OpenState, agents: &dyn AgentCatalog, only: &[String]) -> Result<(Vec<Workspace>, Vec<String>)> {
    let chosen: Vec<&OpenWorkspace> = if only.is_empty() {
        open.workspaces.iter().collect()
    } else {
        let names: Vec<&str> = open.workspaces.iter().map(|w| w.name.as_str()).collect();
        only.iter()
            .map(|q| find_by_name(&names, q, "open workspace").map(|i| &open.workspaces[i]))
            .collect::<Result<_>>()?
    };
    let mut used: Vec<String> = vec![];
    let mut notes = vec![];
    let workspaces = chosen
        .into_iter()
        .map(|w| {
            let name = unique_name(&w.name, &mut used);
            let tabs = w
                .tabs
                .iter()
                .map(|t| to_tab(t, agents, &mut |n| notes.push(format!("{name} › {}: {n}", t.title))))
                .collect();
            Workspace {
                windows: if w.windows.iter().any(|x| x.tabs > 1) { w.windows.clone() } else { vec![] },
                name,
                color: None,
                cwd: w.cwd.clone(),
                git_branch: w.git_branch.clone(),
                pinned: w.pinned,
                tmux_socket: w.tmux_socket.clone(),
                tmux_name: w.tmux_name.clone(),
                cmux_workspace_id: Some(w.id.clone()),
                tabs,
            }
        })
        .collect();
    Ok((workspaces, notes))
}

/// An agent tab keeps only the flags its agent allows (see `AgentCatalog::check_flags`; an agent
/// the catalog does not know keeps none), and `note` names the flags left out. When its flags lose
/// the session (a restricting flag that can't be kept, an unknown flag, a launch that is not a
/// session), the tab keeps its session ID but no flags, with the reason in `left_out` (as loading
/// does), so restore gives the reason and opens a plain shell. An agent record with a control
/// character in its kind, ID or flags is not saved at all (its ID can't be trusted): the tab is
/// saved as a plain terminal, and `note` says so.
fn to_tab(t: &OpenTab, agents: &dyn AgentCatalog, note: &mut dyn FnMut(&str)) -> Tab {
    let terminal = || Tab::Terminal { title: t.title.clone(), cwd: t.cwd.clone(), command: None };
    let Some(a) = t.agent.as_ref() else { return terminal() };
    if has_control(&a.kind) || has_control(&a.session_id) || a.args.iter().any(|x| has_control(x)) {
        note("left out its agent session (control characters in its kind, ID or flags)");
        return terminal();
    }
    let check = agents.check_flags(&a.kind, &a.args);
    let display = agents.display_name(&a.kind);
    if let Some(n) = check.note(&display) {
        note(&n);
    }
    let left_out = check.lost_reason(&display);
    Tab::Agent {
        title: agents
            .history(&a.kind)
            .and_then(|h| h.title_for(&t.cwd, &a.session_id))
            .unwrap_or_else(|| t.title.clone()),
        cwd: t.cwd.clone(),
        agent: agents.kind_of(&a.kind).map_or_else(|| a.kind.clone(), str::to_string),
        session_id: a.session_id.clone(),
        args: if left_out.is_some() { vec![] } else { check.kept },
        left_out,
        left_out_unsure: false,
    }
}

/// Why a session whose live launch flags hold a control character is left out.
pub const CONTROL_FLAGS: &str = "its launch flags have control characters; resume it by hand";

/// The launches `captured` (from `capture` of `open`) were read from, for the record of sessions:
/// its tabs, plus each agent session whose flags hold a control character, which `capture` saved
/// as a plain terminal, as left out (when its kind and ID are clean), so the record never falls
/// back to older flags for it.
pub fn seen(open: &OpenState, agents: &dyn AgentCatalog, captured: &[Workspace]) -> Vec<Workspace> {
    let ids: Vec<&str> = captured.iter().filter_map(|w| w.cmux_workspace_id.as_deref()).collect();
    let tabs: Vec<Tab> = open
        .workspaces
        .iter()
        .filter(|w| ids.contains(&w.id.as_str()))
        .flat_map(|w| &w.tabs)
        .filter_map(|t| t.agent.as_ref())
        .filter(|a| !has_control(&a.kind) && !has_control(&a.session_id) && a.args.iter().any(|x| has_control(x)))
        .map(|a| Tab::Agent {
            title: String::new(),
            cwd: String::new(),
            agent: agents.kind_of(&a.kind).map_or_else(|| a.kind.clone(), str::to_string),
            session_id: a.session_id.clone(),
            args: vec![],
            left_out: Some(CONTROL_FLAGS.to_string()),
            left_out_unsure: false,
        })
        .collect();
    let mut out = captured.to_vec();
    if !tabs.is_empty() {
        out.push(Workspace {
            windows: vec![],
            name: String::new(),
            color: None,
            cwd: String::new(),
            git_branch: None,
            pinned: false,
            tmux_socket: None,
            tmux_name: None,
            cmux_workspace_id: None,
            tabs,
        });
    }
    out
}

/// The saved workspace that `captured` is, read again: the same name on the same tmux server. A
/// session's own name decides, as tmux tells `Main` and `main` apart; one saved without its server
/// may have been numbered for that ("main (2)"), and is found by that name first.
pub fn same(saved: &[Workspace], captured: &Workspace, current: Option<&str>) -> Option<usize> {
    let id = captured.cmux_workspace_id.as_deref();
    let session = captured.session_name();
    let among = |there: &dyn Fn(&Workspace) -> bool| {
        let find = |is: &dyn Fn(&Workspace) -> bool| saved.iter().position(|s| there(s) && is(s));
        find(&|s| s.name == captured.name && (s.tmux_socket.is_none() || s.session_name() == session))
            .or_else(|| find(&|s| s.session_name() == session))
            // Renamed in letter case only: tmux tells it by its ID.
            .or_else(|| {
                let known = |s: &Workspace| s.tmux_socket.is_none() || s.is_same_id(id);
                find(&|s| known(s) && s.session_name().eq_ignore_ascii_case(session))
            })
    };
    // By its ID too: 0.2.1 may have saved it from inside a server that isn't the current one now.
    among(&|s| s.on_server_of(captured, current)).or_else(|| among(&|s| s.is_same_id(id)))
}

/// Before `captured` is saved over `saved`: points those of `saved` that it has under another server,
/// name or ID at what they are now, so that the two are taken for one. The rest stay as they are.
pub fn follow(saved: &mut [Workspace], open: &OpenState, captured: &[Workspace]) {
    let is_captured = |w: &OpenWorkspace| captured.iter().any(|c| c.cmux_workspace_id.as_ref() == Some(&w.id));
    for i in 0..saved.len() {
        let s = &mut saved[i];
        // Saved, or edited, by 0.2.1 or older: its ID can tell the server they left out.
        if s.tmux_socket.is_none() {
            let now = open.workspaces.iter().find(|w| s.cmux_workspace_id.as_ref() == Some(&w.id));
            // Closed: only when it could be taken for another server's.
            let twin = open.workspaces.iter().any(|w| s.is_same_id(Some(&w.id)));
            let current = open.servers.current.as_ref().filter(|_| twin && open.servers.is_currents(s));
            if let Some(socket) = now.and_then(|w| w.tmux_socket.as_ref()).or(current) {
                s.tmux_socket = Some(socket.clone());
                let session = now.map(|w| w.tmux_name.as_ref().unwrap_or(&w.name));
                let numbered = |n: &&String| s.name.strip_prefix(n.as_str()).is_some_and(|n| n.starts_with(" ("));
                s.tmux_name = session.filter(numbered).cloned();
            }
        }
        let s = &saved[i];
        // Its own server runs, and can't be read: it is still open there.
        if open.servers.may_hold(s).is_some() {
            continue;
        }
        if let Some(now) = open.moved(s).filter(|w| is_captured(w)) {
            let session = now.tmux_name.as_ref().unwrap_or(&now.name).clone();
            // It was opened as `job`, or `job-2`: any other name was given to it since.
            let number = |n: &str| n.strip_prefix('-').is_some_and(|n| n.parse::<u32>().is_ok());
            let renamed = !session.strip_prefix(s.name.as_str()).is_some_and(|n| n.is_empty() || number(n));
            let taken = saved.iter().enumerate().any(|(j, o)| j != i && o.name.eq_ignore_ascii_case(&session));
            let s = &mut saved[i];
            if renamed && !taken {
                s.name = session.clone();
            }
            s.tmux_socket = now.tmux_socket.clone();
            s.tmux_name = Some(session).filter(|n| *n != s.name);
            s.cmux_workspace_id = Some(now.id.clone());
        } else if s.tmux_socket.is_some() {
            // Renamed in letter case only, since a restore on a new server gave it another ID. On one
            // server another ID is another session, as tmux tells `Main` and `main` apart.
            let name = |w: &OpenWorkspace| w.tmux_name.as_ref().unwrap_or(&w.name).clone();
            let run = |id: &str| id.split_once('@').map(|(_, run)| run.to_string());
            let same_run = |w: &OpenWorkspace| s.cmux_workspace_id.as_deref().and_then(run) == run(&w.id);
            let is_saved = |w: &OpenWorkspace| {
                let is = |o: &Workspace| o.is_same_id(Some(&w.id)) || o.session_name() == name(w);
                saved.iter().any(|o| o.tmux_socket == w.tmux_socket && is(o))
            };
            let there = || open.workspaces.iter().filter(|w| w.tmux_socket == s.tmux_socket);
            if there().any(|w| name(w) == s.session_name() || s.is_same_id(Some(&w.id))) {
                continue;
            }
            let now = there().find(|w| name(w).eq_ignore_ascii_case(s.session_name()));
            if let Some(id) = now.filter(|w| is_captured(w) && !same_run(w) && !is_saved(w)).map(|w| w.id.clone()) {
                saved[i].cmux_workspace_id = Some(id);
            }
        }
    }
}

/// The name `ws` gets in the snapshot where it was `saved`: its own, unless it was numbered there.
fn name_in(saved: &Workspace, ws: &Workspace) -> String {
    let session = ws.session_name();
    if saved.name.eq_ignore_ascii_case(session) { session.to_string() } else { saved.name.clone() }
}

/// Replaces the workspaces of `base` that `captured` are (`same`), keeping their
/// color; appends new ones, numbered when another tmux server's session has the name.
pub fn merge(base: &[Workspace], captured: Vec<Workspace>, current: Option<&str>) -> Vec<Workspace> {
    let mut out = base.to_vec();
    for mut ws in captured {
        match same(&out, &ws, current) {
            Some(i) => {
                ws.color = out[i].color.take().or(ws.color);
                let name = name_in(&out[i], &ws);
                name_as(&mut ws, name);
                out[i] = ws;
            }
            None => {
                let mut used = out.iter().map(|w| w.name.clone()).collect();
                let name = unique_name(ws.session_name(), &mut used);
                name_as(&mut ws, name);
                out.push(ws);
            }
        }
    }
    out
}

/// Names `ws` in the snapshot, keeping its tmux session's name when that differs.
pub fn name_as(ws: &mut Workspace, name: String) {
    let session = std::mem::replace(&mut ws.name, name);
    let session = ws.tmux_name.take().unwrap_or(session);
    ws.tmux_name = (ws.tmux_socket.is_some() && session != ws.name).then_some(session);
}

/// Gives sessions that were in `previous` the name they had there, so "main (2)" stays that when
/// the other server's `main` closes; the rest are numbered around them.
fn keep_names(previous: &[Workspace], captured: &mut [Workspace], current: Option<&str>) {
    if captured.iter().all(|w| w.tmux_socket.is_none()) {
        return;
    }
    let mut used: Vec<String> = vec![];
    let mut kept = vec![false; captured.len()];
    for (ws, kept) in captured.iter_mut().zip(&mut kept) {
        let had = same(previous, ws, current).map(|i| name_in(&previous[i], ws));
        if let Some(name) = had.filter(|n| !used.iter().any(|u| u.eq_ignore_ascii_case(n))) {
            used.push(name.clone());
            name_as(ws, name);
            *kept = true;
        }
    }
    for (ws, _) in captured.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
        let name = unique_name(ws.session_name(), &mut used);
        name_as(ws, name);
    }
}

/// For a full save: `workspaces` with those of `previous` on a tmux server that runs but can't be
/// read now, or that `waits` says to keep, where they were: leaving them out would save them as
/// closed. Returns their names too, and those of the ones a new session takes the place of.
pub fn keep_unread(
    previous: &[Workspace],
    mut workspaces: Vec<Workspace>,
    servers: &Servers,
    waits: &dyn Fn(&Workspace) -> bool,
) -> (Vec<Workspace>, Vec<String>, Vec<String>) {
    // Unless a newer server on its socket has a session of that name: the two would be one.
    let again = |p| workspaces.iter().any(|w| same(std::slice::from_ref(p), w, servers.current.as_deref()).is_some());
    let unread = previous.iter().enumerate().filter(|(_, p)| servers.failed(p) || waits(p));
    let (replaced, kept): (Vec<_>, Vec<_>) = unread.partition(|(_, p)| again(p));
    let replaced = replaced.iter().filter(|(_, p)| servers.failed(p)).map(|(_, p)| p.name.clone()).collect();
    let names: Vec<String> = kept.iter().map(|(_, p)| p.name.clone()).collect();
    // A new session may have taken a kept one's name: it is numbered around all the others.
    let is_kept = |name: &str| names.iter().any(|n| n.eq_ignore_ascii_case(name));
    let others = workspaces.iter().map(|w| w.name.clone()).filter(|n| !is_kept(n));
    let mut used: Vec<String> = names.iter().cloned().chain(others).collect();
    for w in workspaces.iter_mut().filter(|w| is_kept(&w.name)) {
        let name = unique_name(w.session_name(), &mut used);
        name_as(w, name);
    }
    for (i, p) in kept {
        workspaces.insert(i.min(workspaces.len()), p.clone());
    }
    (workspaces, names, replaced)
}

/// Gives sessions on servers whose processes can't be seen (`Servers::unseen`) the agents they had in
/// `previous`, each in a tab of its folder, the one where it was first: saving them as plain shells
/// would lose agents that may well run. Returns the names of those sessions.
pub fn keep_unseen(previous: &[Workspace], captured: &mut [Workspace], servers: &Servers) -> Vec<String> {
    let mut names = vec![];
    for ws in captured.iter_mut().filter(|w| w.tmux_socket.as_ref().is_some_and(|s| servers.unseen.contains(s))) {
        let Some(prev) = same(previous, ws, servers.current.as_deref()) else { continue };
        let mut kept = false;
        for (i, tab) in previous[prev].tabs.iter().enumerate().filter(|(_, t)| t.session().is_some()) {
            let free = |t: &Tab| matches!(t, Tab::Terminal { cwd, .. } if cwd == tab.cwd());
            let at = Some(i).filter(|&i| ws.tabs.get(i).is_some_and(free)).or_else(|| ws.tabs.iter().position(free));
            if let Some(at) = at {
                ws.tabs[at] = tab.clone();
                kept = true;
            }
        }
        if kept {
            names.push(ws.name.clone());
        }
    }
    names
}

/// Keeps what the terminal cannot tell us from the same workspace in the previous version
/// (`same`): its color, its name there, and the command of a terminal tab with the
/// same folder and title.
pub fn carry_over(previous: &[Workspace], mut captured: Vec<Workspace>, current: Option<&str>) -> Vec<Workspace> {
    keep_names(previous, &mut captured, current);
    captured
        .into_iter()
        .map(|mut ws| {
            let Some(prev) = same(previous, &ws, current).map(|i| &previous[i]) else {
                return ws;
            };
            if ws.color.is_none() {
                ws.color = prev.color.clone();
            }
            for tab in &mut ws.tabs {
                if let Tab::Terminal { title, cwd, command: command @ None } = tab {
                    *command = prev.tabs.iter().find_map(|p| match p {
                        Tab::Terminal { title: pt, cwd: pc, command } if pt == title && pc == cwd => command.clone(),
                        _ => None,
                    });
                }
            }
            ws
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::AgentRef;
    use crate::testing::{A, B, C, FakeHistory, agent_tab, agents, open_ws};

    fn open_state() -> OpenState {
        OpenState {
            servers: Default::default(),
            warnings: vec![],
            live: true,
            state_version: Some(1),
            workspaces: vec![
                open_ws("WA", "Alpha", "/w/a", &[("fix login", "/w/a", Some(A)), ("zsh", "/w/a", None)]),
                open_ws("WB", "Beta", "/w/b", &[]),
            ],
        }
    }

    #[test]
    fn a_name_in_use_is_never_given_twice() {
        let on = |name: &str, own: Option<&str>, socket: &str, id: &str| Workspace {
            windows: vec![],
            name: name.into(),
            color: None,
            cwd: "/w".into(),
            git_branch: None,
            pinned: false,
            tmux_socket: Some(socket.into()),
            tmux_name: own.map(String::from),
            cmux_workspace_id: Some(id.into()),
            tabs: vec![],
        };
        let called = |w: &[Workspace]| w.iter().map(|w| (w.name.clone(), w.tmux_name.clone())).collect::<Vec<_>>();
        // Merged into a snapshot that has a namesake on another server.
        let had = [on("main", None, "/a/s", "$0@1")];
        let merged = merge(&had, vec![on("main", None, "/b/s", "$0@2")], Some("/d"));
        assert_eq!(called(&merged), [("main".into(), None), ("main (2)".into(), Some("main".into()))]);
        // Another server's `main (2)` is kept, so a third one is `main (3)`.
        let had = [on("main", None, "/d", "$0@1"), on("main (2)", Some("main"), "/a/s", "$0@2.7")];
        let now = vec![on("main", None, "/d", "$0@1"), on("main (2)", Some("main"), "/b/s", "$0@3.8")];
        let servers = Servers { current: Some("/d".into()), unreadable: vec!["/a/s".into()], ..Default::default() };
        let all = keep_unread(&had, carry_over(&had, now, Some("/d")), &servers, &|_| false).0;
        let main = || Some("main".to_string());
        assert_eq!(called(&all), [("main".into(), None), ("main (2)".into(), main()), ("main (3)".into(), main())]);
        // Two sessions that were one: only the first keeps the name.
        let now = vec![on("job", None, "/a/s", "$0@1"), on("Job", None, "/a/s", "$1@1")];
        let old = Workspace { tmux_socket: None, ..on("job", None, "/a/s", "$0@1") };
        let names = called(&carry_over(&[old], now, Some("/a/s")));
        assert_eq!(names, [("job".into(), None), ("Job (2)".into(), Some("Job".into()))]);
    }

    #[test]
    fn agents_of_a_server_whose_processes_are_hidden_stay_as_saved() {
        let shell = |cwd: &str| Tab::Terminal { title: "sh".into(), cwd: cwd.into(), command: None };
        let agent = |id: &str, cwd: &str| agent_tab("claude", "t", cwd, id);
        let on = |name: &str, tabs: Vec<Tab>| Workspace {
            windows: vec![],
            name: name.into(),
            color: None,
            cwd: "/w".into(),
            git_branch: None,
            pinned: false,
            tmux_socket: Some("/c/s".into()),
            tmux_name: None,
            cmux_workspace_id: Some("$0@17.4".into()),
            tabs,
        };
        let had = [on("job", vec![shell("/w"), agent(A, "/w"), agent(B, "/x"), agent(C, "/gone")])];
        let now = || vec![on("job", vec![shell("/w"), shell("/w"), shell("/y"), shell("/x")]), on("new", vec![])];
        let mut servers = Servers { unseen: vec!["/c/s".into()], ..Default::default() };
        let mut hidden = now();
        assert_eq!(keep_unseen(&had, &mut hidden, &servers), ["job"]);
        assert_eq!(hidden[0].tabs, [shell("/w"), agent(A, "/w"), shell("/y"), agent(B, "/x")]);
        servers.unseen.clear();
        let mut seen = now();
        assert!(keep_unseen(&had, &mut seen, &servers).is_empty() && seen == now());
    }

    #[test]
    fn a_session_0_2_1_saved_inside_another_server_is_found_by_its_id() {
        let now = {
            let mut open = open_state();
            open.workspaces[0].id = "$0@17.60".into();
            open.workspaces[0].tmux_socket = Some("/run/s".into());
            capture(&open, &agents(vec![]), &["Alpha".into()]).unwrap().0
        };
        let mut old = now[0].clone();
        (old.tmux_socket, old.cmux_workspace_id, old.color) = (None, Some("$0@17".into()), Some("red".into()));
        let merged = merge(&[old.clone()], now.clone(), Some("/tmp/tmux-501/default"));
        assert_eq!((merged.len(), merged[0].name.as_str(), merged[0].color.as_deref()), (1, "Alpha", Some("red")));
        old.cmux_workspace_id = Some("$0@18".into());
        assert_eq!(merge(&[old], now, Some("/tmp/tmux-501/default")).len(), 2, "a namesake elsewhere");
    }

    #[test]
    fn captures_tabs_with_transcript_titles() {
        let history = agents(vec![FakeHistory::with(&[(A, "/w/a", "login fix")])]);
        let ws = capture(&open_state(), &history, &[]).unwrap().0;
        assert_eq!(ws.len(), 2);
        assert_eq!(ws[0].cmux_workspace_id.as_deref(), Some("WA"));
        assert_eq!(ws[0].tabs[0], agent_tab("claude", "login fix", "/w/a", A));
        assert_eq!(ws[0].tabs[1], Tab::Terminal { title: "zsh".into(), cwd: "/w/a".into(), command: None });
    }

    #[test]
    fn captures_any_agent_with_its_flags() {
        let history = agents(vec![FakeHistory::codex(&[(B, "/w/a", "codex title")])]);
        let mut open = open_state();
        let tab = |kind: &str, id: &str, args: &[&str]| OpenTab {
            processes: vec![],
            reference: None,
            title: format!("{kind} tab"),
            cwd: "/w/a".into(),
            agent: Some(AgentRef {
                kind: kind.into(),
                session_id: id.into(),
                args: args.iter().map(|a| a.to_string()).collect(),
                alt_session_id: None,
            }),
        };
        open.workspaces[1].tabs = vec![tab("codex", B, &["-a", "on-request"]), tab("aider", C, &[])];
        let (ws, notes) = capture(&open, &history, &["Beta".into()]).unwrap();
        assert_eq!(notes, Vec::<String>::new());
        assert_eq!(
            ws[0].tabs,
            [
                Tab::Agent {
                    title: "codex title".into(),
                    cwd: "/w/a".into(),
                    agent: "codex".into(),
                    session_id: B.into(),
                    args: vec!["-a".into(), "on-request".into()],
                    left_out: None,
                    left_out_unsure: false,
                },
                // Unknown to sessionsnap: kept as cmux reported it, titled from the tab, without
                // flags (it has no allow-list).
                Tab::Agent {
                    title: "aider tab".into(),
                    cwd: "/w/a".into(),
                    agent: "aider".into(),
                    session_id: C.into(),
                    args: vec![],
                    left_out: None,
                    left_out_unsure: false,
                },
            ]
        );
    }

    #[test]
    fn leaves_out_agent_records_with_control_characters() {
        let history = agents(vec![]);
        let mut open = open_state();
        open.workspaces[1].tabs = vec![OpenTab {
            processes: vec![],
            reference: None,
            title: "bad".into(),
            cwd: "/w/b".into(),
            agent: Some(AgentRef {
                kind: "codex".into(),
                session_id: A.into(),
                args: vec!["\u{3}x\r".into()],
                alt_session_id: None,
            }),
        }];
        let (ws, notes) = capture(&open, &history, &[]).unwrap();
        assert_eq!(ws[1].tabs, [Tab::Terminal { title: "bad".into(), cwd: "/w/b".into(), command: None }]);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].starts_with("Beta › bad: left out its agent session"), "{notes:?}");
    }

    /// Captures one agent tab in workspace "Beta" and returns it with the notes.
    fn capture_one(kind: &str, id: &str, args: &[String]) -> (Tab, Vec<String>) {
        let history = agents(vec![]);
        let mut open = open_state();
        open.workspaces[1].tabs = vec![OpenTab {
            processes: vec![],
            reference: None,
            title: "t".into(),
            cwd: "/w/b".into(),
            agent: Some(AgentRef {
                kind: kind.into(),
                session_id: id.into(),
                args: args.to_vec(),
                alt_session_id: None,
            }),
        }];
        let (ws, notes) = capture(&open, &history, &["Beta".into()]).unwrap();
        (ws[0].tabs[0].clone(), notes)
    }

    fn saved_args(tab: &Tab) -> Vec<String> {
        match tab {
            Tab::Agent { args, .. } => args.clone(),
            Tab::Terminal { .. } => panic!("not an agent tab: {tab:?}"),
        }
    }

    /// The session is kept, without its flags, with the reason they were left out.
    fn is_lost(tab: &Tab) -> bool {
        matches!(tab, Tab::Agent { args, left_out: Some(_), .. } if args.is_empty())
    }

    fn words(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn keeps_the_flags_each_agent_allows() {
        let claude = words(&[
            "--model",
            "opus",
            "--permission-mode",
            "plan",
            "--allowedTools",
            "Bash(git:*)",
            "--disallowedTools",
            "Bash(gh auth:*)",
            "--add-dir",
            "/w/sk-learn-2024",
            "--settings",
            "~/s.json",
        ]);
        let (tab, notes) = capture_one("claude", A, &claude);
        assert_eq!((saved_args(&tab), notes), (claude, vec![]));
        let codex =
            words(&["-m", "o3", "-s", "workspace-write", "-a", "on-request", "-c", "model_reasoning_effort=high"]);
        let (tab, notes) = capture_one("codex", B, &codex);
        assert_eq!((saved_args(&tab), notes), (codex, vec![]));
        // `--flag=value` forms and long names too.
        let inline = words(&["--model=o3", "--sandbox=read-only", "--config=model=o3", "--cd", "/w"]);
        let (tab, notes) = capture_one("codex", B, &inline);
        assert_eq!((saved_args(&tab), notes), (inline, vec![]));
    }

    /// Everything else is left out, and the note names the flag but never its value.
    #[test]
    fn leaves_out_other_flags_with_a_note_naming_them() {
        // Built at runtime so secret scanners don't flag the source.
        let ghp = format!("ghp_{}", "a1".repeat(18));
        let cases: Vec<(&str, Vec<String>, &str, &str)> = vec![
            ("claude", words(&["--mcp-config", r#"{"env":{"X":"y"}}"#]), "--mcp-config", "env"),
            ("codex", vec!["-c".into(), format!("model_context_window={ghp}")], "-c", "ghp_"),
            ("claude", words(&["--append-system-prompt", "secret plan"]), "--append-system-prompt", "secret"),
            ("codex", words(&["--remote-auth-token-env", "MY_TOKEN"]), "--remote-auth-token-env", "MY_"),
            ("claude", vec!["--model".into(), format!("opus-{ghp}")], "--model", "ghp_"),
            ("codex", vec!["-m".into(), ghp.clone()], "-m", "ghp_"),
        ];
        for (kind, mut args, name, value) in cases {
            let id = if kind == "claude" { A } else { B };
            args.extend(words(&["--verbose"]).into_iter().filter(|_| kind == "claude"));
            let (tab, notes) = capture_one(kind, id, &args);
            let want: Vec<String> = if kind == "claude" { words(&["--verbose"]) } else { vec![] };
            assert_eq!(saved_args(&tab), want, "{args:?}");
            assert_eq!(notes.len(), 1, "{notes:?}");
            assert!(notes[0].contains(name), "{notes:?}");
            assert!(!notes[0].contains(value) || name.contains(value), "{notes:?} shows {value}");
        }
    }

    /// A flag the agent's table doesn't know leaves out the session: its arity is unknown, so what
    /// follows it can't be read for certain.
    #[test]
    fn unknown_flags_leave_out_the_session() {
        for (kind, id, args, name) in [
            ("claude", A, words(&["--header", "x-api-key: v"]), "--header"),
            ("codex", B, words(&["--api-key", "v"]), "--api-key"),
            ("claude", A, words(&["--foo", "bar", "--verbose"]), "--foo"),
            ("codex", B, words(&["-vs", "read-only"]), "-v"),
            ("codex", B, words(&["--sandb", "read-only"]), "--sandb"),
        ] {
            let (tab, notes) = capture_one(kind, id, &args);
            assert!(is_lost(&tab), "{args:?}");
            assert_eq!(
                notes,
                [format!("Beta › t: left out its agent session: an unknown flag {name}; resume it by hand")],
                "{args:?}"
            );
            assert!(!notes[0].contains("x-api-key") && !notes[0].contains("bar"), "{notes:?}");
        }
    }
    /// A Codex `-c` key on no list leaves out the session too; its value is never shown.
    #[test]
    fn unlisted_codex_config_keys_leave_out_the_session() {
        let ghp = format!("ghp_{}", "a1".repeat(18));
        let (tab, notes) =
            capture_one("codex", B, &["-c".into(), format!(r#"mcp_servers.gh.env={{GITHUB_TOKEN="{ghp}"}}"#)]);
        assert!(is_lost(&tab));
        assert_eq!(
            notes,
            ["Beta › t: left out its agent session: an unlisted Codex -c key mcp_servers.*; resume it by hand"]
        );
    }

    /// A restricting flag that cannot be saved leaves out the whole agent session: resuming
    /// without it would allow more than the user did.
    #[test]
    fn a_restricting_flag_that_cannot_be_saved_leaves_out_the_session() {
        // Built at runtime so secret scanners don't flag the source.
        let ghp = format!("ghp_{}", "a1".repeat(18));
        for flag in ["--disallowedTools", "--disallowed-tools"] {
            let args = vec![flag.to_string(), "Edit".into(), format!("Bash(curl -H {ghp}:*)")];
            let (tab, notes) = capture_one("claude", A, &args);
            assert!(is_lost(&tab), "{tab:?}");
            assert!(matches!(&tab, Tab::Agent { session_id, left_out: Some(why), .. }
                if session_id == A && why == &format!("a restricting flag ({flag}) could not be saved; resume it by hand")));
            assert_eq!(
                notes,
                [format!(
                    "Beta › t: left out its agent session: a restricting flag ({flag}) could not be saved; resume it by hand"
                )]
            );
            let (tab, notes) = capture_one("claude", A, &[format!("{flag}=Bash(x {ghp})")]);
            assert!(is_lost(&tab) && notes.len() == 1, "{notes:?}");
        }
        // Codex: a sandbox or approval value, or a restricting `-c` key, of an unexpected shape.
        for (args, name) in [
            (words(&["--sandbox", "read only"]), "--sandbox"),
            (words(&["-s", "read-only", "-a"]), "-a"),
            (words(&["-c", "sandbox_mode=[\"read-only\"]"]), "-c"),
            (words(&["-c", "sandbox_workspace_write.writable_roots=[\"/a\"]"]), "-c"),
            (words(&["--profile", "{x}"]), "--profile"),
        ] {
            let (tab, notes) = capture_one("codex", B, &args);
            assert!(is_lost(&tab), "{args:?}");
            assert!(notes[0].contains(&format!("a restricting flag ({name})")), "{notes:?}");
        }
        let fine = words(&["-s", "read-only", "-c", "sandbox_mode=read-only", "-c", "approval_policy=\"never\""]);
        assert_eq!(saved_args(&capture_one("codex", B, &fine).0), fine);
        // A neutral flag that cannot be saved is only noted: the session still resumes.
        let (tab, notes) = capture_one("codex", B, &words(&["--model", "a b", "-s", "read-only"]));
        assert_eq!(
            (saved_args(&tab), notes),
            (words(&["-s", "read-only"]), vec!["Beta › t: left out flags it does not restore: --model".to_string()])
        );
        // An allow rule that cannot be saved only makes the resumed session stricter.
        let args = vec!["--allowedTools".into(), "Edit".into(), format!("Bash(curl -H {ghp}:*)")];
        let (tab, notes) = capture_one("claude", A, &args);
        assert_eq!(saved_args(&tab), words(&["--allowedTools", "Edit"]));
        assert_eq!(notes, ["Beta › t: left out flags it does not restore: --allowedTools"]);
    }

    /// A Claude Code launch that is a subcommand or a one-shot run is not a session to resume.
    #[test]
    fn launches_that_are_not_sessions_are_left_out() {
        for (args, what) in [
            (words(&["-p", "--model", "opus"]), "a launch with -p"),
            (words(&["--print"]), "a launch with --print"),
            (words(&["--no-session-persistence"]), "a launch with --no-session-persistence"),
            (words(&["--model", "opus", "mcp", "list"]), "the `mcp` command"),
            (words(&["setup-token"]), "the `setup-token` command"),
        ] {
            let (tab, notes) = capture_one("claude", A, &args);
            assert!(is_lost(&tab), "{args:?}");
            assert_eq!(
                notes,
                [format!("Beta › t: left out its agent session: {what} is not a session that can be resumed")]
            );
        }
        // A prompt that happens to be a command's name, after a flag's value, is a prompt.
        let (tab, _) = capture_one("claude", A, &words(&["--model", "opus", "fix the mcp config"]));
        assert_eq!(saved_args(&tab), words(&["--model", "opus"]));
    }

    /// Agents whose flags are untested resume only a launch without flags.
    #[test]
    fn resume_only_and_unknown_agents_with_flags_are_left_out() {
        for (kind, id, name) in
            [("gemini", "g-1", "Gemini CLI"), ("opencode", "s1", "OpenCode"), ("aider", "x1", "aider")]
        {
            let (tab, notes) = capture_one(kind, id, &words(&["--sandbox"]));
            assert!(is_lost(&tab), "{kind}");
            assert_eq!(
                notes,
                [format!(
                    "Beta › t: left out its agent session: sessionsnap can't restore {name}'s launch flags yet; resume it by hand"
                )],
                "{kind}"
            );
            let (tab, notes) = capture_one(kind, id, &[]);
            assert_eq!((saved_args(&tab), notes), (vec![], vec![]), "{kind}");
        }
    }

    #[test]
    fn workspace_named_sessionsnap_is_captured() {
        let history = agents(vec![]);
        let open = OpenState {
            servers: Default::default(),
            warnings: vec![],
            live: true,
            state_version: Some(1),
            workspaces: vec![open_ws("W1", "Alpha", "/w/a", &[]), open_ws("W2", "sessionsnap", "~", &[])],
        };
        let all = capture(&open, &history, &[]).unwrap().0;
        assert_eq!(all.iter().map(|w| w.name.as_str()).collect::<Vec<_>>(), ["Alpha", "sessionsnap"]);
    }

    #[test]
    fn captured_names_are_unique() {
        let history = agents(vec![]);
        let open = OpenState {
            servers: Default::default(),
            warnings: vec![],
            live: true,
            state_version: Some(1),
            workspaces: vec![
                open_ws("W1", "Alpha", "/w/a", &[]),
                open_ws("W2", "Alpha", "/w/b", &[]),
                open_ws("W3", "", "/w/c", &[]),
            ],
        };
        let ws = capture(&open, &history, &[]).unwrap().0;
        let names: Vec<&str> = ws.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "Alpha (2)", "workspace"]);
    }

    #[test]
    fn carry_over_keeps_color_and_terminal_commands() {
        let history = agents(vec![]);
        let mut prev = capture(&open_state(), &history, &[]).unwrap().0;
        prev[0].color = Some("blue".into());
        prev[0].tabs[1] = Tab::Terminal { title: "zsh".into(), cwd: "/w/a".into(), command: Some("make dev".into()) };
        let fresh = capture(&open_state(), &history, &[]).unwrap().0;
        let out = carry_over(&prev, fresh, None);
        assert_eq!(out[0].color.as_deref(), Some("blue"));
        assert_eq!(
            out[0].tabs[1],
            Tab::Terminal { title: "zsh".into(), cwd: "/w/a".into(), command: Some("make dev".into()) }
        );
        assert_eq!(out[1].color, None);
    }

    #[test]
    fn capture_filters_and_merge_replaces_by_name() {
        let history = agents(vec![]);
        let only_beta = capture(&open_state(), &history, &["beta".to_string()]).unwrap().0;
        assert_eq!(only_beta.len(), 1);
        let mut base = capture(&open_state(), &history, &[]).unwrap().0;
        base[1].color = Some("blue".into());
        let mut changed = only_beta;
        changed[0].cwd = "/w/b2".into();
        let merged = merge(&base, changed, None);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[1].cwd, "/w/b2");
        assert_eq!(merged[1].color.as_deref(), Some("blue"));
    }

    #[test]
    fn capture_keeps_pinned_and_saves_it_only_when_set() {
        let mut open = open_state();
        open.workspaces[0].pinned = true;
        let ws = capture(&open, &agents(vec![]), &[]).unwrap().0;
        assert!(ws[0].pinned && !ws[1].pinned);
        assert_eq!(serde_json::to_value(&ws[0]).unwrap()["pinned"], true);
        assert!(serde_json::to_value(&ws[1]).unwrap().get("pinned").is_none());
    }
}
