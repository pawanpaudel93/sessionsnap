//! tmux as a terminal: each tmux session is a workspace and each pane a tab. tmux doesn't know
//! which agent runs in a pane, so each tab carries the processes under its shell (exact arguments,
//! from `procs`), and `domain::running` finds the agent and its session in them.
//!
//! tmux runs one server per socket (`-S`, `-L`, `TMUX_TMPDIR`), and one server knows nothing of the
//! others. The default one (or, inside tmux, the one it runs in) is asked as `tmux`; `procs` finds
//! the sockets of the rest, each asked as `tmux -S <socket>`. A session's socket is saved with it,
//! unless it is the default server's, so restore reopens it on its own server.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::procs::{Proc, Processes, System};
use crate::adapters::process::{Output, ProcessRunner, Runner};
use crate::domain::model::{Window, is_socket_path};
use crate::domain::terminal::TerminalKind;
use crate::error::{Exit, failure};
use crate::ports::{LaunchTab, OpenState, OpenTab, OpenWorkspace, Shown, TabProcess, Terminal};

/// The session option that keeps a workspace's name when tmux can't (it turns `.` and `:` into `_`).
const NAME_OPTION: &str = "@sessionsnap_name";
/// The tmux name the session got with it: once the session is renamed, the kept name is stale.
const AS_OPTION: &str = "@sessionsnap_as";
/// Separates the fields of `list-panes` lines: a control character no name or path holds.
const SEP: char = '\u{1f}';
/// Longest wait for one tmux call.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// At most this many processes are read under one pane's shell.
const MAX_PROCESSES: usize = 20;

pub struct Tmux<R: Runner, P: Processes> {
    pub runner: R,
    pub program: String,
    pub procs: P,
    /// Where the default server's socket is.
    pub default_socket: PathBuf,
}

/// Which server a call goes to: None for the one tmux picks (the default one or, inside tmux, the
/// one it runs in), else the one at this socket.
type On<'a> = Option<&'a str>;

/// `$TMUX_TMPDIR/tmux-<uid>/default`, in `/tmp` without it, as tmux works it out.
fn default_socket() -> PathBuf {
    let dir = std::env::var_os("TMUX_TMPDIR").filter(|d| !d.is_empty()).map_or_else(|| "/tmp".into(), PathBuf::from);
    dir.join(format!("tmux-{}", crate::adapters::getuid())).join("default")
}

impl Tmux<ProcessRunner, System<ProcessRunner>> {
    pub fn open_default() -> Self {
        Tmux {
            runner: ProcessRunner,
            program: std::env::var("SESSIONSNAP_TMUX_BIN").unwrap_or_else(|_| "tmux".into()),
            procs: System { runner: ProcessRunner },
            default_socket: default_socket(),
        }
    }
}

/// One `list-panes` line.
struct Pane {
    /// The session's ID with the server's start time: tmux numbers sessions from `$0` again after
    /// a restart, and a saved ID must not match an unrelated session then.
    workspace_id: String,
    session_id: String,
    /// The session for a later call, with its server when not the default one (`target`).
    reference: String,
    /// The server's process.
    server: String,
    /// The server's socket, when not the default one's.
    socket: Option<String>,
    name: String,
    window_name: String,
    window_id: String,
    window_layout: String,
    pane_id: String,
    pid: u32,
    cwd: String,
}

impl<R: Runner, P: Processes> Tmux<R, P> {
    /// A tmux server runs, on any socket, with at least one session.
    pub fn has_sessions(&self) -> bool {
        let answers = |on: On| self.tmux(on, &["list-sessions"]).is_ok_and(|o| o.success);
        answers(None) || self.procs.tmux_servers().is_ok_and(|all| all.iter().any(|s| answers(Some(&s.socket))))
    }

