mod audio;
mod capsule;
mod hotkeys;
mod insertion;
mod tray;
mod worker_mgr;

use audio::{trim_silence, CaptureHandle, RATE};
use capsule::{CapsuleController, NoticeKind};
use dictado_core::config::{AppConfig, CorrectionMode};
use dictado_core::corrector::remove_fillers;
use dictado_core::groq;
use dictado_core::history::HistoryStore;
use dictado_core::ipc::{DaemonStatus, IpcRequest, IpcResponse};
use dictado_core::mem_policy::{evaluate_policy, MemSnapshot};
use dictado_core::models::is_installed;
use dictado_core::paths::{append_log, ipc_socket_path};
use dictado_core::user_data::{
    apply_dictionary_aliases, apply_local_style, apply_snippets, dictionary_as_prompt,
    load_dictionary, load_snippets, load_styles,
};
use hotkeys::{spawn_hotkey_thread, HotkeyCommand, HotkeyEvent, HotkeySharedState};
use insertion::{copy_to_clipboard, DesktopX11, TargetWindow};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tray::{launch_ui, spawn_tray, TrayAction};
use worker_mgr::WorkerManager;

const KEY_BOUNCE: Duration = Duration::from_millis(250);
const MIN_DURATION_SEC: f64 = 0.2;
const DEAD_MIC_SEC: f64 = 2.5;

enum DaemonMsg {
    Hotkey(HotkeyEvent),
    Tray(TrayAction),
    Ipc(IpcRequest, Sender<IpcResponse>),
    JobDone {
        job_id: u64,
        text: String,
        raw: Option<String>,
        target: TargetWindow,
        duration_sec: f64,
        error: Option<String>,
    },
}

struct ActiveRecording {
    job_id: u64,
    capture: CaptureHandle,
    target: TargetWindow,
    started: Instant,
    mode: String,
}

