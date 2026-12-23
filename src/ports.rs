//! Ports: the traits `domain` and `app` depend on, and the data that crosses them. Adapters
//! implement them; tests implement them with fakes (`crate::testing`).
//!
//! Layer rule: ports may use `crate::domain` types and `crate::error`, nothing else in the crate.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::domain::flags::FlagCheck;
use crate::domain::model::{SessionRef, Version};
use crate::domain::schedule::Schedule;
use crate::domain::terminal::TerminalKind;
use anyhow::Result;

/// What is open in the terminal.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OpenState {
    /// False when the terminal is not running and this was read from what it last saved: refs are
    /// then None.
    pub live: bool,
    pub state_version: Option<u64>,
    pub workspaces: Vec<OpenWorkspace>,
    /// What could not be read as it should, for the save to note.
    pub warnings: Vec<OpenWarning>,
    /// tmux: its servers beyond the sessions read. Empty for cmux.
    pub servers: Servers,
}

/// What to know about tmux's servers (one per socket) besides their sessions.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Servers {
    /// The socket plain `tmux` uses here: the server this runs in, else the default one.
    pub current: Option<String>,
    /// The current server runs, with or without sessions.
    pub current_runs: bool,
    /// Sockets of servers that run but can't be read: what they hold may still be open.
    pub unreadable: Vec<String>,
    /// Only the current server is asked, because the user said so.
    pub only_current: bool,
    /// Sockets of the servers that run and were left out for that.
    pub not_asked: Vec<String>,
    /// Servers could not be looked for: any but the current one may run.
    pub unknown: bool,
    /// The servers of `unreadable`, those whose socket another server took, and those whose sockets
    /// can't be told.
    pub unread: Vec<Unread>,
    /// Sockets of the servers that were read.
    pub read: Vec<String>,
    /// Those of them with a session, and when each started (seconds since the epoch).
    pub starts: Vec<(String, u64)>,
    /// Those of them whose processes can't be seen from here (`ps` failed, or the current server is in
    /// another container): which agents run in their tabs isn't known.
    pub unseen: Vec<String>,
    /// What runs on every server that was not read, for `domain::running` to find agents in.
    pub processes: Vec<TabProcess>,
    /// The agent sessions found there: open, in a tab that can't be named.
    pub sessions: HashSet<SessionRef>,
}

/// A tmux server that runs but was not read: its process, its sockets, and when it started (seconds
/// since the epoch; 0 when that can't be told).
#[derive(Debug, Clone, PartialEq)]
pub struct Unread {
    pub pid: u32,
    pub started: u64,
    /// When they can't be told: those of the saved workspaces, and the current server's, that its
    /// command line allows.
    pub sockets: Vec<String>,
}

/// Where a workspace saved from a tmux server reopens.
#[derive(Debug, Clone, PartialEq)]
pub enum Reopen {
    /// The terminal has no servers (cmux).
    Anywhere,
    /// On the server at this socket, started again if needed.
    On(String),
    /// Its server can't be used, for the reason `why`: on the default server, at `default`.
    Moved { default: String, why: String },
}

/// A note about what is open: about one workspace (`save -w` shows only its own), or all.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenWarning {
    pub workspace: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenWorkspace {
    /// The terminal's stable ID for the workspace.
    pub id: String,
    /// Live ref such as "workspace:3".
    pub reference: Option<String>,
    pub name: String,
    pub cwd: String,
    pub git_branch: Option<String>,
    /// Pinned to the top of the terminal's workspace list.
    pub pinned: bool,
    /// tmux: its server's socket, with its folder resolved.
    pub tmux_socket: Option<String>,
    /// tmux: the session's name, when `name` was numbered (`Workspace::tmux_name`).
    pub tmux_name: Option<String>,
    /// tmux: the mark of the saved workspace it was opened for on another server than its own
    /// (`Terminal::mark_moved`).
    pub was: Option<String>,
    pub tabs: Vec<OpenTab>,
    /// tmux: its windows, in order, each with how many of `tabs` it holds and its layout. Empty
    /// for cmux.
    pub windows: Vec<crate::domain::model::Window>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenTab {
    /// Live ref such as "surface:12".
    pub reference: Option<String>,
    pub title: String,
    pub cwd: String,
    /// The agent running in the tab, when the terminal knows one.
    pub agent: Option<AgentRef>,
    /// What runs under the tab's shell, nearest first, from a terminal that can't name the agent
    /// (tmux); `domain::running` finds the agent in it. Empty otherwise.
    pub processes: Vec<TabProcess>,
}

/// A process running in a tab: its exact arguments (program first) and when it started.
#[derive(Debug, Clone, PartialEq)]
pub struct TabProcess {
    pub argv: Vec<String>,
    pub started: SystemTime,
}

/// A coding agent's session running in a terminal tab, as the terminal reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentRef {
    /// The agent's kind as the terminal names it (e.g. "claude", "codex").
    pub kind: String,
    pub session_id: String,
    /// The flags the agent was started with (without the program).
    pub args: Vec<String>,
    /// Another ID the terminal recorded for this session (cmux's resume binding), used when
    /// `session_id` is not a valid ID of the agent.
    pub alt_session_id: Option<String>,
}