    /// Runs tmux with `-u`: without a UTF-8 locale (launchd gives none) tmux turns control
    /// characters, `SEP` included, and non-ASCII names into `_`.
    fn tmux(&self, on: On, args: &[&str]) -> Result<Output> {
        let server = on.map(|socket| ["-S", socket]);
        let args = std::iter::once("-u").chain(server.into_iter().flatten()).chain(args.iter().copied());
        let args: Vec<String> = args.map(String::from).collect();
        // Bounded, so a hung tmux never hangs a restore (or the web UI, which runs one at a time).
        self.runner.run_timeout(&self.program, &args, CALL_TIMEOUT).map_err(|e| {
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

    /// `socket` is the default server's (compared resolved: macOS's `/tmp` is a symlink).
    fn is_default(&self, socket: &str) -> bool {
        let resolved = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        resolved(Path::new(socket)) == resolved(&self.default_socket)
    }

    /// Every pane of every server: the default one's, then the others' by socket, so the order is
    /// the same whichever server this runs inside. A server that can't be read is left out with a
    /// warning; only the one tmux picks failing is an error.
    fn all_panes(&self, warnings: &mut Vec<String>) -> Result<Vec<Pane>> {
        let mut panes = self.panes(None)?;
        let servers = self.procs.tmux_servers().unwrap_or_else(|e| {
            warnings.push(format!("could not look for tmux servers on other sockets: {e:#}"));
            vec![]
        });
        // The server tmux picked is the default one, unless this runs inside another.
        if let Some(own) = panes.first().and_then(|p| servers.iter().find(|s| s.pid.to_string() == p.server))
            && !self.is_default(&own.socket)
        {
            panes.iter_mut().for_each(|p| p.on_socket(&own.socket, false));
        }
        for s in &servers {
            // Compared by what the server says too: its process ID differs inside a container.
            let known = |pid: &str, panes: &[Pane]| panes.iter().any(|p| p.server == pid);
            if known(&s.pid.to_string(), &panes) {
                continue;
            }
            let left_out = |why: &str| format!("left out the tmux sessions of the server at {}: {why}", s.socket);
            match self.panes(Some(&s.socket)) {
                Ok(more) if more.is_empty() => warnings.push(left_out("it runs, but its socket doesn't answer")),
                Ok(more) if known(&more[0].server, &panes) => {}
                Ok(mut more) => {
                    let default = self.is_default(&s.socket);
                    more.iter_mut().for_each(|p| p.on_socket(&s.socket, default));
                    panes.extend(more);
                }
                Err(e) => warnings.push(left_out(&format!("{e:#}"))),
            }
        }
        panes.sort_by(|a, b| a.socket.cmp(&b.socket));
        Ok(panes)
    }

    /// Every pane of one server; none when it doesn't run.
    fn panes(&self, on: On) -> Result<Vec<Pane>> {
        let (name_option, as_option) = (format!("#{{{NAME_OPTION}}}"), format!("#{{{AS_OPTION}}}"));
        let fields = [
            "#{start_time}",
            "#{session_id}",
            "#{session_name}",
            name_option.as_str(),
            as_option.as_str(),
            "#{window_name}",
            "#{pane_id}",
            "#{pane_pid}",
            "#{pane_current_path}",
            "#{window_id}",
            "#{window_layout}",
            "#{pid}",
        ];
        let out = self.tmux(on, &["list-panes", "-a", "-F", &fields.join(&SEP.to_string())])?;
        if !out.success {
            let err = out.stderr.trim();
            if err.contains("no server running") || err.contains("error connecting") {
                return Ok(vec![]);
            }
            let why = if err.is_empty() { "it gave no reason" } else { err };
            return Err(failure(Exit::Error, format!("`tmux list-panes` failed: {why}")));
        }
        Ok(out.stdout.lines().filter_map(parse_pane).collect())
    }

    /// What runs under each pane's shell, breadth first (the agent before the tools it runs).
    fn processes(&self, panes: &[Pane]) -> Result<HashMap<u32, Vec<TabProcess>>> {
        let procs = self.procs.list()?;
        let mut children: HashMap<u32, Vec<&Proc>> = HashMap::new();
        for p in &procs {
            children.entry(p.ppid).or_default().push(p);
        }
        Ok(panes
            .iter()
            .map(|pane| {
                let mut queue: Vec<&Proc> = children.get(&pane.pid).cloned().unwrap_or_default();
                let mut i = 0;
                while i < queue.len() && queue.len() < MAX_PROCESSES {
                    queue.extend(children.get(&queue[i].pid).into_iter().flatten());
                    i += 1;
                }
                let found = queue
                    .iter()
                    .take(MAX_PROCESSES)
                    .filter_map(|p| Some(TabProcess { argv: self.procs.argv(p.pid)?, started: p.started }))
                    .collect();
                (pane.pid, found)
            })
            .collect())
    }

    /// `name`, or `name-2`, `name-3`… when a session already has it (tmux refuses duplicates).
    fn free_name(&self, on: On, name: &str) -> String {
        let taken = |n: &str| self.tmux(on, &["has-session", "-t", &format!("={n}")]).is_ok_and(|o| o.success);
        (1..100)
            .map(|i| if i == 1 { name.to_string() } else { format!("{name}-{i}") })
            .find(|n| !taken(n))
            .unwrap_or_else(|| name.to_string())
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
        let mut left_out = vec![];
        let panes = self.all_panes(&mut left_out)?;
        let mut warnings: Vec<_> =
            left_out.into_iter().map(|message| crate::ports::OpenWarning { workspace: None, message }).collect();
        let mut processes = if panes.is_empty() {
            HashMap::new()
        } else {
            self.processes(&panes).unwrap_or_else(|e| {
                let message = format!("could not read the processes in tmux, so no agent tabs were found: {e:#}");
                warnings.push(crate::ports::OpenWarning { workspace: None, message });
                HashMap::new()
            })
        };
        let mut workspaces: Vec<OpenWorkspace> = vec![];
        // The window of each workspace's last pane: tmux lists a window's panes together.
        let mut last_window: HashMap<String, String> = HashMap::new();
        for pane in &panes {
            let tab = OpenTab {
                reference: Some(pane.pane_id.clone()),
                title: pane.window_name.clone(),
                cwd: pane.cwd.clone(),
                agent: None,
                processes: processes.remove(&pane.pid).unwrap_or_default(),
            };
            let window = Window { tabs: 1, layout: pane.window_layout.clone() };
            let same_window =
                last_window.insert(pane.workspace_id.clone(), pane.window_id.clone()) == Some(pane.window_id.clone());
            match workspaces.iter_mut().find(|w| w.id == pane.workspace_id) {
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
                    tmux_socket: pane.socket.clone(),
                    tabs: vec![tab],
                }),
            }
        }
        // A tmux server always has a session: none open means none runs, and tmux keeps no state.
        Ok(OpenState { live: !workspaces.is_empty(), state_version: None, workspaces, warnings })
    }

    fn create_workspace(&self, name: &str, cwd: &str, tmux_socket: Option<&str>, tabs: &[LaunchTab]) -> Result<String> {
        tabs.iter().try_for_each(check_command)?;
        let on = tmux_socket;
        on.map_or(Ok(()), check_socket)?;
        let first = tabs.first();
        let tmux_name = self.free_name(on, &session_name(name));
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
        self.tmux_ok(on, &["set-option", "-t", session, NAME_OPTION, name])?;
        self.tmux_ok(on, &["set-option", "-t", session, AS_OPTION, &tmux_name])?;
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
        Ok(on.map_or_else(|| session.to_string(), |socket| reference(session, socket)))
    }

    /// Into an open session each tab gets a window of its own: its saved neighbours may be
    /// arranged differently now.
    fn add_tab(&self, workspace_ref: &str, tab: &LaunchTab) -> Result<()> {
        check_command(tab)?;
        let (on, session) = target(workspace_ref);
        on.map_or(Ok(()), check_socket)?;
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
    /// Places a pane on the server at `socket`. The default server's sessions keep the IDs they
    /// have without it; another's get the server's process ID in theirs, since two servers may
    /// start in one second and both number sessions from `$0`.
    fn on_socket(&mut self, socket: &str, default: bool) {
        self.reference = reference(&self.session_id, socket);
        if !default {
            self.workspace_id = format!("{}.{}", self.workspace_id, self.server);
            self.socket = Some(socket.to_string());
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

/// A saved socket is only used when it is a plain absolute path, and never when another user's
/// socket is there now (a `/tmp` folder anyone could make): it would be typed our commands.
fn check_socket(socket: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !is_socket_path(socket) {
        return Err(failure(Exit::Error, "not using a tmux socket that is not a plain absolute path"));
    }
    match std::fs::metadata(socket) {
        Ok(m) if m.uid() != crate::adapters::getuid() => {
            Err(failure(Exit::Error, format!("not using the tmux socket {socket}: another user owns it")))
        }
        _ => Ok(()),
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
        socket: None,
        name: if kept { kept_name } else { session_name }.into(),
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

    use super::super::procs::Server;
    use super::*;
    use crate::testing::A;

    /// tmux answering `list-panes` with `panes` (or "no server running" when None), with sessions
    /// named `taken` open, logging calls (each must start with `-u`, which the log leaves out).
    /// `others`: what the servers on other sockets answer.
    struct FakeTmux {
        panes: Option<String>,
        others: HashMap<String, String>,
        taken: Vec<String>,
        calls: RefCell<Vec<Vec<String>>>,
    }

    impl Runner for FakeTmux {
        fn run(&self, _program: &str, args: &[String]) -> Result<Output> {
            assert_eq!(args[0], "-u", "every tmux call writes UTF-8 whatever the locale");
            let args = &args[1..];
            self.calls.borrow_mut().push(args.to_vec());
            let (panes, args) = match args {
                [flag, socket, rest @ ..] if flag == "-S" => (self.others.get(socket.as_str()), rest),
                _ => (self.panes.as_ref(), args),
            };
            if args[0] == "has-session" {
                let open = self.taken.iter().any(|n| args[2] == format!("={n}"));
                return Ok(Output { success: open, ..Default::default() });
            }
            let ok = |s: &str| Ok(Output { success: true, stdout: s.into(), stderr: String::new() });
            match args[0].as_str() {
                "list-panes" => match panes {
                    Some(p) => ok(p),
                    None => Ok(Output {
                        success: false,
                        stdout: String::new(),
                        stderr: "no server running on /tmp/x".into(),
                    }),
                },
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
    }

    impl Processes for FakeProcs {
        fn list(&self) -> Result<Vec<Proc>> {
            Ok(self.procs.clone())
        }
        fn argv(&self, pid: u32) -> Option<Vec<String>> {
            self.argv.get(&pid).cloned()
        }
        fn tmux_servers(&self) -> Result<Vec<Server>> {
            Ok(self.servers.clone())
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
    const DEFAULT: (u32, &str) = (50, "/nowhere/tmux-501/default");

    /// `line`s of another server: the same, from process `pid`.
    fn from_server(pid: u32, lines: &[String]) -> String {
        let default = format!("{SEP}{}", DEFAULT.0);
        lines.iter().map(|l| format!("{}{SEP}{pid}", l.strip_suffix(&default).unwrap())).collect::<Vec<_>>().join("\n")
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
            servers: vec![],
        }
    }

    fn tmux(panes: &[String], procs: FakeProcs) -> Tmux<FakeTmux, FakeProcs> {
        let runner = FakeTmux {
            panes: Some(panes.join("\n")),
            others: HashMap::new(),
            taken: vec![],
            calls: RefCell::default(),
        };
        Tmux { runner, program: "tmux".into(), procs, default_socket: DEFAULT.1.into() }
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
        assert_eq!(open.workspaces[0].reference.as_deref(), Some("$1"));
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
        t.create_workspace("w", "/w", None, &tabs).unwrap();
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
            t.create_workspace("w", "/w", None, &tabs).unwrap();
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
            [("main", "$0@1700", Some("$0"), None), ("job", "$0@1700.60", Some("$0@/run/pipe/s.sock"), Some(PIPE)),]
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
        assert_eq!(
            rows(&t.read_open_state().unwrap()),
            [
                ("main", "$0@1700", Some("$0@/nowhere/tmux-501/default"), None),
                ("job", "$0@1700.60", Some("$0@/run/pipe/s.sock"), Some(PIPE)),
            ]
        );
    }

    #[test]
    fn a_server_that_does_not_answer_is_left_out_with_a_warning() {
        let mut t = two_servers();
        t.procs.servers.push(Server { pid: 70, socket: "/gone/s".into() });
        // Another path to the default server is not a second one.
        t.procs.servers.push(Server { pid: 71, socket: "/again".into() });
        t.runner.others.insert("/again".into(), t.runner.panes.clone().unwrap());
        let open = t.read_open_state().unwrap();
        assert_eq!(open.workspaces.len(), 2);
        let warnings: Vec<_> = open.warnings.iter().map(|w| w.message.as_str()).collect();
        assert_eq!(
            warnings,
            ["left out the tmux sessions of the server at /gone/s: it runs, but its socket doesn't answer"]
        );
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
        let made = t.create_workspace("job", "/w", Some(PIPE), &[tab(false), tab(true), tab(false)]).unwrap();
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
        for bad in ["", "-x", "rel/s", "/a\nb", "/a\u{1b}b"] {
            assert!(t.create_workspace("w", "/w", Some(bad), &[]).is_err(), "{bad:?}");
        }
        let tab = LaunchTab { split: false, layout: None, title: "a".into(), cwd: "/w".into(), command: None };
        assert!(t.add_tab("$1@rel", &tab).is_err());
        assert!(t.runner.calls.borrow().is_empty());
    }

    #[test]
    fn each_tab_carries_what_runs_under_its_shell_nearest_first() {
        let t = tmux(
            &[line("$1", "w", "", "a", "%1", 100, "/w"), line("$1", "w", "", "b", "%2", 200, "/w")],
            procs(&[
                (100, 1, &["-zsh"]),
                (101, 100, &["claude", "--add-dir", "/a b"]),
                (102, 101, &["git", "status"]),
                (200, 1, &["-zsh"]),
                (300, 1, &["sshd"]),
            ]),
        );
        let open = t.read_open_state().unwrap();
        let first: Vec<Vec<String>> = open.workspaces[0].tabs[0].processes.iter().map(|p| p.argv.clone()).collect();
        assert_eq!(first, [strings(&["claude", "--add-dir", "/a b"]), strings(&["git", "status"])]);
        assert!(open.workspaces[0].tabs[1].processes.is_empty());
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
        assert_eq!(t.create_workspace("my.app", "/w", None, &tabs).unwrap(), "$7");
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
    fn a_hash_in_a_name_folder_or_title_reaches_tmux_escaped() {
        let t = tmux(&[], FakeProcs::default());
        let tab = LaunchTab {
            split: false,
            layout: None,
            title: "#(touch /tmp/t)".into(),
            cwd: "/w/#(id)".into(),
            command: None,
        };
        t.create_workspace("ws#(id)", "/w", None, std::slice::from_ref(&tab)).unwrap();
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
        t.create_workspace("my.app", "/w", None, &[]).unwrap();
        let calls = t.runner.calls.borrow();
        let new_session = calls.iter().find(|c| c[0] == "new-session").unwrap();
        assert!(new_session.windows(2).any(|w| w == ["-s", "my_app-3"]), "{new_session:?}");
        assert!(calls.iter().any(|c| c == &strings(&["set-option", "-t", "$7", AS_OPTION, "my_app-3"])));
    }

    #[test]
    fn a_renamed_session_drops_its_stale_kept_name_and_ids_carry_the_server_start() {
        let renamed = ["1700", "$2", "work", "my.app", "my_app", "edit", "%3", "102", "/w", "@1", LAYOUT, "50"]
            .join(&SEP.to_string());
        let t = tmux(&[renamed, line("$3", "my_app", "my.app", "x", "%4", 103, "/w")], FakeProcs::default());
        let open = t.read_open_state().unwrap();
        let names: Vec<_> = open.workspaces.iter().map(|w| (w.name.as_str(), w.id.as_str())).collect();
        assert_eq!(names, [("work", "$2@1700"), ("my.app", "$3@1700")]);
        assert_eq!(open.workspaces[0].reference.as_deref(), Some("$2"));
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
        assert!(t.create_workspace("w", "/w", None, &[tab]).is_err());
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
        };
        assert!(!t.is_running());
        assert_eq!(crate::error::exit_of(&t.read_open_state().unwrap_err()), Exit::TerminalUnreachable);
    }
}
