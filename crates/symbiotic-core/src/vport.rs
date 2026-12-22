//! Virtual serial ports: an instrument as a serial port, for a program that knows serial ports and not
//! VISA.
//!
//! The daemon makes a pseudo-terminal per port listed in `vports.conf` and a symbolic link to it,
//! `~/.symbiotic/ports/<name>`, which the program opens. A line the program sends goes to the
//! instrument; a line with a `?` outside quotes is a query, whose answer is read and sent back. To the
//! rest of the daemon a port a program has open is a connection like any other (`PeerHost`): VISA's
//! locks hold for it, and `clients` shows it.
//!
//! On Linux the package's helper also gives it a name in /dev, `symbiotic-<name>`, where programs that list ports look
//! (devlinks.rs).
//!
//! On Windows a port is a COM port of our own driver (windows/port-driver), one per instrument (`<name>.com = COM20`): the
//! service `SymbioticPorts` (bin/symbiotic-ports.rs) makes the ones the file lists, the program opens COM20, and the daemon the
//! driver's other end, which is no port and no socket.

use crate::conffile::Field;
use std::io;
use std::path::{Path, PathBuf};

const TIMEOUT_MS: u32 = 10_000;
/// What Windows' register of COM numbers can hold.
pub const COM_MAX: u16 = 256;

/// One port as `vports.conf` has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub name: String,
    /// A resource name or an alias, as the user wrote it: what it stands for is looked up when a program opens the port.
    pub resource: String,
    /// Read after every command, not only after a query: for an instrument whose queries have no `?`.
    pub always: bool,
    pub timeout_ms: u32,
    /// Windows: the COM port the program opens.
    pub com: Option<u16>,
}

impl Port {
    pub fn new(name: &str, resource: &str) -> Result<Port, String> {
        check_name(name)?;
        Field::new(resource, &['#'], "a resource name").map_err(|e| e.to_string())?;
        Ok(Port { name: name.into(), resource: resource.trim().into(), always: false, timeout_ms: TIMEOUT_MS, com: None })
    }

    /// One option, `read=query|always`, `timeout=<ms>` or `com=COMn`.
    pub fn set(&mut self, option: &str, value: &str) -> Result<(), String> {
        match (option, value) {
            ("read", "always") => self.always = true,
            ("read", "query") => self.always = false,
            ("read", _) => return Err(format!("read is query or always, not {value:?}")),
            ("timeout", v) => {
                self.timeout_ms = v.parse().ok().filter(|n| (100..=600_000).contains(n)).ok_or(format!("timeout is 100 to 600000 ms, not {v:?}"))?
            }
            ("com", v) => self.com = Some(crate::serial::com_number(v).filter(|n| *n <= COM_MAX).ok_or(format!("com is a port like COM20, not {v:?}"))?),
            _ => return Err(format!("{option:?} is not an option of a port (read, timeout, and on Windows com)")),
        }
        Ok(())
    }

    /// Where a program finds it (Linux, macOS).
    pub fn link(&self) -> Option<PathBuf> {
        dir().map(|d| d.join(&self.name))
    }

    /// Whether it has what this system needs to make it, and nothing that clashes with `others`.
    pub fn check(&self, others: &[Port]) -> Result<(), String> {
        match self.com {
            Some(_) if cfg!(unix) => Err("com= is for Windows: here a port is a path of its own".into()),
            None if cfg!(windows) => Err("it has no COM port (com=COM20)".into()),
            Some(n) if crate::prologix::is_bridge(n) => Err(format!("COM{n} is set as a GPIB controller (symbiotic-ctl bridge)")),
            Some(n) => match others.iter().find(|p| p.name != self.name && p.com == self.com) {
                Some(p) => Err(format!("COM{n} is the port of {} already", p.name)),
                None => Ok(()),
            },
            None => Ok(()),
        }
    }
}

/// A port's name is a file name and a key of `vports.conf`.
pub(crate) fn check_name(name: &str) -> Result<(), String> {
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
    read().unwrap_or_default()
}

/// `load`, but a file that cannot be read is not one that lists nothing.
pub fn read() -> io::Result<Vec<Port>> {
    match path().map(std::fs::read_to_string) {
        Some(Ok(t)) => Ok(parse(&t)),
        Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(Vec::new()),
    }
}

/// The ports this system can make: on Windows those with a COM port.
fn usable() -> Vec<Port> {
    load().into_iter().filter(|p| cfg!(unix) || p.com.is_some()).collect()
}

