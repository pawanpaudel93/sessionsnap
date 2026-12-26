//! Which tmux sockets are safe to use. A tmux client hands its whole environment to the server it
//! connects to, and types this user's commands there, so connecting to another user's server is
//! already a compromise. tmux checks its own folder (`tmux-<uid>`); a path from the process table
//! or a snapshot is checked here first. So is who answers there: a container that shares a folder
//! could answer in it, and is not to have what this user's shell knows.

use std::ffi::OsString;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(target_os = "linux")]
use super::procs::{self, Status};
use crate::adapters::{getuid, writable};
use crate::domain::model::has_control;

/// The longest path a socket address holds, on macOS (Linux: 107).
const MAX_PATH: usize = 103;
/// Longest wait for a server to take a connection: the kernel does it at once, even for a stopped one.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
const IN_CONTAINER: &str =
    "it is in another container or sandbox than sessionsnap, and connecting would hand it your environment";

/// `socket` with the links in its folder resolved, so one server has one path (macOS's `/tmp` is a
/// link). Folders that are gone are kept as they are, below the nearest one that is there.
pub fn resolve(socket: &str) -> String {
    let path = Path::new(socket);
    // A relative one stays: `check` refuses it.
    let resolved = || {
        path.is_absolute().then_some(())?;
        let there = path.ancestors().skip(1).find(|a| a.exists())?;
        Some(there.canonicalize().ok()?.join(path.strip_prefix(there).ok()?).to_str()?.to_string())
    };
    resolved().unwrap_or_else(|| socket.to_string())
}

/// The default server's socket, as tmux works it out: `$TMUX_TMPDIR/tmux-<uid>/default`, in `/tmp`
/// when that isn't set or isn't there.
pub fn default_socket(tmpdir: Option<OsString>) -> String {
    let base = tmpdir.filter(|d| !d.is_empty()).and_then(|d| PathBuf::from(d).canonicalize().ok());
    let base = base.or_else(|| Path::new("/tmp").canonicalize().ok()).unwrap_or_else(|| "/tmp".into());
    base.join(format!("tmux-{}", getuid())).join("default").to_string_lossy().into_owned()
}

/// The socket plain `tmux` uses: the server's it runs in (`$TMUX`: `<socket>,<pid>,<session>`), else
/// the default one's.
pub fn current_socket(tmux: Option<String>, default: &str) -> String {
    let socket = tmux.as_deref().and_then(|t| t.split(',').next()).filter(|s| !s.is_empty());
    let absolute = socket.and_then(|s| Some(std::path::absolute(s).ok()?.to_str()?.to_string()));
    absolute.map_or_else(|| default.to_string(), |s| resolve(&s))
}

/// What is at a socket path that is safe to use.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum At {
    /// This user's server, on this machine.
    Server,
    /// This user's socket, with no server on it now.
    Socket,
    /// A server that is not connected to, and why.
    Unread(&'static str),
    /// Nothing, in a folder where a server can be started.
    Nothing,
    /// Not even its folder: tmux's own `tmux-<uid>`, which a reboot removes from `/tmp`.
    NoFolder,
}

impl At {
    /// A server may be started here, or be asked for more: not one that isn't to be connected to.
    pub fn startable(self) -> Result<(), String> {
        match self {
            At::Unread(why) => Err(why.into()),
            _ => Ok(()),
        }
    }
}

/// What is at `socket`, or why it is not used: only a plain absolute path to this user's own socket
/// (or to nothing yet), below folders no one else can replace.
pub fn check(socket: &str) -> Result<At, String> {
    check_as(socket, getuid())
}

