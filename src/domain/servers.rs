//! Which saved workspaces may still be open on a tmux server that runs but was not read.

use crate::domain::model::Workspace;
use crate::ports::{Servers, Unread};

const UNREADABLE: &str = "its tmux server runs but can't be read";

impl Servers {
    /// Why a saved workspace may still be open on a server that was not read; None when its server
    /// was read, or doesn't run.
    pub fn may_hold(&self, w: &Workspace) -> Option<&'static str> {
        let id = w.cmux_workspace_id.as_deref().filter(|id| id.starts_with('$') && id.contains('@'));
        let socket = match &w.tmux_socket {
            Some(socket) => socket,
            // Saved by 0.2.1 or older. Without an ID it was never open: recovered sessions, an import.
            None => id.and(self.current.as_ref())?,
        };
        // One whose sockets can't be told isn't at a socket that another answered on.
        let free = !self.read.contains(socket);
        if id.is_some_and(|id| self.unread.iter().any(|u| u.had(id, socket, free))) {
            return Some(UNREADABLE);
        }
        self.not_read_at(socket)
    }

    /// Why the server at `socket`, if one runs, was not read.
    pub fn not_read_at(&self, socket: &str) -> Option<&'static str> {
        let among = |sockets: &[String]| sockets.iter().any(|s| s == socket);
        if among(&self.unreadable) {
            Some(UNREADABLE)
        } else if self.unknown && !among(&self.read) && self.current.as_deref() != Some(socket) {
            Some("tmux's servers could not be looked for")
        } else if among(&self.not_asked) {
            Some("its tmux server runs, but SESSIONSNAP_TMUX_SERVERS leaves it out")
        } else {
            None
        }
    }

    /// Its server could not be read, or perhaps not found, though it was asked for: not a sign that
    /// `w` is closed.
    pub fn failed(&self, w: &Workspace) -> bool {
        let asked = |s: &String| !self.not_asked.contains(s);
        w.tmux_socket.as_ref().is_none_or(asked) && self.may_hold(w).is_some()
    }
}

impl Unread {
    /// The workspace `id` (`$0@<start>`, or `$0@<start>.<process>` off the usual socket), saved at
    /// `socket`, was on this server. The process and start time are enough, since a link in its path
    /// may point elsewhere now; so are the process and socket, since a clock may have been set. With no
    /// process in the ID, a server whose sockets can't be told is it by its start, if `socket` is
    /// `free` (no other server was read there).
    fn had(&self, id: &str, socket: &str, free: bool) -> bool {
        let Some((_, server)) = id.split_once('@') else { return false };
        let here = self.sockets.iter().any(|s| s == socket);
        // The process table's times are whole seconds, rounded.
        let then = |s: &str| s.parse::<u64>().is_ok_and(|s| s.abs_diff(self.started) <= 2);
        match server.split_once('.') {
            Some((start, pid)) => pid.parse() == Ok(self.pid) && (here || then(start)),
            None => (here || (free && self.sockets.is_empty())) && then(server),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workspace_was_on_the_server_its_id_names() {
        let server = |started| Unread { pid: 60, started, sockets: vec!["/a/s".into()] };
        for id in ["$0@1700.60", "$0@1701.60", "$3@1699", "$3@1702", "$0@9000.60"] {
            assert!(server(1700).had(id, "/a/s", false), "{id}");
        }
        for other in ["$0@1700.61", "$0@1703", "$0@", "$0", "WA", ""] {
            assert!(!server(1700).had(other, "/a/s", true), "{other}");
        }
        // Its path is another now: the process and its start say it is the same server.
        assert!(server(1700).had("$0@1700.60", "/b/s", true));
        for other in ["$0@9000.60", "$0@1700"] {
            assert!(!server(1700).had(other, "/b/s", true), "{other}: a process ID used again, or another server");
        }
        assert!(server(0).had("$0@1700.60", "/a/s", true) && !server(0).had("$0@1700", "/a/s", true));
        // One whose sockets can't be told: any that isn't known to be another's.
        let hidden = Unread { sockets: vec![], ..server(1700) };
        for id in ["$0@1700.60", "$0@1701"] {
            assert!(hidden.had(id, "/a/s", true), "{id}");
        }
        assert!(hidden.had("$0@1700.60", "/a/s", false) && !hidden.had("$0@1700", "/a/s", false));
        for other in ["$0@9000.60", "$0@1700.61", "$0@1703"] {
            assert!(!hidden.had(other, "/a/s", true), "{other}");
        }
    }

    #[test]
    fn only_what_was_on_a_server_can_be_held_by_it() {
        let ws = |socket: Option<&str>, id: Option<&str>| Workspace {
            windows: vec![],
            name: "job".into(),
            color: None,
            cwd: "/w".into(),
            git_branch: None,
            pinned: false,
            tmux_socket: socket.map(String::from),
            tmux_name: None,
            cmux_workspace_id: id.map(String::from),
            tabs: vec![],
        };
        let servers =
            Servers { current: Some("/d".into()), unreadable: vec!["/d".into(), "/a/s".into()], ..Default::default() };
        assert!(servers.may_hold(&ws(None, Some("$0@17"))).is_some(), "0.2.1's, on the current server");
        assert_eq!(servers.may_hold(&ws(None, None)), None, "recovered sessions, an import");
        assert_eq!(servers.may_hold(&ws(None, Some("WA"))), None, "from cmux");
        assert!(servers.may_hold(&ws(Some("/a/s"), None)).is_some());
        assert_eq!(servers.may_hold(&ws(Some("/b/s"), Some("$0@17"))), None);
        // The search failed, but this one answered.
        let blind =
            Servers { current: Some("/d".into()), unknown: true, read: vec!["/a/s".into()], ..Default::default() };
        assert_eq!(blind.not_read_at("/a/s"), None);
        assert!(blind.not_read_at("/b/s").is_some());
        assert_eq!(blind.not_read_at("/d"), None, "plain `tmux` said it is down");
    }
}
