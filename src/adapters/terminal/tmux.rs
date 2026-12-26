//! tmux as a terminal: each tmux session is a workspace and each pane a tab. tmux doesn't know
//! which agent runs in a pane, so each tab carries the processes under its shell (exact arguments,
//! from `procs`), and `domain::running` finds the agent and its session in them.
//!
//! tmux runs one server per socket (`-S`, `-L`, `TMUX_TMPDIR`), and one server knows nothing of the
//! others. The current one (the default or, inside tmux, the one it runs in) is asked as plain
//! `tmux`; `procs` finds the sockets of the rest, each asked as `tmux -S <socket>` once `sockets`
//! has checked it is safe to. A session's socket is saved with it, so restore reopens it on its own
//! server. Without one (saved by 0.2.1 or older) it goes to the current server, as it did then.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::{Result, bail};

use super::procs::{self, Proc, Processes, System};
use super::sockets::{self, At};
use crate::adapters::process::{Output, ProcessRunner, Runner};
use crate::domain::model::{Window, has_control, other_server, unique_name};
use crate::domain::terminal::TerminalKind;
use crate::error::{Exit, failure};
use crate::ports::{
    LaunchTab, OpenState, OpenTab, OpenWorkspace, Reopen, Servers, Shown, TabProcess, Terminal, Unread,
};

/// The session option that keeps a workspace's name when tmux can't (it turns `.` and `:` into `_`).
const NAME_OPTION: &str = "@sessionsnap_name";
/// The tmux name the session got with it: once the session is renamed, the kept name is stale.
const AS_OPTION: &str = "@sessionsnap_as";
/// The mark of the saved workspace it was opened for, when that was on another server.
const WAS_OPTION: &str = "@sessionsnap_was";
/// Separates the fields of `list-panes` lines: a control character no name or path holds.
const SEP: char = '\u{1f}';
/// Longest wait for one tmux call.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Longest wait to read a server that isn't the current one: a hung one is left out.
const OTHER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// At most this many processes are read under one pane's shell.
const MAX_PROCESSES: usize = 20;
/// At most this many are read under a server that was not read itself.
const MAX_SERVER_PROCESSES: usize = 1000;

pub struct Tmux<R: Runner, P: Processes> {
    pub runner: R,
    pub program: String,
    pub procs: P,
    /// The default server's socket, and the current one's: the server plain `tmux` uses here. Both
    /// with their folder resolved, as every socket this reports.
    pub default_socket: String,
    pub current_socket: String,
    /// Read only the current server (`SESSIONSNAP_TMUX_SERVERS=current`).
    pub only_current: bool,
    pub sockets: Sockets,
}

/// `sockets`' checks of the file system; faked in tests.
pub struct Sockets {
    pub resolve: fn(&str) -> String,
    pub check: fn(&str) -> Result<At, String>,
    pub prepare: fn(&str) -> Result<(), String>,
    pub elsewhere: fn(&str, &str) -> Option<u32>,
}

/// Which server a call goes to: None for the current one, else the one at this socket.
type On<'a> = Option<&'a str>;

impl Tmux<ProcessRunner, System<ProcessRunner>> {
    pub fn open_default() -> Self {
        let default_socket = sockets::default_socket(std::env::var_os("TMUX_TMPDIR"));
        Tmux {
            runner: ProcessRunner,
            program: std::env::var("SESSIONSNAP_TMUX_BIN").unwrap_or_else(|_| "tmux".into()),
            procs: System { runner: ProcessRunner },
            current_socket: sockets::current_socket(std::env::var("TMUX").ok(), &default_socket),
            default_socket,
            only_current: std::env::var("SESSIONSNAP_TMUX_SERVERS")
                .is_ok_and(|v| v.trim().eq_ignore_ascii_case("current")),
            sockets: Sockets {
                resolve: sockets::resolve,
                check: sockets::check,
                prepare: sockets::prepare,
                elsewhere: sockets::elsewhere,
            },
        }
    }
}

/// One `list-panes` line.
struct Pane {
    /// The session's ID with the server's start time: tmux numbers sessions from `$0` again after
    /// a restart, and a saved ID must not match an unrelated session then.
    workspace_id: String,
    session_id: String,
    /// The session for a later call, with its server (`target`).
    reference: String,
    /// The server's process.
    server: String,
    /// The server's socket.
    socket: String,
    name: String,
    /// `WAS_OPTION`.
    was: Option<String>,
    window_name: String,
    window_id: String,
    window_layout: String,
    pane_id: String,
    pid: u32,
    cwd: String,
}

/// What was read of every server.
#[derive(Default)]
struct Read {
    panes: Vec<Pane>,
    servers: Servers,
    /// The processes of the servers that were not read.
    unread: Vec<u32>,
    /// The current server is in another container than this: its process IDs are others' here. The
    /// one it has here itself, or 0.
    elsewhere: Option<u32>,
    warnings: Vec<String>,
}

impl Read {
    /// `pane` is on a server whose process IDs mean nothing here.
    fn is_elsewhere(&self, pane: &Pane) -> bool {
        self.elsewhere.is_some() && Some(&pane.socket) == self.servers.current.as_ref()
    }

    /// The server with process ID `server` was read.
    fn runs_as(&self, server: &str) -> bool {
        self.panes.iter().any(|p| p.server == server && !self.is_elsewhere(p))
    }

    /// Notes that the server at `socket` runs but was not read.
    fn leave_out(&mut self, socket: &str, process: &str, why: &str) {
        self.warnings.push(format!("left out the tmux sessions of the server at {socket}{process}: {why}"));
        if !self.servers.read.iter().any(|s| s == socket) {
            self.servers.unreadable.push(socket.to_string());
        }
    }
}

/// What the server at each socket answered: its panes, or why it can't be read.
type Asked = BTreeMap<String, Result<Vec<Pane>, String>>;

/// A server the search found that couldn't be read at any of its `sockets`, and why at `socket`.
struct Missed {
    pid: u32,
    sockets: Vec<String>,
    socket: String,
    why: String,
    /// They are a guess, from its command line.
    guessed: bool,
}

impl<R: Runner, P: Processes> Tmux<R, P> {
    /// The current server runs with at least one session; or, with `any`, one on another socket
    /// does, or runs and can't be read (then tmux is what can say why).
    pub fn has_sessions(&self, any: bool) -> bool {
        let has = |on: On, wait| self.panes(on, wait).is_ok_and(|p| p.is_some_and(|p| !p.is_empty()));
        let other = |socket: &str| self.other_panes(socket).map_or(true, |p| !p.is_empty());
        let found = || self.procs.tmux_servers().unwrap_or_default().servers;
        let others = || found().into_iter().map(|s| (self.sockets.resolve)(&s.socket));
        has(None, CALL_TIMEOUT)
            || (any && !self.only_current && others().any(|s| s != self.current_socket && other(&s)))
    }

    /// Runs tmux with `-u`: without a UTF-8 locale (launchd gives none) tmux turns control
    /// characters, `SEP` included, and non-ASCII names into `_`.
    fn tmux(&self, on: On, args: &[&str]) -> Result<Output> {
        self.tmux_within(CALL_TIMEOUT, on, args)
    }

    fn tmux_within(&self, wait: std::time::Duration, on: On, args: &[&str]) -> Result<Output> {
        let server = on.map(|socket| ["-S", socket]);
        let reads = args.first().is_some_and(|a| ["list-panes", "display-message", "has-session"].contains(a));
        let args = std::iter::once("-u").chain(server.into_iter().flatten()).chain(args.iter().copied());
        let args: Vec<String> = args.map(String::from).collect();
        // A client gives the server its whole environment. Reading one needs none of it: it gets none,
        // in case another server took the checked socket's place since.
        let run = if on.is_some() && reads { R::run_bare } else { R::run_timeout };
        // Bounded, so a hung tmux never hangs a restore (or the web UI, which runs one at a time).
        run(&self.runner, &self.program, &args, wait).map_err(|e| {
            let missing = e.chain().any(|c| {
                c.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
            });
            if missing { self.not_installed() } else { e }
        })
    }

    fn not_installed(&self) -> anyhow::Error {
        failure(Exit::TerminalUnreachable, format!("could not run `{}`: is tmux installed and on PATH?", self.program))
    }

    fn tmux_ok(&self, on: On, args: &[&str]) -> Result<String> {
        let out = self.tmux(on, args)?;
        if !out.success {
            return Err(failure(
                Exit::Error,
                format!("`tmux {}` failed: {}", args.first().unwrap_or(&""), out.stderr.trim()),
            ));
        }
        Ok(out.stdout.trim().to_string())
    }