fn check_as(socket: &str, me: u32) -> Result<At, String> {
    if !socket.starts_with('/') || has_control(socket) {
        return Err("its tmux socket is not a plain absolute path".into());
    }
    // Only a resolved path is used: a link could be pointed elsewhere after this.
    let resolved = resolve(socket);
    if resolved != socket {
        return Err("a folder of its tmux socket is a link now".into());
    }
    let path = Path::new(&resolved);
    let (Some(folder), Some(_)) = (path.parent(), path.file_name()) else {
        return Err("its tmux socket is not a plain absolute path".into());
    };
    if resolved.len() > MAX_PATH {
        return Err(format!("the path of its tmux socket, {resolved}, is too long"));
    }
    if !folder.is_dir() {
        let own = folder.file_name().is_some_and(|n| n.to_str() == Some(&format!("tmux-{me}")));
        return match folder.parent().filter(|p| own && p.is_dir()) {
            Some(above) => trusted(above, me).and_then(|()| can_write(above)).map(|()| At::NoFolder),
            None => Err(format!("the folder of its tmux socket, {}, is gone", folder.display())),
        };
    }
    trusted(folder, me)?;
    match std::fs::symlink_metadata(path) {
        Ok(m) => {
            usable(m.file_type().is_socket(), m.uid(), me).map_err(|e| format!("{resolved} {e}"))?;
            match answers(path, outside_containers) {
                At::Socket => can_write(folder).and_then(|()| free_lock(&resolved)).map(|()| At::Socket),
                at => Ok(at),
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            can_write(folder).and_then(|()| free_lock(&resolved)).map(|()| At::Nothing)
        }
        Err(e) => Err(format!("can't look at the tmux socket {resolved}: {e}")),
    }
}

/// Who answers at `socket`. Connecting gives a server nothing until something is sent, and the
/// kernel says which process it is.
fn answers(socket: &Path, is_here: impl Fn(u32) -> bool) -> At {
    let here = |server: UnixStream| peer(&server).is_none_or(|pid| pid != 0 && is_here(pid));
    told(connect(socket).map(|answer| answer.map(here).map_err(|e| e.kind())))
}

/// What a connection's `answer` says: whether who answered is here, or why no one did; None when
/// that took too long.
fn told(answer: Option<Result<bool, ErrorKind>>) -> At {
    match answer {
        Some(Ok(true)) => At::Server,
        Some(Ok(false)) => At::Unread(IN_CONTAINER),
        Some(Err(ErrorKind::NotFound | ErrorKind::ConnectionRefused)) => At::Socket,
        Some(Err(_)) => At::Unread("its socket can't be connected to"),
        None => At::Unread("it runs, but doesn't answer"),
    }
}

/// Connects to `socket`; None when that takes too long.
fn connect(socket: &Path) -> Option<std::io::Result<UnixStream>> {
    let (tell, told) = std::sync::mpsc::channel();
    let path = socket.to_path_buf();
    // On the side: this waits for as long as a stopped server's queue is full.
    std::thread::spawn(move || tell.send(UnixStream::connect(path)));
    told.recv_timeout(ANSWER_TIMEOUT).ok()
}

/// The process that listens at the other end: 0 for one that can't be seen from here, or when the
/// kernel doesn't say.
#[cfg(target_os = "linux")]
fn peer(server: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    const SOL_SOCKET: i32 = 1;
    const SO_PEERCRED: i32 = 17;
    unsafe extern "C" {
        fn getsockopt(fd: i32, level: i32, name: i32, value: *mut std::ffi::c_void, len: *mut u32) -> i32;
    }
    // `struct ucred`: pid, uid, gid.
    let mut peer = [0u32; 3];
    let mut len = 12;
    // SAFETY: the kernel writes at most `len` bytes into `peer`, which is that long.
    let ok = unsafe { getsockopt(server.as_raw_fd(), SOL_SOCKET, SO_PEERCRED, peer.as_mut_ptr().cast(), &mut len) };
    Some(if ok == 0 && len == 12 { peer[0] } else { 0 })
}

/// macOS runs containers in a virtual machine, whose sockets can't be connected to from here.
#[cfg(not(target_os = "linux"))]
fn peer(_server: &UnixStream) -> Option<u32> {
    None
}

#[cfg(not(target_os = "linux"))]
fn outside_containers(_pid: u32) -> bool {
    true
}

/// Process `pid` is in no container (or sandbox) that this one isn't in too.
#[cfg(target_os = "linux")]
fn outside_containers(pid: u32) -> bool {
    let pid = pid.to_string();
    is_outside(&view("self"), &view(&pid), || Seen::of("self").zip(Seen::of(&pid)))
}

/// Whether a process with the view `its` is in no container that one with `own` isn't in too. One
/// with rights this process lacks can't be looked at: then what every user can see of both decides.
/// What can't be told is taken for a container.
#[cfg(target_os = "linux")]
fn is_outside(
    own: &std::io::Result<View>,
    its: &std::io::Result<View>,
    seen: impl FnOnce() -> Option<(Seen, Seen)>,
) -> bool {
    match (own, its) {
        (Ok(own), Ok(its)) => its == own,
        (Ok(_), Err(e)) if e.kind() == ErrorKind::PermissionDenied => {
            seen().is_some_and(|(own, its)| its.is_like(&own))
        }
        _ => false,
    }
}

/// The processes, users and root folder a process has: a container or a sandbox has its own of at
/// least one. A service with only a `/tmp` of its own shares them.
#[cfg(target_os = "linux")]
#[derive(PartialEq)]
struct View {
    pids: Option<PathBuf>,
    users: Option<PathBuf>,
    root: (u64, u64),
}

#[cfg(target_os = "linux")]
fn view(pid: &str) -> std::io::Result<View> {
    // Not there on a kernel without them: then there is one for all.
    let kind = |what: &str| match std::fs::read_link(format!("/proc/{pid}/ns/{what}")) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        link => link.map(Some),
    };
    let root = std::fs::metadata(format!("/proc/{pid}/root/"))?;
    Ok(View { pids: kind("pid")?, users: kind("user")?, root: (root.dev(), root.ino()) })
}

