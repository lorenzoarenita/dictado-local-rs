use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::paths::ipc_socket_path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    Status,
    ReloadConfig,
    LearnKey { action: String },
    CancelLearn,
    UnloadWorker,
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub running: bool,
    pub recording: bool,
    pub processing: usize,
    pub worker_loaded: bool,
    pub worker_model: Option<String>,
    pub corrector_loaded: bool,
    pub talk_problem: bool,
    pub learning_action: Option<String>,
    pub last_learn_error: Option<String>,
    pub mem_total_mb: u64,
    pub mem_available_mb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcResponse {
    Status(DaemonStatus),
    Ok,
    Error { message: String },
}

pub fn send_request(req: &IpcRequest) -> Result<IpcResponse, String> {
    let path = ipc_socket_path();
    let mut stream = UnixStream::connect(&path).map_err(|e| format!("Daemon no activo: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
    line.push('\n');
    stream.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).map_err(|e| e.to_string())?;
    serde_json::from_str(&resp_line).map_err(|e| e.to_string())
}
