use libloading::{Library, Symbol};
use serde_json::Value;
use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

const PA_STREAM_RECORD: c_int = 2;
const PA_SAMPLE_FLOAT32LE: c_int = 5;

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

type PaSimpleNewFn = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    c_int,
    *const c_char,
    *const c_char,
    *const PaSampleSpec,
    *const c_void,
    *const PaBufferAttr,
    *mut c_int,
) -> *mut c_void;
type PaSimpleReadFn = unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut c_int) -> c_int;
type PaSimpleFreeFn = unsafe extern "C" fn(*mut c_void);

pub fn list_mic_sources() -> Vec<(String, String)> {
    let Ok(out) = Command::new("pactl")
        .args(["-f", "json", "list", "sources"])
        .env("LC_ALL", "C.UTF-8")
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let Ok(Value::Array(arr)) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Vec::new();
    };
    let mut res = Vec::new();
    for s in arr {
        if s.get("properties")
            .and_then(|p| p.get("device.class"))
            .and_then(|v| v.as_str())
            == Some("monitor")
        {
            continue;
        }
        let Some(name) = s.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if name.ends_with(".monitor") {
            continue;
        }
        let desc = s
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or(name)
            .to_string();
        res.push((name.to_string(), desc));
    }
    res
}

pub struct LiveMicMeter {
    stop: Arc<AtomicBool>,
    level: Arc<Mutex<f32>>,
    join: Option<JoinHandle<()>>,
}

impl LiveMicMeter {
    pub fn start(source: Option<&str>) -> Option<Self> {
        let lib = unsafe { Library::new("libpulse-simple.so.0") }.ok()?;
        let c_app = CString::new("Dictado local UI").ok()?;
        let c_stream = CString::new("Medidor").ok()?;
        let c_dev = source
            .filter(|s| !s.is_empty())
            .and_then(|s| CString::new(s).ok());
        let ss = PaSampleSpec {
            format: PA_SAMPLE_FLOAT32LE,
            rate: 16000,
            channels: 1,
        };
        let attr = PaBufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: 320 * 4,
        };
        let mut err = 0;
        let ptr = unsafe {
            let pa_new: Symbol<PaSimpleNewFn> = lib.get(b"pa_simple_new\0").ok()?;
            pa_new(
                ptr::null(),
                c_app.as_ptr(),
                PA_STREAM_RECORD,
                c_dev.as_ref().map(|c| c.as_ptr()).unwrap_or(ptr::null()),
                c_stream.as_ptr(),
                &ss,
                ptr::null(),
                &attr,
                &mut err,
            )
        };
        if ptr.is_null() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let level = Arc::new(Mutex::new(0.0f32));
        let sf = stop.clone();
        let lv = level.clone();
        let raw = ptr as usize;
        let join = thread::spawn(move || {
            let s_ptr = raw as *mut c_void;
            let mut buf = [0f32; 320];
            unsafe {
                let pa_read: Symbol<PaSimpleReadFn> = lib.get(b"pa_simple_read\0").unwrap();
                let pa_free: Symbol<PaSimpleFreeFn> = lib.get(b"pa_simple_free\0").unwrap();
                while !sf.load(Ordering::Relaxed) {
                    let mut e = 0;
                    if pa_read(s_ptr, buf.as_mut_ptr() as *mut c_void, 320 * 4, &mut e) < 0 {
                        break;
                    }
                    let sum_sq: f32 = buf.iter().map(|&x| x * x).sum();
                    let rms = (sum_sq / 320.0).sqrt();
                    let norm = if rms <= 1e-7 {
                        0.0
                    } else {
                        ((20.0 * rms.log10() + 58.0) / 46.0).clamp(0.0, 1.0)
                    };
                    if let Ok(mut g) = lv.lock() {
                        *g = *g * 0.55 + norm * 0.45;
                    }
                }
                pa_free(s_ptr);
            }
        });
        Some(Self {
            stop,
            level,
            join: Some(join),
        })
    }

    pub fn current_level(&self) -> f32 {
        self.level.lock().map(|v| *v).unwrap_or(0.0)
    }
}

impl Drop for LiveMicMeter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}