impl OpenTab {
    pub fn session(&self) -> Option<SessionRef> {
        self.agent.as_ref().map(|a| SessionRef::new(&a.kind, &a.session_id))
    }
}

impl OpenState {
    /// Every agent session open in a tab, or on a tmux server that was not read.
    pub fn open_sessions(&self) -> HashSet<SessionRef> {
        let tabs = self.workspaces.iter().flat_map(|w| &w.tabs).filter_map(OpenTab::session);
        tabs.chain(self.servers.sessions.iter().cloned()).collect()
    }

    /// What could not be read at all, as opposed to a workspace's own warnings.
    pub fn not_read(&self) -> Vec<String> {
        self.warnings.iter().filter(|w| w.workspace.is_none()).map(|w| w.message.clone()).collect()
    }
}

/// A tab for the terminal to open. `command` is a complete command line, already quoted for the
/// shell; the terminal runs it as is and never builds one itself.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchTab {
    pub title: String,
    pub cwd: String,
    pub command: Option<String>,
    /// tmux: open it as a pane beside the previous tab, in that tab's window.
    pub split: bool,
    /// tmux: once this tab is open, arrange its window's panes so (the window's last tab).
    pub layout: Option<String>,
}

/// What sessionsnap needs from a terminal: read what is open, open workspaces and tabs. Implemented
/// by `adapters::terminal::cmux::cli::CmuxCli` and `adapters::terminal::tmux::Tmux`.
pub trait Terminal {
    /// Which terminal this is.
    fn kind(&self) -> TerminalKind {
        TerminalKind::Cmux
    }
    /// Its name, as `--terminal`, versions and messages give it.
    fn name(&self) -> &'static str {
        self.kind().name()
    }
    /// True when the terminal is running and answers.
    fn is_running(&self) -> bool;
    /// Starts the terminal if needed and waits until it answers.
    fn ensure_running(&self) -> Result<()>;
    /// Open workspaces and tabs: live when the terminal runs, else from what it last saved.
    fn read_open_state(&self) -> Result<OpenState>;
    /// The same, asking the tmux servers at `sockets` too, where saved workspaces were: one may run
    /// and not be found (a `tmux` of another name, a link moved since).
    fn read_open_state_at(&self, sockets: &[String]) -> Result<OpenState> {
        let _ = sockets;
        self.read_open_state()
    }
    /// The path of the tmux socket `socket` now, with the links in its folder resolved.
    fn real_socket(&self, socket: &str) -> String {
        socket.to_string()
    }
    /// Where a workspace saved from the tmux server at `socket` reopens.
    fn reopen_on(&self, socket: &str) -> Reopen {
        let _ = socket;
        Reopen::Anywhere
    }
    /// Creates a workspace with these tabs; returns its ref (e.g. "workspace:12"). `tmux_socket`:
    /// the tmux server to create it on; None is the one plain `tmux` uses (cmux ignores it).
    fn create_workspace(&self, name: &str, cwd: &str, tmux_socket: Option<&str>, tabs: &[LaunchTab]) -> Result<String>;
    /// Records on the workspace `workspace_ref`, just created, that it is the saved one with the mark
    /// `was` (`Workspace::mark`), whose own server can't be used: its name and server don't tell.
    fn mark_moved(&self, workspace_ref: &str, was: &str) -> Result<()> {
        let _ = (workspace_ref, was);
        Ok(())
    }
    /// Adds one tab to an open workspace.
    fn add_tab(&self, workspace_ref: &str, tab: &LaunchTab) -> Result<()>;
    /// Shows `url` in the terminal: points a browser already on its address (ignoring the `#` part)
    /// at it ("reused"), else adds a Dock browser tab ("dock"), else, with the Dock off, opens a
    /// browser tab ("tab"); tmux opens the default browser ("browser"). The `#` part may carry a
    /// key, so it never goes on a command line; when it cannot be handed over another way, the page
    /// is shown without it.
    fn show_url(&self, url: &str) -> Result<Shown>;
}

/// Where `Terminal::show_url` showed a page, and whether the link's `#` part reached it.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    /// "reused", "dock", "tab" or "browser" (tmux: the default browser).
    pub place: &'static str,
    /// Why the page was shown without its `#` part; None when the whole link reached it.
    pub fragment_error: Option<String>,
}

impl Shown {
    pub fn whole(place: &'static str) -> Self {
        Shown { place, fragment_error: None }
    }
}

/// One agent session as its history records it. The same fields for every agent.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    /// The agent's kind, e.g. "claude".
    pub agent: String,
    pub session_id: String,
    /// The folder the session ran in.
    pub cwd: Option<String>,
    /// The session's name or title, when the agent records one.
    pub title: Option<String>,
    /// The first prompt a person typed.
    pub first_prompt: Option<String>,
    /// Last change, RFC 3339 local time.
    pub modified: String,
    pub modified_at: SystemTime,
    /// When its record was created (the file's birth time), when the system says.
    pub created_at: Option<SystemTime>,
    /// A session a person ran and may want back, as the agent's history judges it; false for
    /// one-shot and scripted runs and the agent's own internal sessions.
    pub recoverable: bool,
}