    /// How to reach the server at `socket`: None for the one plain `tmux` uses, which tmux checks
    /// itself.
    fn on<'a>(&self, socket: &'a str) -> On<'a> {
        (socket != self.current_socket).then_some(socket)
    }

    /// Every pane of every server, the usual one's first, then by socket: the order is the same
    /// whichever server this runs inside. Those at `saved` sockets are asked even when the search
    /// doesn't find them. A server that can't be read is left out, with a warning and in
    /// `Read::servers`; only the one plain `tmux` uses failing is an error.
    fn read_servers(&self, saved: &[String]) -> Result<Read> {
        let current = &self.current_socket;
        let own = self.panes(None, CALL_TIMEOUT)?;
        let servers = Servers {
            current: Some(current.clone()),
            current_runs: own.is_some(),
            only_current: self.only_current,
            ..Default::default()
        };
        let mut read = Read { servers, ..Default::default() };
        // What each socket answered: each is asked once.
        let mut asked = Asked::new();
        if let Some(mut panes) = own {
            panes.iter_mut().for_each(|p| p.on_socket(current));
            // Plain `tmux` reaches it whatever it is, but its process IDs are only known there.
            let server = panes.first().map(|p| p.server.clone()).or_else(|| self.server_at(current));
            read.elsewhere = server.and_then(|pid| (self.sockets.elsewhere)(current, &pid));
            asked.insert(current.clone(), Ok(panes));
        }
        let (mut missed, mut hidden) = self.ask_found(&mut read, &mut asked);
        // One that ended while this read the others is no server that can't be read.
        if !(missed.is_empty() && hidden.is_empty())
            && let Ok(still) = self.procs.tmux_servers()
        {
            let runs = |pid: u32| still.hidden.contains(&pid) || still.servers.iter().any(|s| s.pid == pid);
            missed.retain(|m| runs(m.pid));
            hidden.retain(|&pid| runs(pid));
        }
        self.ask_saved(saved, &mut read, &mut asked);
        for (socket, answer) in asked {
            let Ok(more) = answer else { continue };
            // One server of this machine, reached by two paths.
            let twice = more.first().is_some_and(|m| read.runs_as(&m.server) && !read.is_elsewhere(m));
            if let Some(start) = more.first().and_then(Pane::server_start) {
                read.servers.starts.push((socket.clone(), start));
            }
            if !twice {
                read.panes.extend(more);
            }
            read.servers.read.push(socket);
        }
        let mut usual: Vec<String> = saved.iter().map(|s| (self.sockets.resolve)(s)).collect();
        usual.push(current.clone());
        // Those a server may be on whose sockets can't be told.
        let allowed = |pid: u32| -> Vec<String> {
            let argv = self.procs.argv(pid).unwrap_or_default();
            usual.iter().filter(|s| procs::is_named(s, &argv, crate::adapters::getuid())).cloned().collect()
        };
        for Missed { pid, sockets, socket, why, guessed } in missed {
            // Read after all, at a socket saved before its path changed.
            if read.runs_as(&pid.to_string()) {
                continue;
            }
            read.leave_out(&socket, &format!(" (process {pid})"), &why);
            let sockets = if guessed { allowed(pid) } else { sockets };
            read.servers.unread.push(Unread { pid, started: 0, sockets });
            read.unread.push(pid);
        }
        for pid in hidden {
            if read.runs_as(&pid.to_string()) {
                continue;
            }
            read.unread.push(pid);
            if read.elsewhere == Some(pid) {
                continue;
            }
            read.servers.unread.push(Unread { pid, started: 0, sockets: allowed(pid) });
            if !self.only_current {
                let why = "its sockets can't be read";
                read.warnings.push(format!("left out the tmux sessions of the server with process {pid}: {why}"));
            }
        }
        let place = |p: &Pane| (other_server(Some(&p.socket)).is_some(), p.socket.clone());
        read.panes.sort_by_cached_key(place);
        Ok(read)
    }

    /// Asks the servers that the search finds; returns those that couldn't be read, and the processes
    /// of those whose sockets it can't tell.
    fn ask_found(&self, read: &mut Read, asked: &mut Asked) -> (Vec<Missed>, Vec<u32>) {
        let current = &self.current_socket;
        let found = self.procs.tmux_servers().unwrap_or_else(|e| {
            read.servers.unknown = true;
            if !self.only_current {
                read.warnings.push(format!("could not look for tmux servers on other sockets: {e:#}"));
            }
            Default::default()
        });
        // A process may hold a socket it was started with besides the one it answers on.
        let mut by_pid: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        for s in &found.servers {
            by_pid.entry(s.pid).or_default().push((self.sockets.resolve)(&s.socket));
        }
        let (mut missed, mut hidden) = (vec![], found.hidden);
        for (&pid, sockets) in &by_pid {
            // Its sockets are a guess, from its command line: another server may be the one there.
            let guessed = hidden.contains(&pid);
            // Told in some way below, or put back.
            hidden.retain(|&h| h != pid);
            if self.only_current && !sockets.contains(current) {
                read.servers.not_asked.extend(sockets.iter().cloned());
                if guessed {
                    hidden.push(pid);
                } else {
                    read.unread.push(pid);
                }
                continue;
            }
            // Read already; what runs under it is all that can be told of its agents.
            if read.elsewhere == Some(pid) {
                read.unread.push(pid);
                continue;
            }
            let (mut why, mut read_it) = (None, false);
            let mut sockets = sockets.clone();
            if guessed {
                // Only where a server answers, or may.
                sockets.retain(|s| {
                    asked.contains_key(s) || matches!((self.sockets.check)(s), Ok(At::Server | At::Unread(_)))
                });
            }
            for socket in sockets.iter().filter(|&s| !self.only_current || s == current) {
                let answer = asked
                    .entry(socket.clone())
                    .or_insert_with(|| self.other_panes(socket).map_err(|e| format!("{e:#}")));
                let answered = match answer {
                    Err(e) => Err(e.clone()),
                    // Another server took its path: only the newer one answers.
                    Ok(panes) if !self.is_server(pid, socket, panes, read.elsewhere.is_some()) => {
                        if guessed {
                            continue;
                        }
                        Err("another tmux server took its socket".to_string())
                    }
                    Ok(_) => Ok(()),
                };
                match answered {
                    Ok(()) => {
                        (why, read_it) = (None, true);
                        break;
                    }
                    Err(e) => why = why.or(Some((socket.clone(), e))),
                }
            }
            if let Some((socket, why)) = why {
                missed.push(Missed { pid, sockets, socket, why, guessed });
            } else if !read_it {
                hidden.push(pid);
            }
        }
        (missed, hidden)
    }

    /// The server with `panes` at `socket` is process `pid` (not the current one's when that is
    /// `current_elsewhere`).
    fn is_server(&self, pid: u32, socket: &str, panes: &[Pane], current_elsewhere: bool) -> bool {
        if current_elsewhere && socket == self.current_socket {
            return false;
        }
        let server = panes.first().map(|p| p.server.clone()).or_else(|| self.server_at(socket));
        server.is_none_or(|s| s == pid.to_string())
    }

    /// Asks the servers at `saved` sockets that the search didn't find: one may have another name.
    fn ask_saved(&self, saved: &[String], read: &mut Read, asked: &mut Asked) {
        for socket in saved.iter().map(|s| (self.sockets.resolve)(s)) {
            if socket == self.current_socket || asked.contains_key(&socket) || read.servers.not_asked.contains(&socket)
            {
                continue;
            }
            let why = match (self.sockets.check)(&socket) {
                Ok(At::Server | At::Unread(_)) if self.only_current => {
                    read.servers.not_asked.push(socket);
                    continue;
                }
                Ok(At::Server) => match self.other_panes(&socket) {
                    Ok(panes) => {
                        asked.insert(socket, Ok(panes));
                        continue;
                    }
                    Err(e) => format!("{e:#}"),
                },
                Ok(At::Unread(why)) => why.to_string(),
                // No server there, or not one of this user's to ask.
                _ => continue,
            };
            read.leave_out(&socket, "", &why);
        }
    }

    /// The process ID of the server at `socket` (checked), also when it has no session.
    fn server_at(&self, socket: &str) -> Option<String> {
        let out = self.tmux_within(OTHER_TIMEOUT, self.on(socket), &["display-message", "-p", "#{pid}"]).ok()?;
        Some(out.stdout.trim().to_string()).filter(|pid| out.success && !pid.is_empty())
    }

    /// Every pane of the server at `socket`, which runs; an error says why it can't be read.
    fn other_panes(&self, socket: &str) -> Result<Vec<Pane>> {
        let deaf = "it runs, but its socket doesn't answer; `kill -USR1` its process and it makes a new one";
        match (self.sockets.check)(socket) {
            Ok(At::Server) => {}
            Ok(At::Unread(why)) => bail!(why),
            Ok(At::Socket) => bail!(deaf),
            Ok(At::Nothing | At::NoFolder) => {
                bail!("its socket was deleted; `kill -USR1` its process and it makes a new one")
            }
            Err(why) => bail!(why),
        }
        let Some(mut panes) = self.panes(Some(socket), OTHER_TIMEOUT)? else { bail!(deaf) };
        panes.iter_mut().for_each(|p| p.on_socket(socket));
        Ok(panes)
    }

    /// Every pane of one server; None when it doesn't run.
    fn panes(&self, on: On, wait: std::time::Duration) -> Result<Option<Vec<Pane>>> {
        let [name_option, as_option, was_option] = [NAME_OPTION, AS_OPTION, WAS_OPTION].map(|o| format!("#{{{o}}}"));
        let fields = [
            "#{start_time}",
            "#{session_id}",
            "#{session_name}",
            name_option.as_str(),
            as_option.as_str(),
            was_option.as_str(),
            "#{window_name}",
            "#{pane_id}",
            "#{pane_pid}",
            "#{pane_current_path}",
            "#{window_id}",
            "#{window_layout}",
            "#{pid}",
        ];
        let out = self.tmux_within(wait, on, &["list-panes", "-a", "-F", &fields.join(&SEP.to_string())])?;
        if !out.success {
            let err = out.stderr.trim();
            if err.contains("no server running") || err.contains("error connecting") {
                return Ok(None);
            }
            // It runs with no session (`exit-empty off`).
            if err.contains("no current target") || err.contains("no sessions") {
                return Ok(Some(vec![]));
            }
            let why = if err.is_empty() { "it gave no reason" } else { err };
            return Err(failure(Exit::Error, format!("`tmux list-panes` failed: {why}")));
        }
        Ok(Some(out.stdout.lines().filter_map(parse_pane).collect()))
    }

    /// What runs in each pane, breadth first (the agent before the tools it runs): its own process,
    /// usually a shell but an agent when tmux was given one to run, then what runs under it. Also
    /// what runs on each server that was not read, into `servers`.
    fn processes(&self, read: &mut Read) -> Result<HashMap<(String, u32), Vec<TabProcess>>> {
        let procs = self.procs.list()?;
        let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
        let mut children: HashMap<u32, Vec<&Proc>> = HashMap::new();
        for p in &procs {
            children.entry(p.ppid).or_default().push(p);
        }
        let under = |pid: u32, most: usize| -> Vec<TabProcess> {
            let mut queue: Vec<&Proc> = by_pid.get(&pid).copied().into_iter().collect();
            let mut i = 0;
            while i < queue.len() && queue.len() < most {
                queue.extend(children.get(&queue[i].pid).into_iter().flatten());
                i += 1;
            }
            let found = queue.iter().take(most);
            found.filter_map(|p| Some(TabProcess { argv: self.procs.argv(p.pid)?, started: p.started })).collect()
        };
        for u in &mut read.servers.unread {
            let started = by_pid.get(&u.pid).and_then(|p| p.started.duration_since(UNIX_EPOCH).ok());
            u.started = started.map_or(0, |d| d.as_secs());
        }
        read.servers.processes = read.unread.iter().flat_map(|&pid| under(pid, MAX_SERVER_PROCESSES)).collect();
        if read.elsewhere.is_some() {
            read.warnings.push(format!(
                "the tmux server at {0} is in another container than sessionsnap, so which agents run in its tabs can't be told",
                self.current_socket
            ));
            read.servers.unseen.push(self.current_socket.clone());
        }
        Ok(read
            .panes
            .iter()
            .filter(|p| !read.is_elsewhere(p))
            .map(|pane| ((pane.socket.clone(), pane.pid), under(pane.pid, MAX_PROCESSES)))
            .collect())
    }

    /// The name tmux gets for a session called `whole`, and the one to keep for it: `name-2`,
    /// `name-3`… when a session already has it (tmux refuses duplicates). The kept one is numbered
    /// too only when a session is really called that (`a.b` is `a_b` to tmux, but isn't its name),
    /// so that the next restore finds each by its name.
    fn free_name(&self, on: On, whole: &str) -> Result<(String, String)> {
        let name = session_name(whole);
        for i in 1..100 {
            let number = if i == 1 { String::new() } else { format!("-{i}") };
            let n = format!("{name}{number}");
            if !self.tmux(on, &["has-session", "-t", &format!("={n}")])?.success {
                let same = i > 1 && self.panes(on, CALL_TIMEOUT)?.is_some_and(|p| p.iter().any(|p| p.name == whole));
                return Ok((n, if same { format!("{whole}{number}") } else { whole.to_string() }));
            }
        }
        Ok((name, whole.to_string()))
    }

    /// Opens `tab` in a new window of session `session` and types its command; returns the window.
    fn new_window(&self, on: On, session: &str, tab: &LaunchTab) -> Result<String> {
        let (target, cwd, title) = (format!("{session}:"), literal(&tab.cwd), literal(&tab.title));
        let mut args = vec!["new-window", "-d", "-P", "-F", "#{window_id}", "-t", &target, "-c", &cwd];
        if !title.is_empty() {
            args.extend(["-n", &title]);
        }
        let window = self.tmux_ok(on, &args)?;
        self.type_command(on, &window, tab)?;
        Ok(window)
    }

    /// Numbers the sessions of two servers that share a name ("main (2)"), so a name says which
    /// one; the current server's keep theirs.
    fn number(&self, workspaces: &mut [OpenWorkspace]) {
        let mut order: Vec<&mut OpenWorkspace> = workspaces.iter_mut().collect();
        order.sort_by_key(|w| w.tmux_socket.as_ref() != Some(&self.current_socket));
        let mut used = vec![];
        for w in order {
            let name = unique_name(&w.name, &mut used);
            if name != w.name {
                w.tmux_name = Some(std::mem::replace(&mut w.name, name));
            }
        }
    }

    /// Arranges `window`'s panes by the layout `tab` carries (the window's last tab). A layout
    /// that isn't tmux's own form is left out, and so is one that no longer fits: the panes stay.
    fn arrange(&self, on: On, window: &str, tab: &LaunchTab) {
        if let Some(layout) = tab.layout.as_deref().filter(|l| is_layout(l)) {
            let _ = self.tmux(on, &["select-layout", "-t", window, layout]);
        }
    }

    /// Types `command` into the pane `target` and presses Enter, so the shell stays when it exits.
    fn type_command(&self, on: On, target: &str, tab: &LaunchTab) -> Result<()> {
        if let Some(command) = &tab.command {
            self.tmux_ok(on, &["send-keys", "-t", target, "-l", "--", command])?;
            self.tmux_ok(on, &["send-keys", "-t", target, "Enter"])?;
        }
        Ok(())
    }
}

