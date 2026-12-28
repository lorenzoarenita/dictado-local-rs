use dictado_core::models::{find_model, is_installed, model_path, ModelKind};
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::{CStr, CString};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::raw::{c_char, c_void};
use std::time::Instant;

extern "C" {
    fn dictado_create_parakeet(
        encoder: *const c_char,
        decoder: *const c_char,
        joiner: *const c_char,
        tokens: *const c_char,
        threads: i32,
    ) -> *mut c_void;

    fn dictado_create_canary(
        encoder: *const c_char,
        decoder: *const c_char,
        tokens: *const c_char,
        lang: *const c_char,
        threads: i32,
    ) -> *mut c_void;

    fn dictado_transcribe(
        rec: *mut c_void,
        sample_rate: i32,
        samples: *const f32,
        n: i32,
    ) -> *mut c_char;

    fn dictado_free_str(s: *mut c_char);
    fn dictado_destroy(rec: *mut c_void);
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum WorkerCmd {
    Transcribe {
        job_id: u64,
        sample_rate: u32,
        num_samples: usize,
    },
    Ping,
    Shutdown,
}

#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum WorkerEvent {
    Ready {
        model: String,
        load_ms: u64,
    },
    Result {
        job_id: u64,
        text: String,
        elapsed_ms: u64,
        error: Option<String>,
    },
    Pong,
    Error {
        message: String,
    },
}

