//! AAudio input through dlopen("libaaudio.so"): no data callback (that would wake a SCHED_FIFO
//! thread every burst), no blocking reads (each would wake once per HAL period). The recorder
//! sleeps WAKE_MS and then drains everything the ~2 s buffer has collected with timeout-0 reads.
//!
//! Compiles on the host too (only the dlopen fails there), so the FFI is type-checked by tests.

use crate::sys::{self, Lib};
use std::ffi::{c_char, c_void};
use std::sync::OnceLock;

type Builder = *mut c_void;
type Stream = *mut c_void;
type FCreateBuilder = unsafe extern "C" fn(*mut Builder) -> i32;
type FSetI32 = unsafe extern "C" fn(Builder, i32);
type FOpen = unsafe extern "C" fn(Builder, *mut Stream) -> i32;
type FBuilderDelete = unsafe extern "C" fn(Builder) -> i32;
type FStreamI32 = unsafe extern "C" fn(Stream) -> i32;
type FStreamBool = unsafe extern "C" fn(Stream) -> bool;
type FRead = unsafe extern "C" fn(Stream, *mut c_void, i32, i64) -> i32;
type FWaitState = unsafe extern "C" fn(Stream, i32, *mut i32, i64) -> i32;
type FText = unsafe extern "C" fn(i32) -> *const c_char;
type FVoid = unsafe extern "C" fn();

const DIRECTION_INPUT: i32 = 1;
const FORMAT_PCM_I16: i32 = 1;
const SHARING_SHARED: i32 = 1;
const PERF_NONE: i32 = 10;
const PERF_POWER_SAVING: i32 = 11;
const PERF_LOW_LATENCY: i32 = 12;
pub const STATE_STARTING: i32 = 3;
pub const STATE_DISCONNECTED: i32 = 13;
pub const ERROR_DISCONNECTED: i32 = -899;

struct Api {
    create_builder: FCreateBuilder,
    set_direction: FSetI32,
    set_sample_rate: FSetI32,
    set_channel_count: FSetI32,
    set_format: FSetI32,
    set_sharing_mode: FSetI32,
    set_performance_mode: FSetI32,
    set_buffer_capacity: FSetI32,
    set_input_preset: Option<FSetI32>,
    open: FOpen,
    builder_delete: FBuilderDelete,
    request_start: FStreamI32,
    request_stop: FStreamI32,
    close: FStreamI32,
    get_state: FStreamI32,
    read: FRead,
    wait_state: FWaitState,
    get_sample_rate: FStreamI32,
    get_channel_count: FStreamI32,
    get_format: FStreamI32,
    get_frames_per_burst: FStreamI32,
    get_buffer_capacity: FStreamI32,
    get_buffer_size: FStreamI32,
    get_performance_mode: FStreamI32,
    get_sharing_mode: FStreamI32,
    get_xrun_count: FStreamI32,
    get_device_id: FStreamI32,
    get_input_preset: Option<FStreamI32>,
    get_hw_rate: Option<FStreamI32>,
    get_hw_channels: Option<FStreamI32>,
    get_hw_format: Option<FStreamI32>,
    is_mmap: Option<FStreamBool>,
    text: FText,
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

fn api() -> Result<&'static Api, String> {
    API.get_or_init(|| unsafe {
        start_binder_pool();
        let l = Lib::open("libaaudio.so")?;
        macro_rules! req {
            ($n:literal) => {
                l.sym($n).ok_or_else(|| format!("libaaudio 缺少 {}", $n))?
            };
        }
        let a = Api {
            create_builder: req!("AAudio_createStreamBuilder"),
            set_direction: req!("AAudioStreamBuilder_setDirection"),
            set_sample_rate: req!("AAudioStreamBuilder_setSampleRate"),
            set_channel_count: req!("AAudioStreamBuilder_setChannelCount"),
            set_format: req!("AAudioStreamBuilder_setFormat"),
            set_sharing_mode: req!("AAudioStreamBuilder_setSharingMode"),
            set_performance_mode: req!("AAudioStreamBuilder_setPerformanceMode"),
            set_buffer_capacity: req!("AAudioStreamBuilder_setBufferCapacityInFrames"),
            set_input_preset: l.sym("AAudioStreamBuilder_setInputPreset"),
            open: req!("AAudioStreamBuilder_openStream"),
            builder_delete: req!("AAudioStreamBuilder_delete"),
            request_start: req!("AAudioStream_requestStart"),
            request_stop: req!("AAudioStream_requestStop"),
            close: req!("AAudioStream_close"),
            get_state: req!("AAudioStream_getState"),
            read: req!("AAudioStream_read"),
            wait_state: req!("AAudioStream_waitForStateChange"),
            get_sample_rate: req!("AAudioStream_getSampleRate"),
            get_channel_count: req!("AAudioStream_getChannelCount"),
            get_format: req!("AAudioStream_getFormat"),
            get_frames_per_burst: req!("AAudioStream_getFramesPerBurst"),
            get_buffer_capacity: req!("AAudioStream_getBufferCapacityInFrames"),
            get_buffer_size: req!("AAudioStream_getBufferSizeInFrames"),
            get_performance_mode: req!("AAudioStream_getPerformanceMode"),
            get_sharing_mode: req!("AAudioStream_getSharingMode"),
            get_xrun_count: req!("AAudioStream_getXRunCount"),
            get_device_id: req!("AAudioStream_getDeviceId"),
            get_input_preset: l.sym("AAudioStream_getInputPreset"),
            get_hw_rate: l.sym("AAudioStream_getHardwareSampleRate"),
            get_hw_channels: l.sym("AAudioStream_getHardwareChannelCount"),
            get_hw_format: l.sym("AAudioStream_getHardwareFormat"),
            is_mmap: l.sym("AAudioStream_isMMapUsed"),
            text: req!("AAudio_convertResultToText"),
        };
        Ok(a)
    })
    .as_ref()
    .map_err(|e| e.clone())
}