impl<R: Runner, P: Processes> Terminal for Tmux<R, P> {
    fn kind(&self) -> TerminalKind {
        TerminalKind::Tmux
    }

    /// tmux starts its server with its first session, so it "runs" whenever it can be run.
    fn is_running(&self) -> bool {
        self.tmux(None, &["-V"]).is_ok_and(|o| o.success)
    }

    fn ensure_running(&self) -> Result<()> {
        if self.is_running() { Ok(()) } else { Err(self.not_installed()) }
    }

    fn read_open_state(&self) -> Result<OpenState> {
        self.read_open_state_at(&[])
    }

    fn read_open_state_at(&self, sockets: &[String]) -> Result<OpenState> {
        let mut read = self.read_servers(sockets)?;
        let mut processes = if read.panes.is_empty() && read.unread.is_empty() {
            HashMap::new()
        } else {
            self.processes(&mut read).unwrap_or_else(|e| {
                let message = format!("could not read the processes in tmux, so no agent tabs were found: {e:#}");
                read.warnings.push(message);
                read.servers.unseen = read.servers.read.clone();
                HashMap::new()
            })
        };
        let warning = |message| crate::ports::OpenWarning { workspace: None, message };
        let warnings = read.warnings.into_iter().map(warning).collect();
        let mut workspaces: Vec<OpenWorkspace> = vec![];
        // The window of each workspace's last pane: tmux lists a window's panes together.
        let mut last_window: HashMap<String, String> = HashMap::new();
        for pane in &read.panes {
            let tab = OpenTab {
                reference: Some(pane.pane_id.clone()),
                title: pane.window_name.clone(),
                cwd: pane.cwd.clone(),
                agent: None,
                processes: processes.remove(&(pane.socket.clone(), pane.pid)).unwrap_or_default(),
            };
            let window = Window { tabs: 1, layout: pane.window_layout.clone() };
            let same_window =
                last_window.insert(pane.reference.clone(), pane.window_id.clone()) == Some(pane.window_id.clone());
            match workspaces.iter_mut().find(|w| w.reference.as_ref() == Some(&pane.reference)) {
                Some(w) => {
                    w.tabs.push(tab);
                    match w.windows.last_mut() {
                        Some(last) if same_window => last.tabs += 1,
                        _ => w.windows.push(window),
                    }
                }
                None => workspaces.push(OpenWorkspace {
                    windows: vec![window],
                    id: pane.workspace_id.clone(),
                    reference: Some(pane.reference.clone()),
                    name: pane.name.clone(),
                    cwd: pane.cwd.clone(),
                    git_branch: None,
                    pinned: false,
                    tmux_socket: Some(pane.socket.clone()),
                    tmux_name: None,
                    was: pane.was.clone(),
                    tabs: vec![tab],
                }),
            }
        }
        self.number(&mut workspaces);
        // tmux keeps no state: with no session open there is nothing to read.
        Ok(OpenState { live: !workspaces.is_empty(), state_version: None, workspaces, warnings, servers: read.servers })
    }

    fn reopen_on(&self, socket: &str) -> Reopen {
        let socket = (self.sockets.resolve)(socket);
        // The default server needs no check (tmux makes its folder, or refuses it), and neither
        // does one this runs inside.
        if socket == self.default_socket || (socket == self.current_socket && Path::new(&socket).exists()) {
            return Reopen::On(socket);
        }
        match (self.sockets.check)(&socket) {
            Ok(At::Unread(why)) => Reopen::Moved { default: self.default_socket.clone(), why: why.into() },
            Ok(_) => Reopen::On(socket),
            Err(why) => Reopen::Moved { default: self.default_socket.clone(), why },
        }
    }

    fn real_socket(&self, socket: &str) -> String {
        (self.sockets.resolve)(socket)
    }

    fn create_workspace(
        &self,
        name: &str,
        cwd: &str,
        tmux_socket: Option<&str>,
        was: Option<&str>,
        tabs: &[LaunchTab],
    ) -> Result<String> {
        tabs.iter().try_for_each(check_command)?;
        if was.is_some_and(has_control) {
            return Err(failure(Exit::Error, "the workspace's mark has control characters"));
        }
        let on = tmux_socket.and_then(|s| self.on(s));
        if let Some(socket) = on {
            (self.sockets.prepare)(socket).map_err(|why| failure(Exit::Error, why))?;
        }
        let first = tabs.first();
        let (tmux_name, name) = self.free_name(on, name)?;
        let (session_arg, cwd_arg) = (literal(&tmux_name), literal(first.map_or(cwd, |t| t.cwd.as_str())));
        let title_arg = first.map(|t| literal(&t.title)).filter(|t| !t.is_empty());
        let mut args = vec!["new-session", "-d", "-P", "-F", "#{session_id} #{window_id}", "-s", &session_arg];
        args.extend(["-c", &cwd_arg]);
        if let Some(title) = &title_arg {
            args.extend(["-n", title]);
        }
        let out = self.tmux_ok(on, &args)?;
        let Some((session, first_window)) = out.split_once(' ') else {
            return Err(failure(Exit::Error, format!("tmux new-session printed no session: {out}")));
        };
        // Option values are not formats, so these go as they are.
        self.tmux_ok(on, &["set-option", "-t", session, NAME_OPTION, &name])?;
        self.tmux_ok(on, &["set-option", "-t", session, AS_OPTION, &tmux_name])?;
        if let Some(was) = was {
            self.tmux_ok(on, &["set-option", "-t", session, WAS_OPTION, was])?;
        }
        let mut window = first_window.to_string();
        // The pane the next split goes beside: a new window's only pane, then each split's own, so
        // the panes keep their saved order (the layout fills its places in that order).
        let mut last_pane = window.clone();
        if let Some(t) = first {
            self.type_command(on, &window, t)?;
            self.arrange(on, &window, t);
        }
        for t in tabs.iter().skip(1) {
            if t.split {
                // A pane beside the previous tab, in its window.
                let cwd = literal(&t.cwd);
                let args = ["split-window", "-d", "-P", "-F", "#{pane_id}", "-t", &last_pane, "-c", &cwd];
                last_pane = self.tmux_ok(on, &args)?;
                // Each split halves the last pane: spread them out, in order, so a new 80x24
                // session has room for the next one (the saved layout replaces this at the end).
                let _ = self.tmux(on, &["select-layout", "-t", &window, "tiled"]);
                self.type_command(on, &last_pane, t)?;
            } else {
                window = self.new_window(on, session, t)?;
                last_pane.clone_from(&window);
            }
            self.arrange(on, &window, t);
        }
        Ok(reference(session, on.unwrap_or(&self.current_socket)))
    }

    /// Into an open session each tab gets a window of its own: its saved neighbours may be
    /// arranged differently now.
    fn add_tab(&self, workspace_ref: &str, tab: &LaunchTab) -> Result<()> {
        check_command(tab)?;
        let (socket, session) = target(workspace_ref);
        let on = socket.and_then(|s| self.on(s));
        if let Some(socket) = on {
            match (self.sockets.check)(socket) {
                Ok(At::Server) => {}
                Ok(At::Unread(why)) => return Err(failure(Exit::Error, why)),
                Ok(_) => return Err(failure(Exit::Error, format!("no tmux server answers at {socket}"))),
                Err(why) => return Err(failure(Exit::Error, why)),
            }
        }
        self.new_window(on, session, tab).map(|_| ())
    }

    /// tmux has no browser: the default browser shows the page (`browser_open`).
    fn show_url(&self, url: &str) -> Result<Shown> {
        let (program, args, input, fragment_error) = browser_open(std::env::consts::OS, url)?;
        let args: Vec<String> = args.into_iter().map(String::from).collect();
        let out = match &input {
            Some(input) => self.runner.run_input(program, &args, input)?,
            None => self.runner.run(program, &args)?,
        };
        if !out.success {
            // Its message could quote the link; the caller keeps the key out of what it shows.
            return Err(failure(Exit::Error, format!("`{program}` could not open the browser: {}", out.stderr.trim())));
        }
        Ok(Shown { place: "browser", fragment_error })
    }
}

impl Pane {
    /// When its server started.
    fn server_start(&self) -> Option<u64> {
        self.workspace_id.split_once('@')?.1.split('.').next()?.parse().ok()
    }

    /// Places a pane on the server at `socket`. The usual server's sessions keep the IDs older
    /// versions saved; another's get the server's process ID in theirs, since two servers may
    /// start in one second and both number sessions from `$0`.
    fn on_socket(&mut self, socket: &str) {
        self.reference = reference(&self.session_id, socket);
        self.socket = socket.to_string();
        if other_server(Some(socket)).is_some() {
            self.workspace_id = format!("{}.{}", self.workspace_id, self.server);
        }
    }
}