/// Whether the daemon has ports to keep, and so must stay and start at login.
pub fn wanted() -> bool {
    !usable().is_empty()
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
            if let Some(n) = p.com {
                text += &format!("{name}.com = COM{n}\n");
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
#[derive(Default)]
struct Lines {
    part: Vec<u8>,
}

/// More than any command: what a program sends without ever ending a line is not kept past this.
const LINE_MAX: usize = 1 << 20;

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

pub use serve::{active, start};
#[cfg(not(unix))]
pub fn cleanup() {}
#[cfg(unix)]
pub use pty::cleanup;

/// What the daemon does for every port, whatever its end is.
mod serve {
    use super::*;
    use crate::adapter::{Error, ReadEnd};
    use crate::ipc::*;
    use crate::locks::Target;
    use crate::server::log;
    use crate::share::peer::PeerHost;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// How often a port nobody has open is looked at, and how soon a port asked to stop does.
    pub const LOOK: Duration = Duration::from_millis(100);
    /// A program that has the port open and takes nothing of an answer for this long does not get the rest.
    pub const STALLED: Duration = Duration::from_secs(10);

    /// What a look at the daemon's end finds.
    #[derive(Debug, PartialEq, Eq)]
    pub enum Look {
        /// So many bytes from the program.
        Data(usize),
        /// A program has the port, and sent nothing.
        Open,
        /// No program has it.
        Closed,
    }

    /// The daemon's end of a port.
    pub trait End: Send {
        /// What is there, waiting about `LOOK` for something. An error is a port without a program, for now.
        fn look(&mut self, buf: &mut [u8]) -> Result<Look, String>;
        /// A program has just come: called before anything is sent to it.
        fn opened(&mut self) -> Result<(), String> {
            Ok(())
        }
        /// The program has gone: what it left unread, and unsent, is not the next one's.
        fn renew(&mut self) -> Result<(), String>;
        /// Send `data` to the program; false if it went or does not read.
        fn send(&mut self, data: &[u8]) -> bool;
    }

    #[cfg(not(unix))]
    use com::make;
    #[cfg(unix)]
    use pty::make;

    static ACTIVE: AtomicBool = AtomicBool::new(false);

    /// Whether there are ports to keep: the daemon then does not exit when idle.
    pub fn active() -> bool {
        ACTIVE.load(Ordering::Relaxed)
    }

    struct Running {
        port: Port,
        stop: Arc<AtomicBool>,
        thread: std::thread::JoinHandle<()>,
    }

    /// Make the ports `vports.conf` lists, and keep to it as it changes.
    pub fn start(host: Arc<dyn PeerHost>) {
        #[cfg(unix)]
        pty::tidy();
        let mut running = HashMap::new();
        follow(&host, &mut running);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            follow(&host, &mut running);
        });
    }

    fn follow(host: &Arc<dyn PeerHost>, running: &mut HashMap<String, Running>) {
        let want = usable();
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
            let thread = match make(&port) {
                Ok((end, at)) => {
                    log(&format!("virtual serial port {}: {at} is {}", port.name, port.resource));
                    let (host, stop, port) = (host.clone(), stop.clone(), port.clone());
                    std::thread::spawn(move || Serving::new(&*host, &port, end).run(&stop))
                }
                Err(e) => {
                    log(&format!("virtual serial port {}: cannot be made: {e}", port.name));
                    std::thread::spawn(|| {}) // said once; tried again when its lines change
                }
            };
            running.insert(port.name.clone(), Running { port, stop, thread });
        }
    }

    pub struct Serving<'a, E: End> {
        host: &'a dyn PeerHost,
        port: &'a Port,
        end: E,
        /// The connection it is in the daemon, while a program has the port open.
        me: Option<u64>,
        target: Option<Target>,
        /// The last failure written to the log: a program that polls would fill it with one.
        said: String,
    }

    impl<'a, E: End> Serving<'a, E> {
        pub fn new(host: &'a dyn PeerHost, port: &'a Port, end: E) -> Self {
            Serving { host, port, end, me: None, target: None, said: String::new() }
        }

        pub fn run(&mut self, stop: &AtomicBool) {
            let mut lines = Lines::default();
            let mut buf = [0u8; 4096];
            while !stop.load(Ordering::Relaxed) {
                let look = self.end.look(&mut buf).unwrap_or_else(|e| {
                    self.say(&e);
                    Look::Closed
                });
                let n = match look {
                    Look::Data(n) => n,
                    Look::Open => 0,
                    Look::Closed => {
                        if self.me.is_some() {
                            self.leave();
                            lines = Lines::default();
                            if let Err(e) = self.end.renew() {
                                self.say(&e);
                            }
                        }
                        continue;
                    }
                };
                if self.me.is_none() {
                    if let Err(e) = self.end.opened() {
                        self.say(&e);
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
                listening = listening && self.end.send(&r.data); // the rest is still read: it must not be the next query's answer
                match ReadEnd::from_u32(r.ext) {
                    Some(ReadEnd::MaxCount) => {}
                    Some(ReadEnd::Timeout) => return Err(format!("the answer did not {} within {} ms", if last.is_some() { "end" } else { "come" }, self.port.timeout_ms)),
                    _ => break,
                }
            }
            // EOI does not cross a serial line: a program there waits for the end of the line.
            if listening && last != Some(b'\n') {
                self.end.send(b"\n");
            }
            Ok(())
        }
    }
}

#[cfg(unix)]
mod pty {
    use super::serve::{End, Look, LOOK, STALLED};
    use super::*;
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::sync::{Mutex, PoisonError};
    use std::time::{Duration, Instant};

    /// How the name of a program's end starts.
    const SLAVES: &str = if cfg!(target_os = "macos") { "/dev/ttys" } else { "/dev/pts/" };

    #[cfg(target_os = "macos")]
    extern "C" {
        /// macOS has it since 10.13; the libc crate does not declare it.
        fn ptsname_r(fd: libc::c_int, buf: *mut libc::c_char, len: libc::size_t) -> libc::c_int;
    }
    #[cfg(not(target_os = "macos"))]
    use libc::ptsname_r;

    /// The links this daemon made, with what each points to.
    static LINKS: Mutex<Vec<(PathBuf, PathBuf)>> = Mutex::new(Vec::new());

    /// Take the links away (the daemon is leaving): the number of a terminal that has gone is given to another.
    pub fn cleanup() {
        for (link, to) in std::mem::take(&mut *LINKS.lock().unwrap_or_else(PoisonError::into_inner)) {
            unlink(&link, &to);
        }
    }

    /// Where a port is asked for in /dev, if the package's helper is there to make it (devlinks.rs). Not by a daemon with a
    /// configuration of its own: that is a test's.
    #[cfg(target_os = "linux")]
    fn requests() -> Option<PathBuf> {
        let d = Path::new(crate::devlinks::REQUESTS);
        (std::env::var_os("SYMBIOTIC_CONFIG_DIR").is_none() && d.is_dir()).then(|| d.into())
    }
    #[cfg(not(target_os = "linux"))]
    fn requests() -> Option<PathBuf> {
        None
    }

    /// Remove `link` if it is still the one that points to `to`.
    fn unlink(link: &Path, to: &Path) {
        if std::fs::read_link(link).is_ok_and(|t| t == to) {
            let _ = std::fs::remove_file(link);
        }
    }

    /// Take away the links a killed daemon left: their terminals may be somebody else's by now.
    pub fn tidy() {
        // In the directory of requests are other users' too: those the system does not let us remove.
        for e in [dir(), requests()].into_iter().flatten().filter_map(|d| std::fs::read_dir(d).ok()).flatten().flatten() {
            if std::fs::read_link(e.path()).is_ok_and(|t| t.to_string_lossy().starts_with(SLAVES)) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    /// The end of `port`, and where it is, for the log.
    pub fn make(port: &Port) -> io::Result<(Linked, String)> {
        let pty = Pty::open()?;
        let link = Link::make(port, &pty.slave)?;
        let mut at = format!("{} ({})", link.0.display(), pty.slave.display());
        let asked = requests().and_then(|d| {
            let r = Link::at(d.join(&port.name), &pty.slave);
            r.inspect_err(|e| at += &format!(", with no link in /dev ({e}: another user may have a port of this name)")).ok()
        });
        Ok((Linked { pty, _links: (link, asked) }, at))
    }

    /// A pseudo-terminal with its link, and the request for one in /dev.
    pub struct Linked {
        pty: Pty,
        _links: (Link, Option<Link>),
    }

    impl End for Linked {
        fn look(&mut self, buf: &mut [u8]) -> Result<Look, String> {
            self.pty.look(buf)
        }
        fn opened(&mut self) -> Result<(), String> {
            End::opened(&mut self.pty)
        }
        fn renew(&mut self) -> Result<(), String> {
            End::renew(&mut self.pty)
        }
        fn send(&mut self, data: &[u8]) -> bool {
            End::send(&mut self.pty, data)
        }
    }

    /// The symbolic link of a port, there while this is.
    struct Link(PathBuf, PathBuf);

    impl Link {
        fn make(port: &Port, to: &Path) -> io::Result<Link> {
            use std::os::unix::fs::DirBuilderExt;
            let link = port.link().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))?;
            if let Some(d) = link.parent() {
                std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
            }
            Link::at(link, to)
        }

        fn at(link: PathBuf, to: &Path) -> io::Result<Link> {
            if std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
                std::fs::remove_file(&link)?;
            }
            std::os::unix::fs::symlink(to, &link).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", link.display())))?; // a file of the user's there stays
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
            pty.clean()?;
            Ok(pty)
        }

        /// The program's end as a new one is: raw (no echo: it would come back to us as commands), and nothing in it
        /// left for a reader. Opening and closing it is also what makes `POLLHUP` say that no program has it.
        /// And at a speed no program asks for: a pseudo-terminal keeps 8 bits and no parity, and glibc fails a
        /// program's tcsetattr that changes nothing else (EINVAL), so a second program at 7E1 could not open it.
        fn clean(&self) -> io::Result<()> {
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
        /// back to us as a command. Nothing has been sent yet, so this is in time. Linux keeps what `clean` set.
        fn no_echo(&self) -> io::Result<()> {
            if cfg!(target_os = "macos") { raw(&self.master) } else { Ok(()) }
        }

        /// What is true of our end within `wait`: (`events`, no program has the other).
        fn poll(&self, events: libc::c_short, wait: Duration) -> (bool, bool) {
            let mut p = libc::pollfd { fd: self.master.as_raw_fd(), events, revents: 0 };
            // SAFETY: one pollfd.
            let r = unsafe { libc::poll(&mut p, 1, wait.as_millis() as libc::c_int) };
            (r > 0 && p.revents & events != 0, r > 0 && p.revents & libc::POLLHUP != 0)
        }
    }

    impl End for Pty {
        fn look(&mut self, buf: &mut [u8]) -> Result<Look, String> {
            let (data, hup) = self.poll(libc::POLLIN, LOOK);
            // What was sent before the program went is still taken. (macOS says POLLIN as well when there is nothing.)
            match if data { self.master.read(buf).unwrap_or(0) } else { 0 } {
                0 if hup => {
                    std::thread::sleep(LOOK); // POLLHUP is there at once, every time
                    Ok(Look::Closed)
                }
                0 => Ok(Look::Open),
                n => Ok(Look::Data(n)),
            }
        }

        fn opened(&mut self) -> Result<(), String> {
            self.no_echo().map_err(|e| format!("{}: {e}", self.slave.display()))
        }

        fn renew(&mut self) -> Result<(), String> {
            self.clean().map_err(|e| format!("{}: {e}", self.slave.display()))
        }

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

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::adapter::{Error, ReadEnd};
        use crate::ipc::*;
        use crate::locks::Target;
        use crate::share::peer::PeerHost;
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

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
            let t = std::thread::spawn(move || serve::Serving::new(&*h, &port, pty).run(&s));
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

/// The daemon's end of a COM port of our driver (Windows).
#[cfg(any(windows, test))]
mod com {
    use super::serve::{End, Look, LOOK, STALLED};
    #[cfg(windows)]
    use super::*;
    use std::io::ErrorKind;
    use std::time::{Duration, Instant};

    /// How often a port that is not there, or that another daemon has, is tried again.
    const RETRY: Duration = Duration::from_secs(1);

    /// What the driver says of the program's end.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct State {
        pub open: bool,
        /// How many times it has been opened: another number is another program.
        pub opens: u32,
        /// How much it takes now without waiting for the program to read.
        pub room: usize,
    }

    /// The driver's host end.
    pub trait Wire: Send {
        /// What the program sent, waiting up to `wait` for something; 0 for nothing.
        fn read(&mut self, buf: &mut [u8], wait: Duration) -> std::io::Result<usize>;
        fn state(&mut self) -> std::io::Result<State>;
        /// No more than `State::room` at once.
        fn write(&mut self, data: &[u8]) -> std::io::Result<()>;
    }

    type Open = Box<dyn Fn() -> std::io::Result<Box<dyn Wire>> + Send>;

    pub struct Com {
        n: u16,
        open: Open,
        wire: Option<Box<dyn Wire>>,
        tried: Option<Instant>,
        /// Which opening of the port the program that has it is.
        program: Option<u32>,
        /// What a new program had sent already when the one before was seen to have gone.
        held: Vec<u8>,
    }

    /// The end of `port`, and where it is, for the log. The driver is opened at the first look.
    #[cfg(windows)]
    pub fn make(port: &Port) -> io::Result<(Com, String)> {
        let n = port.com.ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "it has no COM port (com=)"))?;
        Ok((Com::new(n, Box::new(move || Ok(Box::new(super::host::Host::open(n)?) as Box<dyn Wire>))), format!("COM{n}")))
    }

    impl Com {
        pub fn new(n: u16, open: Open) -> Com {
            Com { n, open, wire: None, tried: None, program: None, held: Vec::new() }
        }

        fn lost(&mut self, e: std::io::Error) -> String {
            (self.wire, self.program) = (None, None);
            self.held.clear();
            match e.kind() {
                ErrorKind::NotFound => format!("there is no COM{} yet", self.n),
                ErrorKind::PermissionDenied => format!("another user's Symbiotic service has COM{}", self.n),
                _ => format!("COM{}: {e}", self.n),
            }
        }
    }

    impl End for Com {
        fn look(&mut self, buf: &mut [u8]) -> Result<Look, String> {
            let Some(wire) = &mut self.wire else {
                if self.tried.is_some_and(|t| t.elapsed() < RETRY) {
                    std::thread::sleep(LOOK);
                    return Ok(Look::Closed);
                }
                self.tried = Some(Instant::now());
                return match (self.open)() {
                    Ok(w) => {
                        self.wire = Some(w);
                        Ok(Look::Closed)
                    }
                    Err(e) => Err(self.lost(e)),
                };
            };
            let n = if self.held.is_empty() { wire.read(buf, LOOK) } else { Ok(0) };
            let (n, s) = n.and_then(|n| Ok((n, wire.state()?))).map_err(|e| self.lost(e))?;
            if self.program.is_some_and(|p| p != s.opens) {
                // Another program, though this one was not seen to close it: that one leaves first.
                self.program = None;
                self.held = buf[..n].to_vec();
                return Ok(Look::Closed);
            }
            let n = if self.held.is_empty() {
                n
            } else {
                let h = std::mem::take(&mut self.held);
                buf[..h.len()].copy_from_slice(&h);
                h.len()
            };
            // What a program sent before it closed the port is still taken.
            self.program = (n > 0 || s.open).then_some(s.opens);
            Ok(if n > 0 { Look::Data(n) } else if s.open { Look::Open } else { Look::Closed })
        }

        fn renew(&mut self) -> Result<(), String> {
            Ok(()) // the driver drops what a program left unread as it closes the port
        }

        fn send(&mut self, mut data: &[u8]) -> bool {
            let mut moved = Instant::now();
            while !data.is_empty() {
                let Some(wire) = &mut self.wire else { return false };
                let r = wire.state().and_then(|s| {
                    if !s.open || Some(s.opens) != self.program {
                        return Ok(None); // not the next program's
                    }
                    let n = s.room.min(data.len());
                    if n > 0 {
                        wire.write(&data[..n])?;
                    }
                    Ok(Some(n))
                });
                match r {
                    Ok(None) => return false,
                    Ok(Some(0)) if moved.elapsed() > STALLED => return false,
                    Ok(Some(0)) => std::thread::sleep(Duration::from_millis(5)),
                    Ok(Some(n)) => (data, moved) = (&data[n..], Instant::now()),
                    Err(e) => {
                        crate::server::log(&self.lost(e));
                        return false;
                    }
                }
            }
            true
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::{Arc, Mutex};

        /// The driver, without a program that reads by itself.
        #[derive(Default)]
        struct Driver {
            there: bool,
            input: Vec<u8>,
            sent: Vec<u8>,
            state: Option<State>,
        }
        struct Fake(Arc<Mutex<Driver>>);

        impl Wire for Fake {
            fn read(&mut self, buf: &mut [u8], _: Duration) -> std::io::Result<usize> {
                let mut d = self.0.lock().unwrap();
                if !d.there {
                    return Err(ErrorKind::BrokenPipe.into());
                }
                let n = d.input.len().min(buf.len());
                buf[..n].copy_from_slice(&d.input[..n]);
                d.input.drain(..n);
                Ok(n)
            }
            fn state(&mut self) -> std::io::Result<State> {
                Ok(self.0.lock().unwrap().state.unwrap())
            }
            fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
                let mut d = self.0.lock().unwrap();
                let room = &mut d.state.as_mut().unwrap().room;
                assert!(data.len() <= *room, "more than there is room for");
                *room = 3; // the program read some of it
                d.sent.extend_from_slice(data);
                Ok(())
            }
        }

        fn at(open: bool, opens: u32) -> Option<State> {
            Some(State { open, opens, room: 4 })
        }

        #[test]
        fn one_programs_answers_and_commands_are_never_the_next_ones() {
            let d = Arc::new(Mutex::new(Driver { state: at(false, 0), ..Default::default() }));
            let w = d.clone();
            let mut c = Com::new(
                20,
                Box::new(move || if w.lock().unwrap().there { Ok(Box::new(Fake(w.clone()))) } else { Err(ErrorKind::NotFound.into()) }),
            );
            let mut buf = [0u8; 64];
            let mut look = |c: &mut Com| c.look(&mut buf).map(|l| match l {
                Look::Data(n) => String::from_utf8(buf[..n].to_vec()).unwrap(),
                l => format!("{l:?}"),
            });
            assert_eq!(look(&mut c), Err("there is no COM20 yet".into()));
            assert_eq!(look(&mut c), Ok("Closed".into()), "not tried again at once");
            d.lock().unwrap().there = true;
            c.tried = None;
            assert_eq!(look(&mut c), Ok("Closed".into()));
            assert_eq!(look(&mut c), Ok("Closed".into()));

            d.lock().unwrap().state = at(true, 1);
            assert_eq!(look(&mut c), Ok("Open".into()));
            d.lock().unwrap().input = b"one?\n".to_vec();
            assert_eq!(look(&mut c), Ok("one?\n".into()));
            assert!(c.send(b"answer\n"), "in pieces, as there is room");
            assert_eq!(d.lock().unwrap().sent, b"answer\n");

            // The next program came, and sent something, between two looks.
            d.lock().unwrap().state = at(true, 2);
            assert!(!c.send(b"late\n"), "the first one's answer");
            d.lock().unwrap().input = b"two?\n".to_vec();
            assert_eq!(look(&mut c), Ok("Closed".into()), "the first one leaves");
            assert_eq!(look(&mut c), Ok("two?\n".into()));
            assert!(c.send(b"2\n"));

            // Sent and closed at once: the command is taken, its answer goes nowhere.
            *d.lock().unwrap() = Driver { there: true, input: b"*RST\n".to_vec(), sent: vec![], state: at(false, 3) };
            assert_eq!(look(&mut c), Ok("Closed".into()));
            assert_eq!(look(&mut c), Ok("*RST\n".into()));
            assert!(!c.send(b"x"));
            assert_eq!(look(&mut c), Ok("Closed".into()));

            d.lock().unwrap().there = false;
            assert!(look(&mut c).unwrap_err().starts_with("COM20: "));
            assert!(!c.send(b"x") && d.lock().unwrap().sent.is_empty());
        }
    }
}

