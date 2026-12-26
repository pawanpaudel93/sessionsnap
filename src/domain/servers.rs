//! Which saved workspaces may still be open on a tmux server that runs but was not read.

use crate::domain::model::Workspace;
use crate::error::{exit_of, failure};
use crate::ports::{OpenState, OpenWorkspace, Servers, Unread};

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
        // The server that was read there is the one the ID names, and no longer has it.
        let closed = |id: &str| self.is_run_of(socket, id);
        if id.is_some_and(|id| !closed(id) && self.unread.iter().any(|u| u.had(id, socket))) {
            return Some(UNREADABLE);
        }
        self.not_read_at(socket)
    }

    /// The server that was read at `socket` started when `id`, saved without a process, says.
    fn is_run_of(&self, socket: &str, id: &str) -> bool {
        let start = id.split_once('@').and_then(|(_, start)| start.parse::<u64>().ok());
        start.is_some_and(|start| self.starts.iter().any(|(s, at)| s == socket && *at == start))
    }

    /// `w`, saved without its server (0.2.1 or older), is one of the current server's, which still
    /// runs. Another that started in the same second numbers its sessions alike.
    pub fn is_currents(&self, w: &Workspace) -> bool {
        let of_current = |id: &str| self.current.as_deref().is_some_and(|current| self.is_run_of(current, id));
        w.tmux_socket.is_none() && w.cmux_workspace_id.as_deref().is_some_and(of_current)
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
        let asked = !self.only_current || w.tmux_socket.is_none() || w.tmux_socket == self.current;
        asked && self.may_hold(w).is_some()
    }
}

impl OpenState {
    /// The session a restore opened for the saved `w` on another server than its own, unless `w` is
    /// open on its own (again).
    pub fn moved(&self, w: &Workspace) -> Option<&OpenWorkspace> {
        let name = |o: &OpenWorkspace| o.tmux_name.as_deref().unwrap_or(&o.name) == w.session_name();
        let mark = w.mark()?;
        let found = self.workspaces.iter().find(|o| o.was.as_ref() == Some(&mark))?;
        let back = |o: &OpenWorkspace| w.is_same_id(Some(&o.id)) || (o.tmux_socket == w.tmux_socket && name(o));
        // On the default server, where it was moved to, a namesake is another session.
        let away = found.tmux_socket != w.tmux_socket;
        (!away || !self.workspaces.iter().any(back)).then_some(found)
    }

    /// `e` about a workspace that isn't open, with what could not be read: it may be there.
    pub fn unread_too(&self, e: anyhow::Error) -> anyhow::Error {
        match self.not_read() {
            unread if unread.is_empty() => e,
            unread => failure(exit_of(&e), format!("{e:#} ({})", unread.join("; "))),
        }
    }
}

impl Unread {
    /// The workspace `id` (`$0@<start>`, or `$0@<start>.<process>` off the usual socket), saved at
    /// `socket`, was on this server. The process and start time are enough, since a link in its path
    /// may point elsewhere now; so are the process and socket, since a clock may have been set.
    fn had(&self, id: &str, socket: &str) -> bool {
        let Some((_, server)) = id.split_once('@') else { return false };
        let here = self.sockets.iter().any(|s| s == socket);
        // The process table's times are whole seconds, rounded.
        let then = |s: &str| s.parse::<u64>().is_ok_and(|s| s.abs_diff(self.started) <= 2);
        match server.split_once('.') {
            Some((start, pid)) => pid.parse() == Ok(self.pid) && (here || self.started == 0 || then(start)),
            None => here && (self.started == 0 || then(server)),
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
            assert!(server(1700).had(id, "/a/s"), "{id}");
        }
        for other in ["$0@1700.61", "$0@1703", "$0@", "$0", "WA", ""] {
            assert!(!server(1700).had(other, "/a/s"), "{other}");
        }
        // Its path is another now: the process and its start say it is the same server.
        assert!(server(1700).had("$0@1700.60", "/b/s"));
        for other in ["$0@9000.60", "$0@1700"] {
            assert!(!server(1700).had(other, "/b/s"), "{other}: a process ID used again, or another server");
        }
        // `ps` failed.
        assert!(server(0).had("$0@1700.60", "/a/s") && server(0).had("$0@1700", "/a/s"));
        assert!(!server(0).had("$0@1700", "/b/s"));
        assert!(server(0).had("$0@1700.60", "/b/s"), "nothing says that it is another");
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
        // Left out by choice: held by a restore, but nothing a save was asked for.
        let unread = vec![Unread { pid: 60, started: 17, sockets: vec!["/d".into()] }];
        let mut chosen = Servers { current: Some("/d".into()), only_current: true, unread, ..Default::default() };
        let (other, own) = (ws(Some("/a/s"), Some("$0@17.60")), ws(Some("/d"), Some("$0@17")));
        assert!(chosen.may_hold(&other).is_some() && !chosen.failed(&other));
        assert!(chosen.may_hold(&own).is_some() && chosen.failed(&own));
        assert!(chosen.failed(&ws(None, Some("$0@17"))), "0.2.1's, on the current server");
        chosen.only_current = false;
        assert!(chosen.failed(&other));
        // Another server took the socket: what the one before had may still be open, unless the one
        // that was read there is the one it was on.
        let unread = vec![Unread { pid: 60, started: 18, sockets: vec!["/d".into()] }];
        let read = |start| Servers {
            current: Some("/d".into()),
            unread: unread.clone(),
            read: vec!["/d".into()],
            starts: vec![("/d".into(), start)],
            ..Default::default()
        };
        assert!(read(21).may_hold(&own).is_some() && read(18).may_hold(&own).is_some());
        assert_eq!(read(17).may_hold(&own), None, "closed there");
        // The search failed, but this one answered.
        let blind =
            Servers { current: Some("/d".into()), unknown: true, read: vec!["/a/s".into()], ..Default::default() };
        assert_eq!(blind.not_read_at("/a/s"), None);
        assert!(blind.not_read_at("/b/s").is_some());
        assert_eq!(blind.not_read_at("/d"), None, "plain `tmux` said it is down");
    }
}
