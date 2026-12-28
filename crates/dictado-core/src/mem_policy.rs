use serde::{Deserialize, Serialize};
use std::fs;
use std::time::Duration;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RamPolicy {
    #[default]
    Auto,
    AlwaysWarm,
    MinRam,
}

impl RamPolicy {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Automático",
            Self::AlwaysWarm => "Siempre listo",
            Self::MinRam => "Ahorro de memoria",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Auto => "Se adapta automáticamente a la memoria del equipo.",
            Self::AlwaysWarm => "Mantiene el modelo cargado para responder al instante.",
            Self::MinRam => "Libera la memoria cuando no dictas.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemSnapshot {
    pub total_mb: u64,
    pub available_mb: u64,
}

impl MemSnapshot {
    pub fn read_system() -> Option<Self> {
        let content = fs::read_to_string("/proc/meminfo").ok()?;
        Self::parse_meminfo(&content)
    }

    pub fn parse_meminfo(content: &str) -> Option<Self> {
        let mut total_kb = None;
        let mut avail_kb = None;
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                total_kb = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok());
            } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                avail_kb = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok());
            }
        }
        Some(Self {
            total_mb: total_kb? / 1024,
            available_mb: avail_kb? / 1024,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RamDecision {
    /// ¿Debe mantenerse el worker caliente en reposo?
    pub keep_warm: bool,
    /// Tiempo de inactividad antes de matar el subproceso worker/llama-server (None = no matar por inactividad).
    pub idle_unload_after: Option<Duration>,
    /// ¿Debe liberarse inmediatamente por presión de memoria?
    pub unload_now: bool,
}

/// Evalúa la política adaptativa de RAM según `/proc/meminfo` y la preferencia del usuario.
pub fn evaluate_policy(policy: RamPolicy, mem: Option<MemSnapshot>) -> RamDecision {
    match policy {
        RamPolicy::AlwaysWarm => RamDecision {
            keep_warm: true,
            idle_unload_after: None,
            unload_now: false,
        },
        RamPolicy::MinRam => RamDecision {
            keep_warm: false,
            idle_unload_after: Some(Duration::from_secs(180)),
            unload_now: mem.map(|m| m.available_mb < 1536).unwrap_or(false),
        },
        RamPolicy::Auto => {
            let Some(m) = mem else {
                return RamDecision {
                    keep_warm: false,
                    idle_unload_after: Some(Duration::from_secs(240)),
                    unload_now: false,
                };
            };
            // Equipos ≤ 10 GB RAM o con menos de 2,5 GB disponibles: modo bajo consumo con pre-carga al pulsar F1.
            if m.total_mb <= 10_240 {
                return RamDecision {
                    keep_warm: false,
                    idle_unload_after: Some(Duration::from_secs(240)),
                    unload_now: m.available_mb < 1536,
                };
            }
            // Equipos ≥ 16 GB (o >10 GB): mantiene 1 solo worker caliente y libera automáticamente si MemAvailable < 2 GB.
            if m.available_mb < 2048 {
                return RamDecision {
                    keep_warm: false,
                    idle_unload_after: Some(Duration::from_secs(60)),
                    unload_now: true,
                };
            }
            if m.available_mb < 2560 {
                return RamDecision {
                    keep_warm: false,
                    idle_unload_after: Some(Duration::from_secs(240)),
                    unload_now: false,
                };
            }
            RamDecision {
                keep_warm: true,
                idle_unload_after: None,
                unload_now: false,
            }
        }
    }
}