/// What any user can see of a process that tells a container or a sandbox.
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct Seen {
    status: Status,
    /// How the users in it map to those outside; None on a kernel without that.
    users: Option<String>,
}

#[cfg(target_os = "linux")]
impl Seen {
    fn of(pid: &str) -> Option<Seen> {
        let status = procs::status(if pid == "self" { std::process::id() } else { pid.parse().ok()? })?;
        Some(Seen { status, users: std::fs::read_to_string(format!("/proc/{pid}/uid_map")).ok() })
    }

    /// A process of this user or root (systemd listens for what it starts), as deep as `own`, with
    /// the same users and limits.
    fn is_like(&self, own: &Seen) -> bool {
        let (its, mine) = (&self.status, &own.status);
        [mine.uid, 0].contains(&its.uid)
            && (its.depth, &its.limits, &self.users) == (mine.depth, &mine.limits, &own.users)
    }
}

/// The server at `socket`, which says it is process `pid`, is in a container this process isn't in,
/// or this one is and it isn't: here, `pid` is another process or none. Then this is the process ID
/// it has here, 0 when it can't be seen. A sandbox that shares its processes doesn't matter for that.
#[cfg(target_os = "linux")]
pub fn elsewhere(socket: &str, pid: &str) -> Option<u32> {
    let status = |pid: u32| procs::status(pid);
    let own = status(std::process::id())?;
    // No one, when the server ended since it was asked.
    let listener = peer(&connect(Path::new(socket))?.ok()?)?;
    // Who listens may be another process (systemd), or gone since.
    let apart = listener == 0 || status(listener).is_some_and(|s| s.depth != own.depth);
    // A server may be another user's that lets this one in.
    let is_it = |pid: u32| {
        let mine = |s: Status| !s.ended && s.depth == own.depth && (pid == listener || s.uid == own.uid);
        status(pid).is_some_and(mine)
    };
    let here = !apart && pid.parse().is_ok_and(is_it);
    (!here).then_some(listener)
}

#[cfg(not(target_os = "linux"))]
pub fn elsewhere(_socket: &str, _pid: &str) -> Option<u32> {
    None
}

