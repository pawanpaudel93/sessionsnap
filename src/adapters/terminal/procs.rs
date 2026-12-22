//! The process table, for terminals that don't say which agent runs in a tab (tmux): each
//! process's parent, when it started, and its arguments exactly as they were passed (from
//! `/proc/<pid>/cmdline` on Linux, `sysctl kern.procargs2` on macOS; never from `ps`, which joins
//! them with spaces). Also the sockets tmux's servers listen on, wherever they are.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Result, bail};

use crate::adapters::process::Runner;

#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub started: SystemTime,
}

/// A tmux server: its process and the socket it listens on, an absolute path.
#[derive(Debug, Clone, PartialEq)]
pub struct Server {
    pub pid: u32,
    pub socket: String,
}

/// What a terminal adapter needs from the process table; faked in tests.
pub trait Processes {
    /// Every process.
    fn list(&self) -> Result<Vec<Proc>>;
    /// Process `pid`'s arguments, program first; None when they can't be read (gone, not ours).
    fn argv(&self, pid: u32) -> Option<Vec<String>>;
    /// Every tmux server of this user, by socket. tmux itself can only be asked about a server
    /// whose socket is known, and `-S`, `-L` and `TMUX_TMPDIR` put it anywhere.
    fn tmux_servers(&self) -> Result<Vec<Server>>;
}

/// The real process table: `ps` for parents and ages, the OS for arguments.
pub struct System<R: Runner> {
    pub runner: R,
}

impl<R: Runner> Processes for System<R> {
    fn list(&self) -> Result<Vec<Proc>> {
        let args: Vec<String> = ["-A", "-o", "pid=", "-o", "ppid=", "-o", "etime="].map(String::from).to_vec();
        let out = self.runner.run_timeout("ps", &args, std::time::Duration::from_secs(15))?;
        if !out.success {
            bail!("`ps` failed: {}", out.stderr.trim());
        }
        Ok(parse_ps(&out.stdout, SystemTime::now()))
    }

    fn argv(&self, pid: u32) -> Option<Vec<String>> {
        argv_of(pid)
    }

    fn tmux_servers(&self) -> Result<Vec<Server>> {
        let args: Vec<String> = ["-A", "-o", "pid=", "-o", "uid=", "-o", "comm="].map(String::from).to_vec();
        let out = self.runner.run_timeout("ps", &args, Duration::from_secs(15))?;
        if !out.success {
            bail!("`ps` failed: {}", out.stderr.trim());
        }
        // Only our own: another user's server (root could read it) is not ours to save.
        let pids = parse_tmux_pids(&out.stdout, crate::adapters::getuid());
        let mut servers = if pids.is_empty() { vec![] } else { listening(&self.runner, &pids)? };
        servers.retain(|s| s.socket.starts_with('/') && !crate::domain::model::has_control(&s.socket));
        servers.sort_by(|a, b| (&a.socket, a.pid).cmp(&(&b.socket, b.pid)));
        servers.dedup();
        Ok(servers)
    }
}

/// The tmux processes of user `uid` in `ps -o pid= -o uid= -o comm=` lines. The name is `tmux`, or
/// a path to it (macOS), or `tmux: server` (Linux); clients are in it too, but listen on nothing.
pub fn parse_tmux_pids(text: &str, uid: u32) -> Vec<u32> {
    text.lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim().split_once(char::is_whitespace)?;
            let (owner, name) = rest.trim_start().split_once(char::is_whitespace)?;
            // A leading `-`: started as a login shell (a terminal's own command).
            let name = name.trim().rsplit('/').next()?.trim_start_matches('-');
            // `tmux`, `tmux: server`, or a build kept beside it (`tmux-3.5a`, `tmux3.5a: server`).
            let rest = name.strip_prefix("tmux")?;
            let version = rest.strip_prefix('-').unwrap_or(rest).starts_with(|c: char| c.is_ascii_digit());
            (owner.parse() == Ok(uid) && (rest.is_empty() || rest.starts_with(':') || version))
                .then(|| pid.parse().ok())?
        })
        .collect()
}

