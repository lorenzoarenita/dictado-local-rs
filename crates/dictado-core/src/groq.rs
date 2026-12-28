use reqwest::blocking::{multipart, Client};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use thiserror::Error;

use crate::config::{AppConfig, CorrectionMode, SpeedProfile};
use crate::corrector::{
    acceptable, acceptable_smart, build_smart_system_prompt, build_whisper_prompt, merge_form,
    remove_fillers, split_pieces, strip_wrapper, PIECE_WORDS, STRICT_SYSTEM_PROMPT,
};
use crate::paths::{atomic_write, groq_key_file};
use crate::user_data::{apply_local_style, WritingStyle};

pub const API_BASE: &str = "https://api.groq.com/openai/v1";
pub const WHISPER_ACCURATE: [&str; 2] = ["whisper-large-v3", "whisper-large-v3-turbo"];
pub const WHISPER_FAST: [&str; 2] = ["whisper-large-v3-turbo", "whisper-large-v3"];
pub const CHAT_MODELS: [&str; 3] = [
    "qwen/qwen3.8-27b",
    "openai/gpt-oss-120b",
    "openai/gpt-oss-20b",
];

#[derive(Debug, Error)]
#[error("{message}")]
pub struct GroqError {
    pub message: String,
    pub fatal: bool,
}

#[derive(Debug, Clone)]
pub struct TranscriptionResult {
    pub text: String,
    pub model: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub struct CorrectionResult {
    pub text: String,
    pub raw: Option<String>,
    pub model: Option<String>,
    pub changed: bool,
}

pub fn http_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(300))
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .user_agent("dictado-local-rs/2.0")
            .build()
            .expect("reqwest client")
    })
}

pub fn load_api_key() -> String {
    if let Ok(raw) = fs::read_to_string(groq_key_file()) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(k) = val.get("api_key").and_then(|v| v.as_str()) {
                let trimmed = k.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }
    env::var("GROQ_API_KEY").unwrap_or_default().trim().to_string()
}

pub fn has_key() -> bool {
    !load_api_key().is_empty()
}

pub fn save_api_key(key: &str) -> std::io::Result<()> {
    let path = groq_key_file();
    let mut obj = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Map<String, Value>>(&s).ok())
        .unwrap_or_default();
    obj.insert("api_key".into(), Value::String(key.trim().to_string()));
    let json = serde_json::to_string_pretty(&obj)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write(&path, format!("{json}\n").as_bytes(), 0o600)
}

/// Pre-calienta la conexión TCP + TLS + HTTP/2 al pulsar F1 para ahorrar ~200 ms.
pub fn warmup() {
    let key = load_api_key();
    if key.is_empty() {
        return;
    }
    let _ = http_client()
        .head(format!("{API_BASE}/models"))
        .bearer_auth(&key)
        .timeout(Duration::from_secs(4))
        .send();
}

/// Codifica PCM f32 [-1..1] mono a WAV PCM16 en memoria.
pub fn encode_wav_pcm16(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&1u16.to_le_bytes()); // mono
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        let i = (clamped * 32767.0) as i16;
        buf.extend_from_slice(&i.to_le_bytes());
    }
    buf
}

