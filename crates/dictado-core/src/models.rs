use bzip2_rs::DecoderReader;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tar::Archive;

use crate::groq::http_client;
use crate::paths::models_dir;

pub const RELEASE_API_URL: &str =
    "https://api.github.com/repos/k2-fsa/sherpa-onnx/releases/tags/asr-models";
const RELEASES_DL: &str =
    "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    ParakeetInt8,
    CanaryInt8,
    LlmCorrector,
}

#[derive(Debug, Clone)]
pub struct ModelSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub summary: &'static str,
    pub detail: &'static str,
    pub license: &'static str,
    pub installed_mb: u64,
    pub required: &'static [&'static str],
    pub kind: ModelKind,
    pub max_seconds: u32,
    /// Si es un archivo `.tar.bz2` en GitHub `asr-models`
    pub github_asset: Option<&'static str>,
    /// Si es un archivo directo (como GGUF en Hugging Face)
    pub direct_url: Option<(&'static str, &'static str, Option<&'static str>)>, // (url, filename, optional_sha256)
}

pub const CATALOG: [ModelSpec; 3] = [
    ModelSpec {
        id: "parakeet-int8",
        name: "Parakeet v3",
        summary: "Recomendado · rápido y preciso",
        detail: "16 s de audio: ~0,7 s · RAM worker: ~1,8–2,6 GB (liberada al parar)",
        license: "CC BY 4.0 (NVIDIA)",
        installed_mb: 670,
        required: &[
            "encoder.int8.onnx",
            "decoder.int8.onnx",
            "joiner.int8.onnx",
            "tokens.txt",
        ],
        kind: ModelKind::ParakeetInt8,
        max_seconds: 30,
        github_asset: Some("sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2"),
        direct_url: None,
    },
    ModelSpec {
        id: "canary-int8",
        name: "Canary",
        summary: "Más ligero, en español",
        detail: "16 s de audio: ~1,5 s · RAM worker: ~1,2–1,7 GB",
        license: "CC BY 4.0 (NVIDIA)",
        installed_mb: 198,
        required: &["encoder.int8.onnx", "decoder.int8.onnx", "tokens.txt"],
        kind: ModelKind::CanaryInt8,
        max_seconds: 20,
        github_asset: Some("sherpa-onnx-nemo-canary-180m-flash-en-es-de-fr-int8.tar.bz2"),
        direct_url: None,
    },
    ModelSpec {
        id: "qwen3.5-0.8b",
        name: "Corrector sin conexión",
        summary: "Mejora puntuación y tildes en este equipo",
        detail: "Suma ~1 s por frase · RAM: ~0,9 GB (liberada en reposo)",
        license: "Apache 2.0 (Alibaba)",
        installed_mb: 533,
        required: &["model.gguf"],
        kind: ModelKind::LlmCorrector,
        max_seconds: 0,
        github_asset: None,
        direct_url: Some((
            "https://huggingface.co/unsloth/Qwen3.5-0.8B-GGUF/resolve/main/Qwen3.5-0.8B-Q4_K_M.gguf",
            "model.gguf",
            Some("bd258782e35f7f458f8aced1adc053e6e92e89bc735ba3be89d38a06121dc517"),
        )),
    },
];

pub fn find_model(id: &str) -> Option<&'static ModelSpec> {
    CATALOG.iter().find(|m| m.id == id)
}

pub fn model_path(id: &str) -> PathBuf {
    models_dir().join(id)
}

pub fn is_installed(id: &str) -> bool {
    let Some(spec) = find_model(id) else {
        return false;
    };
    let dir = model_path(id);
    let base_ok = spec.required.iter().all(|f| {
        dir.join(f)
            .metadata()
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false)
    });
    if !base_ok {
        return false;
    }
    // Si encoder.int8.onnx usa pesos externos (<50 MB), exigir .weights o .data
    if spec.kind == ModelKind::ParakeetInt8 {
        if let Ok(meta) = dir.join("encoder.int8.onnx").metadata() {
            if meta.len() < 50_000_000 {
                let has_ext = dir.join("encoder.int8.weights").metadata().map(|m| m.len() > 0).unwrap_or(false)
                    || dir.join("encoder.int8.onnx.data").metadata().map(|m| m.len() > 0).unwrap_or(false);
                if !has_ext {
                    return false;
                }
            }
        }
    }
    true
}

