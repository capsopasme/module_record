//! Codec tripwire: tells when the microphone capture path in the codec switches on, from below
//! the whole Android audio stack.
//!
//! ALSA control events (SNDRV_CTL_IOCTL_SUBSCRIBE_EVENTS on /dev/snd/controlCx) wake us when a
//! mixer control changes value. Watched: the codec's capture-path switches — on SM8550
//! (lpass-cdc + wcd938x) "TX_AIFn_CAP Mixer DECm", "VA_AIFn_CAP Mixer DECm" and "AMICn_MIXER
//! Switch", which the HAL turns on when any capture starts (also a call's uplink, or one that does
//! not go through AudioFlinger at all) and off when it ends. Read-only: we never write a control.
//! The fd sits in poll(): no wake-ups unless a control actually changes; the DSP firmware's
//! heartbeat counters are not watched and raise no events.

use std::collections::HashMap;
use std::ffi::{c_int, c_ulong, c_void};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[cfg(target_os = "android")]
type IoctlReq = c_int;
#[cfg(not(target_os = "android"))]
type IoctlReq = c_ulong;

extern "C" {
    fn ioctl(fd: c_int, req: IoctlReq, ...) -> c_int;
}

const NAME_LEN: usize = 44;

#[repr(C)]
#[derive(Clone, Copy)]
struct ElemId {
    numid: u32,
    iface: i32,
    device: u32,
    subdevice: u32,
    name: [u8; NAME_LEN],
    index: u32,
}

#[repr(C)]
struct ElemList {
    offset: u32,
    space: u32,
    used: u32,
    count: u32,
    pids: *mut ElemId,
    reserved: [u8; 50],
}

#[repr(C)]
struct ElemValue {
    id: ElemId,
    indirect: u32,
    value: [i64; 128],
    reserved: [u8; 128],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CtlEvent {
    typ: i32,
    mask: u32,
    id: ElemId,
}

const fn iowr(nr: u32, size: usize) -> u32 {
    (3 << 30) | ((size as u32) << 16) | ((b'U' as u32) << 8) | nr
}

const ELEM_LIST: u32 = iowr(0x10, std::mem::size_of::<ElemList>());
const ELEM_READ: u32 = iowr(0x12, std::mem::size_of::<ElemValue>());
const SUBSCRIBE_EVENTS: u32 = iowr(0x16, std::mem::size_of::<c_int>());
const EVENT_ELEM: i32 = 0;
const MASK_VALUE: u32 = 1;
const MASK_REMOVE: u32 = !0;
const O_NONBLOCK: i32 = 0o4000;

fn snd_dir() -> PathBuf {
    match std::env::var_os("RECCTL_SND_DIR") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from("/dev/snd"),
    }
}

/// Is this a capture-path switch we watch?
pub fn watched(name: &str) -> bool {
    ((name.starts_with("TX_AIF") || name.starts_with("VA_AIF")) && name.contains("_CAP Mixer "))
        || (name.starts_with("AMIC") && name.ends_with("_MIXER Switch"))
}

fn name_of(id: &ElemId) -> String {
    let end = id.name.iter().position(|&b| b == 0).unwrap_or(NAME_LEN);
    String::from_utf8_lossy(&id.name[..end]).into_owned()
}

fn zero_id() -> ElemId {
    ElemId {
        numid: 0,
        iface: 0,
        device: 0,
        subdevice: 0,
        name: [0; NAME_LEN],
        index: 0,
    }
}

pub struct Tripwire {
    f: File,
    /// numid → (name, last value != 0)
    elems: HashMap<u32, (String, bool)>,
    pub events: u64,
}