pub fn transcribe(
    samples: &[f32],
    sample_rate: u32,
    cfg: &AppConfig,
    dictionary_prompt: &str,
    context_snippet: &str,
) -> Result<TranscriptionResult, GroqError> {
    let key = load_api_key();
    if key.is_empty() {
        return Err(GroqError {
            message: "Falta la clave de Groq".into(),
            fatal: true,
        });
    }
    let wav = encode_wav_pcm16(samples, sample_rate);
    let models = match cfg.speed_profile {
        SpeedProfile::Fast => WHISPER_FAST,
        SpeedProfile::Accurate => WHISPER_ACCURATE,
    };
    let whisper_prompt = build_whisper_prompt(dictionary_prompt, context_snippet);
    let started = Instant::now();
    let mut last_err = "Ningún modelo de Groq respondió".to_string();

    for model in models {
        let file_part = multipart::Part::bytes(wav.clone())
            .file_name("audio.wav")
            .mime_str("audio/wav")
            .unwrap();
        let mut form = multipart::Form::new()
            .part("file", file_part)
            .text("model", model.to_string())
            .text("response_format", "json")
            .text("temperature", "0");
        if !cfg.language.is_empty() && cfg.language != "auto" {
            form = form.text("language", cfg.language.clone());
        }
        if !whisper_prompt.is_empty() {
            form = form.text("prompt", whisper_prompt.clone());
        }

        let resp = http_client()
            .post(format!("{API_BASE}/audio/transcriptions"))
            .bearer_auth(&key)
            .header("Accept", "application/json")
            .multipart(form)
            .send();

        match parse_json_response(resp) {
            Ok(payload) => {
                let text = payload
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                return Ok(TranscriptionResult {
                    text,
                    model: model.to_string(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });
            }
            Err(e) => {
                last_err = e.message.clone();
                if e.fatal {
                    return Err(e);
                }
            }
        }
    }
    Err(GroqError {
        message: last_err,
        fatal: false,
    })
}

pub fn correct_text(
    raw_text: &str,
    cfg: &AppConfig,
    dictionary_prompt: &str,
    context_snippet: &str,
    style: WritingStyle,
) -> CorrectionResult {
    let key = load_api_key();
    if cfg.correction_mode == CorrectionMode::Off
        || style == WritingStyle::Literal
        || key.is_empty()
    {
        let cleaned = remove_fillers(raw_text);
        let base = if cleaned.is_empty() {
            raw_text
        } else {
            cleaned.as_str()
        };
        let styled = apply_local_style(base, style);
        let changed = styled != raw_text;
        return CorrectionResult {
            text: styled,
            raw: changed.then(|| raw_text.to_string()),
            model: None,
            changed,
        };
    }

    let clean = remove_fillers(raw_text);
    if clean.is_empty() {
        return CorrectionResult {
            text: raw_text.to_string(),
            raw: None,
            model: None,
            changed: false,
        };
    }

    let is_smart = cfg.correction_mode == CorrectionMode::Smart;
    let system_prompt = if is_smart {
        build_smart_system_prompt(dictionary_prompt, context_snippet, style)
    } else {
        STRICT_SYSTEM_PROMPT.to_string()
    };

    let limit = if is_smart { 180 } else { PIECE_WORDS };
    let pieces = split_pieces(&clean, limit);
    let mut output = Vec::with_capacity(pieces.len());
    let mut used_model = None;
    let mut failed = false;

    for piece in pieces {
        if failed {
            output.push(piece);
            continue;
        }
        match rewrite_piece(&key, &piece, &system_prompt) {
            Ok((fixed, model)) => {
                used_model = Some(model);
                if is_smart {
                    if acceptable_smart(&piece, &fixed) {
                        output.push(fixed);
                    } else {
                        output.push(piece);
                    }
                } else if acceptable(&piece, &fixed) {
                    output.push(merge_form(&piece, &fixed));
                } else {
                    output.push(piece);
                }
            }
            Err(_) => {
                output.push(piece);
                failed = true;
            }
        }
    }

    let final_text = output.join(" ").trim().to_string();
    let changed = !final_text.is_empty() && final_text != raw_text;
    CorrectionResult {
        text: if final_text.is_empty() {
            raw_text.to_string()
        } else {
            final_text
        },
        raw: changed.then(|| raw_text.to_string()),
        model: used_model,
        changed,
    }
}

fn rewrite_piece(key: &str, piece: &str, system_prompt: &str) -> Result<(String, String), GroqError> {
    let mut last_err = "Ningún modelo de corrección respondió".to_string();
    for model in CHAT_MODELS {
        let body = json!({
            "model": model,
            "messages": [
                {"role": "system", "content": system_prompt},
                {"role": "user", "content": format!("<transcripcion>{piece}</transcripcion>")}
            ],
            "temperature": 0,
            "max_completion_tokens": 1024,
            "top_p": 1,
            "stream": false
        });
        let resp = http_client()
            .post(format!("{API_BASE}/chat/completions"))
            .bearer_auth(key)
            .header("Accept", "application/json")
            .json(&body)
            .send();

        match parse_json_response(resp) {
            Ok(payload) => {
                let content = payload["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .trim();
                let unfenced = strip_code_fence(content);
                let cleaned = strip_wrapper(&unfenced);
                if cleaned.is_empty() {
                    last_err = "El modelo no devolvió texto".into();
                    continue;
                }
                return Ok((cleaned, model.to_string()));
            }
            Err(e) => {
                last_err = e.message.clone();
                if e.fatal {
                    return Err(e);
                }
            }
        }
    }
    Err(GroqError {
        message: last_err,
        fatal: false,
    })
}

fn strip_code_fence(s: &str) -> String {
    if let Some(rest) = s.strip_prefix("```") {
        if let Some((_, body)) = rest.split_once('\n') {
            if let Some(inner) = body.strip_suffix("```") {
                return inner.trim().to_string();
            }
        }
    }
    s.to_string()
}

fn parse_json_response(
    resp: Result<reqwest::blocking::Response, reqwest::Error>,
) -> Result<Value, GroqError> {
    let resp = resp.map_err(|e| GroqError {
        message: if e.is_timeout() {
            "Groq no respondió a tiempo".into()
        } else {
            format!("Sin conexión con Groq: {e}")
        },
        fatal: false,
    })?;
    let status = resp.status();
    let body = resp.text().unwrap_or_default();
    if !status.is_success() {
        let detail = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("message").and_then(|m| m.as_str()).or_else(|| e.as_str()))
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
        let code = status.as_u16();
        let fatal = code == 401 || code == 402;
        let msg = if code == 401 {
            "La clave de Groq no es válida".into()
        } else {
            detail
        };
        return Err(GroqError {
            message: msg,
            fatal,
        });
    }
    serde_json::from_str(&body).map_err(|_| GroqError {
        message: "Respuesta JSON inválida".into(),
        fatal: false,
    })
}