pub fn remove_model(id: &str) -> std::io::Result<()> {
    let path = model_path(id);
    if path.is_symlink() {
        fs::remove_file(&path)?;
    } else if path.exists() {
        fs::remove_dir_all(&path)?;
    }
    let work = models_dir().join(format!(".work-{id}"));
    if work.exists() {
        let _ = fs::remove_dir_all(work);
    }
    Ok(())
}

struct RemoteMeta {
    url: String,
    expected_size: Option<u64>,
    expected_sha256: Option<String>,
}

fn fetch_github_meta(asset_name: &str) -> RemoteMeta {
    let fallback_url = format!("{RELEASES_DL}{asset_name}");
    let resp = http_client()
        .get(RELEASE_API_URL)
        .header("Accept", "application/vnd.github+json")
        .send();
    let Ok(resp) = resp else {
        return RemoteMeta {
            url: fallback_url,
            expected_size: None,
            expected_sha256: None,
        };
    };
    if !resp.status().is_success() {
        return RemoteMeta {
            url: fallback_url,
            expected_size: None,
            expected_sha256: None,
        };
    }
    let Ok(json) = resp.json::<Value>() else {
        return RemoteMeta {
            url: fallback_url,
            expected_size: None,
            expected_sha256: None,
        };
    };
    if let Some(assets) = json.get("assets").and_then(|v| v.as_array()) {
        for a in assets {
            if a.get("name").and_then(|v| v.as_str()) == Some(asset_name) {
                let url = a
                    .get("browser_download_url")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&fallback_url)
                    .to_string();
                let size = a.get("size").and_then(|v| v.as_u64()).filter(|&s| s > 0);
                let sha = a
                    .get("digest")
                    .and_then(|v| v.as_str())
                    .and_then(|d| d.strip_prefix("sha256:").or_else(|| d.strip_prefix("SHA256:")))
                    .map(|s| s.trim().to_string())
                    .filter(|s| s.len() == 64);
                return RemoteMeta {
                    url,
                    expected_size: size,
                    expected_sha256: sha,
                };
            }
        }
    }
    RemoteMeta {
        url: fallback_url,
        expected_size: None,
        expected_sha256: None,
    }
}