/// Whether what is at a socket's path, owned by `owner`, is `me`'s own socket. Not even root's is
/// used: in `/tmp` its owner is all that tells a socket from one another user put there.
fn usable(is_socket: bool, owner: u32, me: u32) -> Result<(), &'static str> {
    match is_socket {
        false => Err("is not a socket"),
        true if owner != me => Err("is another user's tmux socket"),
        true => Ok(()),
    }
}

/// Makes `socket` ready to start a server on: its `tmux-<uid>` folder when that is gone, and the
/// path itself taken, so no one can put a server of theirs there between the check and tmux's
/// start (in `/tmp` anyone can). tmux replaces a socket no server answers on.
pub fn prepare(socket: &str) -> Result<(), String> {
    let mut at = check(socket)?;
    let path = PathBuf::from(resolve(socket));
    if at == At::NoFolder
        && let Some(folder) = path.parent()
    {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(folder)
            .map_err(|e| format!("could not make {}: {e}", folder.display()))?;
        at = check(socket)?;
    }
    at.startable()?;
    if at == At::Nothing {
        std::os::unix::net::UnixListener::bind(&path)
            .map_err(|e| format!("could not make the tmux socket {}: {e}", path.display()))?;
    }
    Ok(())
}

/// A client that starts a server makes `<socket>.lock`, empty, and deletes it after: a file of that
/// name which isn't tmux's (`Cargo.lock` beside a socket `Cargo`) would be lost.
fn free_lock(socket: &str) -> Result<(), String> {
    let lock = format!("{socket}.lock");
    match std::fs::symlink_metadata(&lock) {
        Ok(m) if !m.is_file() || m.len() > 0 => Err(format!("starting tmux there would delete {lock}")),
        _ => Ok(()),
    }
}

/// Nobody but this user and root can replace `folder` (resolved) or anything above it.
fn trusted(folder: &Path, me: u32) -> Result<(), String> {
    for dir in folder.ancestors() {
        let m = std::fs::symlink_metadata(dir).map_err(|e| format!("can't look at {}: {e}", dir.display()))?;
        if !safe(&m, me) {
            return Err(format!("another user can change {}, which holds its tmux socket", dir.display()));
        }
    }
    Ok(())
}

/// Owned by this user or root, and closed to everyone else's changes, or sticky (`/tmp`: nobody
/// replaces another's files there). Its group is trusted, as tmux does for its own folder.
fn safe(dir: &Metadata, me: u32) -> bool {
    let (mode, owner) = (dir.mode(), dir.uid());
    dir.is_dir() && (owner == me || owner == 0) && (mode & 0o002 == 0 || mode & 0o1000 != 0)
}