/// A native process has no binder thread pool unless it starts one. Without it audioserver's
/// death notification and routing callbacks never arrive; start one idle thread (blocked in the
/// binder driver, zero wake-ups) through the stable NDK API.
fn start_binder_pool() {
    if let Ok(l) = Lib::open("libbinder_ndk.so") {
        unsafe {
            if let Some(f) = l.sym::<FVoid>("ABinderProcess_startThreadPool") {
                f();
            }
        }
    }
}

pub fn result_text(r: i32) -> String {
    match api() {
        Ok(a) => unsafe { sys::c_str((a.text)(r)) },
        Err(_) => format!("AAudio error {r}"),
    }
}

pub fn preset_id(name: &str) -> i32 {
    match name {
        "generic" => 1,
        "camcorder" => 5,
        "voice_recognition" => 6,
        "voice_communication" => 7,
        "unprocessed" => 9,
        "voice_performance" => 10,
        _ => 6,
    }
}

fn perf_name(p: i32) -> &'static str {
    match p {
        PERF_NONE => "none",
        PERF_POWER_SAVING => "power_saving",
        PERF_LOW_LATENCY => "low_latency",
        _ => "?",
    }
}

#[derive(Clone, Debug, Default)]
pub struct StreamInfo {
    pub rate: i32,
    pub channels: i32,
    pub format: i32,
    pub burst: i32,
    pub capacity: i32,
    pub buffer_size: i32,
    pub perf: i32,
    pub sharing: i32,
    pub preset: i32,
    pub device: i32,
    pub hw_rate: Option<i32>,
    pub hw_channels: Option<i32>,
    pub hw_format: Option<i32>,
    pub mmap: Option<bool>,
}

impl StreamInfo {
    pub fn text(&self) -> String {
        let o = |v: Option<i32>| v.map(|x| x.to_string()).unwrap_or_else(|| "?".into());
        format!(
            "rate={} ch={} burst={} cap={} buf={} perf={} sharing={} preset={} dev={} hw_rate={} hw_ch={} hw_fmt={} mmap={}",
            self.rate,
            self.channels,
            self.burst,
            self.capacity,
            self.buffer_size,
            perf_name(self.perf),
            if self.sharing == SHARING_SHARED { "shared" } else { "exclusive" },
            self.preset,
            self.device,
            o(self.hw_rate),
            o(self.hw_channels),
            o(self.hw_format),
            self.mmap.map(|m| (m as i32).to_string()).unwrap_or_else(|| "?".into()),
        )
    }

    pub fn json(&self) -> String {
        let mut o = crate::json::Obj::new()
            .str("api", "aaudio")
            .int("rate", self.rate as i64)
            .int("channels", self.channels as i64)
            .int("burst", self.burst as i64)
            .int("capacity", self.capacity as i64)
            .str("perf", perf_name(self.perf))
            .int("preset", self.preset as i64)
            .int("device", self.device as i64);
        if let Some(r) = self.hw_rate {
            o = o.int("hw_rate", r as i64);
        }
        if let Some(c) = self.hw_channels {
            o = o.int("hw_channels", c as i64);
        }
        if let Some(m) = self.mmap {
            o = o.int("mmap", m as i64);
        }
        o.build()
    }
}