/// The ref of session `id` on the server at `socket`: `$1@/run/pipeline/tmux.sock`.
fn reference(id: &str, socket: &str) -> String {
    format!("{id}@{socket}")
}

/// A ref's server and session.
fn target(reference: &str) -> (On<'_>, &str) {
    match reference.split_once('@') {
        Some((id, socket)) => (Some(socket), id),
        None => (None, reference),
    }
}

/// How to open `url` in the default browser on `os`: the program, its arguments, its stdin, and
/// why the `#` part (which carries the page's key, and never goes on a command line) was left off.
/// macOS: `osascript` reads `open location "<url>"` from stdin. Elsewhere: `xdg-open` with the
/// link before its `#`.
type BrowserOpen<'a> = (&'static str, Vec<&'a str>, Option<String>, Option<String>);
fn browser_open<'a>(os: &str, url: &'a str) -> Result<BrowserOpen<'a>> {
    // The server builds the link from a port and a hex key; nothing here may end the string.
    if url.chars().any(|c| c == '"' || c == '\\' || c.is_control()) {
        return Err(failure(Exit::Error, "not opening a link with quotes, backslashes or control characters"));
    }
    if os == "macos" {
        return Ok(("osascript", vec!["-"], Some(format!("open location \"{url}\"")), None));
    }
    let bare = url.split('#').next().unwrap_or(url);
    let why = (bare.len() < url.len()).then(|| "xdg-open takes the link only on its command line".to_string());
    Ok(("xdg-open", vec![bare], None, why))
}

/// A `list-panes` line; None for one that doesn't parse.
fn parse_pane(line: &str) -> Option<Pane> {
    // tmux before 3.5 writes the separator, a control character, as the text `\037`.
    let line = line.replace("\\037", &SEP.to_string());
    let f: Vec<&str> = line.split(SEP).collect();
    let [
        started,
        session_id,
        session_name,
        kept_name,
        kept_as,
        was,
        window_name,
        pane_id,
        pid,
        cwd,
        window_id,
        layout,
        server,
    ] = f[..]
    else {
        return None;
    };
    // The kept name holds only while the session still has the tmux name it was made with.
    let kept = !kept_name.is_empty() && kept_as == session_name;
    Some(Pane {
        workspace_id: format!("{session_id}@{started}"),
        session_id: session_id.into(),
        reference: session_id.into(),
        server: server.into(),
        socket: String::new(),
        name: if kept { kept_name } else { session_name }.into(),
        was: Some(was.to_string()).filter(|w| !w.is_empty()),
        window_name: window_name.into(),
        window_id: window_id.into(),
        window_layout: layout.into(),
        pane_id: pane_id.into(),
        pid: pid.parse().ok()?,
        cwd: cwd.into(),
    })
}

/// `value` for a tmux argument that tmux expands as a format (`-s`, `-c`, `-n`): `#` doubled, so
/// `#(…)` in a saved name or folder is never run as a command.
fn literal(value: &str) -> String {
    value.replace('#', "##")
}

/// tmux turns `.` and `:` in session names into `_`; the real name goes in `NAME_OPTION`.
fn session_name(name: &str) -> String {
    name.replace(['.', ':'], "_")
}

/// tmux's `window_layout`: a checksum and sizes in `{}`/`[]` groups, or (tmux 3.8) the same as
/// JSON. Nothing else reaches `select-layout`: no `#`, spaces or control characters.
fn is_layout(layout: &str) -> bool {
    !layout.is_empty()
        && layout.len() <= 16_384
        && layout.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, ',' | '{' | '}' | '[' | ']' | '"' | ':' | '%' | '-' | '.')
        })
}