/// `socket` as its server was given it: a relative one is relative to `folder`, where it runs.
fn absolute(socket: &str, folder: impl FnOnce() -> Option<PathBuf>) -> Option<String> {
    if socket.starts_with('/') {
        return Some(socket.to_string());
    }
    let relative = Path::new(socket).strip_prefix(".").unwrap_or(Path::new(socket));
    Some(folder()?.join(relative).to_str()?.to_string())
}

/// The sockets with a path that `pids` listen on, from `/proc`.
#[cfg(target_os = "linux")]
fn listening<R: Runner>(_runner: &R, pids: &[u32]) -> Result<Vec<Server>> {
    let mut servers = vec![];
    for &pid in pids {
        // Gone since `ps`, or not readable: nothing to list.
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { continue };
        // Every program's socket is listed, and a path is any bytes.
        let Ok(table) = std::fs::read(format!("/proc/{pid}/net/unix")) else { continue };
        let table = String::from_utf8_lossy(&table);
        let held: Vec<String> = fds
            .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok()?.to_str().map(str::to_string))
            .filter_map(|link| Some(link.strip_prefix("socket:[")?.strip_suffix(']')?.to_string()))
            .collect();
        let folder = || std::fs::read_link(format!("/proc/{pid}/cwd")).ok().map(undeleted);
        servers.extend(
            parse_proc_net_unix(&table)
                .into_iter()
                .filter(|(inode, _)| held.contains(inode))
                .filter_map(|(_, path)| Some(Server { pid, socket: absolute(&path, folder)? }))
                .filter(|s| same_files(pid) || same_file(s)),
        );
    }
    Ok(servers)
}

/// The folder of a `/proc/<pid>/cwd` link, which gets " (deleted)" after it once the folder is gone.
#[cfg(target_os = "linux")]
fn undeleted(folder: PathBuf) -> PathBuf {
    match folder.to_str().and_then(|f| f.strip_suffix(" (deleted)")) {
        Some(was) if !folder.exists() => was.into(),
        _ => folder,
    }
}

/// `pid` sees the same files as this process (the same mount namespace).
#[cfg(target_os = "linux")]
fn same_files(pid: u32) -> bool {
    let view = |pid: &str| std::fs::read_link(format!("/proc/{pid}/ns/mnt")).ok();
    view("self") == view(&pid.to_string())
}

/// A server in a container names a path of its own: here that is another file, or none, unless
/// the folder is shared.
#[cfg(target_os = "linux")]
fn same_file(s: &Server) -> bool {
    use std::os::unix::fs::MetadataExt;
    let file = |path: &str| std::fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()));
    let here = file(&s.socket);
    here.is_some() && here == file(&format!("/proc/{}/root{}", s.pid, s.socket))
}

/// The sockets with a path that `pids` have open, from macOS's own `lsof`. A client's end has no
/// path, so these are the servers'.
#[cfg(not(target_os = "linux"))]
fn listening<R: Runner>(runner: &R, pids: &[u32]) -> Result<Vec<Server>> {
    let list = pids.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
    let lsof = |what: &[&str]| -> Result<Vec<(u32, String)>> {
        let args = ["-n", "-P", "-w", "-a", "-p", &list, "-F", "pn"];
        let args: Vec<String> = args.iter().chain(what).map(|a| a.to_string()).collect();
        // It exits 1 when one of the processes has no match (or is gone): what it printed counts.
        let out = runner.run_timeout("/usr/sbin/lsof", &args, Duration::from_secs(15))?;
        let found = parse_lsof(&out.stdout);
        if found.is_empty() && !out.stderr.trim().is_empty() {
            bail!("`lsof` failed: {}", out.stderr.trim());
        }
        Ok(found)
    };
    let sockets: Vec<_> = lsof(&["-U"])?.into_iter().filter(|(_, n)| !n.starts_with("->")).collect();
    let folders = if sockets.iter().any(|(_, n)| !n.starts_with('/')) { lsof(&["-d", "cwd"])? } else { vec![] };
    let folder = |pid| folders.iter().find(|(p, _)| *p == pid).map(|(_, n)| PathBuf::from(n));
    Ok(sockets.into_iter().filter_map(|(pid, n)| Some(Server { pid, socket: absolute(&n, || folder(pid))? })).collect())
}

