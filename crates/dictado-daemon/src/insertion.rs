use dictado_core::user_data::AppCategory;
use std::io::Write;
use std::process::{Command, Stdio};
use x11rb::connection::Connection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

const NO_PASTE_CLASSES: &[&str] = &["nemo-desktop", "cinnamon", "dictado-local", "dictado-ui"];
const TERMINAL_CLASSES: &[&str] = &[
    "gnome-terminal",
    "gnome-terminal-server",
    "mate-terminal",
    "xfce4-terminal",
    "tilix",
    "konsole",
    "terminator",
    "kitty",
    "alacritty",
    "guake",
    "tabby",
    "wezterm",
    "foot",
];

#[derive(Debug, Clone)]
pub struct TargetWindow {
    pub window: Option<Window>,
    pub wm_class: Option<String>,
    pub label: Option<String>,
    pub category: AppCategory,
    pub pasteable: bool,
    pub terminal: bool,
}

pub struct DesktopX11 {
    conn: RustConnection,
    root: Window,
    atom_active: Atom,
    kc_ctrl: u8,
    kc_shift: u8,
    kc_v: u8,
    modifier_keycodes: Vec<u8>,
}

impl DesktopX11 {
    pub fn connect() -> Result<Self, String> {
        let (conn, screen_num) =
            RustConnection::connect(None).map_err(|e| format!("X11 desktop connect: {e}"))?;
        let root = conn.setup().roots[screen_num].root;
        let atom_active = conn
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?
            .atom;

        let setup = conn.setup();
        let min_kc = setup.min_keycode;
        let max_kc = setup.max_keycode;
        let count = max_kc - min_kc + 1;
        let mut kc_ctrl = 37u8;
        let mut kc_shift = 50u8;
        let mut kc_v = 55u8;
        let mut modifier_keycodes = Vec::new();

        if let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) {
            if let Ok(reply) = cookie.reply() {
                let per = reply.keysyms_per_keycode as usize;
                if per > 0 {
                    for i in 0..(count as usize) {
                        let kc = min_kc + i as u8;
                        let sym = reply.keysyms[i * per];
                        match sym {
                            0xffe3 => {
                                kc_ctrl = kc;
                                modifier_keycodes.push(kc);
                            }
                            0xffe1 => {
                                kc_shift = kc;
                                modifier_keycodes.push(kc);
                            }
                            0xffe2 | 0xffe4 | 0xffe7..=0xffee | 0xfe03 => {
                                modifier_keycodes.push(kc);
                            }
                            0x0076 | 0x0056 => kc_v = kc,
                            _ => {}
                        }
                    }
                }
            }
        }

        Ok(Self {
            conn,
            root,
            atom_active,
            kc_ctrl,
            kc_shift,
            kc_v,
            modifier_keycodes,
        })
    }

    pub fn active_window(&self) -> Option<Window> {
        let prop = self
            .conn
            .get_property(false, self.root, self.atom_active, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let win = prop.value32()?.next()?;
        if win == 0 {
            None
        } else {
            Some(win)
        }
    }

    fn wm_class_of(&self, win: Window) -> Option<String> {
        let prop = self
            .conn
            .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)
            .ok()?
            .reply()
            .ok()?;
        let parts: Vec<&[u8]> = prop
            .value
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .collect();
        let chosen = parts.get(1).or_else(|| parts.first())?;
        Some(String::from_utf8_lossy(chosen).to_string())
    }

    pub fn resolve_active(&self) -> TargetWindow {
        let Some(win) = self.active_window() else {
            return TargetWindow {
                window: None,
                wm_class: None,
                label: None,
                category: AppCategory::Other,
                pasteable: false,
                terminal: false,
            };
        };
        let wm_class = self.wm_class_of(win);
        let key = wm_class.as_deref().unwrap_or("").to_lowercase();
        let label = if key == "xed" {
            Some("Editor de texto".to_string())
        } else {
            wm_class.clone()
        };
        let category = AppCategory::for_wm_class(wm_class.as_deref());
        let pasteable = !key.is_empty() && !NO_PASTE_CLASSES.contains(&key.as_str());
        let terminal = TERMINAL_CLASSES.contains(&key.as_str());
        TargetWindow {
            window: Some(win),
            wm_class,
            label,
            category,
            pasteable,
            terminal,
        }
    }

    pub fn modifiers_down(&self) -> bool {
        let Ok(cookie) = self.conn.query_keymap() else {
            return false;
        };
        let Ok(reply) = cookie.reply() else {
            return false;
        };
        self.modifier_keycodes.iter().any(|&kc| {
            let byte = reply.keys[(kc / 8) as usize];
            (byte & (1 << (kc % 8))) != 0
        })
    }

    pub fn send_paste(&self, terminal: bool) -> Result<(), String> {
        let keys: Vec<u8> = if terminal {
            vec![self.kc_ctrl, self.kc_shift, self.kc_v]
        } else {
            vec![self.kc_ctrl, self.kc_v]
        };
        for &k in &keys {
            self.conn
                .xtest_fake_input(KEY_PRESS_EVENT, k, 0, x11rb::NONE, 0, 0, 0)
                .map_err(|e| e.to_string())?;
        }
        for &k in keys.iter().rev() {
            self.conn
                .xtest_fake_input(KEY_RELEASE_EVENT, k, 0, x11rb::NONE, 0, 0, 0)
                .map_err(|e| e.to_string())?;
        }
        self.conn.sync().map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Copia texto al portapapeles X11 (`CLIPBOARD`) usando `xclip` (con fallback a `xsel`).
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    if let Ok(mut child) = Command::new("xclip")
        .args(["-selection", "clipboard", "-in"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        if status.success() {
            return Ok(());
        }
    }
    if let Ok(mut child) = Command::new("xsel")
        .args(["--clipboard", "--input"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        if status.success() {
            return Ok(());
        }
    }
    Err("No se pudo usar el portapapeles (xclip/xsel)".into())
}
