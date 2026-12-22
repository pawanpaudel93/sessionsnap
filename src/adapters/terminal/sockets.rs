//! Which tmux sockets are safe to use. A tmux client hands its whole environment to the server it
//! connects to, and types this user's commands there, so connecting to another user's server is
//! already a compromise. tmux checks its own folder (`tmux-<uid>`); a path from the process table
//! or a snapshot is checked here first.

use std::ffi::OsString;
use std::fs::Metadata;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::adapters::{getuid, writable};
use crate::domain::model::has_control;

/// The longest path a socket address holds, on macOS (Linux: 107).
const MAX_PATH: usize = 103;

/// `socket` with the links in its folder resolved, so one server has one path (macOS's `/tmp` is a
/// link). Folders that are gone are kept as they are, below the nearest one that is there.
pub fn resolve(socket: &str) -> String {
    let path = Path::new(socket);
    let resolved = || {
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
    /// This user's socket.
    Socket,
    /// Nothing, in a folder where a server can be started.
    Nothing,
    /// Not even its folder: tmux's own `tmux-<uid>`, which a reboot removes from `/tmp`.
    NoFolder,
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
    // Used by the resolved path only: a link could be pointed elsewhere after this.
    let resolved = resolve(socket);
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
            usable(m.file_type().is_socket(), m.uid(), me).map(|()| At::Socket).map_err(|e| format!("{resolved} {e}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => can_write(folder).map(|()| At::Nothing),
        Err(e) => Err(format!("can't look at the tmux socket {resolved}: {e}")),
    }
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
    if at == At::Nothing {
        std::os::unix::net::UnixListener::bind(&path)
            .map_err(|e| format!("could not make the tmux socket {}: {e}", path.display()))?;
    }
    Ok(())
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