/// The (inode, path) of each listening socket with a path in `/proc/<pid>/net/unix`: `Num RefCount
/// Protocol Flags Type St Inode Path`, where a listening one has the flag 0x10000.
#[cfg(any(target_os = "linux", test))]
pub fn parse_proc_net_unix(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let mut rest = line;
            let mut fields = vec![];
            for _ in 0..7 {
                let (field, tail) = rest.trim_start().split_once(' ')?;
                fields.push(field);
                rest = tail;
            }
            let listens = u32::from_str_radix(fields[3], 16).ok()? & 0x10000 != 0;
            // `@…` is an abstract socket: a name, not a path.
            (listens && !rest.is_empty() && !rest.starts_with('@')).then(|| (fields[6].to_string(), rest.to_string()))
        })
        .collect()
}

/// The (pid, name) pairs in `lsof -F pn` output: a `p<pid>` line, then an `n<name>` line per file.
#[cfg(any(not(target_os = "linux"), test))]
pub fn parse_lsof(text: &str) -> Vec<(u32, String)> {
    let (mut pid, mut out) = (None, vec![]);
    for line in text.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse().ok();
        } else if let (Some(pid), Some(name)) = (pid, line.strip_prefix('n').filter(|n| !n.is_empty())) {
            out.push((pid, unescape(name)));
        }
    }
    out
}

/// A name as `lsof` prints it, with its `\\` and `\xNN` (a byte it can't show) undone.
#[cfg(any(not(target_os = "linux"), test))]
fn unescape(name: &str) -> String {
    let (mut out, mut rest) = (vec![], name.as_bytes());
    let digit = |b: u8| char::from(b).to_digit(16).and_then(|d| u8::try_from(d).ok());
    while let [first, tail @ ..] = rest {
        let (byte, used) = match rest {
            [b'\\', b'\\', ..] => (b'\\', 2),
            [b'\\', b'x', a, b, ..] => match (digit(*a), digit(*b)) {
                (Some(a), Some(b)) => (a * 16 + b, 4),
                _ => (b'\\', 1),
            },
            _ => (*first, 1),
        };
        out.push(byte);
        rest = &tail[used - 1..];
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `ps -o pid= -o ppid= -o etime=` lines; lines that don't parse are skipped.
pub fn parse_ps(text: &str, now: SystemTime) -> Vec<Proc> {
    text.lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace();
            let pid = f.next()?.parse().ok()?;
            let ppid = f.next()?.parse().ok()?;
            let age = parse_etime(f.next()?)?;
            Some(Proc { pid, ppid, started: now.checked_sub(Duration::from_secs(age))? })
        })
        .collect()
}

/// Seconds in `ps`'s elapsed time: `[[dd-]hh:]mm:ss`.
pub fn parse_etime(text: &str) -> Option<u64> {
    let (days, clock) = match text.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().ok()?, rest),
        None => (0, text),
    };
    let parts: Vec<u64> = clock.split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let secs = match parts[..] {
        [m, s] => m * 60 + s,
        [h, m, s] => h * 3600 + m * 60 + s,
        _ => return None,
    };
    Some(days * 86_400 + secs)
}

/// NUL-terminated words, as `/proc/<pid>/cmdline` holds them. An empty argument stays: dropping
/// it would shift the values after it onto other flags.
pub fn split_nul(bytes: &[u8]) -> Vec<String> {
    let Some(words) = bytes.strip_suffix(&[0]) else { return vec![] };
    words.split(|&b| b == 0).map(|w| String::from_utf8_lossy(w).into_owned()).collect()
}

#[cfg(target_os = "linux")]
fn argv_of(pid: u32) -> Option<Vec<String>> {
    let words = split_nul(&std::fs::read(format!("/proc/{pid}/cmdline")).ok()?);
    (!words.is_empty()).then_some(words)
}

