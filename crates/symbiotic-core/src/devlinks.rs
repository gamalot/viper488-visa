//! Links in /dev to the virtual serial ports, for programs that list only what is there (Linux). Only root can write /dev and
//! the daemon runs as the user, so the daemon leaves a link of the port's name in `REQUESTS`, and a root helper
//! (bin/symbiotic-ports.rs) keeps `/dev/symbiotic-<name>` like it.
//!
//! Any user can write `REQUESTS`, so nothing in it is believed: a name is a port's name, and what it leads to is a
//! pseudo-terminal of the user who asks. The prefix keeps a request from making a name another program looks for.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Made by the package (linux/symbiotic-ports.tmpfiles), writable by all, each user's files their own to remove.
pub const REQUESTS: &str = "/run/symbiotic-ports";
const PREFIX: &str = "symbiotic-";
const TERMINALS: &str = "/dev/pts/";
/// Links there are at most, and how much of the directory is looked at.
const MOST: usize = 32;
const LOOKED_AT: usize = 1024;
/// How long a request must have been wrong before it is taken away: its daemon was killed.
const STALE: Duration = Duration::from_secs(3);

/// Where the port `name` is in /dev, if the helper has made it and it leads to `terminal`.
pub fn made(name: &str, terminal: &Path) -> Option<PathBuf> {
    let link = Path::new("/dev").join(format!("{PREFIX}{name}"));
    std::fs::read_link(&link).is_ok_and(|t| t == terminal).then_some(link)
}

/// The terminal a link names, `/dev/pts/<number>` and nothing else.
fn terminal(link: &Path) -> Option<PathBuf> {
    let to = std::fs::read_link(link).ok()?;
    let n: u32 = to.to_str()?.strip_prefix(TERMINALS)?.parse().ok()?;
    let plain = PathBuf::from(format!("{TERMINALS}{n}"));
    (to.as_os_str() == plain.as_os_str()).then_some(plain)
}

pub struct Links {
    requests: PathBuf,
    dev: PathBuf,
    /// Requests that lead nowhere, since when. The time a link was made tells it from a new one of its name.
    stale: HashMap<String, ((i64, i64), Instant)>,
    /// What has been said and is still so.
    said: HashSet<String>,
    log: fn(&str),
}

impl Links {
    pub fn new(requests: &Path, dev: &Path, log: fn(&str)) -> Links {
        Links { requests: requests.into(), dev: dev.into(), stale: HashMap::new(), said: HashSet::new(), log }
    }

    /// One look: /dev made like the requests. Whether there is anything in the directory (as systemd's DirectoryNotEmpty=
    /// counts: a hidden file is nothing).
    pub fn pass(&mut self) -> io::Result<bool> {
        let mut names: Vec<_> = std::fs::read_dir(&self.requests)?.take(LOOKED_AT).flatten().map(|e| e.file_name()).collect();
        names.retain(|n| !n.as_encoded_bytes().starts_with(b"."));
        let any = !names.is_empty();
        let (mut want, mut stale) = (BTreeMap::new(), HashMap::new());
        for name in names.iter().filter_map(|n| n.to_str()).filter(|n| crate::vport::check_name(n).is_ok()) {
            let request = self.requests.join(name);
            let Some(m) = std::fs::symlink_metadata(&request).ok().filter(|m| m.is_symlink()) else { continue };
            let to = terminal(&request);
            let theirs = |t: &PathBuf| std::fs::symlink_metadata(t).is_ok_and(|t| t.file_type().is_char_device() && t.uid() == m.uid());
            if let Some(to) = to.filter(theirs) {
                want.insert(name.to_string(), to);
                continue;
            }
            let at = (m.ctime(), m.ctime_nsec());
            let since = self.stale.get(name).filter(|(t, _)| *t == at).map_or_else(Instant::now, |(_, s)| *s);
            if since.elapsed() >= STALE {
                let _ = std::fs::remove_file(&request);
            } else {
                stale.insert(name.to_string(), (at, since));
            }
        }
        self.stale = stale;

        let mut have = self.have();
        have.retain(|name, _| {
            want.contains_key(name) || {
                self.unmake(name);
                false
            }
        });
        let mut wrong = HashSet::new();
        for (name, to) in &want {
            let r = match have.get(name) {
                Some(t) if t == to => continue,
                Some(_) => self.make(name, to),
                None if have.len() >= MOST => Err(io::Error::other(format!("there are {MOST} already"))),
                None => self.make(name, to),
            };
            match r {
                Ok(()) => {
                    (self.log)(&format!("{}: made, for {}", self.link(name).display(), to.display()));
                    have.insert(name.clone(), to.clone());
                }
                Err(e) => {
                    let s = format!("{}: cannot be made: {e}", self.link(name).display());
                    if !self.said.contains(&s) {
                        (self.log)(&s);
                    }
                    wrong.insert(s);
                }
            }
        }
        self.said = wrong;
        Ok(any)
    }

    /// Take every link of ours away.
    pub fn release(&self) {
        self.have().keys().for_each(|n| self.unmake(n));
    }

    fn link(&self, name: &str) -> PathBuf {
        self.dev.join(format!("{PREFIX}{name}"))
    }