fn emit(ev: &WorkerEvent) {
    if let Ok(line) = serde_json::to_string(ev) {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

/// Parte el audio en el punto más silencioso de los últimos segundos de cada tramo (igual que engine.py).
fn split_chunks(samples: &[f32], rate: u32, max_seconds: u32) -> Vec<&[f32]> {
    let limit = (max_seconds as usize) * (rate as usize);
    if max_seconds == 0 || samples.len() <= limit {
        return vec![samples];
    }
    let frame = ((0.02 * rate as f32) as usize).max(1);
    let search = ((max_seconds as f32 / 3.0).min(5.0) * rate as f32) as usize;
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while samples.len() - start > limit {
        let end = start + limit;
        let region_start = end.saturating_sub(search);
        let region = &samples[region_start..end];
        let count = region.len() / frame;
        if count == 0 {
            chunks.push(&samples[start..end]);
            start = end;
            continue;
        }
        let mut best_idx = 0usize;
        let mut best_energy = f64::MAX;
        for i in 0..count {
            let slice = &region[i * frame..(i + 1) * frame];
            let energy: f64 = slice.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>()
                / (frame as f64);
            if energy < best_energy {
                best_energy = energy;
                best_idx = i;
            }
        }
        let cut = region_start + best_idx * frame + frame / 2;
        chunks.push(&samples[start..cut]);
        start = cut;
    }
    if start < samples.len() {
        chunks.push(&samples[start..]);
    }
    chunks
}

struct Recognizer {
    ptr: *mut c_void,
    max_seconds: u32,
}

impl Recognizer {
    fn load(model_id: &str, threads: i32, lang: &str) -> Result<Self, String> {
        let spec = find_model(model_id).ok_or_else(|| format!("Modelo desconocido: {model_id}"))?;
        if !is_installed(model_id) {
            return Err(format!("Modelo no instalado: {model_id}"));
        }
        let dir = model_path(model_id);
        let c_path = |name: &str| -> Result<CString, String> {
            let full = dir.join(name);
            CString::new(full.to_string_lossy().as_bytes()).map_err(|e| e.to_string())
        };
        let ptr = match spec.kind {
            ModelKind::ParakeetInt8 => {
                let enc = c_path("encoder.int8.onnx")?;
                let dec = c_path("decoder.int8.onnx")?;
                let joi = c_path("joiner.int8.onnx")?;
                let tok = c_path("tokens.txt")?;
                unsafe {
                    dictado_create_parakeet(
                        enc.as_ptr(),
                        dec.as_ptr(),
                        joi.as_ptr(),
                        tok.as_ptr(),
                        threads,
                    )
                }
            }
            ModelKind::CanaryInt8 => {
                let enc = c_path("encoder.int8.onnx")?;
                let dec = c_path("decoder.int8.onnx")?;
                let tok = c_path("tokens.txt")?;
                let c_lang = CString::new(if lang.is_empty() || lang == "auto" { "es" } else { lang })
                    .map_err(|e| e.to_string())?;
                unsafe {
                    dictado_create_canary(
                        enc.as_ptr(),
                        dec.as_ptr(),
                        tok.as_ptr(),
                        c_lang.as_ptr(),
                        threads,
                    )
                }
            }
            ModelKind::LlmCorrector => {
                return Err("El corrector LLM no es un modelo de reconocimiento".into());
            }
        };
        if ptr.is_null() {
            return Err(format!("Sherpa-ONNX no pudo cargar {model_id}"));
        }
        Ok(Self {
            ptr,
            max_seconds: spec.max_seconds,
        })
    }

    fn transcribe(&self, samples: &[f32], rate: u32) -> (String, u64) {
        let started = Instant::now();
        let mut parts = Vec::new();
        for chunk in split_chunks(samples, rate, self.max_seconds) {
            if chunk.is_empty() {
                continue;
            }
            let raw = unsafe {
                dictado_transcribe(
                    self.ptr,
                    rate as i32,
                    chunk.as_ptr(),
                    chunk.len() as i32,
                )
            };
            if !raw.is_null() {
                let text = unsafe { CStr::from_ptr(raw) }
                    .to_string_lossy()
                    .trim()
                    .to_string();
                unsafe { dictado_free_str(raw) };
                if !text.is_empty() {
                    parts.push(text);
                }
            }
        }
        (parts.join(" "), started.elapsed().as_millis() as u64)
    }
}

impl Drop for Recognizer {
    fn drop(&mut self) {
        unsafe { dictado_destroy(self.ptr) };
    }
}

fn main() {
    // El worker se cierra automáticamente en cuanto el daemon cierra stdin (EOF) o envía Shutdown.
    // No usar PR_SET_PDEATHSIG porque en Linux se dispara al terminar el hilo que hizo spawn().

    let args: Vec<String> = env::args().collect();
    let model_id = args
        .get(1)
        .map(|s| s.as_str())
        .unwrap_or("parakeet-int8");
    let threads: i32 = args
        .get(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| (n.get() / 2).clamp(2, 4) as i32)
                .unwrap_or(4)
        });
    let lang = args.get(3).map(|s| s.as_str()).unwrap_or("es");

    let started = Instant::now();
    let rec = match Recognizer::load(model_id, threads, lang) {
        Ok(r) => r,
        Err(e) => {
            emit(&WorkerEvent::Error { message: e });
            std::process::exit(1);
        }
    };
    emit(&WorkerEvent::Ready {
        model: model_id.to_string(),
        load_ms: started.elapsed().as_millis() as u64,
    });

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cmd: WorkerCmd = match serde_json::from_str(trimmed) {
            Ok(c) => c,
            Err(e) => {
                emit(&WorkerEvent::Error {
                    message: format!("Comando inválido: {e}"),
                });
                continue;
            }
        };
        match cmd {
            WorkerCmd::Ping => emit(&WorkerEvent::Pong),
            WorkerCmd::Shutdown => break,
            WorkerCmd::Transcribe {
                job_id,
                sample_rate,
                num_samples,
            } => {
                let mut raw_bytes = vec![0u8; num_samples * 4];
                if let Err(e) = reader.read_exact(&mut raw_bytes) {
                    emit(&WorkerEvent::Result {
                        job_id,
                        text: String::new(),
                        elapsed_ms: 0,
                        error: Some(format!("Error leyendo PCM: {e}")),
                    });
                    break;
                }
                let samples: Vec<f32> = raw_bytes
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                    .collect();
                let (text, elapsed_ms) = rec.transcribe(&samples, sample_rate);
                emit(&WorkerEvent::Result {
                    job_id,
                    text,
                    elapsed_ms,
                    error: None,
                });
            }
        }
    }
}