#[cfg(target_os = "macos")]
fn argv_of(pid: u32) -> Option<Vec<String>> {
    procargs2(&macos::procargs2(pid)?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn argv_of(_pid: u32) -> Option<Vec<String>> {
    None
}

/// The arguments in a `kern.procargs2` buffer: argc (a native-endian i32), the executable's path,
/// NUL padding, then argc NUL-terminated arguments (the environment follows; it is never read).
pub fn procargs2(buf: &[u8]) -> Option<Vec<String>> {
    let argc = usize::try_from(i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?)).ok()?;
    let rest = &buf[4..];
    let path_end = rest.iter().position(|&b| b == 0)?;
    let start = path_end + rest[path_end..].iter().position(|&b| b != 0)?;
    let words: Vec<String> =
        rest[start..].split(|&b| b == 0).take(argc).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
    (argc > 0 && words.len() == argc).then_some(words)
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;

    const CTL_KERN: i32 = 1;
    const KERN_ARGMAX: i32 = 8;
    const KERN_PROCARGS2: i32 = 49;

    unsafe extern "C" {
        fn sysctl(
            name: *mut i32,
            namelen: u32,
            old: *mut c_void,
            oldlen: *mut usize,
            new: *mut c_void,
            newlen: usize,
        ) -> i32;
    }

    /// The raw `kern.procargs2` buffer of `pid`.
    pub fn procargs2(pid: u32) -> Option<Vec<u8>> {
        let mut argmax: i32 = 0;
        let mut len = std::mem::size_of::<i32>();
        let mut mib = [CTL_KERN, KERN_ARGMAX];
        // SAFETY: `mib` names an int, written into `argmax` whose size `len` holds.
        let ok = unsafe { sysctl(mib.as_mut_ptr(), 2, (&raw mut argmax).cast(), &mut len, std::ptr::null_mut(), 0) };
        if ok != 0 || argmax <= 0 {
            return None;
        }
        let mut buf = vec![0u8; usize::try_from(argmax).ok()?];
        let mut len = buf.len();
        let mut mib = [CTL_KERN, KERN_PROCARGS2, i32::try_from(pid).ok()?];
        // SAFETY: the kernel writes at most `len` bytes into `buf`, and sets `len` to how many.
        let ok = unsafe { sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
        (ok == 0).then(|| {
            buf.truncate(len);
            buf
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ps_ages_in_every_form() {
        assert_eq!(parse_etime("05:07"), Some(307));
        assert_eq!(parse_etime("02:05:07"), Some(7507));
        assert_eq!(parse_etime("3-02:05:07"), Some(3 * 86_400 + 7507));
        assert_eq!(parse_etime("x"), None);
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let procs = parse_ps("  10     1   01:40\n bad line\n 11 10 00:05\n", now);
        assert_eq!(procs.len(), 2);
        assert_eq!(procs[0], Proc { pid: 10, ppid: 1, started: now - Duration::from_secs(100) });
    }

    #[test]
    fn finds_this_users_tmux_processes() {
        let ps = "  10   501 tmux\n 11 501 tmux: server\n 12 501 /opt/home brew/bin/tmux\n 13 0 tmux\n\
                  14 501 tmuxinator\n 15 501 -zsh\n bad\n 16 501 -tmux\n\
                  17 501 tmux-3.5a: serv\n 18 501 /opt/tmux3.4\n 19 501 tmux-mem-cpu\n";
        assert_eq!(parse_tmux_pids(ps, 501), [10, 11, 12, 16, 17, 18]);
    }

    #[test]
    fn reads_listening_sockets_with_a_path() {
        let table = "Num       RefCount Protocol Flags    Type St Inode Path\n\
            00000000bb7d6992: 00000002 00000000 00010000 0001 01  3509 /tmp/tmux-0/default\n\
            00000000c01debff: 00000002 00000000 00010000 0001 01   180 /w/my pipe/s.sock\n\
            00000000a6d4c009: 00000003 00000000 00000000 0001 03  1253 /tmp/tmux-0/default\n\
            00000000a6d4c00a: 00000002 00000000 00010000 0001 01  1254 @abstract\n\
            000000007eba2f9f: 00000003 00000000 00000000 0001 03  3506\n";
        let found = parse_proc_net_unix(table);
        let found: Vec<_> = found.iter().map(|(i, p)| (i.as_str(), p.as_str())).collect();
        assert_eq!(found, [("3509", "/tmp/tmux-0/default"), ("180", "/w/my pipe/s.sock")]);
    }

    #[test]
    fn reads_lsof_names_by_process() {
        let out = "p10\nf6\nn/private/tmp/tmux-501/default\nf7\nn->0x1234\np11\nf6\nn./s.sock\nf8\nn\n";
        let want = [(10, "/private/tmp/tmux-501/default"), (10, "->0x1234"), (11, "./s.sock")];
        assert_eq!(parse_lsof(out), want.map(|(p, n)| (p, n.to_string())));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_that_is_gone_keeps_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let odd = dir.path().join("x (deleted)");
        assert_eq!(undeleted(odd.clone()), dir.path().join("x"));
        std::fs::create_dir(&odd).unwrap();
        assert_eq!(undeleted(odd.clone()), odd, "really called that");
        assert_eq!(undeleted("/w".into()), Path::new("/w"));
    }

    #[test]
    fn undoes_what_lsof_escapes() {
        assert_eq!(unescape(r"/w/caf\xc3\xa9/a\\b"), r"/w/café/a\b");
        assert_eq!(unescape(r"/w/\xzz\"), r"/w/\xzz\", "not an escape: as it is");
        assert_eq!(unescape("/w/日本"), "/w/日本");
    }

    /// `ps` naming this test as a tmux server.
    #[cfg(target_os = "linux")]
    struct Ps(u32);
    #[cfg(target_os = "linux")]
    impl Runner for Ps {
        fn run(&self, program: &str, _: &[String]) -> Result<crate::adapters::process::Output> {
            assert_eq!(program, "ps");
            let stdout = format!("{} {} tmux: server\n1 {} init\n", std::process::id(), self.0, self.0);
            Ok(crate::adapters::process::Output { success: true, stdout, stderr: String::new() })
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_the_sockets_this_process_listens_on() {
        use std::os::unix::{ffi::OsStrExt, net::UnixListener};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("a b.sock");
        let _server = UnixListener::bind(&socket).unwrap();
        // Another program's name that isn't UTF-8 must not hide the rest.
        let _odd = UnixListener::bind(dir.path().join(std::ffi::OsStr::from_bytes(b"\xff"))).unwrap();
        let find = |uid| System { runner: Ps(uid) }.tmux_servers().unwrap();
        let wanted = Server { pid: std::process::id(), socket: socket.to_str().unwrap().into() };
        assert!(find(crate::adapters::getuid()).contains(&wanted));
        assert_eq!(find(crate::adapters::getuid() + 1), [], "another user's");
    }

    #[test]
    fn a_relative_socket_is_in_its_servers_folder() {
        let never = || -> Option<PathBuf> { panic!("not needed") };
        assert_eq!(absolute("/a/s", never).as_deref(), Some("/a/s"));
        assert_eq!(absolute("./s", || Some("/w/p".into())).as_deref(), Some("/w/p/s"));
        assert_eq!(absolute("run/s", || Some("/w/p".into())).as_deref(), Some("/w/p/run/s"));
        assert_eq!(absolute("s", || None), None);
    }

    #[test]
    fn reads_exact_arguments() {
        assert_eq!(split_nul(b"claude\0--add-dir\0/a b\0"), ["claude", "--add-dir", "/a b"]);
        // `--model "$UNSET" --permission-mode plan`: the empty value keeps its place.
        let empty = split_nul(b"claude\0--model\0\0--permission-mode\0plan\0");
        assert_eq!(empty, ["claude", "--model", "", "--permission-mode", "plan"]);
        assert!(split_nul(b"").is_empty());
        let mut buf = 3i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/usr/bin/claude\0\0\0claude\0--add-dir\0/a b\0HOME=/x\0");
        assert_eq!(procargs2(&buf).unwrap(), ["claude", "--add-dir", "/a b"]);
        assert_eq!(procargs2(&buf[..10]), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn reads_this_process_arguments() {
        let argv = argv_of(std::process::id()).unwrap();
        assert_eq!(argv, std::env::args().collect::<Vec<_>>());
    }
}
