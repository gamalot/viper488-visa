//! Makes the virtual COM ports `vports.conf` lists, and takes away those it no longer does: each is a device of our driver
//! (windows/port-driver), and only an administrator may make one, so this runs as LocalSystem and `symbiotic-ctl port add` needs
//! no rights.
//!
//!     symbiotic-ports            run as the service SymbioticPorts (the MSI installs it with its VirtualPorts feature)
//!     symbiotic-ports scan       one pass now, in this console, saying what it did
//!     symbiotic-ports list       the ports made
//!     symbiotic-ports release    stop the service and take every port away (the MSI's uninstall)
//!
//! On Linux the same program is the helper that puts the daemon's ports in /dev (devlinks.rs), which only root may write. The
//! package's symbiotic-ports.path starts it when a port is asked for, and it exits when there is none:
//!
//!     symbiotic-ports            keep /dev/symbiotic-<name> like the requests in /run/symbiotic-ports, until there are none
//!     symbiotic-ports release    take every such link away
//!
//! On Windows, every user can write vports.conf, so all that is taken from it is which COM numbers there are to be: a port is only ever
//! made as, or removed from, ROOT\SYMBIOTICPORT\COMn, a number another device has is left to it, and there are 32 at most.
//! Log: %SystemRoot%\Logs\Symbiotic\ports.log. On macOS there is nothing for it to do.

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => win::service(),
        ["scan"] => win::scan(),
        ["list"] => {
            for n in symbiotic_core::vport::host::made() {
                println!("COM{n}");
            }
            0
        }
        ["release"] => win::release(),
        _ => {
            eprintln!("usage: symbiotic-ports [scan | list | release] (no argument: the service)");
            2
        }
    };
    std::process::exit(code);
}