fn can_write(folder: &Path) -> Result<(), String> {
    if writable(folder) { Ok(()) } else { Err(format!("no tmux server can start in {}", folder.display())) }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;

    use super::*;

    /// A folder this test owns, by its resolved path.
    fn folder() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    fn text(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    fn mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn an_own_socket_or_a_free_path_is_used() {
        let (_dir, dir) = folder();
        let socket = dir.join("s");
        assert_eq!(check(text(&socket)), Ok(At::Nothing));
        prepare(text(&socket)).unwrap();
        assert_eq!(check(text(&socket)), Ok(At::Socket), "taken, for tmux to replace");
        prepare(text(&socket)).unwrap();
        assert!(std::os::unix::net::UnixStream::connect(&socket).is_err(), "nothing listens there");
    }

    #[test]
    fn a_path_that_is_not_plain_is_refused() {
        for bad in ["", "-x", "rel/s", "/a\nb", "/a\u{1b}b", "/", "/tmp/.."] {
            assert!(check(bad).is_err() && prepare(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_file_or_a_link_in_the_sockets_place_is_kept() {
        let (_dir, dir) = folder();
        let (file, link, real) = (dir.join("notes"), dir.join("link"), dir.join("real"));
        std::fs::write(&file, "mine").unwrap();
        let _server = UnixListener::bind(&real).unwrap();
        symlink(&real, &link).unwrap();
        assert!(check(text(&file)).unwrap_err().ends_with("is not a socket"));
        assert!(prepare(text(&file)).is_err() && prepare(text(&link)).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
    }

    #[test]
    fn another_users_socket_or_folder_is_refused() {
        let (_dir, dir) = folder();
        let socket = dir.join("s");
        let _server = UnixListener::bind(&socket).unwrap();
        // The same files, seen by a user who doesn't own them.
        let why = check_as(text(&socket), getuid() + 1).unwrap_err();
        assert!(why.contains("another user"), "{why}");
        assert_eq!(usable(true, 501, 501), Ok(()));
        assert_eq!(usable(true, 502, 501), Err("is another user's tmux socket"));
        assert_eq!(usable(true, 0, 501), Err("is another user's tmux socket"), "not even root's");
        let m = std::fs::symlink_metadata(&dir).unwrap();
        assert!(safe(&m, getuid()) && (getuid() == 0 || !safe(&m, getuid() + 1)));
    }

    #[test]
    fn a_folder_anyone_can_change_is_refused_unless_sticky() {
        let (_dir, dir) = folder();
        let open = dir.join("open");
        std::fs::create_dir_all(open.join("in")).unwrap();
        let socket = open.join("in/s");
        mode(&open, 0o777);
        assert!(check(text(&socket)).unwrap_err().starts_with("another user can change"));
        mode(&open, 0o1777);
        assert_eq!(check(text(&socket)), Ok(At::Nothing));
        mode(&open, 0o775);
        assert_eq!(check(text(&socket)), Ok(At::Nothing), "a group is trusted, as tmux does");
    }

    #[test]
    fn only_tmuxs_own_folder_is_made_again() {
        let (_dir, dir) = folder();
        let gone = check(text(&dir.join("gone/s"))).unwrap_err();
        assert!(gone.ends_with("/gone, is gone"), "{gone}");
        let own = dir.join(format!("tmux-{}/default", getuid()));
        assert_eq!(check(text(&own)), Ok(At::NoFolder));
        prepare(text(&own)).unwrap();
        assert_eq!(std::fs::metadata(own.parent().unwrap()).unwrap().mode() & 0o777, 0o700);
        // Not where anyone could make it first.
        std::fs::remove_dir_all(own.parent().unwrap()).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(check(text(&own)).unwrap_err().contains("another user can change"));
    }

    /// tmux makes a lock beside the socket, also where a stopped server left its socket.
    #[test]
    fn no_server_is_started_in_a_folder_that_cannot_be_written_to() {
        let (_dir, dir) = folder();
        let socket = dir.join("s");
        let server = UnixListener::bind(&socket).unwrap();
        mode(&dir, 0o555);
        // Root can write anywhere.
        if !writable(&dir) {
            assert_eq!(check(text(&socket)), Ok(At::Server), "one that runs is only asked");
            drop(server);
            no_one_answers(&socket);
            assert!(check(text(&socket)).unwrap_err().contains("no tmux server can start in"));
        }
        mode(&dir, 0o755);
    }

    #[test]
    fn a_path_too_long_for_a_socket_is_refused() {
        let (_dir, dir) = folder();
        assert!(check(text(&dir.join("x".repeat(MAX_PATH)))).unwrap_err().ends_with("is too long"));
    }

    #[test]
    fn sockets_are_named_by_their_real_folder() {
        let (_dir, dir) = folder();
        std::fs::create_dir(dir.join("real")).unwrap();
        symlink(dir.join("real"), dir.join("link")).unwrap();
        assert_eq!(resolve(text(&dir.join("link/s"))), text(&dir.join("real/s")));
        assert_eq!(resolve(text(&dir.join("link/gone/s"))), text(&dir.join("real/gone/s")));
        assert_eq!(resolve("/no/such/s"), "/no/such/s");
        assert_eq!(resolve("src/s"), "src/s", "not to depend on where this runs");
        assert!(check("src/s").is_err());
        assert!(check(text(&dir.join("link/s"))).unwrap_err().ends_with("is a link now"));
        assert!(prepare(text(&dir.join("link/s"))).is_err() && !dir.join("real/s").exists());
    }

    /// Waits for that: a program another test starts may hold a closed socket for a moment.
    fn no_one_answers(socket: &Path) {
        let gone = (0..200).any(|_| {
            let gone = answers(socket, |_| true) == At::Socket;
            if !gone {
                std::thread::sleep(Duration::from_millis(20));
            }
            gone
        });
        assert!(gone, "still answers");
    }

    #[test]
    fn who_answers_is_told_from_no_one() {
        let (_dir, dir) = folder();
        let socket = dir.join("s");
        let server = UnixListener::bind(&socket).unwrap();
        assert_eq!(check(text(&socket)), Ok(At::Server), "this process");
        drop(server);
        no_one_answers(&socket);
        assert_eq!(check(text(&socket)), Ok(At::Socket));
        assert_eq!(answers(&dir.join("none"), |_| true), At::Socket);
    }

    #[test]
    fn a_file_tmux_would_delete_as_its_lock_keeps_a_server_from_starting() {
        let (_dir, dir) = folder();
        let (socket, lock) = (dir.join("Cargo"), dir.join("Cargo.lock"));
        std::fs::write(&lock, "").unwrap();
        assert_eq!(check(text(&socket)), Ok(At::Nothing), "tmux's own is empty");
        std::fs::write(&lock, "[[package]]").unwrap();
        for refused in [check(text(&socket)).map(|_| ()), prepare(text(&socket))] {
            assert!(refused.unwrap_err().contains("would delete"));
        }
        let server = UnixListener::bind(&socket).unwrap();
        assert_eq!(check(text(&socket)), Ok(At::Server), "one that runs is only asked");
        drop(server);
        no_one_answers(&socket);
        for refused in [check(text(&socket)).map(|_| ()), prepare(text(&socket))] {
            assert!(refused.unwrap_err().contains("would delete"), "nor where one was killed");
        }
        assert_eq!(std::fs::read(&lock).unwrap(), b"[[package]]");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_server_that_is_not_here_is_not_started_or_connected_to() {
        let (_dir, dir) = folder();
        let socket = dir.join("s");
        let _server = UnixListener::bind(&socket).unwrap();
        assert_eq!(answers(&socket, |pid| pid == std::process::id()), At::Server);
        let at = answers(&socket, |_| false);
        assert_eq!(at, At::Unread(IN_CONTAINER));
        assert!(at.startable().is_err() && At::Socket.startable().is_ok() && At::Nothing.startable().is_ok());
    }

    #[test]
    fn only_a_server_that_is_here_is_connected_to() {
        assert_eq!(told(Some(Ok(true))), At::Server);
        assert_eq!(told(Some(Err(ErrorKind::ConnectionRefused))), At::Socket);
        for answer in [Some(Ok(false)), Some(Err(ErrorKind::PermissionDenied)), None] {
            assert!(matches!(told(answer), At::Unread(_)), "{answer:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_is_gone_is_not_on_this_machine() {
        assert!(outside_containers(std::process::id()));
        assert!(!outside_containers(u32::MAX));
        let (_dir, dir) = folder();
        let _server = UnixListener::bind(dir.join("s")).unwrap();
        let server = connect(&dir.join("s")).unwrap().unwrap();
        assert_eq!(peer(&server), Some(std::process::id()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_with_a_view_of_its_own_is_in_a_container() {
        let view = |pids: &str, users: Option<&str>, root| {
            Ok(View { pids: Some(pids.into()), users: users.map(PathBuf::from), root: (1, root) })
        };
        let unseen = || -> Option<(Seen, Seen)> { panic!("its view tells") };
        let own = view("pid:[1]", Some("user:[1]"), 2);
        assert!(is_outside(&own, &view("pid:[1]", Some("user:[1]"), 2), unseen));
        assert!(!is_outside(&own, &view("pid:[9]", Some("user:[1]"), 2), unseen), "processes");
        assert!(!is_outside(&own, &view("pid:[1]", Some("user:[9]"), 2), unseen), "users");
        assert!(!is_outside(&own, &view("pid:[1]", Some("user:[1]"), 9), unseen), "root folder");
        assert!(is_outside(&view("pid:[1]", None, 2), &view("pid:[1]", None, 2), unseen), "a kernel without them");
        // It can't be looked at.
        let denied = || Err(ErrorKind::PermissionDenied.into());
        let both = |change: fn(&mut Seen)| {
            let own = Seen::of("self").unwrap();
            let mut its = own.clone();
            change(&mut its);
            Some((own, its))
        };
        assert!(is_outside(&own, &denied(), || both(|_| {})));
        assert!(!is_outside(&own, &denied(), || both(|s| s.status.depth += 1)));
        assert!(!is_outside(&own, &denied(), || None));
        assert!(!is_outside(&own, &Err(ErrorKind::NotFound.into()), unseen), "gone");
        assert!(!is_outside(&denied(), &own, unseen));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_with_more_rights_is_told_by_what_all_can_see() {
        let mut own = Seen::of("self").unwrap();
        own.status.uid = 501;
        let its = |change: fn(&mut Seen)| {
            let mut its = own.clone();
            change(&mut its);
            its.is_like(&own)
        };
        assert!(its(|_| {}));
        assert!(its(|s| s.status.uid = 0), "systemd's");
        assert!(!its(|s| s.status.uid = u32::MAX), "another user's");
        assert!(!its(|s| s.status.depth += 1), "in a container");
        assert!(!its(|s| s.status.limits[0].push('1')), "in a sandbox");
        assert!(!its(|s| s.status.limits[1].push('1')), "in a sandbox");
        assert!(!its(|s| s.users = Some("0 1000 1".into())), "with users of its own");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_whose_process_is_not_here_is_elsewhere() {
        let (_dir, dir) = folder();
        let socket = dir.join("s");
        let _server = UnixListener::bind(&socket).unwrap();
        let own = std::process::id();
        assert_eq!(elsewhere(text(&socket), &own.to_string()), None, "whatever its program is called");
        assert_eq!(elsewhere(text(&dir.join("gone")), "x"), None, "it ended");
        for pid in ["4294967295", "", "x"] {
            assert_eq!(elsewhere(text(&socket), pid), Some(own), "{pid:?}");
        }
    }

    #[test]
    fn the_default_and_current_sockets_are_tmuxs() {
        let (_dir, dir) = folder();
        let own = format!("tmux-{}/default", getuid());
        assert_eq!(default_socket(Some(dir.clone().into())), text(&dir.join(&own)));
        let tmp = Path::new("/tmp").canonicalize().unwrap().join(&own);
        for unset in [None, Some("".into()), Some("/no/such/folder".into())] {
            assert_eq!(default_socket(unset), text(&tmp), "tmux falls back to /tmp");
        }
        assert_eq!(current_socket(None, "/d"), "/d");
        assert_eq!(current_socket(Some("".into()), "/d"), "/d");
        assert_eq!(current_socket(Some(format!("{}/s,12,0", text(&dir))), "/d"), text(&dir.join("s")));
    }

    #[test]
    fn a_socket_keeps_its_path_when_folders_above_it_go() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(real.join("real/x/y")).unwrap();
        std::os::unix::fs::symlink(real.join("real"), real.join("link")).unwrap();
        let socket = real.join("link/x/y/s");
        let saved = resolve(socket.to_str().unwrap());
        assert_eq!(saved, real.join("real/x/y/s").to_str().unwrap());
        std::fs::remove_dir(real.join("real/x/y")).unwrap();
        assert_eq!(resolve(socket.to_str().unwrap()), saved);
        std::fs::remove_dir(real.join("real/x")).unwrap();
        assert_eq!(resolve(socket.to_str().unwrap()), saved);
        assert_eq!(resolve("rel"), "rel");
    }
}
