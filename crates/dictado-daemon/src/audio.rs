use libloading::{Library, Symbol};
use serde_json::Value;
use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub const RATE: u32 = 16000;
pub const BLOCK_SAMPLES: usize = 320; // 20 ms

// Constantes ABI de PulseAudio simple API (estables desde PulseAudio 0.9 / PipeWire-Pulse)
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
    server: *const c_char,
    name: *const c_char,
    dir: c_int,
    dev: *const c_char,
    stream_name: *const c_char,
    ss: *const PaSampleSpec,
    map: *const c_void,
    attr: *const PaBufferAttr,
    error: *mut c_int,
) -> *mut c_void;

type PaSimpleReadFn = unsafe extern "C" fn(
    s: *mut c_void,
    data: *mut c_void,
    bytes: usize,
    error: *mut c_int,
) -> c_int;

type PaSimpleFreeFn = unsafe extern "C" fn(s: *mut c_void);
type PaStrerrorFn = unsafe extern "C" fn(error: c_int) -> *const c_char;

const ROLES: [(&str, &str); 8] = [
    ("Digital Microphone", "Micrófono digital"),
    ("Internal Microphone", "Micrófono interno"),
    ("Headset Microphone", "Micrófono de auriculares"),
    ("Headphones Stereo Microphone", "Micrófono de auriculares"),
    ("Front Microphone", "Micrófono frontal"),
    ("Rear Microphone", "Micrófono trasero"),
    ("Microphone", "Micrófono"),
    ("Line In", "Entrada de línea"),
];

fn friendly_name(desc: &str) -> String {
    for (en, es) in ROLES {
        if desc.ends_with(en) {
            return es.to_string();
        }
    }
    desc.to_string()
}

/// Lista `[(name, label)]` de micrófonos reales de PipeWire/PulseAudio, excluyendo monitores.
pub fn list_sources() -> Vec<(String, String)> {
    let output = Command::new("pactl")
        .args(["-f", "json", "list", "sources"])
        .env("LC_ALL", "C.UTF-8")
        .output();
    let Ok(out) = output else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let Ok(Value::Array(arr)) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Vec::new();
    };

    let mut raw_entries = Vec::new();
    for s in arr {
        if s.get("monitor_source").and_then(|v| v.as_str()).is_some()
            && !s["monitor_source"].as_str().unwrap_or("").is_empty()
        {
            continue;
        }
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
        raw_entries.push((name.to_string(), friendly_name(&desc), desc));
    }

    let mut result = Vec::with_capacity(raw_entries.len());
    for (name, label, orig) in &raw_entries {
        let dup = raw_entries.iter().filter(|(_, l, _)| l == label).count() > 1;
        result.push((name.clone(), if dup { orig.clone() } else { label.clone() }));
    }
    result
}

/// RMS a 0..1 perceptivo: -58 dBFS es silencio, -12 dBFS llena la escala.
pub fn normalized_level(rms: f32) -> f32 {
    if rms <= 1e-7 {
        return 0.0;
    }
    ((20.0 * rms.log10() + 58.0) / 46.0).clamp(0.0, 1.0)
}

/// Recorta silencios largos al principio y final manteniendo 160 ms de margen.
pub fn trim_silence(samples: &[f32], rate: u32) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    let thresh = 0.008f32;
    let pad = (rate as usize * 160) / 1000;
    let first = samples.iter().position(|&s| s.abs() > thresh);
    let last = samples.iter().rposition(|&s| s.abs() > thresh);
    match (first, last) {
        (Some(f), Some(l)) if f <= l => {
            let start = f.saturating_sub(pad);
            let end = (l + pad).min(samples.len());
            samples[start..end].to_vec()
        }
        _ => samples.to_vec(),
    }
}

pub struct CaptureHandle {
    stop_flag: Arc<AtomicBool>,
    pub levels: Arc<Mutex<VecDeque<f32>>>,
    pub peak: Arc<Mutex<f32>>,
    pub died: Arc<AtomicBool>,
    join: Option<JoinHandle<Vec<f32>>>,
}

