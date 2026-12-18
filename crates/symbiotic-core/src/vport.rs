//! Virtual serial ports: an instrument as a serial port, for a program that knows serial ports and not
//! VISA.
//!
//! The daemon makes a pseudo-terminal per port listed in `vports.conf` and a symbolic link to it,
//! `~/.symbiotic/ports/<name>`, which the program opens. A line the program sends goes to the
//! instrument; a line with a `?` outside quotes is a query, whose answer is read and sent back. To the
//! rest of the daemon a port a program has open is a connection like any other (`PeerHost`): VISA's
//! locks hold for it, and `clients` shows it.
//!
//! Linux and macOS; a COM port on Windows needs a driver. The configuration and the line rules here are for every platform.

use crate::conffile::Field;
use std::io;
use std::path::{Path, PathBuf};

/// Whether this system's daemon can make the ports.
pub const SUPPORTED: bool = cfg!(unix);

const TIMEOUT_MS: u32 = 10_000;

/// One port as `vports.conf` has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub name: String,
    /// A resource name or an alias, as the user wrote it: what it stands for is looked up when a program opens the port.
    pub resource: String,
    /// Read after every command, not only after a query: for an instrument whose queries have no `?`.
    pub always: bool,
    pub timeout_ms: u32,
}

impl Port {
    pub fn new(name: &str, resource: &str) -> Result<Port, String> {
        check_name(name)?;
        Field::new(resource, &['#'], "a resource name").map_err(|e| e.to_string())?;
        Ok(Port { name: name.into(), resource: resource.trim().into(), always: false, timeout_ms: TIMEOUT_MS })
    }

    /// One option, `read=query|always` or `timeout=<ms>`.
    pub fn set(&mut self, option: &str, value: &str) -> Result<(), String> {
        match (option, value) {
            ("read", "always") => self.always = true,
            ("read", "query") => self.always = false,
            ("read", _) => return Err(format!("read is query or always, not {value:?}")),
            ("timeout", v) => {
                self.timeout_ms = v.parse().ok().filter(|n| (100..=600_000).contains(n)).ok_or(format!("timeout is 100 to 600000 ms, not {v:?}"))?
            }
            _ => return Err(format!("{option:?} is not an option of a port (read, timeout)")),
        }
        Ok(())
    }

    /// Where a program finds it.
    pub fn link(&self) -> Option<PathBuf> {
        dir().map(|d| d.join(&self.name))
    }
}

/// A port's name is a file name and a key of `vports.conf`.
fn check_name(name: &str) -> Result<(), String> {
    let ok = (1..=64).contains(&name.len()) && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_');
    if ok { Ok(()) } else { Err(format!("a port's name is letters, digits, '-' and '_', not {name:?}")) }
}

/// Whether `resource` can be a port: an alias or a name of a GPIB or USBTMC instrument.
pub fn check_resource(resource: &str) -> Result<(), String> {
    let name = crate::alias::resolve(resource).map(|(_, r)| r).unwrap_or_else(|| resource.to_string());
    if crate::resource::parse(&name).is_some() || crate::resource::parse_usb(&name).is_some() {
        return Ok(());
    }
    Err(if crate::resource::parse_asrl(&name).is_some() {
        format!("{resource} is a serial port already")
    } else if crate::resource::canonical(&name).is_some() {
        format!("{resource} is not a GPIB or USB instrument, and only those can be a virtual serial port")
    } else {
        format!("{resource} is neither a resource name nor an alias of this computer")
    })
}

pub fn path() -> Option<PathBuf> {
    crate::paths::config_file("vports.conf")
}

/// The directory of the links: short, since a user types it into programs.
pub fn dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("SYMBIOTIC_CONFIG_DIR") {
        return Some(PathBuf::from(d).join("ports"));
    }
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(".symbiotic").join("ports"))
}

/// `name = resource`, then `name.option = value`; a line that does not parse costs only itself.
pub fn parse(text: &str) -> Vec<Port> {
    let mut out: Vec<Port> = Vec::new();
    for l in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        let Some((k, v)) = l.split_once('=').map(|(k, v)| (k.trim(), v.trim())) else { continue };
        match k.split_once('.') {
            None if !v.is_empty() && !out.iter().any(|p| p.name == k) => out.extend(Port::new(k, v)),
            None => {}
            Some((name, option)) => {
                if let Some(p) = out.iter_mut().find(|p| p.name == name) {
                    let _ = p.set(option, v);
                }
            }
        }
    }
    out
}

