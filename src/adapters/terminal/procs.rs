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

/// The tmux servers of this user.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Found {
    pub servers: Vec<Server>,
    /// Processes of servers whose sockets can't be told: Linux shows them only of a process with no
    /// more rights than this one (a setgid tmux has more, and so has one started by a desktop login).
    /// `servers` has the ones they may be on.
    pub hidden: Vec<u32>,
}

/// What a terminal adapter needs from the process table; faked in tests.
pub trait Processes {
    /// Every process.
    fn list(&self) -> Result<Vec<Proc>>;
    /// Process `pid`'s arguments, program first; None when they can't be read (gone, not ours).
    fn argv(&self, pid: u32) -> Option<Vec<String>>;
    /// Every tmux server of this user, by socket. tmux itself can only be asked about a server
    /// whose socket is known, and `-S`, `-L` and `TMUX_TMPDIR` put it anywhere.
    fn tmux_servers(&self) -> Result<Found>;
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

    fn tmux_servers(&self) -> Result<Found> {
        // Only our own: another user's server (root could read it) is not ours to save.
        let tmux = tmux_processes(&self.runner, crate::adapters::getuid())?;
        let pids: Vec<u32> = tmux.iter().map(|&(pid, _)| pid).collect();
        let mut found = if pids.is_empty() { Found::default() } else { listening(&self.runner, &pids)? };
        let servers = &mut found.servers;
        servers.retain(|s| s.socket.starts_with('/') && !crate::domain::model::has_control(&s.socket));
        drop_children(servers, &tmux);
        servers.sort_by(|a, b| (&a.socket, a.pid).cmp(&(&b.socket, b.pid)));
        servers.dedup();
        Ok(found)
    }
}

/// Drops the servers that are a child of another on the same socket: a server that starts a program
/// is, for a moment, two processes with its name and socket. `tmux` holds (process, parent) pairs.
fn drop_children(servers: &mut Vec<Server>, tmux: &[(u32, u32)]) {
    let all = servers.clone();
    let parent = |pid| tmux.iter().find(|(p, _)| *p == pid).map(|(_, parent)| *parent);
    servers.retain(|s| !all.iter().any(|o| Some(o.pid) == parent(s.pid) && o.socket == s.socket));
}

/// `name`, a process's, is tmux's: `tmux`, or a path to it (macOS), or `tmux: server` (Linux), or a
/// build kept beside it (`tmux-3.5a`, `tmux3.5a: server`). Linux names a client too (`tmux: client`):
/// it is not a server, even if it holds a listening socket of the program that started it.
fn is_tmux(name: &str) -> bool {
    // A leading `-`: started as a login shell (a terminal's own command).
    let name = name.rsplit('/').next().unwrap_or(name).trim_start_matches('-');
    name.strip_prefix("tmux").is_some_and(|rest| {
        let version = rest.strip_prefix('-').unwrap_or(rest).starts_with(|c: char| c.is_ascii_digit());
        (rest.is_empty() || rest.starts_with(':') || version) && !rest.contains(": c")
    })
}

/// The tmux processes of user `uid` and their parents, from `/proc`: not every `ps` names a
/// process's user (BusyBox's).
#[cfg(target_os = "linux")]
fn tmux_processes<R: Runner>(_runner: &R, uid: u32) -> Result<Vec<(u32, u32)>> {
    let table = std::fs::read_dir("/proc").map_err(|e| anyhow::anyhow!("can't read /proc: {e}"))?;
    let pids = table.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok());
    let tmux = |pid| status(pid).filter(|s| s.is_tmux_of(uid)).map(|s| (pid, s.ppid));
    Ok(pids.filter_map(tmux).collect())
}

/// The tmux processes of user `uid` and their parents, from `ps`.
#[cfg(not(target_os = "linux"))]
fn tmux_processes<R: Runner>(runner: &R, uid: u32) -> Result<Vec<(u32, u32)>> {
    // `-ww`: macOS's cuts a long path to tmux (Nix's, say) at 80 columns otherwise.
    let args = ["-A", "-ww", "-o", "pid=", "-o", "ppid=", "-o", "uid=", "-o", "comm="];
    let args: Vec<String> = args.map(String::from).to_vec();
    let out = runner.run_timeout("ps", &args, Duration::from_secs(15))?;
    if !out.success {
        bail!("`ps` failed: {}", out.stderr.trim());
    }
    Ok(parse_tmux(&out.stdout, uid))
}