    /// The links of ours in /dev: of our prefix, and to a terminal. Anything else of such a name is not ours.
    fn have(&self) -> HashMap<String, PathBuf> {
        let mut out = HashMap::new();
        for e in std::fs::read_dir(&self.dev).into_iter().flatten().flatten() {
            if let Some(name) = e.file_name().to_str().and_then(|n| n.strip_prefix(PREFIX)) {
                out.extend(terminal(&e.path()).map(|t| (name.to_string(), t)));
            }
        }
        out
    }

    /// Put the link there, in place of an older one of ours at once: a program never finds it missing.
    fn make(&self, name: &str, to: &Path) -> io::Result<()> {
        let link = self.link(name);
        if std::fs::symlink_metadata(&link).is_ok() {
            if terminal(&link).is_none() {
                return Err(io::Error::other("something else has that name"));
            }
            let new = self.dev.join(format!(".{PREFIX}new"));
            let _ = std::fs::remove_file(&new);
            symlink(to, &new)?;
            return std::fs::rename(&new, &link);
        }
        symlink(to, &link)
    }

    fn unmake(&self, name: &str) {
        let link = self.link(name);
        match std::fs::remove_file(&link) {
            Ok(()) => (self.log)(&format!("{}: taken away", link.display())),
            Err(e) => (self.log)(&format!("{}: cannot be taken away: {e}", link.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd};

    fn pty() -> (File, PathBuf) {
        // SAFETY: the descriptor is ours, and `File` then owns it; a buffer of the length said.
        unsafe {
            let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(fd >= 0);
            let f = File::from_raw_fd(fd);
            assert_eq!((libc::grantpt(fd), libc::unlockpt(fd)), (0, 0));
            let mut b = [0u8; 64];
            assert_eq!(libc::ptsname_r(f.as_raw_fd(), b.as_mut_ptr().cast(), b.len()), 0);
            (f, std::ffi::CStr::from_bytes_until_nul(&b).unwrap().to_str().unwrap().into())
        }
    }

    #[test]
    fn dev_follows_the_requests_and_believes_none_of_them() {
        let d = std::env::temp_dir().join(format!("symbiotic-devlinks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (run, dev) = (d.join("run"), d.join("dev"));
        std::fs::create_dir_all(&run).unwrap();
        std::fs::create_dir_all(&dev).unwrap();
        let mut l = Links::new(&run, &dev, |_| ());
        let at = |n: &str| std::fs::read_link(dev.join(n)).ok();
        assert!(!l.pass().unwrap(), "nothing asked");

        let ((a, a_at), (_b, b_at)) = (pty(), pty());
        symlink(&a_at, run.join("k2000")).unwrap();
        assert!(l.pass().unwrap());
        assert_eq!(at("symbiotic-k2000"), Some(a_at.clone()));

        // Another terminal, as after a restart of the daemon.
        std::fs::remove_file(run.join("k2000")).unwrap();
        symlink(&b_at, run.join("k2000")).unwrap();
        l.pass().unwrap();
        assert_eq!(at("symbiotic-k2000"), Some(b_at.clone()));

        // What nobody may have: a file, another device, a way round, no terminal, a name that is none.
        symlink("/etc/passwd", run.join("file")).unwrap();
        symlink("/dev/null", run.join("null")).unwrap();
        symlink("/dev/pts/../null", run.join("round")).unwrap();
        symlink(format!("/dev/pts/0{}", b_at.to_str().unwrap().rsplit('/').next().unwrap()), run.join("zero")).unwrap();
        symlink("/dev/pts/ptmx", run.join("ptmx")).unwrap();
        symlink("/dev/pts/4000000", run.join("gone")).unwrap();
        symlink(&b_at, run.join("a.b")).unwrap();
        File::create(run.join("plain")).unwrap();
        // And names in /dev that are not ours to touch.
        symlink(&b_at, run.join("taken")).unwrap();
        File::create(dev.join("symbiotic-taken")).unwrap();
        symlink("/dev/null", dev.join("symbiotic-other")).unwrap();
        l.pass().unwrap();
        let mut there: Vec<_> = std::fs::read_dir(&dev).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        there.sort();
        assert_eq!(there, ["symbiotic-k2000", "symbiotic-other", "symbiotic-taken"]);
        assert!(at("symbiotic-taken").is_none());

        // A request whose terminal has gone is taken away after a while, and one made anew meanwhile is not.
        for (_, s) in l.stale.values_mut() {
            *s -= STALE;
        }
        std::fs::remove_file(run.join("gone")).unwrap();
        symlink("/dev/pts/4000001", run.join("gone")).unwrap();
        l.pass().unwrap();
        assert!(std::fs::symlink_metadata(run.join("file")).is_err());
        assert!(std::fs::symlink_metadata(run.join("gone")).is_ok());
        assert!(run.join("plain").exists());

        // No more than there may be; those there are stay.
        for i in 0..40 {
            symlink(&b_at, run.join(format!("a{i}"))).unwrap();
        }
        l.pass().unwrap();
        assert_eq!(l.have().len(), MOST);
        assert_eq!(at("symbiotic-k2000"), Some(b_at));
        drop(a);
        l.release();
        assert_eq!(l.have().len(), 0);
        assert!(dev.join("symbiotic-taken").exists() && at("symbiotic-other").is_some());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