pub fn load() -> Vec<Port> {
    path().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| parse(&t)).unwrap_or_default()
}

/// Whether the daemon has ports to keep, and so must stay and start at login.
pub fn wanted() -> bool {
    SUPPORTED && !load().is_empty()
}

/// Put `port` in the file in place of the one of its name, or with None take that out; the other lines stay.
fn store_in(p: &Path, name: &str, port: Option<&Port>) -> io::Result<()> {
    crate::conffile::update(p, |old| {
        let other = |l: &&str| l.trim_start().starts_with('#') || l.split_once('=').is_none_or(|(k, _)| k.trim().split('.').next() != Some(name));
        let mut text: String = old.lines().filter(other).map(|l| format!("{l}\n")).collect();
        if let Some(p) = port {
            text += &format!("{name} = {}\n", p.resource);
            if p.always {
                text += &format!("{name}.read = always\n");
            }
            if p.timeout_ms != TIMEOUT_MS {
                text += &format!("{name}.timeout = {}\n", p.timeout_ms);
            }
        }
        (text != old).then_some(text)
    })
    .map(|_| ())
}

pub fn store(name: &str, port: Option<&Port>) -> io::Result<()> {
    let p = path().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no configuration directory"))?;
    store_in(&p, name, port)
}

/// The bytes a program sends, cut into lines at `\n` or `\r`. An empty line is nothing (the middle of a `\r\n`).
#[cfg(any(unix, test))]
#[derive(Default)]
struct Lines {
    part: Vec<u8>,
}

/// More than any command: what a program sends without ever ending a line is not kept past this.
#[cfg(any(unix, test))]
const LINE_MAX: usize = 1 << 20;

#[cfg(any(unix, test))]
impl Lines {
    fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for &b in bytes {
            if b != b'\n' && b != b'\r' {
                if self.part.len() < LINE_MAX {
                    self.part.push(b);
                }
            } else if !self.part.is_empty() {
                out.push(std::mem::take(&mut self.part));
            }
        }
        out
    }
}

/// Whether a command asks for an answer: a `?` that is not inside a quoted string.
#[cfg(any(unix, test))]
fn is_query(line: &[u8]) -> bool {
    let mut quote = None;
    for &b in line {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'?' => return true,
            None => {}
        }
    }
    false
}

#[cfg(unix)]
pub use pty::{active, cleanup, start};

/// Elsewhere the daemon keeps no port.
#[cfg(not(unix))]
pub fn start(_host: std::sync::Arc<dyn crate::share::peer::PeerHost>) {}
#[cfg(not(unix))]
pub fn active() -> bool {
    false
}
#[cfg(not(unix))]
pub fn cleanup() {}

#[cfg(unix)]
mod pty {
    use super::*;
    use crate::adapter::{Error, ReadEnd};
    use crate::ipc::*;
    use crate::locks::Target;
    use crate::server::log;
    use crate::share::peer::PeerHost;
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    /// How often a port nobody has open is looked at, and how soon a port asked to stop does.
    const LOOK: Duration = Duration::from_millis(100);
    /// A program that has the port open and takes nothing of an answer for this long does not get the rest.
    const STALLED: Duration = Duration::from_secs(10);

    /// How the name of a program's end starts.
    const SLAVES: &str = if cfg!(target_os = "macos") { "/dev/ttys" } else { "/dev/pts/" };

    #[cfg(target_os = "macos")]
    extern "C" {
        /// macOS has it since 10.13; the libc crate does not declare it.
        fn ptsname_r(fd: libc::c_int, buf: *mut libc::c_char, len: libc::size_t) -> libc::c_int;
    }
    #[cfg(not(target_os = "macos"))]
    use libc::ptsname_r;

    static ACTIVE: AtomicBool = AtomicBool::new(false);
    /// The links this daemon made, with what each points to.
    static LINKS: Mutex<Vec<(PathBuf, PathBuf)>> = Mutex::new(Vec::new());

