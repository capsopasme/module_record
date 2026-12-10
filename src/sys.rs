//! Minimal hand-written FFI to libc (glibc on the x86_64 test host, bionic on aarch64 Android).
//!
//! Only LP64 Linux targets are supported. Every struct below has the same layout on glibc/x86_64
//! and bionic/aarch64; where the two differ (sigset_t, statvfs tail) an over-sized buffer is used
//! and only the common leading fields are read.

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr, CString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{FromRawFd, OwnedFd};

#[cfg(not(target_pointer_width = "64"))]
compile_error!("recctl supports 64-bit (LP64) targets only");

#[repr(C)]
pub struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}
pub const POLLIN: i16 = 0x1;

#[cfg(target_os = "android")]
type NfdsT = c_uint;
#[cfg(not(target_os = "android"))]
type NfdsT = std::ffi::c_ulong;

/// Large enough for glibc's 1024-bit sigset_t and bionic's 64-bit one.
#[repr(C, align(8))]
struct SigSet([u8; 128]);

#[repr(C)]
struct Tm {
    tm_sec: c_int,
    tm_min: c_int,
    tm_hour: c_int,
    tm_mday: c_int,
    tm_mon: c_int,
    tm_year: c_int,
    tm_wday: c_int,
    tm_yday: c_int,
    tm_isdst: c_int,
    tm_gmtoff: c_long,
    tm_zone: *const c_char,
}

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: c_long,
}

/// The first five fields are identical on glibc/x86_64 and bionic/LP64; the tail differs.
#[repr(C)]
struct StatVfs {
    f_bsize: u64,
    f_frsize: u64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    _rest: [u64; 24],
}

extern "C" {
    fn poll(fds: *mut PollFd, nfds: NfdsT, timeout: c_int) -> c_int;
    fn sigemptyset(set: *mut SigSet) -> c_int;
    fn sigaddset(set: *mut SigSet, sig: c_int) -> c_int;
    fn pthread_sigmask(how: c_int, set: *const SigSet, old: *mut SigSet) -> c_int;
    fn signalfd(fd: c_int, mask: *const SigSet, flags: c_int) -> c_int;
    fn tzset();
    fn localtime_r(t: *const i64, tm: *mut Tm) -> *mut Tm;
    fn clock_gettime(clk: c_int, ts: *mut Timespec) -> c_int;
    fn statvfs(path: *const c_char, buf: *mut StatVfs) -> c_int;
    fn sched_setaffinity(pid: c_int, size: usize, mask: *const u64) -> c_int;
    fn setpriority(which: c_int, who: c_uint, prio: c_int) -> c_int;
    fn setsid() -> c_int;
    fn getuid() -> c_uint;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}

pub const SIGHUP: c_int = 1;
pub const SIGINT: c_int = 2;
pub const SIGTERM: c_int = 15;
const SIG_BLOCK: c_int = 0;
const SFD_NONBLOCK: c_int = 0o4000;
const SFD_CLOEXEC: c_int = 0o2000000;
const CLOCK_BOOTTIME: c_int = 7;
const RTLD_NOW: c_int = 2;

pub fn poll_fds(fds: &mut [PollFd], timeout_ms: i32) -> io::Result<usize> {
    let r = unsafe { poll(fds.as_mut_ptr(), fds.len() as NfdsT, timeout_ms) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r as usize)
    }
}

/// Blocks `sigs` for the calling thread (threads spawned afterwards inherit the mask) and
/// returns a non-blocking signalfd that reports them.
pub fn signal_fd(sigs: &[c_int]) -> io::Result<File> {
    unsafe {
        let mut set = SigSet([0; 128]);
        sigemptyset(&mut set);
        for &s in sigs {
            sigaddset(&mut set, s);
        }
        let r = pthread_sigmask(SIG_BLOCK, &set, std::ptr::null_mut());
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r));
        }
        let fd = signalfd(-1, &set, SFD_NONBLOCK | SFD_CLOEXEC);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from(OwnedFd::from_raw_fd(fd)))
    }
}