impl SessionInfo {
    /// Best label: title, then first prompt, then the ID.
    pub fn label(&self) -> String {
        self.title.clone().or_else(|| self.first_prompt.clone()).unwrap_or_else(|| self.session_id.clone())
    }
}

/// What the domain needs from one agent's session history. Implementations live in
/// `adapters::agents`.
pub trait SessionHistory {
    /// The agent's kind in the registry, e.g. "claude".
    fn agent(&self) -> &'static str;
    /// True when the history has session `session_id` (in any folder).
    fn contains(&self, session_id: &str) -> bool {
        self.find(session_id).ok().flatten().is_some()
    }
    /// The session's details; `Ok(None)` when the history does not have it.
    fn find(&self, session_id: &str) -> Result<Option<SessionInfo>>;
    /// The title for a session last seen in `cwd`: its name, else its first prompt.
    fn title_for(&self, cwd: &str, session_id: &str) -> Option<String>;
    /// Sessions changed within `within` (all when None), newest first.
    fn scan(&self, within: Option<Duration>) -> Result<Vec<SessionInfo>>;
    /// The flags the session's agent was last started with, as the agent itself recorded them, for
    /// an agent that hides them from the terminal (Pi); None when it recorded none.
    fn launch_args(&self, _session_id: &str) -> Option<Vec<String>> {
        None
    }
    /// True for an agent whose launch flags only its own record holds (`launch_args`).
    fn records_launches(&self) -> bool {
        false
    }
    /// True when what keeps that record is installed (Pi's sessionsnap extension).
    fn recorder_installed(&self) -> bool {
        false
    }
}

/// What the domain needs to know about coding agents: their names, what their session IDs look
/// like, and the session histories sessionsnap can read. Implemented by `adapters::agents::Agents`.
pub trait AgentCatalog {
    /// The kind of the agent with this name, alias or program name; None when unknown.
    fn kind_of(&self, name: &str) -> Option<&'static str>;
    /// The session a launch of agent `kind` names in its args (`--resume <id>`); None when it
    /// names none or an invalid one.
    fn session_in_args(&self, kind: &str, args: &[String]) -> Option<String>;
    /// A name for people, e.g. "Codex"; the name itself for unknown agents.
    fn display_name(&self, name: &str) -> String;
    /// True when `session_id` is a session ID of agent `kind` (false for unknown agents).
    fn valid_id(&self, kind: &str, session_id: &str) -> bool;
    /// The session history of agent `kind`, for agents sessionsnap fully supports.
    fn history(&self, kind: &str) -> Option<&dyn SessionHistory>;
    /// Every session history, in registry order.
    fn histories(&self) -> Vec<&dyn SessionHistory>;
    /// The saved flags of agent `name` that resuming passes again, and what is left out: only the
    /// agent's allowed flags are kept (none for unknown agents). The same check runs at save and at
    /// restore.
    fn check_flags(&self, name: &str, args: &[String]) -> FlagCheck;
}

/// Read access to saved snapshots, for edits that copy from another snapshot.
pub trait Snapshots {
    /// Loads `version` of `name`, or the latest when `version` is None.
    fn load(&self, name: &str, version: Option<u32>) -> Result<Version>;
}

/// Where released builds come from, and the few file steps an update needs (download, checksum,
/// unpack, ask a binary its version). Implemented by `adapters::releases::GitHubReleases`.
pub trait Releases {
    /// The latest release's tag (e.g. "v0.2.0"); `Ok(None)` when none is published or it can't be
    /// seen (a private repo looks the same).
    fn latest_tag(&self) -> Result<Option<String>>;
    /// Downloads `url` to `dest`.
    fn download(&self, url: &str, dest: &Path) -> Result<()>;
    /// The file's SHA-256, lowercase hex.
    fn sha256(&self, path: &Path) -> Result<String>;
    /// Unpacks a .tar.gz into the folder `into`.
    fn extract(&self, archive: &Path, into: &Path) -> Result<()>;
    /// What `<binary> --version` prints, trimmed.
    fn version_of(&self, binary: &Path) -> Result<String>;
}

/// Runs `sessionsnap schedule run <name>` every so often, even with sessionsnap not running.
/// Implemented by `adapters::scheduler::Launchd` (macOS); tests use `testing::FakeScheduler`.
pub trait Scheduler {
    /// Runs the save of `name` every `schedule.interval` seconds, from `schedule.terminal`,
    /// replacing any earlier schedule of it.
    fn install(&self, name: &str, schedule: &Schedule) -> Result<()>;
    /// Stops the saves of `name`; nothing to do when there are none.
    fn remove(&self, name: &str) -> Result<()>;
}
