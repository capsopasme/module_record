//! TEN VAD (TEN-framework/ten-vad, prebuilt libten_vad.so, pinned commit) through dlopen.
//! Loaded once per process; one handle per recording session.

use super::{VadEngine, HOP};
use crate::sys::{self, Lib};
use std::ffi::{c_char, c_int, c_void};
use std::path::Path;
use std::sync::OnceLock;

type Create = unsafe extern "C" fn(*mut *mut c_void, usize, f32) -> c_int;
type Process = unsafe extern "C" fn(*mut c_void, *const i16, usize, *mut f32, *mut c_int) -> c_int;
type Destroy = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type Version = unsafe extern "C" fn() -> *const c_char;

struct Api {
    create: Create,
    process: Process,
    destroy: Destroy,
    version: String,
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

fn api(path: &Path) -> Result<&'static Api, String> {
    API.get_or_init(|| {
        let p = path.to_str().ok_or("bad path")?;
        if !path.is_file() {
            return Err(format!("{p} 不存在"));
        }
        let lib = Lib::open(p)?;
        unsafe {
            let create: Create = lib.sym("ten_vad_create").ok_or("缺少 ten_vad_create")?;
            let process: Process = lib.sym("ten_vad_process").ok_or("缺少 ten_vad_process")?;
            let destroy: Destroy = lib.sym("ten_vad_destroy").ok_or("缺少 ten_vad_destroy")?;
            let version = lib
                .sym::<Version>("ten_vad_get_version")
                .map(|f| sys::c_str(f()))
                .unwrap_or_default();
            Ok(Api {
                create,
                process,
                destroy,
                version,
            })
        }
    })
    .as_ref()
    .map_err(|e| e.clone())
}

pub fn version(path: &Path) -> Option<String> {
    api(path).ok().map(|a| a.version.clone())
}

pub struct TenVad {
    api: &'static Api,
    h: *mut c_void,
}

// The handle is only ever used by the thread that owns the TenVad.
unsafe impl Send for TenVad {}

impl TenVad {
    pub fn new(path: &Path) -> Result<TenVad, String> {
        let api = api(path)?;
        let mut h: *mut c_void = std::ptr::null_mut();
        let r = unsafe { (api.create)(&mut h, HOP, 0.5) };
        if r != 0 || h.is_null() {
            return Err(format!("ten_vad_create 返回 {r}"));
        }
        Ok(TenVad { api, h })
    }
}

impl VadEngine for TenVad {
    fn prob(&mut self, hop: &[i16]) -> f32 {
        debug_assert_eq!(hop.len(), HOP);
        let mut p: f32 = 0.0;
        let mut flag: c_int = 0;
        let r = unsafe { (self.api.process)(self.h, hop.as_ptr(), HOP, &mut p, &mut flag) };
        if r != 0 || !p.is_finite() {
            0.0
        } else {
            p.clamp(0.0, 1.0)
        }
    }

    fn name(&self) -> String {
        format!("tenvad {}", self.api.version)
    }
}

impl Drop for TenVad {
    fn drop(&mut self) {
        unsafe { (self.api.destroy)(&mut self.h) };
    }
}