#[cfg(target_os = "linux")]
fn main() {
    use std::time::{Duration, Instant};
    use symbiotic_core::devlinks::{Links, REQUESTS};
    /// How long it stays with nothing to do: a port changed again and again must not look to systemd like a service that fails.
    const IDLE: Duration = Duration::from_secs(10);
    let mut links = Links::new(REQUESTS.as_ref(), "/dev".as_ref(), |m| println!("{m}"));
    match std::env::args().skip(1).collect::<Vec<_>>().iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => {}
        ["release"] => return links.release(),
        _ => {
            eprintln!("usage: symbiotic-ports [release] (no argument: what symbiotic-ports.service runs)");
            std::process::exit(2);
        }
    }
    let mut asked = Instant::now();
    while asked.elapsed() < IDLE {
        match links.pass() {
            Ok(true) => asked = Instant::now(),
            Ok(false) => {}
            Err(e) => {
                eprintln!("{REQUESTS}: {e}");
                std::process::exit(1);
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {
    eprintln!("symbiotic-ports is for Windows and Linux: here the daemon makes the ports itself");
    std::process::exit(1);
}

#[cfg(windows)]
mod win {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};
    use symbiotic_core::vport::{self, host, Port};
    use symbiotic_core::windev::{self, failed as err, remove_node, run_service, wide, Service, Set};
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
    use windows_sys::Win32::Devices::SerialCommunication::{ComDBClaimPort, ComDBClose, ComDBOpen, ComDBReleasePort, HCOMDB};
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegSetValueExW, REG_SZ};

    const SERVICE: &str = "SymbioticPorts";
    const MOST: usize = 32;
    /// A port is taken away when the file has not listed it for this long: the daemon has let go of it by then, and a file
    /// being written costs nobody their port.
    const GONE: Duration = Duration::from_secs(3);
    /// How soon a port that could not be made is tried again.
    const AGAIN: Duration = Duration::from_secs(30);

    fn log(say: bool, msg: &str) {
        windev::log("ports.log", say, msg);
    }

    fn node(n: u16) -> String {
        format!("{}COM{n}", host::DEVICE)
    }

    /// Use Windows' register of COM numbers, if it opens.
    fn register(f: impl FnOnce(HCOMDB) -> i32) -> Result<(), String> {
        let mut db: HCOMDB = std::ptr::null_mut();
        // SAFETY: an out pointer; closed below.
        let r = unsafe { ComDBOpen(&mut db) };
        if r != ERROR_SUCCESS as i32 {
            return Err(format!("the register of COM numbers cannot be opened (error {r})"));
        }
        let r = f(db);
        // SAFETY: opened above.
        unsafe { ComDBClose(db) };
        if r == ERROR_SUCCESS as i32 { Ok(()) } else { Err(format!("the register of COM numbers refuses (error {r})")) }
    }

    /// What Device Manager and programs that list ports call it. (`COMn` in brackets at the end is how many of them find the port.)
    fn title(p: &Port, n: u16) -> Vec<u8> {
        wide(&format!("Symbiotic {} (COM{n})", p.name)).iter().flat_map(|c| c.to_le_bytes()).collect()
    }

    fn make(p: &Port, n: u16) -> Result<(), String> {
        if let Some(who) = host::taken(n) {
            return Err(format!("COM{n} belongs to {who}"));
        }
        // Claimed though no device has it: a device that was taken away without saying so. Ours, then.
        // SAFETY: the open register, a number it can hold.
        register(|db| unsafe { ComDBClaimPort(db, n as u32, 1, std::ptr::null_mut()) })?;
        let made = (|| {
            let set = Set::empty(Some(&host::PORTS))?;
            let mut d = windev::info();
            let (id, what) = (wide(&node(n)), wide("Symbiotic virtual COM port"));
            let hardware: Vec<u8> = format!("{}\0\0", host::HARDWARE_ID).encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
            // SAFETY: NUL-terminated names, sized structs, buffers with their lengths, all of this set.
            unsafe {
                if SetupDiCreateDeviceInfoW(set.0, id.as_ptr(), &host::PORTS, what.as_ptr(), std::ptr::null_mut(), 0, &mut d) == 0 {
                    return Err(err("SetupDiCreateDeviceInfo"));
                }
                if SetupDiSetDeviceRegistryPropertyW(set.0, &mut d, SPDRP_HARDWAREID, hardware.as_ptr(), hardware.len() as u32) == 0 {
                    return Err(err("setting the hardware ID"));
                }
                if SetupDiCallClassInstaller(DIF_REGISTERDEVICE, set.0, &d) == 0 {
                    return Err(err("registering the device"));
                }
            }
            // From here on there is a device to take away again if the rest fails.
            let rest = || {
                // The number, before the driver is installed: Windows' installer of ports keeps it.
                let name: Vec<u8> = wide(&format!("COM{n}")).iter().flat_map(|c| c.to_le_bytes()).collect();
                // SAFETY: the device of this set; the key is closed here.
                unsafe {
                    let k = SetupDiCreateDevRegKeyW(set.0, &d, DICS_FLAG_GLOBAL, 0, DIREG_DEV, std::ptr::null_mut(), std::ptr::null());
                    if k as isize == -1 {
                        return Err(err("SetupDiCreateDevRegKey"));
                    }
                    let r = RegSetValueExW(k, wide("PortName").as_ptr(), 0, REG_SZ, name.as_ptr(), name.len() as u32);
                    RegCloseKey(k);
                    if r != ERROR_SUCCESS {
                        return Err(format!("writing the port's name failed (error {r})"));
                    }
                    let mut reboot = 0;
                    if DiInstallDevice(std::ptr::null_mut(), set.0, &d, std::ptr::null(), 0, &mut reboot) == 0 {
                        return Err(err("installing the driver on the device"));
                    }
                }
                Ok(())
            };
            rest().inspect_err(|_| {
                let _ = remove_node(&node(n));
            })
        })();
        match made {
            Ok(()) => {
                name(p, n);
                match host::trouble(n) {
                    Some(t) if t.contains("problem") => Err(t), // the device stays: Device Manager shows what is wrong
                    _ => Ok(()),
                }
            }
            Err(e) => {
                free(n);
                Err(e)
            }
        }
    }

    fn free(n: u16) {
        // SAFETY: as in `make`.
        let _ = register(|db| unsafe { ComDBReleasePort(db, n as u32) });
    }

    /// Give the device its title, if it has another.
    fn name(p: &Port, n: u16) {
        let Ok((set, mut d)) = Set::of(&node(n)) else { return };
        let t = title(p, n);
        let now: Vec<u8> = set.prop(&d, SPDRP_FRIENDLYNAME).first().map(|s| wide(s).iter().flat_map(|c| c.to_le_bytes()).collect()).unwrap_or_default();
        if now != t {
            // SAFETY: the device of this set; `t` for its length.
            unsafe { SetupDiSetDeviceRegistryPropertyW(set.0, &mut d, SPDRP_FRIENDLYNAME, t.as_ptr(), t.len() as u32) };
        }
    }

    /// Take COM`n` away. Windows refuses while a program has it open: with `force` the node goes at the next start of Windows.
    fn unmake(n: u16, force: bool) -> Result<(), String> {
        let id = node(n);
        let (_set, d) = Set::of(&id)?;
        if windev::status(d.DevInst).is_some() {
            let mut veto: PNP_VETO_TYPE = 0;
            // SAFETY: the device just opened; no buffer for the name of who refuses, which is this device.
            let r = unsafe { CM_Query_And_Remove_SubTreeW(d.DevInst, &mut veto, std::ptr::null_mut(), 0, CM_REMOVE_NO_RESTART) };
            if r != CR_SUCCESS && !force {
                return Err(format!("a program has it open (error {r}, veto {veto}): taken away when it closes it"));
            }
        }
        remove_node(&id)?;
        free(n);
        Ok(())
    }

    #[derive(Default)]
    struct State {
        /// Ports the file does not list, since when.
        unlisted: HashMap<u16, Instant>,
        /// The last thing said of a port that could not be made or taken away, and when it was tried.
        failed: HashMap<u16, (String, Instant)>,
    }

    impl State {
        fn failed(&mut self, say: bool, n: u16, e: String) {
            let tried = Instant::now();
            if self.failed.get(&n).is_none_or(|(old, _)| *old != e) {
                log(say, &format!("COM{n}: {e}"));
            }
            self.failed.insert(n, (e, tried));
        }

        /// One look at the file and at the devices.
        fn pass(&mut self, say: bool, gone: Duration) {
            if !host::driver_installed() {
                if say {
                    println!("{}", host::NO_DRIVER);
                }
                return;
            }
            let listed = match vport::read() {
                Ok(l) => l,
                Err(e) => {
                    self.failed(say, 0, format!("vports.conf cannot be read: {e}"));
                    return;
                }
            };
            let mut want: Vec<(u16, Port)> = Vec::new();
            for p in listed {
                if let Some(n) = p.com.filter(|n| want.len() < MOST && !want.iter().any(|(w, _)| w == n)) {
                    want.push((n, p));
                }
            }
            let made = host::made();
            self.unlisted.retain(|n, _| made.contains(n) && !want.iter().any(|(w, _)| w == n));
            self.failed.retain(|n, _| made.contains(n) || want.iter().any(|(w, _)| w == n));
            for &n in made.iter().filter(|n| !want.iter().any(|(w, _)| w == *n)) {
                if self.unlisted.entry(n).or_insert_with(Instant::now).elapsed() < gone {
                    continue;
                }
                match unmake(n, false) {
                    Ok(()) => log(say, &format!("COM{n}: taken away")),
                    Err(e) => self.failed(say, n, e),
                }
            }
            for (n, p) in &want {
                if made.contains(n) {
                    name(p, *n);
                    continue;
                }
                if self.failed.get(n).is_some_and(|(_, t)| t.elapsed() < AGAIN) {
                    continue;
                }
                match make(p, *n) {
                    Ok(()) => {
                        self.failed.remove(n);
                        log(say, &format!("COM{n}: made for {}", p.name));
                    }
                    Err(e) => self.failed(say, *n, e),
                }
            }
        }
    }

    pub fn scan() -> i32 {
        State::default().pass(true, Duration::ZERO);
        0
    }

    /// `release`, run by the MSI as SYSTEM before the driver is taken away. vports.conf stays, and lists them still.
    pub fn release() -> i32 {
        windev::stop_service(SERVICE);
        let mut bad = 0;
        for n in host::made() {
            match unmake(n, true) {
                Ok(()) => log(true, &format!("COM{n}: taken away")),
                Err(e) => {
                    log(true, &format!("COM{n}: not taken away: {e}"));
                    bad = 1;
                }
            }
        }
        bad
    }

    pub fn service() -> i32 {
        let mut state = State::default();
        run_service(Service { name: SERVICE, log: "ports.log", pause: Duration::from_secs(1), started: || (), pass: Box::new(move || state.pass(false, GONE)) })
    }
}