fn main() {
    let sock_path = ipc_socket_path();
    // Instancia única: si ya responde un daemon en el socket, salir limpio.
    if sock_path.exists() {
        if UnixStream::connect(&sock_path).is_ok() {
            append_log("daemon", "ya existe una instancia activa");
            return;
        }
        let _ = fs::remove_file(&sock_path);
    }
    if let Some(parent) = sock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(e) => {
            append_log("daemon", &format!("no se pudo enlazar socket IPC: {e}"));
            return;
        }
    };

    append_log("daemon", "iniciando dictado-daemon (Rust)");

    let mut cfg = AppConfig::load();
    let history = match HistoryStore::open_default() {
        Ok(h) => h,
        Err(e) => {
            append_log("daemon", &format!("error abriendo SQLite: {e}"));
            return;
        }
    };
    let _ = history.prune(cfg.retention_days);

    let desktop = match DesktopX11::connect() {
        Ok(d) => d,
        Err(e) => {
            append_log("daemon", &format!("error conectando X11 desktop: {e}"));
            return;
        }
    };

    let capsule = CapsuleController::spawn();
    let workers = Arc::new(WorkerManager::new());

    // Pre-cargar 1 worker solo si política RAM lo indica y el motor es local
    if !cfg.is_api() {
        if let Some(ref model_id) = cfg.model {
            let dec = evaluate_policy(cfg.ram_policy, MemSnapshot::read_system());
            if dec.keep_warm && is_installed(model_id) {
                workers.ensure_warm_async(model_id.clone(), cfg.language.clone());
            }
        }
    }

    let (msg_tx, msg_rx): (Sender<DaemonMsg>, Receiver<DaemonMsg>) = mpsc::channel();

    // Hilo hotkeys X11
    let (hk_cmd_tx, hk_cmd_rx) = mpsc::channel::<HotkeyCommand>();
    let (hk_ev_tx, hk_ev_rx) = mpsc::channel::<HotkeyEvent>();
    let hk_shared = Arc::new(Mutex::new(HotkeySharedState::default()));
    let _hk_thread = match spawn_hotkey_thread(cfg.clone(), hk_ev_tx, hk_cmd_rx, hk_shared.clone())
    {
        Ok(h) => h,
        Err(e) => {
            append_log("daemon", &format!("error hotkeys X11: {e}"));
            return;
        }
    };
    {
        let tx = msg_tx.clone();
        thread::spawn(move || {
            while let Ok(ev) = hk_ev_rx.recv() {
                if tx.send(DaemonMsg::Hotkey(ev)).is_err() {
                    break;
                }
            }
        });
    }

    // Icono de bandeja (StatusNotifierItem)
    let (tray_tx, tray_rx) = mpsc::channel::<TrayAction>();
    let _tray_handle = spawn_tray(tray_tx);
    {
        let tx = msg_tx.clone();
        thread::spawn(move || {
            while let Ok(act) = tray_rx.recv() {
                if tx.send(DaemonMsg::Tray(act)).is_err() {
                    break;
                }
            }
        });
    }

    // Servidor IPC Unix socket
    let ipc_stop = Arc::new(AtomicBool::new(false));
    {
        let tx = msg_tx.clone();
        let stop = ipc_stop.clone();
        thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let tx2 = tx.clone();
                        thread::spawn(move || handle_ipc_client(stream, tx2));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => break,
                }
            }
        });
    }

    let mut active: Option<ActiveRecording> = None;
    let processing_count = Arc::new(AtomicUsize::new(0));
    let cancelled_jobs = Arc::new(Mutex::new(std::collections::HashSet::<u64>::new()));
    let job_counter = AtomicU64::new(1);
    let mut last_talk_press = Instant::now() - Duration::from_secs(10);
    let mut last_paste: Option<(u32, Instant)> = None;
    let mut last_ram_tick = Instant::now();

    if hk_shared.lock().map(|s| s.talk_problem).unwrap_or(false) {
        capsule.notify(NoticeKind::Alert, Some("Atajo de dictado ocupado por otra app"));
    }

    loop {
        match msg_rx.recv_timeout(Duration::from_millis(120)) {
            Ok(DaemonMsg::Hotkey(ev)) => match ev {
                HotkeyEvent::Press(action) => {
                    if action == "cancel" {
                        if let Some(rec) = active.take() {
                            let _ = rec.capture.stop();
                            capsule.set_activity(false, processing_count.load(Ordering::Relaxed), None);
                            capsule.notify(NoticeKind::Neutral, Some("Cancelado"));
                            let _ = hk_cmd_tx.send(HotkeyCommand::SetCancelArmed(
                                processing_count.load(Ordering::Relaxed) > 0,
                            ));
                        } else if processing_count.load(Ordering::Relaxed) > 0 {
                            let latest = job_counter.load(Ordering::Relaxed).saturating_sub(1);
                            if let Ok(mut set) = cancelled_jobs.lock() {
                                set.insert(latest);
                            }
                            capsule.notify(NoticeKind::Neutral, Some("Cancelado"));
                        }
                    } else if action == "talk" {
                        let now = Instant::now();
                        if now.duration_since(last_talk_press) < KEY_BOUNCE {
                            continue;
                        }
                        last_talk_press = now;
                        if active.is_none() {
                            start_recording(
                                &cfg,
                                &desktop,
                                &capsule,
                                &workers,
                                &hk_cmd_tx,
                                &job_counter,
                                &processing_count,
                                &mut active,
                            );
                        } else if active.as_ref().map(|r| r.mode.as_str()) == Some("toggle") {
                            stop_recording_and_dispatch(
                                &cfg,
                                &capsule,
                                &workers,
                                &hk_cmd_tx,
                                &processing_count,
                                &cancelled_jobs,
                                &msg_tx,
                                &mut active,
                            );
                        }
                    }
                }
                HotkeyEvent::Release(action) => {
                    if action == "talk"
                        && active.as_ref().map(|r| r.mode.as_str()) == Some("hold")
                    {
                        stop_recording_and_dispatch(
                            &cfg,
                            &capsule,
                            &workers,
                            &hk_cmd_tx,
                            &processing_count,
                            &cancelled_jobs,
                            &msg_tx,
                            &mut active,
                        );
                    }
                }
                HotkeyEvent::Learned {
                    action,
                    binding,
                    error,
                } => {
                    if let Some(kb) = binding {
                        if action == "talk" {
                            cfg.talk = kb;
                        } else {
                            cfg.cancel = kb;
                        }
                        let _ = cfg.save();
                    }
                    if let Some(err) = error {
                        capsule.notify(NoticeKind::Alert, Some(&err));
                    }
                }
            },
            Ok(DaemonMsg::Tray(act)) => match act {
                TrayAction::OpenUi(sec) => launch_ui(sec),
                TrayAction::ToggleDictation => {
                    if active.is_none() {
                        start_recording(
                            &cfg,
                            &desktop,
                            &capsule,
                            &workers,
                            &hk_cmd_tx,
                            &job_counter,
                            &processing_count,
                            &mut active,
                        );
                    } else {
                        stop_recording_and_dispatch(
                            &cfg,
                            &capsule,
                            &workers,
                            &hk_cmd_tx,
                            &processing_count,
                            &cancelled_jobs,
                            &msg_tx,
                            &mut active,
                        );
                    }
                }
                TrayAction::UnloadWorker => {
                    workers.unload_all();
                    capsule.notify(NoticeKind::Neutral, Some("Memoria del modelo liberada"));
                }
                TrayAction::Quit => break,
            },
            Ok(DaemonMsg::Ipc(req, reply_tx)) => match req {
                IpcRequest::Status => {
                    let (w_loaded, w_model, c_loaded) = workers.status();
                    let hk = hk_shared.lock().map(|s| s.clone()).unwrap_or_default();
                    let mem = MemSnapshot::read_system();
                    let st = DaemonStatus {
                        running: true,
                        recording: active.is_some(),
                        processing: processing_count.load(Ordering::Relaxed),
                        worker_loaded: w_loaded,
                        worker_model: w_model,
                        corrector_loaded: c_loaded,
                        talk_problem: hk.talk_problem,
                        learning_action: hk.learning_action,
                        last_learn_error: hk.last_learn_error,
                        mem_total_mb: mem.map(|m| m.total_mb).unwrap_or(0),
                        mem_available_mb: mem.map(|m| m.available_mb).unwrap_or(0),
                    };
                    let _ = reply_tx.send(IpcResponse::Status(st));
                }
                IpcRequest::ReloadConfig => {
                    cfg = AppConfig::load();
                    let _ = hk_cmd_tx.send(HotkeyCommand::Reload(cfg.clone()));
                    if cfg.is_api() {
                        workers.unload_all();
                    }
                    let _ = reply_tx.send(IpcResponse::Ok);
                }
                IpcRequest::LearnKey { action } => {
                    let _ = hk_cmd_tx.send(HotkeyCommand::StartLearn(action));
                    let _ = reply_tx.send(IpcResponse::Ok);
                }
                IpcRequest::CancelLearn => {
                    let _ = hk_cmd_tx.send(HotkeyCommand::CancelLearn);
                    let _ = reply_tx.send(IpcResponse::Ok);
                }
                IpcRequest::UnloadWorker => {
                    workers.unload_all();
                    let _ = reply_tx.send(IpcResponse::Ok);
                }
                IpcRequest::Quit => {
                    let _ = reply_tx.send(IpcResponse::Ok);
                    break;
                }
            },
            Ok(DaemonMsg::JobDone {
                job_id,
                text,
                raw,
                target,
                duration_sec,
                error,
            }) => {
                let rem = processing_count.fetch_sub(1, Ordering::Relaxed).saturating_sub(1);
                capsule.set_activity(
                    active.is_some(),
                    rem,
                    active.as_ref().map(|r| r.capture.levels.clone()),
                );
                let _ = hk_cmd_tx.send(HotkeyCommand::SetCancelArmed(active.is_some() || rem > 0));

                let was_cancelled = cancelled_jobs
                    .lock()
                    .map(|mut s| s.remove(&job_id))
                    .unwrap_or(false);
                if was_cancelled {
                    continue;
                }
                if let Some(err) = error {
                    capsule.notify(NoticeKind::Alert, Some(&err));
                    continue;
                }
                let text = text.trim().to_string();
                if text.is_empty() {
                    capsule.notify(NoticeKind::Neutral, Some("No se detectó voz"));
                    continue;
                }

                // Entrega: portapapeles + Ctrl+V / Ctrl+Mayús+V si auto_paste y ventana no cambió
                let mut payload = text.clone();
                if let (Some(w), Some((last_w, last_t))) = (target.window, last_paste) {
                    if w == last_w && last_t.elapsed() < Duration::from_secs(120) {
                        payload = format!(" {text}");
                    }
                }

                let copied = copy_to_clipboard(&payload).is_ok();
                let same_win = target.window.is_some() && desktop.active_window() == target.window;
                let can_paste = cfg.auto_paste && copied && target.pasteable && same_win;

                let (state_str, reason) = if can_paste {
                    // Esperar hasta 1,5 s si el usuario aún está soltando el atajo o algún modificador
                    let wait_until = Instant::now() + Duration::from_millis(1500);
                    while desktop.modifiers_down() && Instant::now() < wait_until {
                        thread::sleep(Duration::from_millis(25));
                    }
                    if desktop.modifiers_down() {
                        capsule.notify(NoticeKind::Clipboard, None);
                        ("not_inserted", Some("había teclas pulsadas al pegar"))
                    } else if desktop.active_window() != target.window {
                        capsule.notify(NoticeKind::Clipboard, None);
                        ("not_inserted", Some("cambió la ventana"))
                    } else {
                        thread::sleep(Duration::from_millis(55));
                        if desktop.send_paste(target.terminal).is_ok() {
                            if let Some(w) = target.window {
                                last_paste = Some((w, Instant::now()));
                            }
                            capsule.notify(NoticeKind::Pasted, None);
                            ("inserted", None)
                        } else {
                            capsule.notify(NoticeKind::Clipboard, None);
                            ("not_inserted", Some("no se pudo simular Ctrl+V"))
                        }
                    }
                } else if copied {
                    capsule.notify(NoticeKind::Clipboard, None);
                    (
                        "not_inserted",
                        Some(if !same_win {
                            "cambió la ventana"
                        } else {
                            "copiado al portapapeles"
                        }),
                    )
                } else {
                    capsule.notify(NoticeKind::Alert, Some("No se pudo usar el portapapeles"));
                    ("not_inserted", Some("no se pudo usar el portapapeles"))
                };

                let _ = history.add(
                    &text,
                    state_str,
                    reason,
                    target.label.as_deref(),
                    Some(duration_sec),
                    None,
                    raw.as_deref(),
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        // Vigilancia de micrófono mudo / desconectado durante grabación
        if let Some(ref rec) = active {
            let died = rec.capture.died.load(Ordering::Relaxed);
            let elapsed = rec.started.elapsed().as_secs_f64();
            let dead_mic = elapsed >= DEAD_MIC_SEC && rec.capture.current_peak() < 1e-4;
            if died || dead_mic {
                if let Some(r) = active.take() {
                    let _ = r.capture.stop();
                }
                capsule.set_activity(false, processing_count.load(Ordering::Relaxed), None);
                capsule.notify(NoticeKind::Microphone, None);
                let _ = hk_cmd_tx.send(HotkeyCommand::SetCancelArmed(
                    processing_count.load(Ordering::Relaxed) > 0,
                ));
            }
        }

        // Política adaptativa de RAM cada 5 segundos
        if last_ram_tick.elapsed() >= Duration::from_secs(5) {
            last_ram_tick = Instant::now();
            if active.is_none() && processing_count.load(Ordering::Relaxed) == 0 {
                workers.tick_ram_policy(cfg.ram_policy);
            }
        }
    }

    append_log("daemon", "cerrando dictado-daemon");
    ipc_stop.store(true, Ordering::Relaxed);
    let _ = hk_cmd_tx.send(HotkeyCommand::Shutdown);
    capsule.shutdown();
    workers.unload_all();
    let _ = fs::remove_file(&sock_path);
}

#[allow(clippy::too_many_arguments)]
fn start_recording(
    cfg: &AppConfig,
    desktop: &DesktopX11,
    capsule: &CapsuleController,
    workers: &Arc<WorkerManager>,
    hk_cmd_tx: &Sender<HotkeyCommand>,
    job_counter: &AtomicU64,
    processing_count: &Arc<AtomicUsize>,
    active: &mut Option<ActiveRecording>,
) {
    if cfg.is_api() {
        if !groq::has_key() {
            capsule.notify(NoticeKind::Alert, Some("Falta la clave de Groq"));
            launch_ui(Some("settings"));
            return;
        }
        // Pre-calentar TLS/HTTP2 en paralelo mientras hablas
        thread::spawn(groq::warmup);
    } else {
        let model_id = cfg.model.as_deref().unwrap_or("parakeet-int8");
        if !is_installed(model_id) {
            capsule.notify(NoticeKind::Alert, Some("Descarga un modelo en Ajustes"));
            launch_ui(Some("settings"));
            return;
        }
        // Pre-cargar worker en paralelo al pulsar F1 (0 ms de espera percibida en equipos con baja RAM)
        workers.ensure_warm_async(model_id.to_string(), cfg.language.clone());
    }

    let target = desktop.resolve_active();
    let capture = match CaptureHandle::start(cfg.microphone.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            append_log("audio", &e);
            capsule.notify(NoticeKind::Microphone, None);
            return;
        }
    };
    let job_id = job_counter.fetch_add(1, Ordering::Relaxed);
    let levels = capture.levels.clone();
    *active = Some(ActiveRecording {
        job_id,
        capture,
        target,
        started: Instant::now(),
        mode: cfg.mode.clone(),
    });
    capsule.set_activity(true, processing_count.load(Ordering::Relaxed), Some(levels));
    let _ = hk_cmd_tx.send(HotkeyCommand::SetCancelArmed(true));
}

#[allow(clippy::too_many_arguments)]
fn stop_recording_and_dispatch(
    cfg: &AppConfig,
    capsule: &CapsuleController,
    workers: &Arc<WorkerManager>,
    hk_cmd_tx: &Sender<HotkeyCommand>,
    processing_count: &Arc<AtomicUsize>,
    cancelled_jobs: &Arc<Mutex<std::collections::HashSet<u64>>>,
    msg_tx: &Sender<DaemonMsg>,
    active: &mut Option<ActiveRecording>,
) {
    let Some(rec) = active.take() else {
        return;
    };
    let raw_samples = rec.capture.stop();
    let duration_sec = raw_samples.len() as f64 / RATE as f64;
    if duration_sec < MIN_DURATION_SEC {
        let rem = processing_count.load(Ordering::Relaxed);
        capsule.set_activity(false, rem, None);
        capsule.notify(NoticeKind::Neutral, Some("Grabación muy corta"));
        let _ = hk_cmd_tx.send(HotkeyCommand::SetCancelArmed(rem > 0));
        return;
    }

    let samples = trim_silence(&raw_samples, RATE);
    let count = processing_count.fetch_add(1, Ordering::Relaxed) + 1;
    capsule.set_activity(false, count, None);

    let cfg_c = cfg.clone();
    let workers_c = workers.clone();
    let tx_c = msg_tx.clone();
    let cancel_c = cancelled_jobs.clone();
    let target = rec.target;
    let job_id = rec.job_id;

    thread::spawn(move || {
        let dict = load_dictionary();
        let snippets = load_snippets();
        let styles = load_styles();
        let style = styles.for_category(target.category);
        let dict_prompt = dictionary_as_prompt(&dict);

        let stt_result = if cfg_c.is_api() {
            groq::transcribe(&samples, RATE, &cfg_c, &dict_prompt, "")
                .map(|r| (r.text, r.elapsed_ms))
                .map_err(|e| e.message)
        } else {
            let model_id = cfg_c.model.as_deref().unwrap_or("parakeet-int8");
            workers_c.transcribe(job_id, model_id, &cfg_c.language, &samples, RATE)
        };

        let (raw_text, _ms) = match stt_result {
            Ok(v) => v,
            Err(err) => {
                let _ = tx_c.send(DaemonMsg::JobDone {
                    job_id,
                    text: String::new(),
                    raw: None,
                    target,
                    duration_sec,
                    error: Some(err),
                });
                return;
            }
        };

        if cancel_c
            .lock()
            .map(|s| s.contains(&job_id))
            .unwrap_or(false)
        {
            let _ = tx_c.send(DaemonMsg::JobDone {
                job_id,
                text: String::new(),
                raw: None,
                target,
                duration_sec,
                error: None,
            });
            return;
        }

        // 1. Alias fonéticos deterministas (<1 ms) + Snippets locales (<1 ms)
        let after_alias = apply_dictionary_aliases(&raw_text, &dict);
        let after_snip = apply_snippets(&after_alias, &snippets);

        // 2. Corrección opcional (Groq inteligente/estricta o llama-server local o estilo local)
        let (final_text, orig_raw) = if cfg_c.is_api() {
            let corr = groq::correct_text(&after_snip, &cfg_c, &dict_prompt, "", style);
            (corr.text, corr.raw.or_else(|| (after_snip != raw_text).then(|| raw_text.clone())))
        } else if cfg_c.correction_mode != CorrectionMode::Off && is_installed("qwen3.5-0.8b") {
            let fixed = workers_c.correct_local(&after_snip);
            let styled = apply_local_style(&fixed, style);
            let changed = styled != raw_text;
            (styled, changed.then(|| raw_text.clone()))
        } else {
            let cleaned = remove_fillers(&after_snip);
            let base = if cleaned.is_empty() { &after_snip } else { &cleaned };
            let styled = apply_local_style(base, style);
            let changed = styled != raw_text;
            (styled, changed.then(|| raw_text.clone()))
        };

        let _ = tx_c.send(DaemonMsg::JobDone {
            job_id,
            text: final_text,
            raw: orig_raw,
            target,
            duration_sec,
            error: None,
        });
    });
}

fn handle_ipc_client(mut stream: UnixStream, tx: Sender<DaemonMsg>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut line = String::new();
    let read_ok = {
        let mut reader = BufReader::new(&stream);
        reader.read_line(&mut line).is_ok()
    };
    if !read_ok || line.trim().is_empty() {
        return;
    }
    let resp = match serde_json::from_str::<IpcRequest>(line.trim()) {
        Ok(req) => {
            let (rtx, rrx) = mpsc::channel();
            if tx.send(DaemonMsg::Ipc(req, rtx)).is_ok() {
                rrx.recv_timeout(Duration::from_secs(2))
                    .unwrap_or(IpcResponse::Error {
                        message: "Tiempo de espera agotado".into(),
                    })
            } else {
                IpcResponse::Error {
                    message: "Daemon cerrándose".into(),
                }
            }
        }
        Err(e) => IpcResponse::Error {
            message: format!("Petición IPC inválida: {e}"),
        },
    };
    if let Ok(mut out) = serde_json::to_string(&resp) {
        out.push('\n');
        let _ = stream.write_all(out.as_bytes());
    }
}
