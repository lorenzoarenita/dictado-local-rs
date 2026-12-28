use dictado_core::corrector::{
    acceptable, llama_unix_correct_piece, llama_unix_health, merge_form, remove_fillers,
    split_pieces, PIECE_WORDS,
};
use dictado_core::mem_policy::{evaluate_policy, MemSnapshot, RamPolicy};
use dictado_core::models::{is_installed, model_path};
use dictado_core::paths::append_log;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum WorkerCmd {
    Transcribe {
        job_id: u64,
        sample_rate: u32,
        num_samples: usize,
    },
    Shutdown,
}

#[derive(Debug, Deserialize)]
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

struct RunningWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    model_id: String,
    lang: String,
    last_used: Instant,
}

impl RunningWorker {
    fn kill_clean(mut self) {
        let _ = writeln!(
            self.stdin,
            "{}",
            serde_json::to_string(&WorkerCmd::Shutdown).unwrap()
        );
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct WorkerManager {
    inner: Arc<Mutex<Option<RunningWorker>>>,
    busy: Arc<Mutex<bool>>,
    llama: Arc<Mutex<Option<RunningLlama>>>,
}

struct RunningLlama {
    child: Child,
    socket: PathBuf,
    dir: PathBuf,
    last_used: Instant,
}

impl RunningLlama {
    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn find_worker_binary() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("dictado-worker")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("dictado-worker"))
}

fn find_llama_server() -> Option<PathBuf> {
    if let Ok(p) = env::var("DICTADO_LLAMA_SERVER") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let candidates = [
        PathBuf::from("/usr/lib/dictado-local/llama-server"),
        PathBuf::from("/home/ale/brisa/llama/llama-server"),
    ];
    candidates.into_iter().find(|p| p.exists())
}

impl WorkerManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            busy: Arc::new(Mutex::new(false)),
            llama: Arc::new(Mutex::new(None)),
        }
    }

    pub fn status(&self) -> (bool, Option<String>, bool) {
        let w = self.inner.lock().ok();
        let (loaded, model) = match w.as_deref() {
            Some(Some(rw)) => (true, Some(rw.model_id.clone())),
            _ => (false, None),
        };
        let l = self.llama.lock().ok().map(|g| g.is_some()).unwrap_or(false);
        (loaded, model, l)
    }

    /// Pre-carga el worker en segundo plano (por ejemplo, al pulsar F1 mientras hablas).
    pub fn ensure_warm_async(&self, model_id: String, lang: String) {
        if !is_installed(&model_id) {
            return;
        }
        {
            if let Ok(guard) = self.inner.lock() {
                if let Some(ref rw) = *guard {
                    if rw.model_id == model_id && rw.lang == lang {
                        return;
                    }
                }
            }
        }
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            let _ = Self::ensure_loaded_inner(&inner, &model_id, &lang);
        });
    }

    fn ensure_loaded_inner(
        inner: &Arc<Mutex<Option<RunningWorker>>>,
        model_id: &str,
        lang: &str,
    ) -> Result<(), String> {
        let mut guard = inner.lock().map_err(|_| "lock poisoned".to_string())?;
        if let Some(ref mut rw) = *guard {
            if rw.model_id == model_id && rw.lang == lang {
                if rw.child.try_wait().ok().flatten().is_none() {
                    return Ok(());
                }
            }
            if let Some(old) = guard.take() {
                old.kill_clean();
            }
        }

        let bin = find_worker_binary();
        let mut child = Command::new(&bin)
            .arg(model_id)
            .arg("4")
            .arg(lang)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("No se pudo lanzar dictado-worker ({}): {e}", bin.display()))?;

        let stdin = child.stdin.take().ok_or("worker stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("worker stdout")?);
        let mut rw = RunningWorker {
            child,
            stdin,
            stdout,
            model_id: model_id.to_string(),
            lang: lang.to_string(),
            last_used: Instant::now(),
        };

        let mut line = String::new();
        rw.stdout
            .read_line(&mut line)
            .map_err(|e| format!("Error esperando worker: {e}"))?;
        let ev: WorkerEvent =
            serde_json::from_str(line.trim()).map_err(|e| format!("Worker respuesta inválida: {e}"))?;
        match ev {
            WorkerEvent::Ready { model, load_ms } => {
                append_log("worker", &format!("cargado {model} en {load_ms} ms"));
                *guard = Some(rw);
                Ok(())
            }
            WorkerEvent::Error { message } => {
                rw.kill_clean();
                Err(message)
            }
            _ => {
                rw.kill_clean();
                Err("Respuesta inesperada al iniciar worker".into())
            }
        }
    }

    pub fn transcribe(
        &self,
        job_id: u64,
        model_id: &str,
        lang: &str,
        samples: &[f32],
        sample_rate: u32,
    ) -> Result<(String, u64), String> {
        if let Ok(mut b) = self.busy.lock() {
            *b = true;
        }
        let res = (|| {
            Self::ensure_loaded_inner(&self.inner, model_id, lang)?;
            let mut guard = self.inner.lock().map_err(|_| "lock poisoned".to_string())?;
            let rw = guard.as_mut().ok_or("Worker no disponible")?;
            let cmd = WorkerCmd::Transcribe {
                job_id,
                sample_rate,
                num_samples: samples.len(),
            };
            let line = serde_json::to_string(&cmd).unwrap();
            writeln!(rw.stdin, "{line}").map_err(|e| e.to_string())?;
            let mut bytes = Vec::with_capacity(samples.len() * 4);
            for &s in samples {
                bytes.extend_from_slice(&s.to_le_bytes());
            }
            rw.stdin.write_all(&bytes).map_err(|e| e.to_string())?;
            rw.stdin.flush().map_err(|e| e.to_string())?;

            let mut resp_line = String::new();
            rw.stdout
                .read_line(&mut resp_line)
                .map_err(|e| format!("Worker desconectado: {e}"))?;
            let ev: WorkerEvent = serde_json::from_str(resp_line.trim())
                .map_err(|e| format!("Error leyendo resultado worker: {e}"))?;
            rw.last_used = Instant::now();
            match ev {
                WorkerEvent::Result {
                    text,
                    elapsed_ms,
                    error,
                    ..
                } => {
                    if let Some(err) = error {
                        Err(err)
                    } else {
                        Ok((text, elapsed_ms))
                    }
                }
                WorkerEvent::Error { message } => Err(message),
                _ => Err("Respuesta inesperada del worker".into()),
            }
        })();
        if let Ok(mut b) = self.busy.lock() {
            *b = false;
        }
        if res.is_err() {
            // Si el worker murió, limpiarlo para que la siguiente petición lo reinicie limpio
            self.unload_all();
        }
        res
    }

    /// Corrección local opcional con `llama-server` (`Qwen3.5-0.8B`) bajo demanda.
    pub fn correct_local(&self, text: &str) -> String {
        let clean = remove_fillers(text);
        if clean.is_empty() || !is_installed("qwen3.5-0.8b") {
            return clean;
        }
        let Some(binary) = find_llama_server() else {
            return clean;
        };
        let socket = {
            let mut guard = self.llama.lock().unwrap();
            if guard.is_none() {
                let dir = dictado_core::paths::runtime_dir()
                    .join(format!("llama-{}", std::process::id()));
                let _ = fs::create_dir_all(&dir);
                let sock = dir.join("llama.sock");
                let gguf = model_path("qwen3.5-0.8b").join("model.gguf");
                if let Ok(child) = Command::new(&binary)
                    .args([
                        "-m",
                        &gguf.to_string_lossy(),
                        "-t",
                        "4",
                        "-c",
                        "4096",
                        "-np",
                        "1",
                        "--jinja",
                        "--no-webui",
                        "--offline",
                        "--host",
                        &sock.to_string_lossy(),
                        "-ngl",
                        "0",
                        "--reasoning",
                        "off",
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    *guard = Some(RunningLlama {
                        child,
                        socket: sock.clone(),
                        dir,
                        last_used: Instant::now(),
                    });
                    append_log("corrector", "llama-server iniciado bajo demanda");
                }
            }
            guard.as_ref().map(|l| l.socket.clone())
        };
        let Some(sock) = socket else {
            return clean;
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !llama_unix_health(&sock) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(80));
        }
        if !llama_unix_health(&sock) {
            return clean;
        }
        let mut out = Vec::new();
        for piece in split_pieces(&clean, PIECE_WORDS) {
            match llama_unix_correct_piece(&sock, &piece, Duration::from_secs(12)) {
                Ok(fixed) if acceptable(&piece, &fixed) => out.push(merge_form(&piece, &fixed)),
                _ => out.push(piece),
            }
        }
        if let Ok(mut g) = self.llama.lock() {
            if let Some(ref mut l) = *g {
                l.last_used = Instant::now();
            }
        }
        out.join(" ")
    }

    /// Revisa política adaptativa de RAM y libera subprocesos ociosos / bajo presión.
    pub fn tick_ram_policy(&self, policy: RamPolicy) {
        if self.busy.lock().map(|b| *b).unwrap_or(false) {
            return;
        }
        let mem = MemSnapshot::read_system();
        let dec = evaluate_policy(policy, mem);

        if let Ok(mut guard) = self.inner.lock() {
            if let Some(ref rw) = *guard {
                let expired = dec
                    .idle_unload_after
                    .map(|d| rw.last_used.elapsed() >= d)
                    .unwrap_or(false);
                if dec.unload_now || expired {
                    if let Some(old) = guard.take() {
                        append_log(
                            "ram_policy",
                            &format!(
                                "liberando dictado-worker (unload_now={}, idle={})",
                                dec.unload_now, expired
                            ),
                        );
                        old.kill_clean();
                    }
                }
            }
        }

        if let Ok(mut guard) = self.llama.lock() {
            if let Some(ref rl) = *guard {
                let expired = dec
                    .idle_unload_after
                    .unwrap_or(Duration::from_secs(300));
                if dec.unload_now || rl.last_used.elapsed() >= expired {
                    if let Some(old) = guard.take() {
                        append_log("ram_policy", "liberando llama-server por inactividad/RAM");
                        old.stop();
                    }
                }
            }
        }
    }

    pub fn unload_all(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(old) = guard.take() {
                old.kill_clean();
            }
        }
        if let Ok(mut guard) = self.llama.lock() {
            if let Some(old) = guard.take() {
                old.stop();
            }
        }
    }
}

impl Drop for WorkerManager {
    fn drop(&mut self) {
        self.unload_all();
    }
}