/// The driver's host end, and what else of Windows the ports need.
#[cfg(windows)]
pub mod host {
    use super::com::{State, Wire};
    use super::*;
    use crate::windev::{self, wide, Set};
    use std::time::Duration;
    use windows_sys::core::GUID;
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{CM_Locate_DevNodeW, CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS, SPDRP_FRIENDLYNAME};
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING};
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_BINARY, RRF_RT_REG_SZ};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};

    /// The instance ids of our devices: this and the COM port (windows/port-driver/symbioticport.inx).
    pub const DEVICE: &str = r"ROOT\SYMBIOTICPORT\";
    pub const HARDWARE_ID: &str = r"Root\SymbioticPort";
    /// What port-driver.ps1 writes when the driver is installed.
    pub const DRIVER_KEY: &str = r"SOFTWARE\Viper488\Symbiotic\PortDriver";
    /// The setup class "Ports (COM & LPT)".
    pub const PORTS: GUID = GUID::from_u128(0x4d36e978_e325_11ce_bfc1_08002be10318);
    /// Device Manager's code 52: the driver's signature is not accepted.
    const SIGNATURE_PROBLEM: u32 = 52;

    // symbioticport.h
    const INTERFACE: &str = "{2C1D49B0-970F-47F0-9C7C-BF9386554B58}";
    const GET_PORT_STATE: u32 = (0x1b << 16) | (1 << 14) | (0x900 << 2);
    const COM_OPEN: u32 = 1;
    const BUFFER: usize = 64 * 1024;

    #[repr(C)]
    #[derive(Default)]
    struct PortState {
        size: u32,
        flags: u32,
        baud: u32,
        data_bits: u8,
        parity: u8,
        stop_bits: u8,
        reserved: u8,
        waiting_for_com: u32,
        waiting_for_host: u32,
        opens: u32,
        name: [u16; 16],
    }

    pub struct Host {
        h: HANDLE,
        event: HANDLE,
    }

    // SAFETY: handles may be used from any thread; the daemon uses them from one at a time.
    unsafe impl Send for Host {}

    impl Drop for Host {
        fn drop(&mut self) {
            // SAFETY: our own handles, closed once.
            unsafe {
                CloseHandle(self.h);
                CloseHandle(self.event);
            }
        }
    }

    impl Host {
        pub fn open(n: u16) -> io::Result<Host> {
            let path = wide(&format!(r"\\?\{}COM{n}#{INTERFACE}\HOST", DEVICE.replace('\\', "#")));
            // SAFETY: a NUL-terminated path; no security attributes, no template. The event is a manual-reset one of ours.
            unsafe {
                let h = CreateFileW(path.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_OVERLAPPED, std::ptr::null_mut());
                if h == INVALID_HANDLE_VALUE {
                    return Err(io::Error::last_os_error());
                }
                let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
                if event.is_null() {
                    let e = io::Error::last_os_error();
                    CloseHandle(h);
                    return Err(e);
                }
                Ok(Host { h, event })
            }
        }

        /// One overlapped call, let go of after `wait`: how many bytes it moved, 0 when it was let go of.
        fn io(&mut self, wait: u32, start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32) -> io::Result<usize> {
            // SAFETY: the OVERLAPPED and the caller's buffer outlive the call: GetOverlappedResult waits for its end, also after
            // CancelIoEx.
            unsafe {
                let mut o: OVERLAPPED = std::mem::zeroed();
                o.hEvent = self.event;
                let mut cancelled = false;
                if start(self.h, &mut o) == 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                        return Err(e);
                    }
                    if WaitForSingleObject(self.event, wait) != 0 {
                        cancelled = CancelIoEx(self.h, &o) != 0;
                    }
                }
                let mut n = 0u32;
                if GetOverlappedResult(self.h, &o, &mut n, 1) == 0 {
                    let e = io::Error::last_os_error();
                    return if cancelled && e.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED as i32) { Ok(0) } else { Err(e) };
                }
                Ok(n as usize)
            }
        }
    }

    impl Wire for Host {
        fn read(&mut self, buf: &mut [u8], wait: Duration) -> io::Result<usize> {
            // SAFETY: `buf` for its length; `io` sees the call to its end.
            self.io(wait.as_millis() as u32, |h, o| unsafe { ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, std::ptr::null_mut(), o) })
        }

        fn state(&mut self) -> io::Result<State> {
            let mut s = PortState::default();
            let size = std::mem::size_of::<PortState>();
            // SAFETY: `s` for its size; `io` sees the call to its end.
            let n = self.io(5000, |h, o| unsafe {
                DeviceIoControl(h, GET_PORT_STATE, std::ptr::null(), 0, (&mut s as *mut PortState).cast(), size as u32, std::ptr::null_mut(), o)
            })?;
            if n != size || s.size as usize != size {
                return Err(io::Error::other("the driver is of another version"));
            }
            Ok(State { open: s.flags & COM_OPEN != 0, opens: s.opens, room: BUFFER.saturating_sub(s.waiting_for_com as usize) })
        }

        fn write(&mut self, data: &[u8]) -> io::Result<()> {
            // SAFETY: `data` for its length; `io` sees the call to its end.
            let n = self.io(5000, |h, o| unsafe { WriteFile(h, data.as_ptr(), data.len() as u32, std::ptr::null_mut(), o) })?;
            if n == data.len() { Ok(()) } else { Err(io::Error::other(format!("{n} of {} bytes were taken", data.len()))) }
        }
    }

    pub fn driver_installed() -> bool {
        windev::has_key(DRIVER_KEY)
    }

    /// A value under HKLM as text.
    fn text(key: &str, value: &str) -> Option<String> {
        let (k, v) = (wide(key), wide(value));
        let mut b = [0u16; 260];
        let mut len = (b.len() * 2) as u32;
        // SAFETY: NUL-terminated names, a buffer of `len` bytes.
        let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, k.as_ptr(), v.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), b.as_mut_ptr().cast(), &mut len) };
        (r == 0).then(|| windev::from_wide(&b))
    }

    /// The COM port a device node of the class "Ports" was given.
    pub fn port_of(id: &str) -> Option<u16> {
        crate::serial::com_number(&text(&format!(r"SYSTEM\CurrentControlSet\Enum\{id}\Device Parameters"), "PortName")?)
    }

    /// Our devices, plugged in as Windows sees it or not: the COM port each is.
    pub fn made() -> Vec<u16> {
        let is = |id: &str| id.get(..DEVICE.len()).is_some_and(|d| d.eq_ignore_ascii_case(DEVICE)).then(|| id[DEVICE.len()..].to_ascii_uppercase());
        Set::find(Some(&PORTS), None, 0).1.iter().filter_map(|(id, _)| crate::serial::com_number(&is(id)?)).collect()
    }

    /// The device that has COM`n` and is not ours, plugged in or not: its name.
    pub fn taken(n: u16) -> Option<String> {
        let (set, found) = Set::find(Some(&PORTS), None, 0);
        let other = found.iter().find(|(id, _)| !id.get(..DEVICE.len()).is_some_and(|d| d.eq_ignore_ascii_case(DEVICE)) && port_of(id) == Some(n));
        if let Some((id, d)) = other {
            let name = set.prop(d, SPDRP_FRIENDLYNAME).into_iter().next().unwrap_or_else(|| id.clone());
            return Some(if windev::status(d.DevInst).is_some() { name } else { format!("{name}, not plugged in now") });
        }
        // Not every driver's ports are of that class; and a port of ours removed while a program had it open (only the
        // uninstaller does that) keeps its name until Windows restarts, though there is no such device any more.
        let there = !made().contains(&n) && crate::serial::all().is_ok_and(|l| l.iter().any(|f| f.n == n));
        there.then(|| "a device that Device Manager does not show under Ports (if it was a Symbiotic port before, restart Windows)".into())
    }

    /// The lowest COM port from COM3 on that nothing has, not even something not plugged in now, and no port of `vports.conf`.
    pub fn free(ports: &[Port]) -> Option<u16> {
        let (k, v) = (wide(r"SYSTEM\CurrentControlSet\Control\COM Name Arbiter"), wide("ComDB"));
        let mut used = [0u8; 512];
        let mut len = used.len() as u32;
        // SAFETY: NUL-terminated names, a buffer of `len` bytes. Without the value nothing was ever given out.
        unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, k.as_ptr(), v.as_ptr(), RRF_RT_REG_BINARY, std::ptr::null_mut(), used.as_mut_ptr().cast(), &mut len) };
        let claimed = |n: u16| used[(n as usize - 1) / 8] >> ((n - 1) % 8) & 1 != 0;
        (3..=COM_MAX).find(|n| !claimed(*n) && !ports.iter().any(|p| p.com == Some(*n)) && taken(*n).is_none())
    }

    /// Why COM`n` cannot be used now; nothing if a program can open it and the daemon answers.
    pub fn trouble(n: u16) -> Option<String> {
        let log = windev::log_path("ports.log").display().to_string();
        if !driver_installed() {
            return Some(NO_DRIVER.into());
        }
        let id = wide(&format!("{DEVICE}COM{n}"));
        let mut d = 0u32;
        // SAFETY: a NUL-terminated id.
        if unsafe { CM_Locate_DevNodeW(&mut d, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) } != CR_SUCCESS {
            return Some(match taken(n) {
                Some(who) => format!("COM{n} belongs to {who}"),
                None => format!("not made: the service SymbioticPorts makes it, and {log} says why it did not"),
            });
        }
        match windev::status(d) {
            Some((true, _)) => {}
            Some((_, SIGNATURE_PROBLEM)) => return Some("Windows does not accept the driver's signature on this computer (problem 52)".into()),
            s => return Some(format!("the driver does not run (problem {})", s.map_or(0, |s| s.1))),
        }
        match Host::open(n) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => None, // the daemon has it
            Err(e) => Some(format!("the driver cannot be opened: {e}")),
            Ok(_) => Some("no Symbiotic service has it".into()),
        }
    }

    pub const NO_DRIVER: &str = "the virtual COM port driver is not installed: run Symbiotic's installer again, choose Change, and add \"Virtual COM ports\"";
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
        k.set("com", "COM21").unwrap();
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
        assert!(p.set("timeout", "5").is_err() && p.set("read", "no").is_err() && p.set("baud", "9600").is_err() && p.set("com", "21x").is_err());
        assert_eq!(p.check(&[]).is_ok(), cfg!(unix), "Windows wants a COM port");
        p.set("com", "COM21").unwrap();
        assert_eq!(p.check(&[]).is_ok(), cfg!(windows));
        let other = Port { name: "b".into(), ..p.clone() };
        assert!(p.check(&[other]).is_err(), "one COM port, one instrument");
        assert!(check_resource("GPIB0::3").is_ok() && check_resource("USB::0x1::0x2::S::INSTR").is_ok());
        assert!(check_resource("ASRL1::INSTR").unwrap_err().contains("already"));
        assert!(check_resource("TCPIP::192.0.2.1::INSTR").unwrap_err().contains("not a GPIB or USB"));
        assert!(check_resource("no-such-alias-here").unwrap_err().contains("neither"));
    }
}