impl Tripwire {
    /// Finds the card with the watched controls and subscribes. Err: no such card / no access.
    pub fn open() -> Result<Tripwire, String> {
        let dir = snd_dir();
        let mut cards: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("controlC"))
            })
            .collect();
        cards.sort();
        let mut last = String::from("no control device");
        for c in cards {
            match Tripwire::open_card(&c) {
                Ok(t) => return Ok(t),
                Err(e) => last = format!("{}: {e}", c.display()),
            }
        }
        Err(last)
    }

    fn open_card(path: &Path) -> Result<Tripwire, String> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK | 0o2000000 /* O_CLOEXEC */)
            .open(path)
            .map_err(|e| e.to_string())?;
        let fd = f.as_raw_fd();
        let ids = list(fd).map_err(|e| format!("ELEM_LIST: {e}"))?;
        let mut elems = HashMap::new();
        for id in &ids {
            let n = name_of(id);
            if watched(&n) {
                let v = read_value(fd, id.numid).unwrap_or(0) != 0;
                elems.insert(id.numid, (n, v));
            }
        }
        if elems.is_empty() {
            return Err("no capture-path controls".into());
        }
        let on: c_int = 1;
        let r = unsafe {
            ioctl(
                fd,
                SUBSCRIBE_EVENTS as IoctlReq,
                &on as *const c_int as *const c_void,
            )
        };
        if r < 0 {
            return Err(format!("SUBSCRIBE_EVENTS: {}", io::Error::last_os_error()));
        }
        Ok(Tripwire {
            f,
            elems,
            events: 0,
        })
    }

    pub fn fd(&self) -> RawFd {
        self.f.as_raw_fd()
    }

    pub fn watched_count(&self) -> usize {
        self.elems.len()
    }

    /// Any watched switch on.
    pub fn active(&self) -> bool {
        self.elems.values().any(|&(_, v)| v)
    }

    /// Names of the switches that are on (for the log).
    pub fn active_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .elems
            .values()
            .filter(|(_, on)| *on)
            .map(|(n, _)| n.clone())
            .collect();
        v.sort();
        v
    }

    /// Drains pending events. Returns true when a watched switch changed value.
    pub fn drain(&mut self) -> bool {
        const N: usize = 16;
        let sz = std::mem::size_of::<CtlEvent>();
        let mut buf = vec![0u8; sz * N];
        let mut changed = false;
        loop {
            let n = match self.f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            for chunk in buf[..n - n % sz].chunks_exact(sz) {
                let ev: CtlEvent =
                    unsafe { std::ptr::read_unaligned(chunk.as_ptr() as *const CtlEvent) };
                if ev.typ != EVENT_ELEM || ev.mask == MASK_REMOVE || ev.mask & MASK_VALUE == 0 {
                    continue;
                }
                let fd = self.f.as_raw_fd();
                if let Some(e) = self.elems.get_mut(&ev.id.numid) {
                    self.events += 1;
                    let v = read_value(fd, ev.id.numid).unwrap_or(0) != 0;
                    if v != e.1 {
                        e.1 = v;
                        changed = true;
                    }
                }
            }
            if n < buf.len() {
                break;
            }
        }
        changed
    }
}

fn list(fd: RawFd) -> io::Result<Vec<ElemId>> {
    let mut l = ElemList {
        offset: 0,
        space: 0,
        used: 0,
        count: 0,
        pids: std::ptr::null_mut(),
        reserved: [0; 50],
    };
    if unsafe {
        ioctl(
            fd,
            ELEM_LIST as IoctlReq,
            &mut l as *mut ElemList as *mut c_void,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    let count = l.count as usize;
    if count == 0 || count > 65_536 {
        return Ok(Vec::new());
    }
    let mut ids = vec![zero_id(); count];
    l.space = count as u32;
    l.pids = ids.as_mut_ptr();
    if unsafe {
        ioctl(
            fd,
            ELEM_LIST as IoctlReq,
            &mut l as *mut ElemList as *mut c_void,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    ids.truncate((l.used as usize).min(count));
    Ok(ids)
}

fn read_value(fd: RawFd, numid: u32) -> io::Result<i64> {
    // 1.2 KB, on the heap: this runs on a small thread stack
    let mut v: Box<ElemValue> = Box::new(ElemValue {
        id: zero_id(),
        indirect: 0,
        value: [0; 128],
        reserved: [0; 128],
    });
    v.id.numid = numid;
    if unsafe {
        ioctl(
            fd,
            ELEM_READ as IoctlReq,
            &mut *v as *mut ElemValue as *mut c_void,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(v.value[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uapi_layout() {
        // include/uapi/sound/asound.h on LP64
        assert_eq!(std::mem::size_of::<ElemId>(), 64);
        assert_eq!(std::mem::size_of::<ElemList>(), 80);
        assert_eq!(std::mem::size_of::<ElemValue>(), 1224);
        assert_eq!(std::mem::offset_of!(ElemValue, value), 72);
        assert_eq!(std::mem::size_of::<CtlEvent>(), 72);
        assert_eq!(SUBSCRIBE_EVENTS, 0xC004_5516);
        assert_eq!(ELEM_LIST, 0xC050_5510);
        assert_eq!(ELEM_READ, 0xC4C8_5512);
    }

    #[test]
    fn watched_names() {
        assert!(watched("TX_AIF1_CAP Mixer DEC1"));
        assert!(watched("VA_AIF3_CAP Mixer DEC0"));
        assert!(watched("AMIC5_MIXER Switch"));
        assert!(!watched("TX SMIC MUX1"));
        assert!(!watched("B DSP1 Protection 400a4 HALO_HEARTBEAT"));
        assert!(!watched("ADC1 Volume"));
        assert!(!watched("RX_MACRO RX0 MUX"));
    }

    #[test]
    fn open_fails_cleanly_without_sound_devices() {
        std::env::set_var("RECCTL_SND_DIR", "/nonexistent-recctl");
        assert!(Tripwire::open().is_err());
        std::env::remove_var("RECCTL_SND_DIR");
    }
}
