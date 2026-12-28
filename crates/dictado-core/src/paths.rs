use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const APP_NAME: &str = "Dictado local";
pub const APP_SLUG: &str = "dictado-local";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn config_dir() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
        .join(APP_SLUG)
}

pub fn data_dir() -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local/share"))
        .join(APP_SLUG)
}

pub fn state_dir() -> PathBuf {
    env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local/state"))
        .join(APP_SLUG)
}

pub fn runtime_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/dictado-local-{}", libc_uid())))
}

fn libc_uid() -> u32 {
    env::var("UID").ok().and_then(|s| s.parse().ok()).unwrap_or(1000)
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

pub fn dictionary_file() -> PathBuf {
    config_dir().join("dictionary.json")
}

pub fn snippets_file() -> PathBuf {
    config_dir().join("snippets.json")
}

pub fn styles_file() -> PathBuf {
    config_dir().join("styles.json")
}

pub fn history_file() -> PathBuf {
    data_dir().join("history.sqlite3")
}

pub fn models_dir() -> PathBuf {
    data_dir().join("models")
}

pub fn log_file() -> PathBuf {
    state_dir().join("app.log")
}

pub fn ipc_socket_path() -> PathBuf {
    runtime_dir().join("dictado-local.sock")
}

pub fn groq_key_file() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
        .join("optimiza-prompt")
        .join("config.json")
}

pub fn autostart_file() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
        .join("autostart")
        .join(format!("{APP_SLUG}.desktop"))
}

pub fn autostart_enabled() -> bool {
    autostart_file().exists()
}

pub fn set_autostart(enabled: bool) -> std::io::Result<()> {
    let path = autostart_file();
    if enabled {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let content = format!(
            "[Desktop Entry]\nType=Application\nName={APP_NAME}\nComment=Dictado por voz local en segundo plano\nExec=dictado-daemon\nTryExec=dictado-daemon\nIcon={APP_SLUG}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
        );
        atomic_write(&path, content.as_bytes(), 0o644)?;
    } else if path.exists() {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

/// Escritura atómica en el mismo directorio (tmp + rename) con permisos estrictos.
pub fn atomic_write(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
    fs::rename(&tmp, path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    Ok(())
}

static LOG_LOCK: Mutex<()> = Mutex::new(());

/// Registro seguro en `~/.local/state/dictado-local/app.log` (nunca escribir texto dictado ni claves).
pub fn append_log(component: &str, msg: &str) {
    let _guard = LOG_LOCK.lock().ok();
    let path = log_file();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[{now}] [{component}] {msg}");
    }
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
}