/// A command with a control character is never typed into a pane.
fn check_command(tab: &LaunchTab) -> Result<()> {
    match &tab.command {
        Some(c) if c.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}') => Err(failure(
            Exit::Error,
            format!("not running the command of tab '{}': it has control characters", tab.title),
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::SystemTime;

    use super::super::procs::{Found, Server};
    use super::*;
    use crate::testing::A;

    /// tmux answering `list-panes` with `panes` (or "no server running" when None), with sessions
    /// named `taken` open, logging calls (each must start with `-u`, which the log leaves out).
    /// `others`: what the servers on other sockets answer.
    struct FakeTmux {
        panes: Option<String>,
        others: HashMap<String, String>,
        taken: Vec<String>,
        /// The process a server with no session gives, by socket.
        pids: HashMap<String, u32>,
        calls: RefCell<Vec<Vec<String>>>,
    }

    fn reads(command: &str) -> bool {
        ["list-panes", "display-message", "has-session"].contains(&command)
    }

    impl Runner for FakeTmux {
        fn run_timeout(&self, program: &str, args: &[String], _: std::time::Duration) -> Result<Output> {
            assert!(args[1] != "-S" || !reads(&args[3]), "reading needs no environment: {args:?}");
            self.run(program, args)
        }

        fn run_bare(&self, program: &str, args: &[String], _: std::time::Duration) -> Result<Output> {
            assert!(args[1] == "-S" && reads(&args[3]), "{args:?}");
            self.run(program, args)
        }

        fn run(&self, _program: &str, args: &[String]) -> Result<Output> {
            assert_eq!(args[0], "-u", "every tmux call writes UTF-8 whatever the locale");
            let args = &args[1..];
            self.calls.borrow_mut().push(args.to_vec());
            let (panes, socket, args) = match args {
                [flag, socket, rest @ ..] if flag == "-S" => (self.others.get(socket.as_str()), socket.as_str(), rest),
                _ => (self.panes.as_ref(), DEFAULT.1, args),
            };
            if args[0] == "has-session" {
                let open = self.taken.iter().any(|n| args[2] == format!("={n}"));
                return Ok(Output { success: open, ..Default::default() });
            }
            let ok = |s: &str| Ok(Output { success: true, stdout: s.into(), stderr: String::new() });
            match args[0].as_str() {
                "list-panes" => match panes {
                    Some(p) if p == "no current target" || p.starts_with("error: ") => {
                        Ok(Output { success: false, stdout: String::new(), stderr: p.clone() })
                    }
                    Some(p) => ok(p),
                    None => Ok(Output {
                        success: false,
                        stdout: String::new(),
                        stderr: "no server running on /tmp/x".into(),
                    }),
                },
                "display-message" => ok(&self.pids.get(socket).map(|p| format!("{p}\n")).unwrap_or_default()),
                "new-session" => ok("$7 @20\n"),
                "new-window" => ok("@21\n"),
                "split-window" => ok("%30\n"),
                _ => ok(""),
            }
        }
    }

    #[derive(Default)]
    struct FakeProcs {
        procs: Vec<Proc>,
        argv: HashMap<u32, Vec<String>>,
        servers: Vec<Server>,
        /// Servers can't be looked for (`lsof` failed).
        blind: bool,
        /// `ps` fails.
        no_table: bool,
        hidden: Vec<u32>,
        /// Servers gone at the second search, hidden ones too.
        ends: Vec<u32>,
        searched: std::cell::Cell<bool>,
    }

    impl Processes for FakeProcs {
        fn list(&self) -> Result<Vec<Proc>> {
            if self.no_table {
                bail!("`ps` failed")
            }
            Ok(self.procs.clone())
        }
        fn argv(&self, pid: u32) -> Option<Vec<String>> {
            self.argv.get(&pid).cloned()
        }
        fn tmux_servers(&self) -> Result<Found> {
            if self.blind {
                bail!("`lsof` failed")
            }
            let (mut servers, mut hidden) = (self.servers.clone(), self.hidden.clone());
            if self.searched.replace(true) {
                servers.retain(|s| !self.ends.contains(&s.pid));
                hidden.retain(|pid| !self.ends.contains(pid));
            }
            Ok(Found { servers, hidden })
        }
    }

    /// A `list-panes` line of a server started at 1700; a kept name is kept for tmux name `name`.
    /// Panes with the same window name share a window (`@<window>`).
    fn line(session: &str, name: &str, kept: &str, window: &str, pane: &str, pid: u32, cwd: &str) -> String {
        let kept_as = if kept.is_empty() { "" } else { name };
        let (id, layout) = (format!("@{window}"), format!("{LAYOUT}-{window}"));
        let fields = [
            "1700",
            session,
            name,
            kept,
            kept_as,
            "",
            window,
            pane,
            &pid.to_string(),
            cwd,
            &id,
            &layout,
            &DEFAULT.0.to_string(),
        ];
        fields.join(&SEP.to_string())
    }

    /// The default server's process and socket.
    const DEFAULT: (u32, &str) = (50, "/tmp/tmux-501/default");

    /// `line`s of another server: the same, from process `pid`.
    fn from_server(pid: u32, lines: &[String]) -> String {
        let default = format!("{SEP}{}", DEFAULT.0);
        lines.iter().map(|l| format!("{}{SEP}{pid}", l.strip_suffix(&default).unwrap())).collect::<Vec<_>>().join("\n")
    }

    /// The file system's answers: a server everywhere, but none in `/gone`, `/deleted` and `/run/dead`,
    /// another user's in `/evil`, and a container's in `/c…`.
    fn checks() -> Sockets {
        let check = |s: &str| match s {
            s if s.starts_with("/gone/") => Err("its folder is gone".to_string()),
            s if s.starts_with("/deleted/") => Ok(At::Nothing),
            s if s.starts_with("/evil/") || !s.starts_with('/') || s.contains(char::is_control) => {
                Err("not safe".to_string())
            }
            s if s.starts_with("/c") => Ok(At::Unread("in a container")),
            s if s.starts_with("/run/dead/") => Ok(At::Socket),
            _ => Ok(At::Server),
        };
        let prepare = |s: &str| (checks().check)(s)?.startable();
        Sockets {
            resolve: |s| s.replace("/link/", "/run/"),
            check,
            prepare,
            elsewhere: |s, _| s.starts_with("/c").then_some(99),
        }
    }

    fn servers(list: &[(u32, &str)]) -> Vec<Server> {
        list.iter().map(|&(pid, socket)| Server { pid, socket: socket.into() }).collect()
    }

    const LAYOUT: &str = "b25d,80x24,0,0{40x24,0,0,1,39x24,41,0,2}";

    /// Processes (pid, ppid, argv), all started at the epoch.
    fn procs(list: &[(u32, u32, &[&str])]) -> FakeProcs {
        FakeProcs {
            procs: list.iter().map(|&(pid, ppid, _)| Proc { pid, ppid, started: SystemTime::UNIX_EPOCH }).collect(),
            argv: list.iter().map(|&(pid, _, argv)| (pid, argv.iter().map(|a| a.to_string()).collect())).collect(),
            ..Default::default()
        }
    }

    fn tmux(panes: &[String], procs: FakeProcs) -> Tmux<FakeTmux, FakeProcs> {
        let runner = FakeTmux {
            panes: Some(panes.join("\n")),
            others: HashMap::new(),
            taken: vec![],
            pids: HashMap::new(),
            calls: RefCell::default(),
        };
        Tmux {
            runner,
            program: "tmux".into(),
            procs,
            default_socket: DEFAULT.1.into(),
            current_socket: DEFAULT.1.into(),
            only_current: false,
            sockets: checks(),
        }
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn sessions_are_workspaces_and_panes_are_tabs() {
        let t = tmux(
            &[
                line("$1", "api", "", "server", "%1", 100, "/w/api"),
                line("$1", "api", "", "logs", "%2", 101, "/w/api/logs"),
                line("$2", "my_app", "my.app", "edit", "%3", 102, "/w/app"),
            ],
            FakeProcs::default(),
        );
        let open = t.read_open_state().unwrap();
        assert!(open.live);
        let names: Vec<_> = open.workspaces.iter().map(|w| (w.name.as_str(), w.tabs.len())).collect();
        assert_eq!(names, [("api", 2), ("my.app", 1)]);
        let tab = &open.workspaces[0].tabs[1];
        assert_eq!(
            (tab.title.as_str(), tab.cwd.as_str(), tab.reference.as_deref()),
            ("logs", "/w/api/logs", Some("%2"))
        );
        assert_eq!(open.workspaces[0].reference.as_deref(), Some("$1@/tmp/tmux-501/default"));
    }

    #[test]
    fn panes_in_one_window_are_grouped_with_its_layout() {
        let t = tmux(
            &[
                line("$1", "api", "", "edit", "%1", 100, "/w/api"),
                line("$1", "api", "", "edit", "%2", 101, "/w/api"),
                line("$1", "api", "", "logs", "%3", 102, "/w/logs"),
                line("$2", "web", "", "edit", "%4", 103, "/w/web"),
            ],
            FakeProcs::default(),
        );
        let open = t.read_open_state().unwrap();
        let windows = |w: usize| -> Vec<(usize, String)> {
            open.workspaces[w].windows.iter().map(|x| (x.tabs, x.layout.clone())).collect()
        };
        assert_eq!(windows(0), [(2, format!("{LAYOUT}-edit")), (1, format!("{LAYOUT}-logs"))]);
        assert_eq!(windows(1), [(1, format!("{LAYOUT}-edit"))], "another session's window of the same name");
    }

    #[test]
    fn split_tabs_open_as_panes_and_their_window_takes_the_layout() {
        let t = tmux(&[], FakeProcs::default());
        let tab = |title: &str, split: bool, layout: Option<&str>| LaunchTab {
            split,
            layout: layout.map(str::to_string),
            title: title.into(),
            cwd: "/w/b".into(),
            command: Some("make".into()),
        };
        let tabs = [
            tab("edit", false, None),
            tab("edit", true, None),
            tab("edit", true, Some(LAYOUT)),
            tab("logs", false, None),
        ];
        t.create_workspace("w", "/w", None, None, &tabs).unwrap();
        let calls = t.runner.calls.borrow();
        let at =
            |c: &[&str]| calls.iter().position(|x| x == &strings(c)).unwrap_or_else(|| panic!("{c:?} in {calls:?}"));
        let split = at(&["split-window", "-d", "-P", "-F", "#{pane_id}", "-t", "@20", "-c", "/w/b"]);
        let typed = at(&["send-keys", "-t", "%30", "-l", "--", "make"]);
        at(&["split-window", "-d", "-P", "-F", "#{pane_id}", "-t", "%30", "-c", "/w/b"]);
        assert!(at(&["select-layout", "-t", "@20", "tiled"]) < at(&["send-keys", "-t", "%30", "-l", "--", "make"]));
        let arranged = at(&["select-layout", "-t", "@20", LAYOUT]);
        let logs = calls.iter().position(|c| c[0] == "new-window").unwrap();
        assert!(split < typed && typed < arranged && arranged < logs, "{calls:?}");
    }

    #[test]
    fn a_layout_not_in_tmux_form_is_never_passed() {
        let t = tmux(&[], FakeProcs::default());
        for hostile in ["#(touch /tmp/x)", "a;b", "80x24 0", ""] {
            let tabs = [
                LaunchTab { split: false, layout: None, title: "a".into(), cwd: "/w".into(), command: None },
                LaunchTab {
                    split: true,
                    layout: Some(hostile.into()),
                    title: "a".into(),
                    cwd: "/w".into(),
                    command: None,
                },
            ];
            t.create_workspace("w", "/w", None, None, &tabs).unwrap();
        }
        // Only the spreading between splits; no saved layout reaches tmux.
        assert!(t.runner.calls.borrow().iter().filter(|c| c[0] == "select-layout").all(|c| c[3] == "tiled"));
        let json = r#"{"V":2,"L":{"t":"h","w":160,"h":48,"x":0,"y":0,"c":[{"t":"p","w":80,"I":"%0"}]}}"#;
        assert!(is_layout(LAYOUT) && is_layout(json), "both forms tmux prints");
    }

    #[test]
    fn panes_from_a_tmux_that_escapes_the_separator_are_read() {
        // tmux 3.4 prints the 0x1f separator as `\037`.
        let escaped = line("$1", "api", "", "server", "%1", 100, "/w/api").replace(SEP, "\\037");
        let open = tmux(&[escaped], FakeProcs::default()).read_open_state().unwrap();
        let tab = &open.workspaces[0].tabs[0];
        assert_eq!(
            (open.workspaces[0].name.as_str(), tab.title.as_str(), tab.cwd.as_str()),
            ("api", "server", "/w/api")
        );
    }

    #[test]
    fn no_server_is_nothing_open() {
        let mut t = tmux(&[], FakeProcs::default());
        t.runner.panes = None;
        let open = t.read_open_state().unwrap();
        assert!(open.workspaces.is_empty() && !open.live);
    }

    const PIPE: &str = "/run/pipe/s.sock";

    /// The default server with session `main`, and one at `PIPE` (process 60) with session `job`.
    fn two_servers() -> Tmux<FakeTmux, FakeProcs> {
        let mut t = tmux(&[line("$0", "main", "", "a", "%0", 100, "/w")], FakeProcs::default());
        t.procs.servers = servers(&[DEFAULT, (60, PIPE)]);
        let job = line("$0", "job", "", "a", "%0", 200, "/w/job");
        t.runner.others.insert(PIPE.into(), from_server(60, &[job]));
        t
    }

    type Row<'a> = (&'a str, &'a str, Option<&'a str>, Option<&'a str>);
    fn rows(open: &OpenState) -> Vec<Row<'_>> {
        open.workspaces
            .iter()
            .map(|w| (w.name.as_str(), w.id.as_str(), w.reference.as_deref(), w.tmux_socket.as_deref()))
            .collect()
    }

    #[test]
    fn sessions_on_other_sockets_are_read_with_their_server() {
        let open = two_servers().read_open_state().unwrap();
        assert_eq!(open.warnings, []);
        // Both are session `$0` of a server started in the same second: their IDs still differ.
        assert_eq!(
            rows(&open),
            [
                ("main", "$0@1700", Some("$0@/tmp/tmux-501/default"), Some(DEFAULT.1)),
                ("job", "$0@1700.60", Some("$0@/run/pipe/s.sock"), Some(PIPE)),
            ]
        );
    }

    #[test]
    fn with_no_default_server_the_others_are_still_open() {
        let mut t = two_servers();
        t.runner.panes = None;
        t.procs.servers = servers(&[(60, PIPE)]);
        let open = t.read_open_state().unwrap();
        assert!(open.live);
        assert_eq!(rows(&open), [("job", "$0@1700.60", Some("$0@/run/pipe/s.sock"), Some(PIPE))]);
    }

    /// The same sessions get the same order, IDs and sockets wherever sessionsnap runs, so a save from
    /// inside the other server is not a change.
    #[test]
    fn inside_another_server_both_are_told_apart_the_same_way() {
        let mut t = two_servers();
        let main = t.runner.panes.replace(t.runner.others.remove(PIPE).unwrap()).unwrap();
        t.runner.others.insert(DEFAULT.1.into(), main);
        t.current_socket = PIPE.into();
        assert_eq!(
            rows(&t.read_open_state().unwrap()),
            [
                ("main", "$0@1700", Some("$0@/tmp/tmux-501/default"), Some(DEFAULT.1)),
                ("job", "$0@1700.60", Some("$0@/run/pipe/s.sock"), Some(PIPE)),
            ]
        );
    }

    fn messages(open: &OpenState) -> Vec<&str> {
        open.warnings.iter().map(|w| w.message.as_str()).collect()
    }

    #[test]
    fn a_server_that_cannot_be_read_is_left_out_with_a_warning() {
        let mut t = two_servers();
        t.procs.servers.extend(servers(&[(70, "/silent/s"), (71, "/gone/s"), (72, "/deleted/s"), (73, "/evil/s")]));
        t.runner.others.insert("/evil/s".into(), t.runner.others[PIPE].clone());
        let open = t.read_open_state().unwrap();
        assert_eq!(open.workspaces.len(), 2);
        let left_out = |what: &str| format!("left out the tmux sessions of the server at {what}");
        assert_eq!(
            messages(&open),
            [
                left_out(
                    "/silent/s (process 70): it runs, but its socket doesn't answer; `kill -USR1` its process and it makes a new one"
                ),
                left_out("/gone/s (process 71): its folder is gone"),
                left_out(
                    "/deleted/s (process 72): its socket was deleted; `kill -USR1` its process and it makes a new one"
                ),
                left_out("/evil/s (process 73): not safe"),
            ]
        );
        assert_eq!(open.servers.unreadable, ["/silent/s", "/gone/s", "/deleted/s", "/evil/s"]);
        assert_eq!(open.servers.current.as_deref(), Some(DEFAULT.1));
        // Only checked, never connected to: a client gives a server its whole environment.
        assert!(!t.runner.calls.borrow().iter().any(|c| c[1] == "/evil/s" || c[1] == "/deleted/s"));
    }

    #[test]
    fn a_server_reached_twice_is_read_once() {
        let mut t = two_servers();
        // Its socket's folder is a link, and it holds another program's socket too.
        t.procs.servers = servers(&[DEFAULT, (60, "/a/other"), (60, "/link/pipe/s.sock")]);
        let open = t.read_open_state().unwrap();
        assert_eq!((rows(&open).len(), messages(&open), open.servers.unreadable.len()), (2, vec![], 0));
        assert_eq!(open.workspaces[1].tmux_socket.as_deref(), Some(PIPE), "by its real folder");
    }

    #[test]
    fn a_server_whose_socket_another_took_is_named() {
        let mut t = two_servers();
        t.procs.servers.push(Server { pid: 61, socket: PIPE.into() });
        let open = t.read_open_state().unwrap();
        assert_eq!(open.workspaces.len(), 2);
        let why = "(process 61): another tmux server took its socket";
        assert_eq!(messages(&open), [format!("left out the tmux sessions of the server at {PIPE} {why}")]);
        assert!(open.servers.unreadable.is_empty(), "what is at that path was read");
        assert_eq!(open.servers.unread, [Unread { pid: 61, started: 0, sockets: vec![PIPE.into()] }]);
    }

    /// `pid`, started at 1700, a child of `ppid`, running `argv`.
    fn started(t: &mut Tmux<FakeTmux, FakeProcs>, pid: u32, ppid: u32, argv: &[&str]) {
        t.procs.procs.push(Proc { pid, ppid, started: UNIX_EPOCH + std::time::Duration::from_secs(1700) });
        t.procs.argv.insert(pid, strings(argv));
    }

    #[test]
    fn what_runs_on_a_server_that_was_not_read_is_still_seen() {
        let programs = |t: &Tmux<FakeTmux, FakeProcs>| -> Vec<String> {
            t.read_open_state().unwrap().servers.processes.into_iter().map(|p| p.argv[0].clone()).collect()
        };
        let mut t = two_servers();
        started(&mut t, 60, 1, &["tmux"]);
        started(&mut t, 200, 60, &["claude"]);
        assert!(programs(&t).is_empty(), "read: its sessions say what runs");
        // Its socket taken by a newer server.
        t.procs.servers.push(Server { pid: 61, socket: PIPE.into() });
        started(&mut t, 61, 1, &["tmux"]);
        started(&mut t, 201, 61, &["zsh"]);
        started(&mut t, 202, 201, &["codex"]);
        assert_eq!(programs(&t), ["tmux", "zsh", "codex"]);
        // Every tab of it counts, however many: an agent past a tab's own limit is as open.
        (300..340).for_each(|pid| started(&mut t, pid, 61, &["zsh"]));
        assert_eq!(programs(&t).len(), 43);
        assert_eq!(
            t.read_open_state().unwrap().servers.unread,
            [Unread { pid: 61, started: 1700, sockets: vec![PIPE.into()] }]
        );
        // Its sessions unreadable, and no other server read.
        let mut t = two_servers();
        t.runner.panes = None;
        t.runner.others.clear();
        started(&mut t, 60, 1, &["tmux"]);
        started(&mut t, 200, 60, &["claude"]);
        assert_eq!(programs(&t), ["tmux", "claude"]);
    }

    #[test]
    fn a_server_with_no_session_is_not_a_problem() {
        let mut t = two_servers();
        t.runner.others.insert(PIPE.into(), "no current target".into());
        let open = t.read_open_state().unwrap();
        assert_eq!((rows(&open).len(), messages(&open)), (1, vec![]));
        t.runner.panes = Some("no current target".into());
        let open = t.read_open_state().unwrap();
        assert_eq!((rows(&open).len(), messages(&open)), (0, vec![]));
        assert!(!t.has_sessions(true));
    }

    #[test]
    fn sessions_with_one_name_on_two_servers_are_numbered_from_the_current_one() {
        let mut t = two_servers();
        let main = line("$0", "main", "", "a", "%0", 200, "/w/job");
        t.runner.others.insert(PIPE.into(), from_server(60, &[main]));
        let names = |t: &Tmux<FakeTmux, FakeProcs>| -> Vec<(String, Option<String>)> {
            t.read_open_state().unwrap().workspaces.into_iter().map(|w| (w.name, w.tmux_name)).collect()
        };
        let (plain, numbered) = (("main".to_string(), None), ("main (2)".to_string(), Some("main".to_string())));
        assert_eq!(names(&t), [plain.clone(), numbered.clone()]);
        let own = t.runner.panes.replace(t.runner.others.remove(PIPE).unwrap()).unwrap();
        t.runner.others.insert(DEFAULT.1.into(), own);
        t.current_socket = PIPE.into();
        assert_eq!(names(&t), [numbered, plain], "inside the other server, its session has the name");
    }

    #[test]
    fn only_the_current_server_is_read_when_asked() {
        let mut t = two_servers();
        t.only_current = true;
        started(&mut t, 200, 60, &["claude"]);
        started(&mut t, 60, 1, &["tmux"]);
        let open = t.read_open_state().unwrap();
        assert_eq!((rows(&open).len(), messages(&open)), (1, vec![]));
        assert_eq!(open.servers.not_asked, [PIPE], "it runs: what it has isn't closed");
        assert_eq!((open.servers.unreadable.len(), open.servers.processes.len()), (0, 2));
        assert!(!t.runner.calls.borrow().iter().any(|c| c.contains(&PIPE.to_string())), "never asked");
        assert!(open.servers.current_runs && !open.servers.unknown);
    }

    /// Left out are the others; the current one failing is as bad as without it.
    #[test]
    fn asked_for_alone_the_current_server_is_still_missed() {
        let mut t = two_servers();
        t.only_current = true;
        t.runner.panes = None;
        t.current_socket = "/deleted/s".into();
        t.procs.servers = servers(&[(50, "/deleted/s"), (60, PIPE)]);
        started(&mut t, 50, 1, &["tmux"]);
        let open = t.read_open_state().unwrap();
        assert_eq!(open.servers.unreadable, ["/deleted/s"]);
        assert_eq!(open.servers.unread[0].pid, 50);
        assert!(messages(&open)[0].contains("/deleted/s (process 50): its socket was deleted"));
        assert_eq!(open.servers.not_asked, [PIPE]);
    }

    #[test]
    fn a_server_the_search_misses_is_asked_at_its_saved_socket() {
        let mut t = two_servers();
        started(&mut t, 200, 60, &["sh"]);
        t.procs.servers = servers(&[DEFAULT]);
        assert_eq!(rows(&t.read_open_state().unwrap()).len(), 1);
        t.runner.others.insert("/evil/s".into(), t.runner.others[PIPE].clone());
        let saved = ["/link/pipe/s.sock", DEFAULT.1, "/evil/s", "/deleted/s", "/run/dead/s", "rel"].map(String::from);
        t.runner.calls.borrow_mut().clear();
        let open = t.read_open_state_at(&saved).unwrap();
        assert_eq!(rows(&open)[1], ("job", "$0@1700.60", Some("$0@/run/pipe/s.sock"), Some(PIPE)));
        assert_eq!((open.workspaces.len(), messages(&open)), (2, vec![]), "a dead one is just closed");
        let asked: Vec<String> =
            t.runner.calls.borrow().iter().filter(|c| c[0] == "-S").map(|c| c[1].clone()).collect();
        assert_eq!(asked, [PIPE], "only a server, and one that is safe to ask");
        // Left out by choice: not asked, but it runs.
        t.only_current = true;
        let open = t.read_open_state_at(&saved).unwrap();
        assert_eq!((rows(&open).len(), open.servers.not_asked), (1, vec![PIPE.to_string()]));
    }

    #[test]
    fn a_server_whose_link_moved_is_read_at_its_saved_socket() {
        let mut t = two_servers();
        // `/srv/current` pointed at r1 when it started, and at r2, with no socket, now.
        t.procs.servers = servers(&[DEFAULT, (60, "/deleted/r2/s")]);
        let open = t.read_open_state().unwrap();
        assert_eq!((open.servers.unread.len(), messages(&open).len()), (1, 1));
        let open = t.read_open_state_at(&[PIPE.into()]).unwrap();
        assert_eq!((rows(&open).len(), messages(&open), open.servers.unread.len()), (2, vec![], 0));
        assert!(open.servers.unreadable.is_empty());
    }

    #[test]
    fn a_server_with_no_session_that_took_a_socket_hides_no_one() {
        // By another server on its path, or on the default one.
        for (socket, own) in [(PIPE, false), (DEFAULT.1, true)] {
            let mut t = two_servers();
            t.procs.servers = servers(&[(50, DEFAULT.1), (60, PIPE), (90, socket)]);
            let empty = "no current target".to_string();
            if own {
                t.runner.panes = Some(empty)
            } else {
                drop(t.runner.others.insert(PIPE.into(), empty))
            }
            t.runner.pids.insert(socket.into(), 90);
            let open = t.read_open_state().unwrap();
            let old = if own { 50 } else { 60 };
            assert_eq!(open.servers.unread.iter().map(|u| u.pid).collect::<Vec<_>>(), [old], "{socket}");
            assert!(messages(&open)[0].contains("another tmux server took its socket"));
        }
    }

    /// Two containers from one image, sharing folders with this machine.
    #[test]
    fn a_server_in_a_container_is_never_connected_to() {
        let mut t = two_servers();
        t.procs.servers = servers(&[DEFAULT, (60, "/c1/s")]);
        started(&mut t, 60, 1, &["tmux"]);
        started(&mut t, 61, 60, &["codex"]);
        let saved = ["/c1/s".to_string(), "/c2/s".to_string()];
        let open = t.read_open_state_at(&saved).unwrap();
        assert_eq!(rows(&open).len(), 1);
        assert!(!t.runner.calls.borrow().iter().any(|c| c[1].starts_with("/c")), "it would get the environment");
        assert_eq!(open.servers.unreadable, ["/c2/s", "/c1/s"], "found or only saved, it runs");
        assert_eq!(messages(&open).len(), 2);
        let seen: Vec<_> = open.servers.processes.iter().map(|p| p.argv[0].as_str()).collect();
        assert_eq!(seen, ["tmux", "codex"], "what runs there is still open");
        // Nor by a restore, or a tab added after the plan.
        assert!(matches!(t.reopen_on("/c2/s"), Reopen::Moved { .. }));
        let tab = LaunchTab { split: false, layout: None, title: "a".into(), cwd: "/w".into(), command: None };
        assert!(
            t.create_workspace("w", "/w", Some("/c2/s"), None, &[]).is_err() && t.add_tab("$1@/c2/s", &tab).is_err()
        );
        assert!(t.add_tab("$1@/run/dead/s", &tab).is_err(), "no server to add to");
        assert!(!t.runner.calls.borrow().iter().any(|c| c[1].starts_with("/c") || c[1] == "/run/dead/s"));
    }

    /// `$TMUX` handed into a container: plain `tmux` reaches a server whose process IDs are others' there.
    #[test]
    fn the_current_servers_ids_mean_nothing_from_another_container() {
        let mut t = two_servers();
        t.current_socket = "/c1/s".into();
        t.runner.panes = Some(from_server(60, &[line("$0", "main", "", "a", "%0", 7, "/w")]));
        started(&mut t, 7, 60, &["claude", "--resume", "mine"]);
        started(&mut t, 200, 60, &["sh"]);
        t.procs.servers = servers(&[(60, PIPE)]);
        let open = t.read_open_state().unwrap();
        assert_eq!(rows(&open).iter().map(|r| r.0).collect::<Vec<_>>(), ["main", "job"], "not one server");
        assert_eq!(open.workspaces[0].tabs[0].processes.len(), 0, "another process has that ID");
        assert_eq!(open.workspaces[1].tabs[0].processes.len(), 1);
        assert_eq!(open.servers.unseen, ["/c1/s"]);
        assert!(messages(&open)[0].contains("another container"));
        // Its own process, seen from here, is no other server that lost its socket.
        t.procs.servers = servers(&[(60, PIPE), (99, "/c1/s")]);
        started(&mut t, 99, 1, &["tmux"]);
        let open = t.read_open_state().unwrap();
        assert_eq!((rows(&open).len(), messages(&open).len()), (2, 1), "{:?}", messages(&open));
        assert!(open.servers.unreadable.is_empty() && open.servers.unread.is_empty());
        assert_eq!(open.servers.processes.len(), 1, "what runs there is seen");
        t.procs.servers = servers(&[(60, PIPE), (98, "/c1/s")]);
        assert!(messages(&t.read_open_state().unwrap())[0].ends_with("took its socket"), "another one did");
    }

    #[test]
    fn a_server_that_ends_while_the_rest_are_read_is_not_left_out() {
        let mut t = two_servers();
        t.runner.others.clear();
        assert_eq!(t.read_open_state().unwrap().servers.unreadable, [PIPE]);
        t.procs.ends = vec![60];
        t.procs.searched.set(false);
        let open = t.read_open_state().unwrap();
        assert_eq!((rows(&open).len(), messages(&open)), (1, vec![]));
        assert!(open.servers.unreadable.is_empty());
        // One whose open files can't be read.
        t.procs.servers = servers(&[DEFAULT]);
        t.procs.hidden = vec![60];
        t.procs.searched.set(false);
        let open = t.read_open_state().unwrap();
        assert_eq!((open.servers.unread, open.warnings), (vec![], vec![]));
    }

    #[test]
    fn without_a_process_table_every_servers_agents_are_unseen() {
        let mut t = two_servers();
        t.procs.no_table = true;
        let open = t.read_open_state().unwrap();
        assert_eq!(rows(&open).len(), 2);
        assert_eq!(open.servers.unseen, [PIPE, DEFAULT.1]);
        assert!(messages(&open)[0].contains("no agent tabs were found"));
    }

    #[test]
    fn a_saved_server_that_fails_is_left_out() {
        let mut t = two_servers();
        t.procs.servers = servers(&[DEFAULT]);
        t.runner.others.insert(PIPE.into(), "error: it hangs".into());
        let open = t.read_open_state_at(&[PIPE.into()]).unwrap();
        assert_eq!(open.servers.unreadable, [PIPE]);
        assert!(messages(&open)[0].ends_with("it hangs"), "{:?}", messages(&open));
    }

    #[test]
    fn a_server_answers_on_any_of_its_sockets_and_is_read_once() {
        let mut t = two_servers();
        t.procs.servers = servers(&[DEFAULT, (60, "/deleted/s"), (60, PIPE)]);
        let open = t.read_open_state().unwrap();
        assert_eq!((rows(&open).len(), messages(&open)), (2, vec![]));
        // The same one at a second path, saved before.
        t.runner.others.insert("/run/z/s".into(), t.runner.others[PIPE].clone());
        assert_eq!(rows(&t.read_open_state_at(&["/run/z/s".into()]).unwrap()).len(), 2);
    }

    #[test]
    fn a_server_whose_sockets_are_hidden_is_named() {
        let mut t = two_servers();
        t.procs.hidden = vec![80];
        started(&mut t, 80, 1, &["tmux"]);
        started(&mut t, 81, 80, &["claude"]);
        let open = t.read_open_state().unwrap();
        assert_eq!(
            messages(&open),
            ["left out the tmux sessions of the server with process 80: its sockets can't be read"]
        );
        assert_eq!(open.servers.processes.len(), 2);
        assert_eq!(open.servers.unread, [Unread { pid: 80, started: 1700, sockets: vec![] }], "what it had is held");
        // The current one, or one read at a socket saved before.
        t.procs.hidden = vec![DEFAULT.0, 60];
        t.procs.servers = servers(&[]);
        let open = t.read_open_state_at(&[PIPE.into()]).unwrap();
        assert_eq!((rows(&open).len(), messages(&open)), (2, vec![]));
    }

    /// Servers that say `-L x`, or nothing, may be on any socket of that name.
    #[test]
    fn a_guessed_socket_is_a_servers_only_when_it_answers_there() {
        let mut t = two_servers();
        t.procs.hidden = vec![DEFAULT.0, 60];
        t.procs.servers = servers(&[DEFAULT, (DEFAULT.0, PIPE), (60, DEFAULT.1), (60, PIPE)]);
        let open = t.read_open_state().unwrap();
        assert_eq!((rows(&open).len(), messages(&open)), (2, vec![]));
        assert!(open.servers.unread.is_empty() && open.servers.unreadable.is_empty());
        // Its own socket is gone: the default server's isn't taken for it.
        t.procs.servers = servers(&[DEFAULT, (60, DEFAULT.1)]);
        let open = t.read_open_state().unwrap();
        assert_eq!(rows(&open).len(), 1);
        assert_eq!(open.servers.unread, [Unread { pid: 60, started: 0, sockets: vec![] }]);
        assert!(open.servers.unreadable.is_empty());
        assert!(messages(&open)[0].ends_with("process 60: its sockets can't be read"), "{:?}", messages(&open));
        // No server answers at the one it may be on: that says nothing of what was there.
        t.procs.servers = servers(&[DEFAULT, (60, "/run/dead/s")]);
        t.procs.argv.insert(60, strings(&["tmux", "-S", "/run/dead/s"]));
        let open = t.read_open_state_at(&["/run/dead/s".into()]).unwrap();
        assert_eq!(open.servers.unread, [Unread { pid: 60, started: 0, sockets: vec!["/run/dead/s".into()] }]);
        assert_eq!(open.servers.unreadable, Vec::<String>::new());
        assert_eq!(open.servers.starts, [(DEFAULT.1.to_string(), 1700)]);
        // One of that name that can't be read may be it, or not.
        t.procs.servers = servers(&[DEFAULT, (60, "/c/tmux-501/default")]);
        t.procs.argv.insert(60, strings(&["tmux", "-S", DEFAULT.1]));
        let open = t.read_open_state().unwrap();
        assert_eq!(open.servers.unread, [Unread { pid: 60, started: 0, sockets: vec![DEFAULT.1.into()] }]);
        assert_eq!(open.servers.unreadable, ["/c/tmux-501/default"]);
        t.only_current = true;
        assert!(messages(&t.read_open_state().unwrap()).is_empty());
        t.procs.servers = servers(&[DEFAULT, (60, PIPE)]);
        let open = t.read_open_state().unwrap();
        assert_eq!(open.servers.unread.len(), 1, "it may be on another socket than the one guessed");
        assert!(messages(&open).is_empty() && open.servers.not_asked == [PIPE]);
    }

    #[test]
    fn servers_that_cannot_be_looked_for_are_not_taken_for_closed() {
        let mut t = two_servers();
        started(&mut t, 100, DEFAULT.0, &["sh"]);
        t.procs.blind = true;
        let open = t.read_open_state().unwrap();
        assert!(open.servers.unknown);
        assert_eq!(rows(&open).len(), 1);
        assert_eq!(messages(&open), ["could not look for tmux servers on other sockets: `lsof` failed"]);
    }

    #[test]
    fn a_name_taken_on_the_server_is_numbered_in_full() {
        let mut t = two_servers();
        t.runner.taken = vec!["a_b".into()];
        let mut kept = |open: &str, whole: &str| {
            t.runner.panes = Some(line("$0", "a_b", open, "a", "%0", 100, "/w"));
            t.runner.calls.borrow_mut().clear();
            t.create_workspace(whole, "/w", None, None, &[]).unwrap();
            let calls = t.runner.calls.borrow();
            calls.iter().find(|c| c.contains(&NAME_OPTION.to_string()) && c[0] == "set-option").unwrap()[4].clone()
        };
        assert_eq!(kept("a:b", "a:b"), "a:b-2", "else both read back as `a:b`");
        assert_eq!(kept("a.b", "a:b"), "a:b", "only tmux has them alike: found by its name next time");
        assert_eq!(kept("", "a_b"), "a_b-2");
    }

    #[test]
    fn any_servers_sessions_count_only_when_asked() {
        let mut t = two_servers();
        t.runner.panes = None;
        assert!(t.has_sessions(true) && !t.has_sessions(false));
        t.only_current = true;
        assert!(!t.has_sessions(true));
        t.only_current = false;
        t.procs.servers = servers(&[(60, "/evil/s")]);
        assert!(t.has_sessions(true), "it runs, and only tmux can say why it can't be read");
        t.procs.servers.clear();
        assert!(!t.has_sessions(true));
    }

    #[test]
    fn a_workspace_reopens_on_its_socket_or_says_why_not() {
        let t = two_servers();
        assert_eq!(t.reopen_on("/link/pipe/s.sock"), Reopen::On(PIPE.into()));
        assert_eq!(t.reopen_on(DEFAULT.1), Reopen::On(DEFAULT.1.into()));
        let moved = Reopen::Moved { default: DEFAULT.1.into(), why: "not safe".into() };
        assert_eq!(t.reopen_on("/evil/s"), moved);
    }

    #[test]
    fn from_inside_another_server_the_default_one_is_named() {
        let mut t = two_servers();
        t.current_socket = PIPE.into();
        t.create_workspace("w", "/w", Some(DEFAULT.1), None, &[]).unwrap();
        assert!(t.runner.calls.borrow().iter().all(|c| c[..2] == ["-S", DEFAULT.1]));
        t.runner.calls.borrow_mut().clear();
        t.create_workspace("w", "/w", Some(PIPE), None, &[]).unwrap();
        assert!(t.runner.calls.borrow().iter().all(|c| c[0] != "-S"), "plain tmux is that server");
    }

    #[test]
    fn a_session_opens_on_its_own_server() {
        let t = two_servers();
        let tab = |split| LaunchTab {
            split,
            layout: split.then(|| LAYOUT.to_string()),
            title: "a".into(),
            cwd: "/w".into(),
            command: Some("make".into()),
        };
        let made = t.create_workspace("job", "/w", Some(PIPE), None, &[tab(false), tab(true), tab(false)]).unwrap();
        assert_eq!(made, "$7@/run/pipe/s.sock");
        t.add_tab(&made, &tab(false)).unwrap();
        let calls = t.runner.calls.borrow();
        assert!(calls.iter().all(|c| c[..2] == ["-S", PIPE]), "{calls:?}");
        let added = calls.iter().rfind(|c| c[2] == "new-window").unwrap();
        assert!(added.windows(2).any(|w| w == ["-t", "$7:"]), "{added:?}");
    }

    #[test]
    fn a_hostile_socket_never_reaches_tmux() {
        let t = two_servers();
        for bad in ["", "-x", "rel/s", "/a\nb", "/a\u{1b}b", "/evil/s"] {
            assert!(t.create_workspace("w", "/w", Some(bad), None, &[]).is_err(), "{bad:?}");
        }
        let tab = LaunchTab { split: false, layout: None, title: "a".into(), cwd: "/w".into(), command: None };
        assert!(t.add_tab("$1@rel", &tab).is_err() && t.add_tab("$1@/evil/s", &tab).is_err());
        assert!(t.runner.calls.borrow().is_empty());
    }

    #[test]
    fn each_tab_carries_what_runs_under_its_shell_nearest_first() {
        let t = tmux(
            &[line("$1", "w", "", "a", "%1", 100, "/w"), line("$1", "w", "", "b", "%2", 200, "/w")],
            procs(&[
                (100, DEFAULT.0, &["-zsh"]),
                (101, 100, &["claude", "--add-dir", "/a b"]),
                (102, 101, &["git", "status"]),
                (200, DEFAULT.0, &["-zsh"]),
                (300, 1, &["sshd"]),
            ]),
        );
        let open = t.read_open_state().unwrap();
        let first: Vec<Vec<String>> = open.workspaces[0].tabs[0].processes.iter().map(|p| p.argv.clone()).collect();
        let want = [strings(&["-zsh"]), strings(&["claude", "--add-dir", "/a b"]), strings(&["git", "status"])];
        assert_eq!(first, want, "the pane's own first: tmux may run the agent with no shell");
        assert_eq!(open.workspaces[0].tabs[1].processes.len(), 1);
        assert!(open.workspaces[0].tabs.iter().all(|t| t.agent.is_none()), "named by domain::running");
    }

    #[test]
    fn creates_a_session_per_workspace_and_types_each_command() {
        let t = tmux(&[], FakeProcs::default());
        let tabs = [
            LaunchTab {
                split: false,
                layout: None,
                title: "fix".into(),
                cwd: "/w/a".into(),
                command: Some(format!("claude --resume {A}")),
            },
            LaunchTab { split: false, layout: None, title: "shell".into(), cwd: "/w/b".into(), command: None },
        ];
        assert_eq!(t.create_workspace("my.app", "/w", None, None, &tabs).unwrap(), "$7@/tmp/tmux-501/default");
        let calls = t.runner.calls.borrow();
        let new_session =
            ["new-session", "-d", "-P", "-F", "#{session_id} #{window_id}", "-s", "my_app", "-c", "/w/a", "-n", "fix"];
        assert_eq!(calls[0], strings(&["has-session", "-t", "=my_app"]));
        assert_eq!(calls[1], strings(&new_session));
        assert_eq!(calls[2], strings(&["set-option", "-t", "$7", NAME_OPTION, "my.app"]));
        assert_eq!(calls[3], strings(&["set-option", "-t", "$7", AS_OPTION, "my_app"]));
        assert_eq!(calls[4], strings(&["send-keys", "-t", "@20", "-l", "--", &format!("claude --resume {A}")]));
        assert_eq!(calls[5], strings(&["send-keys", "-t", "@20", "Enter"]));
        let new_window = ["new-window", "-d", "-P", "-F", "#{window_id}", "-t", "$7:", "-c", "/w/b", "-n", "shell"];
        assert_eq!(calls[6], strings(&new_window));
        assert_eq!(calls.len(), 7);
    }

    #[test]
    fn a_moved_session_carries_its_mark() {
        let mut t = tmux(&[], FakeProcs::default());
        let tab =
            LaunchTab { title: "x".into(), cwd: "/w".into(), command: Some("ls".into()), split: false, layout: None };
        t.create_workspace("job", "/w", None, Some("job $1@17.60"), std::slice::from_ref(&tab)).unwrap();
        let at = |what: &[&str]| t.runner.calls.borrow().iter().position(|c| c.starts_with(&strings(what)));
        let mark = at(&["set-option", "-t", "$7", WAS_OPTION, "job $1@17.60"]);
        assert!(mark.is_some() && mark < at(&["send-keys"]), "before a tab that may fail");
        let calls = t.runner.calls.borrow().len();
        assert!(t.create_workspace("job", "/w", None, Some("$1\u{1f}x"), &[]).is_err());
        assert_eq!(t.runner.calls.borrow().len(), calls);
        let marked = line("$7", "job", "job", "a", "%0", 100, "/w")
            .replace(&format!("job{SEP}job{SEP}{SEP}"), &format!("job{SEP}job{SEP}job $1@17.60{SEP}"));
        t.runner.panes = Some([marked, line("$8", "x", "", "a", "%1", 101, "/w")].join("\n"));
        let was: Vec<_> = t.read_open_state().unwrap().workspaces.into_iter().map(|w| w.was).collect();
        assert_eq!(was, [Some("job $1@17.60".to_string()), None]);
    }

    #[test]
    fn a_hash_in_a_name_folder_or_title_reaches_tmux_escaped() {
        let t = tmux(&[], FakeProcs::default());
        let tab = LaunchTab {
            split: false,
            layout: None,
            title: "#(touch /tmp/t)".into(),
            cwd: "/w/#(id)".into(),
            command: None,
        };
        t.create_workspace("ws#(id)", "/w", None, None, std::slice::from_ref(&tab)).unwrap();
        t.add_tab("$7", &tab).unwrap();
        let calls = t.runner.calls.borrow();
        let new_session = &calls[1];
        assert!(new_session.windows(2).any(|w| w == ["-s", "ws##(id)"]), "{new_session:?}");
        assert!(new_session.windows(2).any(|w| w == ["-c", "/w/##(id)"]), "{new_session:?}");
        assert!(new_session.windows(2).any(|w| w == ["-n", "##(touch /tmp/t)"]), "{new_session:?}");
        let new_window = calls.iter().find(|c| c[0] == "new-window").unwrap();
        assert!(
            new_window.windows(2).any(|w| w == ["-c", "/w/##(id)"])
                && new_window.windows(2).any(|w| w[0] == "-n" && w[1].starts_with("##("))
        );
        // The kept name is the real one, unescaped (options are not formats).
        assert!(calls.iter().any(|c| c == &strings(&["set-option", "-t", "$7", NAME_OPTION, "ws#(id)"])));
    }

    #[test]
    fn a_taken_session_name_gets_a_number() {
        let mut t = tmux(&[], FakeProcs::default());
        t.runner.taken = vec!["my_app".into(), "my_app-2".into()];
        t.create_workspace("my.app", "/w", None, None, &[]).unwrap();
        let calls = t.runner.calls.borrow();
        let new_session = calls.iter().find(|c| c[0] == "new-session").unwrap();
        assert!(new_session.windows(2).any(|w| w == ["-s", "my_app-3"]), "{new_session:?}");
        assert!(calls.iter().any(|c| c == &strings(&["set-option", "-t", "$7", AS_OPTION, "my_app-3"])));
    }

    #[test]
    fn a_renamed_session_drops_its_stale_kept_name_and_ids_carry_the_server_start() {
        let renamed = ["1700", "$2", "work", "my.app", "my_app", "", "edit", "%3", "102", "/w", "@1", LAYOUT, "50"]
            .join(&SEP.to_string());
        let t = tmux(&[renamed, line("$3", "my_app", "my.app", "x", "%4", 103, "/w")], FakeProcs::default());
        let open = t.read_open_state().unwrap();
        let names: Vec<_> = open.workspaces.iter().map(|w| (w.name.as_str(), w.id.as_str())).collect();
        assert_eq!(names, [("work", "$2@1700"), ("my.app", "$3@1700")]);
        assert_eq!(open.workspaces[0].reference.as_deref(), Some("$2@/tmp/tmux-501/default"));
    }

    #[test]
    fn a_hostile_command_is_never_typed() {
        let t = tmux(&[], FakeProcs::default());
        let tab = LaunchTab {
            split: false,
            layout: None,
            title: "x".into(),
            cwd: "/w".into(),
            command: Some("claude\nrm -rf ~".into()),
        };
        assert!(t.add_tab("$1", &tab).is_err());
        assert!(t.create_workspace("w", "/w", None, None, &[tab]).is_err());
        assert!(t.runner.calls.borrow().is_empty());
    }

    #[test]
    fn the_browser_gets_the_key_only_off_the_command_line() {
        let url = "http://127.0.0.1:7777/#t=abc123";
        let (program, args, input, why) = browser_open("macos", url).unwrap();
        assert_eq!((program, args), ("osascript", vec!["-"]));
        assert_eq!(input.as_deref(), Some("open location \"http://127.0.0.1:7777/#t=abc123\""));
        assert_eq!(why, None);
        let (program, args, input, why) = browser_open("linux", url).unwrap();
        assert_eq!((program, args, input), ("xdg-open", vec!["http://127.0.0.1:7777/"], None));
        assert!(why.is_some(), "the page gets no key; the server prints the keyed link");
        assert!(browser_open("macos", "http://x/\" & do shell script \"rm\"").is_err());
    }

    #[test]
    fn shows_the_page_in_the_browser() {
        struct Osascript(RefCell<Option<String>>);
        impl Runner for Osascript {
            fn run(&self, _: &str, _: &[String]) -> Result<Output> {
                unreachable!("macOS opens the link from stdin")
            }
            fn run_input(&self, program: &str, args: &[String], input: &str) -> Result<Output> {
                assert_eq!((program, args), ("osascript", &["-".to_string()][..]));
                *self.0.borrow_mut() = Some(input.into());
                Ok(Output { success: true, ..Default::default() })
            }
        }
        if std::env::consts::OS != "macos" {
            return;
        }
        let t = Tmux {
            runner: Osascript(RefCell::default()),
            program: "tmux".into(),
            procs: FakeProcs::default(),
            default_socket: DEFAULT.1.into(),
            current_socket: DEFAULT.1.into(),
            only_current: false,
            sockets: checks(),
        };
        let shown = t.show_url("http://127.0.0.1:7777/#t=k").unwrap();
        assert_eq!((shown.place, shown.fragment_error), ("browser", None));
        assert_eq!(t.runner.0.borrow().as_deref(), Some("open location \"http://127.0.0.1:7777/#t=k\""));
    }

    #[test]
    fn a_missing_tmux_is_unreachable() {
        struct Missing;
        impl Runner for Missing {
            fn run(&self, _: &str, _: &[String]) -> Result<Output> {
                Err(anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound)).context("running tmux"))
            }
        }
        let t = Tmux {
            runner: Missing,
            program: "tmux".into(),
            procs: FakeProcs::default(),
            default_socket: DEFAULT.1.into(),
            current_socket: DEFAULT.1.into(),
            only_current: false,
            sockets: checks(),
        };
        assert!(!t.is_running());
        assert_eq!(crate::error::exit_of(&t.read_open_state().unwrap_err()), Exit::TerminalUnreachable);
    }
}