    /// Whether there are ports to keep: the daemon then does not exit when idle.
    pub fn active() -> bool {
        ACTIVE.load(Ordering::Relaxed)
    }

    /// Take the links away (the daemon is leaving): the number of a terminal that has gone is given to another.
    pub fn cleanup() {
        for (link, to) in std::mem::take(&mut *LINKS.lock().unwrap_or_else(PoisonError::into_inner)) {
            unlink(&link, &to);
        }
    }

    /// Remove `link` if it is still the one that points to `to`.
    fn unlink(link: &Path, to: &Path) {
        if std::fs::read_link(link).is_ok_and(|t| t == to) {
            let _ = std::fs::remove_file(link);
        }
    }

    struct Running {
        port: Port,
        stop: Arc<AtomicBool>,
        thread: std::thread::JoinHandle<()>,
    }

    /// Make the ports `vports.conf` lists, and keep to it as it changes.
    pub fn start(host: Arc<dyn PeerHost>) {
        // Links a killed daemon left: their terminals may be somebody else's by now.
        for e in dir().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten() {
            if std::fs::read_link(e.path()).is_ok_and(|t| t.to_string_lossy().starts_with(SLAVES)) {
                let _ = std::fs::remove_file(e.path());
            }
        }
        let mut running = HashMap::new();
        follow(&host, &mut running);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            follow(&host, &mut running);
        });
    }

    fn follow(host: &Arc<dyn PeerHost>, running: &mut HashMap<String, Running>) {
        let want = load();
        ACTIVE.store(!want.is_empty(), Ordering::Relaxed);
        let old: Vec<String> = running.iter().filter(|(_, r)| !want.contains(&r.port)).map(|(n, _)| n.clone()).collect();
        let old: Vec<Running> = old.iter().filter_map(|n| running.remove(n)).collect();
        old.iter().for_each(|r| r.stop.store(true, Ordering::Relaxed));
        for r in old {
            let _ = r.thread.join();
            log(&format!("virtual serial port {}: closed", r.port.name));
        }
        for port in want {
            if running.contains_key(&port.name) {
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            let thread = match Pty::open().and_then(|pty| Ok((Link::make(&port, &pty.slave)?, pty))) {
                Ok((link, pty)) => {
                    log(&format!("virtual serial port {}: {} is {} ({})", port.name, link.0.display(), port.resource, pty.slave.display()));
                    let (host, stop, port) = (host.clone(), stop.clone(), port.clone());
                    std::thread::spawn(move || {
                        let _link = link;
                        Serving { host: &*host, port: &port, pty, me: None, target: None, said: String::new() }.run(&stop);
                    })
                }
                Err(e) => {
                    log(&format!("virtual serial port {}: cannot be made: {e}", port.name));
                    std::thread::spawn(|| {}) // said once; tried again when its lines change
                }
            };
            running.insert(port.name.clone(), Running { port, stop, thread });
        }
    }

    /// The symbolic link of a port, there while this is.
    struct Link(PathBuf, PathBuf);

    impl Link {
        fn make(port: &Port, to: &Path) -> io::Result<Link> {
            use std::os::unix::fs::{symlink, DirBuilderExt};
            let link = port.link().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))?;
            if let Some(d) = link.parent() {
                std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
            }
            if std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
                std::fs::remove_file(&link)?;
            }
            symlink(to, &link).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", link.display())))?; // a file of the user's there stays
            LINKS.lock().unwrap_or_else(PoisonError::into_inner).push((link.clone(), to.to_path_buf()));
            Ok(Link(link, to.to_path_buf()))
        }
    }

    impl Drop for Link {
        fn drop(&mut self) {
            unlink(&self.0, &self.1);
            LINKS.lock().unwrap_or_else(PoisonError::into_inner).retain(|(l, t)| (l, t) != (&self.0, &self.1));
        }
    }

    /// The daemon's end of a pseudo-terminal, and the name of the program's.
    struct Pty {
        master: File,
        slave: PathBuf,
    }

    fn check(r: libc::c_int) -> io::Result<libc::c_int> {
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
    }

    /// Set the terminal of `f` (either end) raw, at 50 baud.
    fn raw(f: &File) -> io::Result<()> {
        // SAFETY: the descriptor is open while `f` is; a termios is plain data that tcgetattr fills.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            check(libc::tcgetattr(f.as_raw_fd(), &mut t))?;
            libc::cfmakeraw(&mut t);
            check(libc::cfsetspeed(&mut t, libc::B50))?;
            check(libc::tcsetattr(f.as_raw_fd(), libc::TCSANOW, &t))?;
        }
        Ok(())
    }

    impl Pty {
        fn open() -> io::Result<Pty> {
            // SAFETY: each call is given our own descriptor, which `master` then owns, and a buffer of the length said.
            let (master, name) = unsafe {
                let fd = check(libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC))?;
                let master = File::from_raw_fd(fd);
                check(libc::grantpt(fd))?;
                check(libc::unlockpt(fd))?;
                let mut buf = [0u8; 128];
                match ptsname_r(fd, buf.as_mut_ptr().cast(), buf.len()) {
                    0 => {}
                    e => return Err(io::Error::from_raw_os_error(e)),
                }
                (master, std::ffi::CStr::from_bytes_until_nul(&buf).map_err(io::Error::other)?.to_string_lossy().into_owned())
            };
            let pty = Pty { master, slave: name.into() };
            pty.renew()?;
            Ok(pty)
        }

        /// The program's end as a new one is: raw (no echo: it would come back to us as commands), and nothing in it
        /// left for a reader. Opening and closing it is also what makes `POLLHUP` say that no program has it.
        /// And at a speed no program asks for: a pseudo-terminal keeps 8 bits and no parity, and glibc fails a
        /// program's tcsetattr that changes nothing else (EINVAL), so a second program at 7E1 could not open it.
        fn renew(&self) -> io::Result<()> {
            let path = CString::new(self.slave.to_string_lossy().as_bytes()).map_err(io::Error::other)?;
            // SAFETY: a NUL-terminated path; the descriptor is owned by `f`.
            unsafe {
                let f = File::from_raw_fd(check(libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC))?);
                raw(&f)?;
                check(libc::tcflush(f.as_raw_fd(), libc::TCIFLUSH))?;
            }
            Ok(())
        }

        /// A program has just opened it. macOS gives every first opener a terminal that echoes: an answer would come
        /// back to us as a command. Nothing has been sent yet, so this is in time. Linux keeps what `renew` set.
        fn opened(&self) -> io::Result<()> {
            if cfg!(target_os = "macos") { raw(&self.master) } else { Ok(()) }
        }

        /// What is true of our end within `wait`: (`events`, no program has the other).
        fn poll(&self, events: libc::c_short, wait: Duration) -> (bool, bool) {
            let mut p = libc::pollfd { fd: self.master.as_raw_fd(), events, revents: 0 };
            // SAFETY: one pollfd.
            let r = unsafe { libc::poll(&mut p, 1, wait.as_millis() as libc::c_int) };
            (r > 0 && p.revents & events != 0, r > 0 && p.revents & libc::POLLHUP != 0)
        }

        /// Send `data` to the program; false if it went or does not read.
        fn send(&mut self, mut data: &[u8]) -> bool {
            let mut moved = Instant::now();
            while !data.is_empty() {
                let (room, hup) = self.poll(libc::POLLOUT, LOOK);
                if hup || moved.elapsed() > STALLED {
                    return false;
                }
                if room {
                    match self.master.write(data) {
                        Ok(n) if n > 0 => (data, moved) = (&data[n..], Instant::now()),
                        Err(e) if !matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => return false,
                        _ => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            }
            true
        }
    }

    struct Serving<'a> {
        host: &'a dyn PeerHost,
        port: &'a Port,
        pty: Pty,
        /// The connection it is in the daemon, while a program has the port open.
        me: Option<u64>,
        target: Option<Target>,
        /// The last failure written to the log: a program that polls would fill it with one.
        said: String,
    }

    impl Serving<'_> {
        fn run(&mut self, stop: &AtomicBool) {
            let mut lines = Lines::default();
            let mut buf = [0u8; 4096];
            while !stop.load(Ordering::Relaxed) {
                let (data, hup) = self.pty.poll(libc::POLLIN, LOOK);
                let n = if data { self.pty.master.read(&mut buf).unwrap_or(0) } else { 0 };
                // What was sent before the program went is still taken. (macOS says POLLIN as well when there is nothing.)
                if hup && n == 0 {
                    if self.me.is_some() {
                        self.leave();
                        lines = Lines::default();
                        if let Err(e) = self.pty.renew() {
                            self.say(&format!("{}: {e}", self.pty.slave.display()));
                        }
                    }
                    std::thread::sleep(LOOK); // POLLHUP is there at once, every time
                    continue;
                }
                if self.me.is_none() {
                    if let Err(e) = self.pty.opened() {
                        self.say(&format!("{}: {e}", self.pty.slave.display()));
                    }
                    self.me = Some(self.host.begin(&format!("virtual serial port {}", self.port.name)));
                }
                for line in lines.feed(&buf[..n]) {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match self.command(line) {
                        Ok(()) => self.said.clear(),
                        Err(e) => self.say(&e),
                    }
                }
            }
            self.leave();
        }

        fn leave(&mut self) {
            self.target = None; // the next program gets what the name stands for then
            if let Some(me) = self.me.take() {
                self.host.end(me);
            }
        }

        fn say(&mut self, what: &str) {
            if self.said != what {
                log(&format!("virtual serial port {} ({}): {what}", self.port.name, self.port.resource));
                self.said = what.to_string();
            }
        }

        /// One request for the instrument.
        fn ask(&mut self, op: u8, flags: u8, count: u32, data: Vec<u8>) -> Result<Resp, Error> {
            let target = match self.target {
                Some(t) => t,
                None => self.find()?,
            };
            self.target = Some(target);
            let mut q = Req { op, flags, tmo: self.port.timeout_ms, count, data, ..Default::default() };
            q.set_target(target);
            let r = self.host.call(self.me.unwrap_or_default(), q);
            match r.error() {
                None => Ok(r),
                Some(e) => {
                    if matches!(r.code, C_GONE | C_NOBOARD) {
                        self.target = None; // looked for again at the next command: it may be back, elsewhere
                    }
                    Err(e)
                }
            }
        }

        /// What the port's name stands for now.
        fn find(&self) -> Result<Target, Error> {
            let name = crate::alias::resolve(&self.port.resource).map(|(_, r)| r).unwrap_or_else(|| self.port.resource.clone());
            if let Some(i) = crate::resource::parse(&name) {
                return Ok(Target::Gpib(i.board, i.pad, i.sad));
            }
            let Some(u) = crate::resource::parse_usb(&name) else {
                return Err(Error::Io(check_resource(&self.port.resource).err().unwrap_or_default()));
            };
            let key = crate::usbtmc::key(u.vid, u.pid, &u.serial);
            let r = self.host.call(self.me.unwrap_or_default(), Req { op: op::USB_LIST, ..Default::default() });
            let l = crate::client::parse_usb_list(&r.data);
            l.iter().position(|x| x.present && x.key() == key).map(|n| Target::Usb(n as u16)).ok_or(Error::Gone)
        }

        fn command(&mut self, mut line: Vec<u8>) -> Result<(), String> {
            let reads = self.port.always || is_query(&line);
            line.push(b'\n');
            self.ask(op::WRITE, F_EOI, 0, line).map_err(|e| format!("a command was not taken: {e}"))?;
            if !reads {
                return Ok(());
            }
            let (mut last, mut listening) = (None, true);
            loop {
                let r = self.ask(op::READ, 0, 1 << 16, Vec::new()).map_err(|e| format!("no answer: {e}"))?;
                last = r.data.last().copied().or(last);
                listening = listening && self.pty.send(&r.data); // the rest is still read: it must not be the next query's answer
                match ReadEnd::from_u32(r.ext) {
                    Some(ReadEnd::MaxCount) => {}
                    Some(ReadEnd::Timeout) => return Err(format!("the answer did not {} within {} ms", if last.is_some() { "end" } else { "come" }, self.port.timeout_ms)),
                    _ => break,
                }
            }
            // EOI does not cross a serial line: a program there waits for the end of the line.
            if listening && last != Some(b'\n') {
                self.pty.send(b"\n");
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::OpenOptionsExt;

        /// An instrument that answers queries with what it was sent, `big?` with 200000 bytes, `mute?` with nothing.
        #[derive(Default)]
        struct Fake {
            out: Mutex<Vec<u8>>,
            log: Mutex<Vec<String>>,
        }

        impl PeerHost for Fake {
            fn begin(&self, who: &str) -> u64 {
                self.log.lock().unwrap().push(format!("begin {who}"));
                7
            }
            fn call(&self, me: u64, q: Req) -> Resp {
                assert_eq!((me, q.target()), (7, Target::Gpib(1, 3, crate::backend::NO_SAD)));
                let mut out = self.out.lock().unwrap();
                match q.op {
                    op::WRITE => {
                        let s = String::from_utf8(q.data).unwrap();
                        assert!(s.ends_with('\n') && q.flags & F_EOI != 0);
                        *out = match s.trim_end() {
                            "big?" => vec![b'x'; 200_000],
                            "mute?" => vec![],
                            t => format!("<{t}>").into_bytes(),
                        };
                        self.log.lock().unwrap().push(s.trim_end().to_string());
                        Resp::ok(0, vec![])
                    }
                    op::READ if out.is_empty() => Resp::err(&Error::Timeout, 0),
                    op::READ => {
                        let n = out.len().min(q.count as usize);
                        let d: Vec<u8> = out.drain(..n).collect();
                        Resp::ok(if out.is_empty() { ReadEnd::End } else { ReadEnd::MaxCount } as u32, d)
                    }
                    o => panic!("op {o}"),
                }
            }
            fn end(&self, _: u64) {
                self.log.lock().unwrap().push("end".into());
            }
        }

        fn line(f: &mut File) -> Vec<u8> {
            let (mut out, mut b) = (Vec::new(), [0u8; 4096]);
            while out.last() != Some(&b'\n') {
                let n = f.read(&mut b).unwrap();
                out.extend_from_slice(&b[..n]);
            }
            out
        }

        /// Set 9600 7E1, as a program for an old instrument does: what tcsetattr returned.
        fn seven_even(f: &File) -> libc::c_int {
            // SAFETY: our own descriptor; a termios is plain data that tcgetattr fills.
            unsafe {
                let mut t: libc::termios = std::mem::zeroed();
                libc::tcgetattr(f.as_raw_fd(), &mut t);
                t.c_cflag = t.c_cflag & !libc::CSIZE | libc::CS7 | libc::PARENB;
                libc::cfsetspeed(&mut t, libc::B9600);
                libc::tcsetattr(f.as_raw_fd(), libc::TCSANOW, &t)
            }
        }

        fn until(what: impl Fn() -> bool) {
            let t = Instant::now();
            while !what() {
                assert!(t.elapsed() < Duration::from_secs(5), "waited too long");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        #[test]
        fn a_program_talks_to_the_instrument_and_the_next_one_starts_clean() {
            let fake = Arc::new(Fake::default());
            let port = Port { timeout_ms: 100, ..Port::new("k2000", "GPIB1::3::INSTR").unwrap() };
            let pty = Pty::open().unwrap();
            let slave = pty.slave.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let (h, s) = (fake.clone(), stop.clone());
            let t = std::thread::spawn(move || Serving { host: &*h, port: &port, pty, me: None, target: None, said: String::new() }.run(&s));
            let open = || std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open(&slave).unwrap();

            let mut f = open();
            f.write_all(b"*RST\r\n*IDN?\r\n").unwrap();
            assert_eq!(line(&mut f), b"<*IDN?>\n", "an answer without a line end gets one; nothing was read for *RST");
            f.write_all(b"big?\n").unwrap();
            assert_eq!(line(&mut f).len(), 200_001);
            f.write_all(b"mute?\nback?\n").unwrap();
            assert_eq!(line(&mut f), b"<back?>\n", "a query without an answer gives nothing, and the port goes on");
            // Leaves an answer unread and a command unfinished.
            f.write_all(b"unread?\nhalf").unwrap();
            until(|| fake.log.lock().unwrap().last().is_some_and(|l| l == "unread?"));
            std::thread::sleep(Duration::from_millis(50));
            drop(f);
            until(|| fake.log.lock().unwrap().last().is_some_and(|l| l == "end"));
            std::thread::sleep(Duration::from_millis(50));

            for n in 1..=3 {
                let mut f = open();
                assert_eq!(seven_even(&f), 0, "opened for the {n}. time at the same settings");
                f.write_all(b"new?\n").unwrap();
                assert_eq!(line(&mut f), b"<new?>\n");
                drop(f);
                until(|| fake.log.lock().unwrap().iter().filter(|l| *l == "end").count() == n + 1);
                std::thread::sleep(Duration::from_millis(50));
            }
            stop.store(true, Ordering::Relaxed);
            t.join().unwrap();
            let who = "begin virtual serial port k2000";
            let next = [who, "new?", "end"];
            let all = [&[who, "*RST", "*IDN?", "big?", "mute?", "back?", "unread?", "end"][..], &next, &next, &next].concat();
            assert_eq!(*fake.log.lock().unwrap(), all);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_end_at_either_character_and_wait_for_it() {
        let mut l = Lines::default();
        assert!(l.feed(b"*ID").is_empty());
        assert_eq!(l.feed(b"N?\r\n*RST\rA\n\nB"), [&b"*IDN?"[..], b"*RST", b"A"]);
        assert_eq!(l.feed(b"\n"), [b"B"]);
    }

    #[test]
    fn a_question_mark_in_a_string_asks_nothing() {
        for q in ["*IDN?", "MEAS:VOLT? 10", "DISP:TEXT \"a\";:READ?", ":FUNC?;:RANG 1"] {
            assert!(is_query(q.as_bytes()), "{q}");
        }
        for c in ["*RST", "DISP:TEXT \"WHY?\"", "DISP:TEXT 'WHY?'", "FUNC 'VOLT:DC'"] {
            assert!(!is_query(c.as_bytes()), "{c}");
        }
    }

    #[test]
    fn the_file_reads_back_and_keeps_its_other_lines() {
        let d = std::env::temp_dir().join(format!("symbiotic-vport-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("vports.conf");
        std::fs::write(&p, "# mine\nscope = USB0::0x0699::0x0363::C1::INSTR\nscope.read = maybe\nbad name = x\nk2000x = DMM\n").unwrap();
        let read = || parse(&std::fs::read_to_string(&p).unwrap());
        assert_eq!(read(), [Port::new("scope", "USB0::0x0699::0x0363::C1::INSTR").unwrap(), Port::new("k2000x", "DMM").unwrap()]);
        let mut k = Port::new("k2000", "GPIB0::3::INSTR").unwrap();
        k.set("read", "always").unwrap();
        k.set("timeout", "5000").unwrap();
        store_in(&p, "k2000", Some(&k)).unwrap();
        assert_eq!(read()[2], k);
        store_in(&p, "k2000", Some(&k)).unwrap();
        assert_eq!(read().len(), 3, "replaced, not added again");
        store_in(&p, "k2000", None).unwrap();
        assert_eq!(read().len(), 2);
        assert!(std::fs::read_to_string(&p).unwrap().starts_with("# mine\n"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn what_cannot_be_a_port_is_refused() {
        for n in ["", "a b", "../x", "a.b", "a=b", "é"] {
            assert!(Port::new(n, "GPIB0::3::INSTR").is_err(), "{n:?}");
        }
        let mut p = Port::new("a", "GPIB0::3::INSTR").unwrap();
        assert!(p.set("timeout", "5").is_err() && p.set("read", "no").is_err() && p.set("baud", "9600").is_err());
        assert!(check_resource("GPIB0::3").is_ok() && check_resource("USB::0x1::0x2::S::INSTR").is_ok());
        assert!(check_resource("ASRL1::INSTR").unwrap_err().contains("already"));
        assert!(check_resource("TCPIP::192.0.2.1::INSTR").unwrap_err().contains("not a GPIB or USB"));
        assert!(check_resource("no-such-alias-here").unwrap_err().contains("neither"));
    }
}