/// What `/proc/<pid>/status`, which every user can read, says of a process.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Status {
    name: String,
    /// Ended, and waiting for its parent to see it.
    pub(super) ended: bool,
    ppid: u32,
    /// The user it acts as.
    pub(super) uid: u32,
    /// How many levels of containers it is in, seen from here.
    pub(super) depth: usize,
    /// Whether it can gain rights, and the kind of filter on its system calls: a sandbox sets both.
    pub(super) limits: [String; 2],
}

#[cfg(target_os = "linux")]
impl Status {
    /// A tmux server (or client) that `uid` runs.
    pub(super) fn is_tmux_of(&self, uid: u32) -> bool {
        self.uid == uid && !self.ended && is_tmux(&self.name)
    }
}

#[cfg(target_os = "linux")]
pub(super) fn status(pid: u32) -> Option<Status> {
    parse_status(&String::from_utf8_lossy(&std::fs::read(format!("/proc/{pid}/status")).ok()?))
}

#[cfg(target_os = "linux")]
fn parse_status(text: &str) -> Option<Status> {
    let field = |name: &str| text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':')).map(str::trim);
    Some(Status {
        name: field("Name")?.to_string(),
        ended: field("State")?.starts_with(['Z', 'X']),
        ppid: field("PPid")?.parse().ok()?,
        uid: field("Uid")?.split_whitespace().nth(1)?.parse().ok()?,
        depth: field("NSpid").map_or(1, |pids| pids.split_whitespace().count()),
        limits: ["NoNewPrivs", "Seccomp"].map(|name| field(name).unwrap_or_default().to_string()),
    })
}