/// Reads one pending signal number from a signalfd, if any.
pub fn read_signal(f: &mut File) -> Option<i32> {
    let mut buf = [0u8; 128]; // struct signalfd_siginfo; ssi_signo is the first u32
    match f.read(&mut buf) {
        Ok(128) => Some(u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as i32),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub min: u32,
    pub sec: u32,
    /// seconds east of UTC
    pub gmtoff: i64,
}

/// Local civil time. tzset() first, so a time-zone change (bionic: persist.sys.timezone) is
/// picked up; called at most a few times per minute.
pub fn local_time(epoch_s: i64) -> LocalTime {
    unsafe {
        tzset();
        let mut tm: Tm = std::mem::zeroed();
        if localtime_r(&epoch_s, &mut tm).is_null() {
            return LocalTime {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                min: 0,
                sec: 0,
                gmtoff: 0,
            };
        }
        LocalTime {
            year: tm.tm_year + 1900,
            month: (tm.tm_mon + 1) as u32,
            day: tm.tm_mday as u32,
            hour: tm.tm_hour as u32,
            min: tm.tm_min as u32,
            sec: tm.tm_sec as u32,
            gmtoff: tm.tm_gmtoff as i64,
        }
    }
}

/// CLOCK_BOOTTIME in ms (= Android's SystemClock.elapsedRealtime()).
pub fn boottime_ms() -> i64 {
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        clock_gettime(CLOCK_BOOTTIME, &mut ts);
    }
    ts.tv_sec * 1000 + ts.tv_nsec / 1_000_000
}

/// Bytes available to unprivileged writers on the file system holding `path`.
pub fn free_bytes(path: &std::path::Path) -> io::Result<u64> {
    let c = cstring(path.as_os_str().as_encoded_bytes())?;
    let mut st: StatVfs = unsafe { std::mem::zeroed() };
    let r = unsafe { statvfs(c.as_ptr(), &mut st) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    let unit = if st.f_frsize != 0 {
        st.f_frsize
    } else {
        st.f_bsize
    };
    Ok(st.f_bavail.saturating_mul(unit))
}

/// Pins the calling thread (and threads it spawns later) to `cpus`.
pub fn set_affinity(cpus: &[usize]) -> io::Result<()> {
    let mut mask = [0u64; 16];
    for &c in cpus {
        if c < 1024 {
            mask[c / 64] |= 1 << (c % 64);
        }
    }
    let r = unsafe { sched_setaffinity(0, std::mem::size_of_val(&mask), mask.as_ptr()) };
    if r != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// nice value of the calling thread (inherited by threads spawned afterwards).
pub fn set_nice(n: i32) -> io::Result<()> {
    let r = unsafe {
        setpriority(0 /* PRIO_PROCESS */, 0, n)
    };
    if r != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// For Command::pre_exec: detaches the child into its own session.
pub fn new_session() -> io::Result<()> {
    if unsafe { setsid() } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The child starts with SIGPIPE ignored (std resets it to default before exec): the bridge then
/// sees EPIPE on a closed stdout and cleans up (unmute) instead of being killed by the signal.
pub fn ignore_sigpipe_on_exec(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    const SIGPIPE: c_int = 13;
    const SIG_IGN: usize = 1;
    unsafe {
        cmd.pre_exec(|| {
            signal(SIGPIPE, SIG_IGN);
            Ok(())
        });
    }
}

pub fn uid() -> u32 {
    unsafe { getuid() }
}

fn cstring(b: &[u8]) -> io::Result<CString> {
    CString::new(b).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
}

/// A dlopen()ed library. Never closed: the few libraries recctl loads stay for the process' life.
pub struct Lib(*mut c_void);
unsafe impl Send for Lib {}
unsafe impl Sync for Lib {}

impl Lib {
    pub fn open(name: &str) -> Result<Lib, String> {
        let c = CString::new(name).map_err(|_| "bad library name".to_string())?;
        let h = unsafe { dlopen(c.as_ptr(), RTLD_NOW) };
        if h.is_null() {
            Err(last_dl_error())
        } else {
            Ok(Lib(h))
        }
    }

    /// Looks up a function. `T` must be an `unsafe extern "C" fn(..)` pointer type matching the
    /// symbol's real C signature.
    pub unsafe fn sym<T: Copy>(&self, name: &str) -> Option<T> {
        assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
        let c = CString::new(name).ok()?;
        let p = dlsym(self.0, c.as_ptr());
        if p.is_null() {
            None
        } else {
            Some(std::mem::transmute_copy::<*mut c_void, T>(&p))
        }
    }
}

fn last_dl_error() -> String {
    unsafe {
        let e = dlerror();
        if e.is_null() {
            "dlopen failed".into()
        } else {
            CStr::from_ptr(e).to_string_lossy().into_owned()
        }
    }
}

/// Converts a C string returned by a library into an owned String.
pub unsafe fn c_str(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_time_and_clocks() {
        let t = local_time(0);
        assert!(t.year == 1970 || t.year == 1969);
        assert!(boottime_ms() > 0);
        assert!(free_bytes(std::path::Path::new("/")).unwrap() > 0);
    }

    #[test]
    fn dlopen_libc() {
        let lib = Lib::open("libc.so.6").expect("libc");
        type Getpid = unsafe extern "C" fn() -> c_int;
        let f: Getpid = unsafe { lib.sym("getpid") }.expect("getpid");
        assert_eq!(unsafe { f() } as u32, std::process::id());
        assert!(Lib::open("libdoes-not-exist.so").is_err());
    }
}