/// Descarga reanudable + verificación dinámica de `size`/`digest` + extracción completa atómica.
pub fn install_model<F>(id: &str, cancel: &AtomicBool, mut on_progress: F) -> Result<(), String>
where
    F: FnMut(&str, u64, u64),
{
    let spec = find_model(id).ok_or_else(|| format!("Modelo desconocido: {id}"))?;
    let root = models_dir();
    fs::create_dir_all(&root).map_err(|e| format!("No se pudo crear directorio de modelos: {e}"))?;
    let work = root.join(format!(".work-{id}"));
    fs::create_dir_all(&work).map_err(|e| e.to_string())?;

    let (meta, direct_filename) = if let Some(asset) = spec.github_asset {
        on_progress("download", 0, 0);
        (fetch_github_meta(asset), None)
    } else if let Some((url, filename, sha)) = spec.direct_url {
        on_progress("download", 0, 0);
        (
            RemoteMeta {
                url: url.to_string(),
                expected_size: None,
                expected_sha256: sha.map(|s| s.to_string()),
            },
            Some(filename),
        )
    } else {
        return Err("Especificación de modelo sin origen".into());
    };

    let part_file = work.join("payload.part");
    let meta_file = work.join("meta.txt");
    let signature = format!(
        "{}:{}",
        meta.expected_size.map(|s| s.to_string()).unwrap_or_default(),
        meta.expected_sha256.as_deref().unwrap_or("")
    );
    if let Ok(prev) = fs::read_to_string(&meta_file) {
        if !prev.trim().is_empty() && prev.trim() != signature {
            let _ = fs::remove_file(&part_file);
        }
    }
    let _ = fs::write(&meta_file, &signature);

    let mut existing = part_file.metadata().map(|m| m.len()).unwrap_or(0);
    if let Some(exp) = meta.expected_size {
        if existing > exp {
            let _ = fs::remove_file(&part_file);
            existing = 0;
        }
    }

    if meta.expected_size.map(|exp| existing < exp).unwrap_or(true) {
        let mut req = http_client().get(&meta.url);
        if existing > 0 {
            req = req.header("Range", format!("bytes={existing}-"));
        }
        let mut resp = req
            .send()
            .map_err(|e| format!("Error de red al descargar {}: {e}", spec.name))?;
        let status = resp.status().as_u16();
        if status != 200 && status != 206 {
            return Err(format!("Error HTTP {status} al descargar {}", spec.name));
        }
        let append = existing > 0 && status == 206;
        if !append {
            let _ = fs::remove_file(&part_file);
            existing = 0;
        }
        let content_len = resp.content_length().unwrap_or(0);
        let total = meta
            .expected_size
            .unwrap_or_else(|| if content_len > 0 { existing + content_len } else { 0 });

        let mut out = OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(&part_file)
            .map_err(|e| e.to_string())?;

        let mut downloaded = existing;
        let mut buf = vec![0u8; 128 * 1024];
        on_progress("download", downloaded, total);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Descarga cancelada".into());
            }
            let n = resp.read(&mut buf).map_err(|e| format!("Error leyendo descarga: {e}"))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            downloaded += n as u64;
            on_progress("download", downloaded, total);
        }
        if total > 0 && downloaded != total {
            return Err(format!(
                "Descarga incompleta ({downloaded}/{total} bytes). Pulsa para reanudar."
            ));
        }
    }

    if let Some(expected_sha) = &meta.expected_sha256 {
        let len = part_file.metadata().map(|m| m.len()).unwrap_or(0);
        on_progress("verify", len, len);
        let actual = sha256_file(&part_file, cancel)?;
        if !actual.eq_ignore_ascii_case(expected_sha) {
            let _ = fs::remove_file(&part_file);
            return Err("Huella SHA-256 incorrecta. Archivo descartado; vuelve a intentarlo.".into());
        }
    }

    let staging = work.join("staging");
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;

    let len = part_file.metadata().map(|m| m.len()).unwrap_or(0);
    on_progress("extract", len, len);

    if let Some(filename) = direct_filename {
        fs::rename(&part_file, staging.join(filename)).map_err(|e| e.to_string())?;
    } else {
        extract_tar_bz2(&part_file, &staging, cancel)?;
    }

    // Verificar archivos requeridos
    for req in spec.required {
        let p = staging.join(req);
        if !p.metadata().map(|m| m.is_file() && m.len() > 0).unwrap_or(false) {
            let _ = fs::remove_dir_all(&staging);
            let _ = fs::remove_file(&part_file);
            return Err(format!("El archivo descargado está incompleto (falta {req})."));
        }
    }

    let final_dir = model_path(id);
    if final_dir.exists() {
        let _ = fs::remove_dir_all(&final_dir);
    }
    fs::rename(&staging, &final_dir).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&work);
    on_progress("done", 1, 1);
    Ok(())
}

fn sha256_file(path: &Path, cancel: &AtomicBool) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelado".into());
        }
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn extract_tar_bz2(archive_path: &Path, staging: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let f = File::open(archive_path).map_err(|e| e.to_string())?;
    let buf = BufReader::with_capacity(256 * 1024, f);
    let bz = DecoderReader::new(buf);
    let mut tar = Archive::new(bz);
    let entries = tar.entries().map_err(|e| format!("Archivo tar.bz2 dañado: {e}"))?;

    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            return Err("Instalación cancelada".into());
        }
        let mut entry = entry.map_err(|e| format!("Error leyendo tar: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let raw_path = entry.path().map_err(|e| e.to_string())?.to_string_lossy().to_string();
        let Some((_, rel)) = raw_path.split_once('/') else {
            continue;
        };
        let rel = rel.trim_start_matches('/');
        if rel.is_empty() || rel.contains("..") {
            continue;
        }
        let lower = rel.to_lowercase();
        // Extraer todos los archivos del modelo (.onnx, .weights, .data, .txt, etc.) excluyendo demos .wav/.md
        if lower.ends_with(".wav") || lower.ends_with(".md") {
            continue;
        }
        let dest = staging.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = File::create(&dest).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
    }
    Ok(())
}