/// The tmux processes of user `uid` and their parents in `ps -o pid= -o ppid= -o uid= -o comm=` lines.
#[cfg(any(not(target_os = "linux"), test))]
pub fn parse_tmux(text: &str, uid: u32) -> Vec<(u32, u32)> {
    text.lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim().split_once(char::is_whitespace)?;
            let (ppid, rest) = rest.trim_start().split_once(char::is_whitespace)?;
            let (owner, name) = rest.trim_start().split_once(char::is_whitespace)?;
            let tmux = owner.parse() == Ok(uid) && is_tmux(name.trim());
            tmux.then(|| Some((pid.parse().ok()?, ppid.parse().ok()?)))?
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
fn listening<R: Runner>(_runner: &R, pids: &[u32]) -> Result<Found> {
    Ok(listening_as(pids, open_files, status))
}

/// `listening`, with what processes have open and what they are from `files` and `status`.
#[cfg(target_os = "linux")]
fn listening_as(
    pids: &[u32],
    files: impl Fn(u32) -> std::io::Result<Vec<PathBuf>>,
    status: impl Fn(u32) -> Option<Status>,
) -> Found {
    let (mut servers, mut hidden) = (vec![], vec![]);
    for &pid in pids {
        let fds = match files(pid) {
            Ok(fds) => fds,
            // A server that isn't in a container.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let here = status(std::process::id()).map(|s| s.depth);
                if status(pid).is_some_and(|s| s.name.contains(": s") && Some(s.depth) == here) {
                    hidden.push(pid);
                    servers.extend(named(pid));
                }
                continue;
            }
            Err(_) => continue,
        };
        // Every program's socket is listed, and a path is any bytes.
        let Ok(table) = std::fs::read(format!("/proc/{pid}/net/unix")) else { continue };
        let table = String::from_utf8_lossy(&table);
        let held: Vec<&str> =
            fds.iter().filter_map(|link| link.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')).collect();
        let folder = || std::fs::read_link(format!("/proc/{pid}/cwd")).ok().map(undeleted);
        servers.extend(
            parse_proc_net_unix(&table)
                .into_iter()
                .filter(|(inode, _)| held.contains(&inode.as_str()))
                .filter_map(|(_, path)| Some(Server { pid, socket: absolute(&path, folder)? }))
                .filter(|s| same_files(pid) || same_file(s)),
        );
    }
    Found { servers, hidden }
}

/// What `pid` has open; an error when that can't be read.
#[cfg(target_os = "linux")]
fn open_files(pid: u32) -> std::io::Result<Vec<PathBuf>> {
    let mut links = vec![];
    for fd in std::fs::read_dir(format!("/proc/{pid}/fd"))? {
        match std::fs::read_link(fd?.path()) {
            // The list can be read when what is in it can't.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Err(e),
            // Closed since.
            Err(_) => {}
            Ok(link) => links.push(link),
        }
    }
    Ok(links)
}

/// The sockets server `pid` may be on by its command line: those of that name that are there and
/// listened on. Which one is its own, tmux says when it is asked.
#[cfg(target_os = "linux")]
fn named(pid: u32) -> Vec<Server> {
    let argv = argv_of(pid).unwrap_or_default();
    let table = std::fs::read("/proc/self/net/unix").unwrap_or_default();
    let listed = parse_proc_net_unix(&String::from_utf8_lossy(&table));
    let mut paths: Vec<String> = listed.into_iter().map(|(_, path)| path).collect();
    // A relative one is relative to a folder that can't be told.
    let plain = |path: &str| path.starts_with('/') && !crate::domain::model::has_control(path);
    paths.retain(|p| plain(p) && is_named(p, &argv, crate::adapters::getuid()) && Path::new(p).exists());
    paths.into_iter().map(|socket| Server { pid, socket }).collect()
}

/// tmux run as `argv` by user `uid` uses the socket `path`: the one after `-S`, or in some
/// `tmux-<uid>` folder the one after `-L`, or `default`.
pub(super) fn is_named(path: &str, argv: &[String], uid: u32) -> bool {
    let (mut given, mut name) = (None, "default");
    let mut args = argv.iter().skip(1).map(String::as_str);
    while let Some(flags) = args.next().and_then(|a| a.strip_prefix('-')) {
        // Flags in one word, up to one that takes a value: the rest of the word, or the next.
        if let Some(at) = flags.find(['c', 'f', 'L', 'S', 'T']) {
            let value = Some(&flags[at + 1..]).filter(|v| !v.is_empty()).or_else(|| args.next());
            match (&flags[at..=at], value) {
                ("S", value) => given = value,
                ("L", Some(value)) => name = value,
                _ => {}
            }
        }
    }
    match given {
        Some(socket) => path == socket,
        None => path.ends_with(&format!("/tmux-{uid}/{name}")),
    }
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

/// A server with files of its own (in a container, or a service's `/tmp`) names a path there: here
/// that is another file, or none, unless the folder is shared. Its folder tells when the socket is gone.
#[cfg(target_os = "linux")]
fn same_file(s: &Server) -> bool {
    use std::os::unix::fs::MetadataExt;
    let file = |path: &str| std::fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()));
    let folder = Path::new(&s.socket).parent().and_then(Path::to_str).unwrap_or("/");
    let both = |path: &str| (file(path), file(&format!("/proc/{}/root{path}", s.pid)));
    match both(&s.socket) {
        (None, None) => matches!(both(folder), (Some(here), Some(there)) if here == there),
        (here, there) => here.is_some() && here == there,
    }
}

