//! What the two services of the Windows installer share (`symbiotic-bind`, `symbiotic-ports`): device nodes through
//! SetupAPI, the registry under HKLM, a log under %SystemRoot%, and running as a service. Windows only.

use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use windows_sys::core::{GUID, PWSTR};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_SUCCESS, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW, SetServiceStatus,
    StartServiceCtrlDispatcherW, SC_MANAGER_CONNECT, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP,
    SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn from_wide(b: &[u16]) -> String {
    String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())])
}

/// `what failed: Win32 error n`, for the call just made.
pub fn failed(what: &str) -> String {
    // SAFETY: reads the calling thread's last error.
    format!("{what} failed: Win32 error {}", unsafe { GetLastError() })
}

/// One line to `%SystemRoot%\Logs\Symbiotic\<file>`; and to the console when `say`.
pub fn log(file: &str, say: bool, msg: &str) {
    use std::io::Write;
    if say {
        println!("{msg}");
    }
    let p = log_path(file);
    let _ = p.parent().map(std::fs::create_dir_all);
    if std::fs::metadata(&p).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = std::fs::rename(&p, p.with_extension("log.1"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let _ = writeln!(f, "{t} pid {} {msg}", std::process::id());
    }
}

pub fn log_path(file: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join(r"Logs\Symbiotic").join(file)
}

/// A key under HKLM, made if it is to be written. The caller closes it.
pub fn key_at(sub: &str, write: bool) -> Option<HKEY> {
    let mut k: HKEY = std::ptr::null_mut();
    let path = wide(sub);
    // SAFETY: valid NUL-terminated path and out pointer.
    let r = unsafe {
        if write {
            RegCreateKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, std::ptr::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE, std::ptr::null(), &mut k, std::ptr::null_mut())
        } else {
            RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut k)
        }
    };
    (r == ERROR_SUCCESS).then_some(k)
}

pub fn has_key(sub: &str) -> bool {
    // SAFETY: a key opened just now.
    key_at(sub, false).map(|k| unsafe { RegCloseKey(k) }).is_some()
}

// ---- Device nodes.

pub struct Set(pub HDEVINFO);

impl Drop for Set {
    fn drop(&mut self) {
        // SAFETY: a set this module created.
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

impl Set {
    /// An empty set, for devices of one class or of any.
    pub fn empty(class: Option<&GUID>) -> Result<Set, String> {
        // SAFETY: a class GUID or none; no window.
        let h = unsafe { SetupDiCreateDeviceInfoList(class.map_or(std::ptr::null(), |c| c), std::ptr::null_mut()) };
        if h == INVALID_HANDLE_VALUE as HDEVINFO { Err(failed("SetupDiCreateDeviceInfoList")) } else { Ok(Set(h)) }
    }

    /// The one device node `id`.
    pub fn of(id: &str) -> Result<(Set, SP_DEVINFO_DATA), String> {
        let set = Set::empty(None)?;
        let mut d = info();
        let wid = wide(id);
        // SAFETY: a NUL-terminated id and a sized struct.
        if unsafe { SetupDiOpenDeviceInfoW(set.0, wid.as_ptr(), std::ptr::null_mut(), 0, &mut d) } == 0 {
            return Err(failed("SetupDiOpenDeviceInfo"));
        }
        Ok((set, d))
    }

    /// The device nodes of the enumerator `from` (`USB`), or of `class`, with their instance ids. Those not present are in it
    /// only without DIGCF_PRESENT in `flags`.
    pub fn find(class: Option<&GUID>, from: Option<&str>, flags: u32) -> (Set, Vec<(String, SP_DEVINFO_DATA)>) {
        let from = from.map(wide);
        // SAFETY: a class or none, a NUL-terminated enumerator or none.
        let set = Set(unsafe { SetupDiGetClassDevsW(class.map_or(std::ptr::null(), |c| c), from.as_ref().map_or(std::ptr::null(), |f| f.as_ptr()), std::ptr::null_mut(), flags) });
        let mut out = Vec::new();
        if set.0 == INVALID_HANDLE_VALUE as HDEVINFO {
            return (set, out);
        }
        for i in 0.. {
            let mut d = info();
            // SAFETY: `d` is sized.
            if unsafe { SetupDiEnumDeviceInfo(set.0, i, &mut d) } == 0 {
                break;
            }
            let mut id = [0u16; 512];
            // SAFETY: `id` holds its length.
            if unsafe { SetupDiGetDeviceInstanceIdW(set.0, &d, id.as_mut_ptr(), id.len() as u32, std::ptr::null_mut()) } != 0 {
                out.push((from_wide(&id), d));
            }
        }
        (set, out)
    }

    /// A string or multi-string registry property of the device, as its strings.
    pub fn prop(&self, d: &SP_DEVINFO_DATA, which: u32) -> Vec<String> {
        let mut buf = vec![0u16; 2048];
        let mut need = 0u32;
        // SAFETY: `buf` holds its length in bytes.
        let ok = unsafe { SetupDiGetDeviceRegistryPropertyW(self.0, d, which, std::ptr::null_mut(), buf.as_mut_ptr().cast(), (buf.len() * 2) as u32, &mut need) };
        if ok == 0 {
            return Vec::new();
        }
        buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
    }
}

pub fn info() -> SP_DEVINFO_DATA {
    // SAFETY: plain-old-data.
    let mut d: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
    d.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
    d
}

/// Whether the device runs, and its Device Manager problem code; none if it is not present.
pub fn status(devinst: u32) -> Option<(bool, u32)> {
    let (mut status, mut problem) = (0u32, 0u32);
    // SAFETY: out pointers.
    let cr = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, devinst, 0) };
    (cr == CR_SUCCESS).then_some((status & DN_STARTED != 0, problem))
}