impl CaptureHandle {
    pub fn start(source: Option<&str>) -> Result<Self, String> {
        let lib = unsafe { Library::new("libpulse-simple.so.0") }
            .map_err(|e| format!("No se pudo cargar libpulse-simple.so.0: {e}"))?;

        let c_app = CString::new("Dictado local").unwrap();
        let c_stream = CString::new("Dictado").unwrap();
        let c_dev = source
            .filter(|s| !s.is_empty())
            .map(|s| CString::new(s).unwrap());

        let ss = PaSampleSpec {
            format: PA_SAMPLE_FLOAT32LE,
            rate: RATE,
            channels: 1,
        };
        let attr = PaBufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: (BLOCK_SAMPLES * 4) as u32,
        };

        let mut err_code: c_int = 0;
        let raw_ptr = unsafe {
            let pa_new: Symbol<PaSimpleNewFn> = lib
                .get(b"pa_simple_new\0")
                .map_err(|e| format!("pa_simple_new: {e}"))?;
            let pa_err: Symbol<PaStrerrorFn> = lib
                .get(b"pa_strerror\0")
                .map_err(|e| format!("pa_strerror: {e}"))?;
            let ptr = pa_new(
                ptr::null(),
                c_app.as_ptr(),
                PA_STREAM_RECORD,
                c_dev.as_ref().map(|c| c.as_ptr()).unwrap_or(ptr::null()),
                c_stream.as_ptr(),
                &ss,
                ptr::null(),
                &attr,
                &mut err_code,
            );
            if ptr.is_null() {
                let msg = CStr::from_ptr(pa_err(err_code))
                    .to_string_lossy()
                    .into_owned();
                return Err(format!("No se pudo abrir el micrófono: {msg}"));
            }
            ptr
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let levels = Arc::new(Mutex::new(VecDeque::with_capacity(400)));
        let peak = Arc::new(Mutex::new(0.0f32));
        let died = Arc::new(AtomicBool::new(false));

        let sf = stop_flag.clone();
        let lv = levels.clone();
        let pk = peak.clone();
        let dd = died.clone();
        let raw_usize = raw_ptr as usize;

        let join = thread::spawn(move || {
            let s_ptr = raw_usize as *mut c_void;
            let mut all_samples: Vec<f32> = Vec::with_capacity(RATE as usize * 15);
            let mut block = [0f32; BLOCK_SAMPLES];
            unsafe {
                let pa_read: Symbol<PaSimpleReadFn> = lib.get(b"pa_simple_read\0").unwrap();
                let pa_free: Symbol<PaSimpleFreeFn> = lib.get(b"pa_simple_free\0").unwrap();
                while !sf.load(Ordering::Relaxed) {
                    let mut err: c_int = 0;
                    let rc = pa_read(
                        s_ptr,
                        block.as_mut_ptr() as *mut c_void,
                        BLOCK_SAMPLES * 4,
                        &mut err,
                    );
                    if rc < 0 {
                        dd.store(true, Ordering::Relaxed);
                        break;
                    }
                    all_samples.extend_from_slice(&block);
                    let mut sum_sq = 0.0f32;
                    let mut local_peak = 0.0f32;
                    for &v in &block {
                        sum_sq += v * v;
                        let a = v.abs();
                        if a > local_peak {
                            local_peak = a;
                        }
                    }
                    let rms = (sum_sq / BLOCK_SAMPLES as f32).sqrt();
                    let norm = normalized_level(rms);
                    if let Ok(mut q) = lv.lock() {
                        if q.len() >= 400 {
                            q.pop_front();
                        }
                        q.push_back(norm);
                    }
                    if let Ok(mut p) = pk.lock() {
                        if local_peak > *p {
                            *p = local_peak;
                        }
                    }
                }
                pa_free(s_ptr);
            }
            all_samples
        });

        Ok(Self {
            stop_flag,
            levels,
            peak,
            died,
            join: Some(join),
        })
    }

    pub fn current_peak(&self) -> f32 {
        self.peak.lock().map(|p| *p).unwrap_or(0.0)
    }

    pub fn stop(mut self) -> Vec<f32> {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            j.join().unwrap_or_default()
        } else {
            Vec::new()
        }
    }
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}