/// The sockets with a path that `pids` have open, from macOS's own `lsof`. A client's end has no
/// path, so these are the servers'.
#[cfg(not(target_os = "linux"))]
fn listening<R: Runner>(runner: &R, pids: &[u32]) -> Result<Found> {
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
    let server = |(pid, n): (u32, String)| Some(Server { pid, socket: absolute(&n, || folder(pid))? });
    Ok(Found { servers: sockets.into_iter().filter_map(server).collect(), hidden: vec![] })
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
        let ps = "  10  1 501 tmux\n 11 1 501 tmux: server\n 12 1 501 /opt/home brew/bin/tmux\n 13 1 0 tmux\n\
                  14 1 501 tmuxinator\n 15 1 501 -zsh\n bad\n 16 9 501 -tmux\n\
                  17 1 501 tmux-3.5a: serv\n 18 1 501 /opt/tmux3.4\n 19 1 501 tmux-mem-cpu\n\
                  20 1 501 tmux: client\n 21 1 501 tmux-3.5a: clie\n";
        assert_eq!(parse_tmux(ps, 501), [(10, 1), (11, 1), (12, 1), (16, 9), (17, 1), (18, 1)]);
    }

    #[test]
    fn a_server_starting_a_program_is_one_server() {
        let server = |pid, socket: &str| Server { pid, socket: socket.into() };
        let mut found = vec![server(10, "/a"), server(11, "/a"), server(12, "/b"), server(20, "/a")];
        // 11 was just forked by 10; 12 is a server of its own, run in 10's tab; 20 took 10's socket.
        drop_children(&mut found, &[(10, 1), (11, 10), (12, 10), (20, 1)]);
        assert_eq!(found, [server(10, "/a"), server(12, "/b"), server(20, "/a")]);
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

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_the_sockets_this_process_listens_on() {
        use std::os::unix::{ffi::OsStrExt, net::UnixListener};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("a b.sock");
        let _server = UnixListener::bind(&socket).unwrap();
        // Another program's name that isn't UTF-8 must not hide the rest.
        let _odd = UnixListener::bind(dir.path().join(std::ffi::OsStr::from_bytes(b"\xff"))).unwrap();
        let wanted = Server { pid: std::process::id(), socket: socket.to_str().unwrap().into() };
        let found = listening(&crate::adapters::process::ProcessRunner, &[std::process::id()]).unwrap();
        assert!(found.servers.contains(&wanted) && found.hidden.is_empty());
        // Its socket's folder still says it is this machine's once the socket is gone.
        assert!(same_file(&wanted));
        std::fs::remove_file(&socket).unwrap();
        assert!(same_file(&wanted) && !same_file(&Server { socket: "/no/such/s".into(), ..wanted }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_what_a_process_is_from_its_status() {
        let text = "Name:\ttmux: server\nUmask:\t0022\nState:\tS (sleeping)\nPPid:\t1\nUid:\t0\t501\t0\t0\nNSpid:\t70\t4\nNoNewPrivs:\t0\nSeccomp:\t2\n";
        let want = Status {
            name: "tmux: server".into(),
            ended: false,
            ppid: 1,
            uid: 501,
            depth: 2,
            limits: ["0".into(), "2".into()],
        };
        assert_eq!(parse_status(text), Some(want.clone()));
        assert!(want.is_tmux_of(501) && !want.is_tmux_of(0));
        let ended = parse_status(&text.replace("S (sleeping)", "Z (zombie)")).unwrap();
        assert!(!ended.is_tmux_of(501), "ended, and not seen by its parent yet");
        assert_eq!(parse_status("Name:\tx\n"), None);
        assert_eq!(status(std::process::id()).unwrap().uid, crate::adapters::getuid());
        let tmux = tmux_processes(&crate::adapters::process::ProcessRunner, crate::adapters::getuid()).unwrap();
        assert!(tmux.iter().all(|&(pid, _)| pid != std::process::id()));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_server_whose_open_files_cannot_be_read_is_told() {
        let me = std::process::id();
        let denied = |_| Err(std::io::ErrorKind::PermissionDenied.into());
        let gone = |_| Err(std::io::ErrorKind::NotFound.into());
        let called = |name: &'static str| move |pid| status(pid).map(|s| Status { name: name.into(), ..s });
        assert_eq!(listening_as(&[me], denied, called("tmux: server")).hidden, [me]);
        assert!(listening_as(&[me], denied, called("tmux: client")).hidden.is_empty());
        assert!(listening_as(&[me], gone, called("tmux: server")).hidden.is_empty(), "it ended");
    }

    #[test]
    fn a_servers_command_line_names_its_socket() {
        let is = |path: &str, args: &str| {
            is_named(path, &args.split_whitespace().map(String::from).collect::<Vec<_>>(), 501)
        };
        for args in [
            "tmux -S /p/s new -d",
            "tmux -S/p/s",
            "tmux -2uS /p/s -L x",
            "tmux -f /c -L y -S /p/s",
            "tmux -T RGB -S /p/s",
        ] {
            assert!(is("/p/s", args) && !is("/p/x", args) && !is("/tmp/tmux-501/default", args), "{args}");
        }
        for args in ["tmux", "tmux new -s a -L b", "tmux -f -Lx new", "tmux -c -S new", "-tmux"] {
            assert!(is("/tmp/tmux-501/default", args) && is("/r/tmux-501/default", args), "{args}");
            assert!(!is("/tmp/tmux-502/default", args) && !is("/tmp/tmux-501/b", args), "{args}");
        }
        assert!(is("/tmp/tmux-501/x", "tmux -L x new") && is("/tmp/tmux-501/x", "tmux -uLx"));
        assert!(!is("/tmp/tmux-501/default", "tmux -L x new"));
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