pub struct AAudioSource {
    api: &'static Api,
    stream: Stream,
    pub info: StreamInfo,
}

// The stream is only touched by the thread that owns the source (AAudio is not thread-safe).
unsafe impl Send for AAudioSource {}

const CHUNK: usize = 4096;

impl AAudioSource {
    pub fn open(preset: i32, capacity_frames: i32) -> Result<AAudioSource, String> {
        let a = api()?;
        unsafe {
            let mut b: Builder = std::ptr::null_mut();
            let r = (a.create_builder)(&mut b);
            if r != 0 || b.is_null() {
                return Err(format!("createStreamBuilder: {}", result_text(r)));
            }
            (a.set_direction)(b, DIRECTION_INPUT);
            (a.set_sample_rate)(b, 16_000);
            (a.set_channel_count)(b, 1);
            (a.set_format)(b, FORMAT_PCM_I16);
            (a.set_sharing_mode)(b, SHARING_SHARED);
            // keeps the stream off the FAST/MMAP low-latency paths (which poll per burst)
            (a.set_performance_mode)(b, PERF_POWER_SAVING);
            (a.set_buffer_capacity)(b, capacity_frames);
            if let Some(f) = a.set_input_preset {
                f(b, preset);
            }
            let mut s: Stream = std::ptr::null_mut();
            let r = (a.open)(b, &mut s);
            (a.builder_delete)(b);
            if r != 0 || s.is_null() {
                return Err(format!("openStream: {}", result_text(r)));
            }
            let mut src = AAudioSource {
                api: a,
                stream: s,
                info: StreamInfo::default(),
            };
            src.info = StreamInfo {
                rate: (a.get_sample_rate)(s),
                channels: (a.get_channel_count)(s),
                format: (a.get_format)(s),
                burst: (a.get_frames_per_burst)(s),
                capacity: (a.get_buffer_capacity)(s),
                buffer_size: (a.get_buffer_size)(s),
                perf: (a.get_performance_mode)(s),
                sharing: (a.get_sharing_mode)(s),
                preset: a.get_input_preset.map(|f| f(s)).unwrap_or(preset),
                device: (a.get_device_id)(s),
                hw_rate: a.get_hw_rate.map(|f| f(s)),
                hw_channels: a.get_hw_channels.map(|f| f(s)),
                hw_format: a.get_hw_format.map(|f| f(s)),
                mmap: a.is_mmap.map(|f| f(s)),
            };
            if src.info.rate != 16_000
                || src.info.channels != 1
                || src.info.format != FORMAT_PCM_I16
            {
                return Err(format!("流参数不符：{}", src.info.text()));
            }
            let r = (a.request_start)(s);
            if r != 0 {
                return Err(format!("requestStart: {}", result_text(r)));
            }
            let mut next = 0;
            (a.wait_state)(s, STATE_STARTING, &mut next, 1_000_000_000);
            Ok(src)
        }
    }

    pub fn state(&self) -> i32 {
        unsafe { (self.api.get_state)(self.stream) }
    }

    pub fn xruns(&self) -> i32 {
        unsafe { (self.api.get_xrun_count)(self.stream) }
    }

    /// Non-blocking drain of everything buffered. Err on disconnect or other stream errors.
    pub fn read_available(&mut self, out: &mut Vec<i16>) -> Result<usize, String> {
        let mut total = 0usize;
        let limit = (self.info.capacity.max(CHUNK as i32) as usize) * 2;
        loop {
            let start = out.len();
            out.resize(start + CHUNK, 0);
            let n = unsafe {
                (self.api.read)(
                    self.stream,
                    out[start..].as_mut_ptr() as *mut c_void,
                    CHUNK as i32,
                    0,
                )
            };
            if n < 0 {
                out.truncate(start);
                return Err(result_text(n));
            }
            out.truncate(start + n as usize);
            total += n as usize;
            if (n as usize) < CHUNK || total >= limit {
                break;
            }
        }
        if total == 0 && self.state() == STATE_DISCONNECTED {
            return Err(result_text(ERROR_DISCONNECTED));
        }
        Ok(total)
    }
}

impl Drop for AAudioSource {
    fn drop(&mut self) {
        unsafe {
            (self.api.request_stop)(self.stream);
            (self.api.close)(self.stream);
        }
    }
}
