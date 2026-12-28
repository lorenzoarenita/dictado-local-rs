use dictado_core::config::{AppConfig, KeyBinding};
use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const LOCK_COMBOS: [u16; 4] = [0, 0x0002, 0x0010, 0x0002 | 0x0010]; // LockMask=2, Mod2Mask=16
const MOD_MASK: u16 = 0x0001 | 0x0004 | 0x0008 | 0x0040 | 0x0080; // Shift|Ctrl|Alt|Super|Mod5

#[derive(Debug, Clone)]
pub enum HotkeyEvent {
    Press(String),   // "talk" | "cancel"
    Release(String), // "talk" | "cancel"
    Learned {
        action: String,
        binding: Option<KeyBinding>,
        error: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub enum HotkeyCommand {
    Reload(AppConfig),
    SetCancelArmed(bool),
    StartLearn(String),
    CancelLearn,
    Shutdown,
}

#[derive(Debug, Default, Clone)]
pub struct HotkeySharedState {
    pub talk_problem: bool,
    pub learning_action: Option<String>,
    pub last_learn_error: Option<String>,
}

/// Resuelve nombres comunes de keysym a código keysym X11.
fn keysym_from_name(name: &str) -> u32 {
    match name {
        "F1" => 0xffbe,
        "F2" => 0xffbf,
        "F3" => 0xffc0,
        "F4" => 0xffc1,
        "F5" => 0xffc2,
        "F6" => 0xffc3,
        "F7" => 0xffc4,
        "F8" => 0xffc5,
        "F9" => 0xffc6,
        "F10" => 0xffc7,
        "F11" => 0xffc8,
        "F12" => 0xffc9,
        "Escape" => 0xff1b,
        "Pause" => 0xff13,
        "Scroll_Lock" => 0xff14,
        "Print" => 0xff61,
        "Insert" => 0xff63,
        "Menu" => 0xff67,
        _ => 0xffbe, // F1 fallback
    }
}

fn keysym_to_label(sym: u32, keycode: u8) -> String {
    match sym {
        0xffbe..=0xffd5 => format!("F{}", sym - 0xffbe + 1),
        0xff1b => "Escape".into(),
        0xff13 => "Pause".into(),
        0xff14 => "Scroll_Lock".into(),
        0xff61 => "Print".into(),
        0xff63 => "Insert".into(),
        0xff67 => "Menu".into(),
        0x0020 => "Space".into(),
        0x0021..=0x007e => (sym as u8 as char).to_ascii_uppercase().to_string(),
        _ => format!("Tecla {keycode}"),
    }
}

fn is_modifier_keysym(sym: u32) -> bool {
    matches!(
        sym,
        0xffe1..=0xffee | 0xfe03
    )
}

fn is_function_or_special(sym: u32) -> bool {
    (0x1008_ff00..=0x1008_ffff).contains(&sym)
        || (0xffbe..=0xffe0).contains(&sym)
        || matches!(sym, 0 | 0xff1b | 0xff13 | 0xff14 | 0xff61 | 0xff63 | 0xff67)
}

fn build_keymap(conn: &RustConnection) -> (HashMap<u32, u8>, HashMap<u8, u32>) {
    let setup = conn.setup();
    let min_kc = setup.min_keycode;
    let max_kc = setup.max_keycode;
    let count = max_kc - min_kc + 1;
    let mut sym_to_code = HashMap::new();
    let mut code_to_sym = HashMap::new();
    if let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) {
        if let Ok(reply) = cookie.reply() {
            let per = reply.keysyms_per_keycode as usize;
            if per > 0 {
                for i in 0..(count as usize) {
                    let kc = min_kc + i as u8;
                    let sym = reply.keysyms[i * per];
                    if sym != 0 {
                        code_to_sym.insert(kc, sym);
                        sym_to_code.entry(sym).or_insert(kc);
                    }
                }
            }
        }
    }
    (sym_to_code, code_to_sym)
}

fn resolve_binding(b: &KeyBinding, sym_to_code: &HashMap<u32, u8>) -> (u8, u16) {
    let kc = b.keycode.unwrap_or_else(|| {
        let sym = keysym_from_name(b.keysym.as_deref().unwrap_or(&b.label));
        *sym_to_code.get(&sym).unwrap_or(&67) // 67 = F1 típico evdev
    });
    (kc, b.modifiers & MOD_MASK)
}

fn grab_key_all(conn: &RustConnection, root: Window, kc: u8, mods: u16) -> bool {
    let mut ok = true;
    for lock in LOCK_COMBOS {
        if let Ok(cookie) = conn.grab_key(
            false,
            root,
            ModMask::from(mods | lock),
            kc,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        ) {
            if cookie.check().is_err() {
                ok = false;
            }
        } else {
            ok = false;
        }
    }
    let _ = conn.flush();
    ok
}

fn ungrab_key_all(conn: &RustConnection, root: Window, kc: u8, mods: u16) {
    for lock in LOCK_COMBOS {
        let _ = conn.ungrab_key(kc, root, ModMask::from(mods | lock));
    }
    let _ = conn.flush();
}

pub fn spawn_hotkey_thread(
    initial_cfg: AppConfig,
    ev_tx: Sender<HotkeyEvent>,
    cmd_rx: std::sync::mpsc::Receiver<HotkeyCommand>,
    shared: Arc<Mutex<HotkeySharedState>>,
) -> Result<std::thread::JoinHandle<()>, String> {
    let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11 connect: {e}"))?;
    let root = conn.setup().roots[screen_num].root;

    let handle = std::thread::spawn(move || {
        let (sym_to_code, code_to_sym) = build_keymap(&conn);
        let mut talk_bind = resolve_binding(&initial_cfg.talk, &sym_to_code);
        let mut cancel_bind = resolve_binding(&initial_cfg.cancel, &sym_to_code);

        let talk_ok = grab_key_all(&conn, root, talk_bind.0, talk_bind.1);
        if let Ok(mut st) = shared.lock() {
            st.talk_problem = !talk_ok;
        }

        let mut cancel_armed = false;
        let mut cancel_grabbed = false;
        let mut learning: Option<(String, Instant)> = None;
        let mut pressed: HashMap<u8, String> = HashMap::new();
        let mut pending_releases: HashMap<u8, (String, Instant)> = HashMap::new();

        loop {
            // 1. Procesar comandos del daemon
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    HotkeyCommand::Shutdown => {
                        ungrab_key_all(&conn, root, talk_bind.0, talk_bind.1);
                        if cancel_grabbed {
                            ungrab_key_all(&conn, root, cancel_bind.0, cancel_bind.1);
                        }
                        return;
                    }
                    HotkeyCommand::Reload(cfg) => {
                        let new_talk = resolve_binding(&cfg.talk, &sym_to_code);
                        let new_cancel = resolve_binding(&cfg.cancel, &sym_to_code);
                        if new_talk != talk_bind {
                            ungrab_key_all(&conn, root, talk_bind.0, talk_bind.1);
                            talk_bind = new_talk;
                            let ok = grab_key_all(&conn, root, talk_bind.0, talk_bind.1);
                            if let Ok(mut st) = shared.lock() {
                                st.talk_problem = !ok;
                            }
                        }
                        if new_cancel != cancel_bind {
                            if cancel_grabbed {
                                ungrab_key_all(&conn, root, cancel_bind.0, cancel_bind.1);
                                cancel_grabbed = false;
                            }
                            cancel_bind = new_cancel;
                            if cancel_armed && learning.is_none() {
                                cancel_grabbed = grab_key_all(&conn, root, cancel_bind.0, cancel_bind.1);
                            }
                        }
                    }
                    HotkeyCommand::SetCancelArmed(armed) => {
                        if armed != cancel_armed {
                            cancel_armed = armed;
                            if learning.is_none() {
                                if cancel_armed && !cancel_grabbed {
                                    cancel_grabbed =
                                        grab_key_all(&conn, root, cancel_bind.0, cancel_bind.1);
                                } else if !cancel_armed && cancel_grabbed {
                                    ungrab_key_all(&conn, root, cancel_bind.0, cancel_bind.1);
                                    cancel_grabbed = false;
                                }
                            }
                        }
                    }
                    HotkeyCommand::StartLearn(action) => {
                        let res = conn
                            .grab_keyboard(
                                false,
                                root,
                                x11rb::CURRENT_TIME,
                                GrabMode::ASYNC,
                                GrabMode::ASYNC,
                            )
                            .ok()
                            .and_then(|c| c.reply().ok());
                        match res {
                            Some(r) if r.status == GrabStatus::SUCCESS => {
                                learning = Some((action.clone(), Instant::now()));
                                pressed.clear();
                                pending_releases.clear();
                                if let Ok(mut st) = shared.lock() {
                                    st.learning_action = Some(action);
                                    st.last_learn_error = None;
                                }
                            }
                            _ => {
                                let msg = "No se pudo capturar el teclado. Cierra otros menús e inténtalo de nuevo.".to_string();
                                if let Ok(mut st) = shared.lock() {
                                    st.learning_action = None;
                                    st.last_learn_error = Some(msg.clone());
                                }
                                let _ = ev_tx.send(HotkeyEvent::Learned {
                                    action,
                                    binding: None,
                                    error: Some(msg),
                                });
                            }
                        }
                    }
                    HotkeyCommand::CancelLearn => {
                        if let Some((action, _)) = learning.take() {
                            let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
                            let _ = conn.flush();
                            if let Ok(mut st) = shared.lock() {
                                st.learning_action = None;
                            }
                            let _ = ev_tx.send(HotkeyEvent::Learned {
                                action,
                                binding: None,
                                error: None,
                            });
                        }
                    }
                }
            }

            // Timeout de aprendizaje (30 s)
            if let Some((ref action, started)) = learning {
                if started.elapsed() >= Duration::from_secs(30) {
                    let act = action.clone();
                    learning = None;
                    let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
                    let _ = conn.flush();
                    if let Ok(mut st) = shared.lock() {
                        st.learning_action = None;
                    }
                    let _ = ev_tx.send(HotkeyEvent::Learned {
                        action: act,
                        binding: None,
                        error: None,
                    });
                }
            }

            // 2. Vaciar eventos X11 sin bloquear demasiado
            while let Ok(Some(ev)) = conn.poll_for_event() {
                match ev {
                    Event::KeyPress(kp) => {
                        if let Some((ref action, _)) = learning.clone() {
                            let sym = *code_to_sym.get(&kp.detail).unwrap_or(&0);
                            if sym == 0xff1b && action == "talk" {
                                // Escape anula aprendizaje de talk
                                learning = None;
                                let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
                                let _ = conn.flush();
                                if let Ok(mut st) = shared.lock() {
                                    st.learning_action = None;
                                }
                                let _ = ev_tx.send(HotkeyEvent::Learned {
                                    action: action.clone(),
                                    binding: None,
                                    error: None,
                                });
                                continue;
                            }
                            if is_modifier_keysym(sym) {
                                continue;
                            }
                            let base_mods = u16::from(kp.state) & MOD_MASK;
                            if !(is_function_or_special(sym) || base_mods != 0) {
                                continue;
                            }
                            let new_pair = (kp.detail, base_mods);
                            let other = if action == "talk" { cancel_bind } else { talk_bind };
                            learning = None;
                            let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
                            let _ = conn.flush();

                            if new_pair == other {
                                let msg = format!(
                                    "Esa tecla ya se usa para {}.",
                                    if action == "talk" { "cancelar" } else { "dictar" }
                                );
                                if let Ok(mut st) = shared.lock() {
                                    st.learning_action = None;
                                    st.last_learn_error = Some(msg.clone());
                                }
                                let _ = ev_tx.send(HotkeyEvent::Learned {
                                    action: action.clone(),
                                    binding: None,
                                    error: Some(msg),
                                });
                                continue;
                            }

                            let mut prefix = String::new();
                            if base_mods & 0x0004 != 0 {
                                prefix.push_str("Ctrl+");
                            }
                            if base_mods & 0x0008 != 0 {
                                prefix.push_str("Alt+");
                            }
                            if base_mods & 0x0040 != 0 {
                                prefix.push_str("Super+");
                            }
                            if base_mods & 0x0001 != 0 {
                                prefix.push_str("Shift+");
                            }
                            let label = format!("{prefix}{}", keysym_to_label(sym, kp.detail));

                            let old_pair = if action == "talk" { talk_bind } else { cancel_bind };
                            let held = (action == "talk" || cancel_grabbed) && new_pair == old_pair;
                            if !held && !grab_key_all(&conn, root, new_pair.0, new_pair.1) {
                                ungrab_key_all(&conn, root, new_pair.0, new_pair.1);
                                let msg = format!("{label} está reservada por el escritorio.");
                                if let Ok(mut st) = shared.lock() {
                                    st.learning_action = None;
                                    st.last_learn_error = Some(msg.clone());
                                }
                                let _ = ev_tx.send(HotkeyEvent::Learned {
                                    action: action.clone(),
                                    binding: None,
                                    error: Some(msg),
                                });
                                continue;
                            }
                            if new_pair != old_pair {
                                if action == "talk" || cancel_grabbed {
                                    ungrab_key_all(&conn, root, old_pair.0, old_pair.1);
                                }
                                if action == "cancel" && !cancel_grabbed {
                                    ungrab_key_all(&conn, root, new_pair.0, new_pair.1);
                                }
                            }
                            if action == "talk" {
                                talk_bind = new_pair;
                                if let Ok(mut st) = shared.lock() {
                                    st.talk_problem = false;
                                }
                            } else {
                                cancel_bind = new_pair;
                            }
                            if let Ok(mut st) = shared.lock() {
                                st.learning_action = None;
                                st.last_learn_error = None;
                            }
                            let kb = KeyBinding {
                                keycode: Some(new_pair.0),
                                modifiers: new_pair.1,
                                label,
                                keysym: None,
                            };
                            let _ = ev_tx.send(HotkeyEvent::Learned {
                                action: action.clone(),
                                binding: Some(kb),
                                error: None,
                            });
                            continue;
                        }

                        let kc = kp.detail;
                        let mods = u16::from(kp.state) & MOD_MASK;
                        pending_releases.remove(&kc);
                        if pressed.contains_key(&kc) {
                            continue;
                        }
                        let matched = if (kc, mods) == talk_bind {
                            Some("talk")
                        } else if cancel_grabbed && (kc, mods) == cancel_bind {
                            Some("cancel")
                        } else {
                            None
                        };
                        if let Some(act) = matched {
                            pressed.insert(kc, act.to_string());
                            let _ = ev_tx.send(HotkeyEvent::Press(act.to_string()));
                        }
                    }
                    Event::KeyRelease(kr) => {
                        if learning.is_some() {
                            continue;
                        }
                        let kc = kr.detail;
                        if let Some(act) = pressed.get(&kc).cloned() {
                            pending_releases.entry(kc).or_insert((act, Instant::now()));
                        }
                    }
                    _ => {}
                }
            }

            // 3. Emitir KeyRelease aplazados (>18 ms) para filtrar autorrepetición X11
            let now = Instant::now();
            let expired: Vec<u8> = pending_releases
                .iter()
                .filter(|(_, (_, t))| now.duration_since(*t) >= Duration::from_millis(18))
                .map(|(&kc, _)| kc)
                .collect();
            for kc in expired {
                if let Some((act, _)) = pending_releases.remove(&kc) {
                    pressed.remove(&kc);
                    let _ = ev_tx.send(HotkeyEvent::Release(act));
                }
            }

            std::thread::sleep(Duration::from_millis(8));
        }
    });

    Ok(handle)
}