/// Take a device node away.
pub fn remove_node(id: &str) -> Result<(), String> {
    let (set, d) = Set::of(id)?;
    // SAFETY: the device of this set.
    if unsafe { SetupDiCallClassInstaller(DIF_REMOVE, set.0, &d) } == 0 {
        return Err(failed("removing the device node"));
    }
    Ok(())
}

// ---- The service.

/// Stop the service `name` if it runs, so that it does nothing more; waits up to 10 s for it to stop.
pub fn stop_service(name: &str) {
    // SAFETY: handles opened here and closed here; SERVICE_STATUS is plain-old-data.
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return;
        }
        let name = wide(name);
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_STOP | SERVICE_QUERY_STATUS);
        if !svc.is_null() {
            let mut st: SERVICE_STATUS = std::mem::zeroed();
            ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
            for _ in 0..100 {
                if QueryServiceStatus(svc, &mut st) == 0 || st.dwCurrentState == SERVICE_STOPPED {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            CloseServiceHandle(svc);
        }
        CloseServiceHandle(scm);
    }
}

/// What a service does: once when it has started, then again and again with `pause` in between.
pub struct Service {
    pub name: &'static str,
    pub log: &'static str,
    pub pause: Duration,
    pub started: fn(),
    pub pass: Box<dyn FnMut() + Send>,
}

static STOP: AtomicBool = AtomicBool::new(false);
static HANDLE: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());
static RUN: Mutex<Option<Service>> = Mutex::new(None);

fn tell(state: u32) {
    let s = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 },
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_STOP_PENDING { 5000 } else { 0 },
    };
    // SAFETY: the handle RegisterServiceCtrlHandlerExW gave.
    unsafe { SetServiceStatus(HANDLE.load(Ordering::SeqCst) as SERVICE_STATUS_HANDLE, &s) };
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut core::ffi::c_void, _: *mut core::ffi::c_void) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            tell(SERVICE_STOP_PENDING);
            STOP.store(true, Ordering::SeqCst);
        }
        SERVICE_CONTROL_INTERROGATE => {}
        _ => return 120, // ERROR_CALL_NOT_IMPLEMENTED
    }
    0
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    let Some(mut s) = RUN.lock().ok().and_then(|mut r| r.take()) else { return };
    let name = wide(s.name);
    // SAFETY: a static handler function and a NUL-terminated name.
    let h = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(control), std::ptr::null()) };
    if h.is_null() {
        return;
    }
    HANDLE.store(h, Ordering::SeqCst);
    tell(SERVICE_RUNNING);
    log(s.log, false, &format!("started, version {}", crate::ipc::BUILD));
    (s.started)();
    while !STOP.load(Ordering::SeqCst) {
        (s.pass)();
        let end = std::time::Instant::now() + s.pause;
        while !STOP.load(Ordering::SeqCst) && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    log(s.log, false, "stopped");
    tell(SERVICE_STOPPED);
}

/// Run as the service `s`: the process's exit code. Not started by the service manager, it is an error.
pub fn run_service(s: Service) -> i32 {
    let (name, file) = (s.name, s.log);
    std::panic::set_hook(Box::new(move |i| log(file, false, &format!("PANIC: {i}"))));
    if let Ok(mut r) = RUN.lock() {
        *r = Some(s);
    }
    let mut wname = wide(name);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: wname.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: std::ptr::null_mut(), lpServiceProc: None },
    ];
    // SAFETY: a NULL-terminated table whose name outlives the call (it returns when the service stops).
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        eprintln!("this runs as the service {name} (the installer sets it up); `scan` does one pass here");
        return 1;
    }
    0
}
