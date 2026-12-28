use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

use crate::history::normalize_search;
use crate::paths::{atomic_write, dictionary_file, snippets_file, styles_file};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DictionaryEntry {
    pub term: String,
    #[serde(default, alias = "spokenAlias")]
    pub alias: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnippetEntry {
    pub trigger: String,
    pub expansion: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AppCategory {
    Personal,
    Work,
    Email,
    Other,
}

impl AppCategory {
    pub const ALL: [Self; 4] = [Self::Personal, Self::Work, Self::Email, Self::Other];

    pub fn label(self) -> &'static str {
        match self {
            Self::Personal => "Personal",
            Self::Work => "Trabajo",
            Self::Email => "Correo",
            Self::Other => "Otros",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::Personal => "WhatsApp, Telegram, Signal, Instagram",
            Self::Work => "Slack, Teams, Discord, Notion, VS Code, Terminal",
            Self::Email => "Thunderbird, Gmail, Outlook, Geary",
            Self::Other => "Resto de aplicaciones",
        }
    }

    /// Clasifica una ventana X11 a partir de su `WM_CLASS` (y título opcional).
    pub fn for_wm_class(wm_class: Option<&str>) -> Self {
        let p = wm_class.unwrap_or("").to_lowercase();
        if p.contains("whatsapp")
            || p.contains("telegram")
            || p.contains("signal")
            || p.contains("instagram")
            || p.contains("messenger")
            || p.contains("vesktop")
            || p.contains("hexchat")
        {
            Self::Personal
        } else if p.contains("slack")
            || p.contains("teams")
            || p.contains("discord")
            || p.contains("notion")
            || p.contains("jira")
            || p.contains("linear")
            || p.contains("code")
            || p.contains("zed")
            || p.contains("terminal")
            || p.contains("kitty")
            || p.contains("alacritty")
            || p.contains("konsole")
        {
            Self::Work
        } else if p.contains("thunderbird")
            || p.contains("geary")
            || p.contains("evolution")
            || p.contains("mail")
            || p.contains("outlook")
        {
            Self::Email
        } else {
            Self::Other
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum WritingStyle {
    Formal,
    #[default]
    Natural,
    Casual,
    Literal,
}

impl WritingStyle {
    pub const ALL: [Self; 4] = [Self::Formal, Self::Natural, Self::Casual, Self::Literal];

    pub fn label(self) -> &'static str {
        match self {
            Self::Formal => "Formal",
            Self::Natural => "Natural",
            Self::Casual => "Casual",
            Self::Literal => "Literal",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Formal => "Mayúsculas, tildes y puntuación completa",
            Self::Natural => "Limpio y fluido, sin rigidez",
            Self::Casual => "Cercano, sin punto final en mensajes breves",
            Self::Literal => "Sin reescritura, solo limpieza de muletillas",
        }
    }

    pub fn preview(self) -> &'static str {
        match self {
            Self::Formal => "Hola, mañana revisaremos el informe antes de enviarlo. ¿Te parece bien a las 10:00?",
            Self::Natural => "Hola, mañana revisamos el informe antes de enviarlo. ¿Te viene bien a las 10?",
            Self::Casual => "hey, mañana miramos el informe antes de mandarlo, ¿te va bien a las 10?",
            Self::Literal => "Mañana revisamos el informe antes de enviarlo te viene bien a las diez",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct StyleConfig {
    pub personal: WritingStyle,
    pub work: WritingStyle,
    pub email: WritingStyle,
    pub other: WritingStyle,
}

impl Default for StyleConfig {
    fn default() -> Self {
        Self {
            personal: WritingStyle::Casual,
            work: WritingStyle::Natural,
            email: WritingStyle::Formal,
            other: WritingStyle::Natural,
        }
    }
}

impl StyleConfig {
    pub fn for_category(&self, cat: AppCategory) -> WritingStyle {
        match cat {
            AppCategory::Personal => self.personal,
            AppCategory::Work => self.work,
            AppCategory::Email => self.email,
            AppCategory::Other => self.other,
        }
    }

    pub fn set_category(&mut self, cat: AppCategory, style: WritingStyle) {
        match cat {
            AppCategory::Personal => self.personal = style,
            AppCategory::Work => self.work = style,
            AppCategory::Email => self.email = style,
            AppCategory::Other => self.other = style,
        }
    }
}

pub fn default_dictionary() -> Vec<DictionaryEntry> {
    vec![
        DictionaryEntry { term: "Groq".into(), alias: "grok".into() },
        DictionaryEntry { term: "Parakeet".into(), alias: "para git".into() },
        DictionaryEntry { term: "Rust".into(), alias: "".into() },
        DictionaryEntry { term: "Sherpa-ONNX".into(), alias: "".into() },
        DictionaryEntry { term: "Whisper".into(), alias: "".into() },
        DictionaryEntry { term: "Wispr Flow".into(), alias: "".into() },
        DictionaryEntry { term: "Linux Mint".into(), alias: "".into() },
        DictionaryEntry { term: "Cinnamon".into(), alias: "".into() },
    ]
}

pub fn load_dictionary() -> Vec<DictionaryEntry> {
    load_dictionary_from(&dictionary_file())
}

pub fn load_dictionary_from(path: &Path) -> Vec<DictionaryEntry> {
    let Ok(raw) = fs::read_to_string(path) else {
        return default_dictionary();
    };
    serde_json::from_str::<Vec<DictionaryEntry>>(&raw)
        .map(|v| {
            v.into_iter()
                .filter(|e| !e.term.trim().is_empty())
                .map(|e| DictionaryEntry {
                    term: e.term.trim().to_string(),
                    alias: e.alias.trim().to_string(),
                })
                .collect()
        })
        .unwrap_or_else(|_| default_dictionary())
}

pub fn save_dictionary(entries: &[DictionaryEntry]) -> std::io::Result<()> {
    save_dictionary_to(&dictionary_file(), entries)
}

pub fn save_dictionary_to(path: &Path, entries: &[DictionaryEntry]) -> std::io::Result<()> {
    let clean: Vec<DictionaryEntry> = entries
        .iter()
        .filter(|e| !e.term.trim().is_empty())
        .map(|e| DictionaryEntry {
            term: e.term.trim().to_string(),
            alias: e.alias.trim().to_string(),
        })
        .collect();
    let json = serde_json::to_string_pretty(&clean)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write(path, json.as_bytes(), 0o600)
}

pub fn dictionary_as_prompt(entries: &[DictionaryEntry]) -> String {
    let joined: String = entries
        .iter()
        .map(|e| e.term.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    joined.chars().take(380).collect()
}

/// Aplica alias fonéticos del diccionario de forma 100 % local (<1 ms).
pub fn apply_dictionary_aliases(text: &str, entries: &[DictionaryEntry]) -> String {
    let mut out = text.to_string();
    for entry in entries {
        let alias = entry.alias.trim();
        if alias.is_empty() {
            continue;
        }
        let pattern = format!(r"\b{}\b", regex::escape(alias));
        if let Ok(re) = RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .unicode(true)
            .build()
        {
            out = re
                .replace_all(&out, regex::NoExpand(entry.term.as_str()))
                .into_owned();
        }
    }
    out
}

pub fn load_snippets() -> Vec<SnippetEntry> {
    load_snippets_from(&snippets_file())
}

pub fn load_snippets_from(path: &Path) -> Vec<SnippetEntry> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<SnippetEntry>>(&raw)
        .map(|v| {
            v.into_iter()
                .filter(|s| !s.trigger.trim().is_empty() && !s.expansion.trim().is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn save_snippets(entries: &[SnippetEntry]) -> std::io::Result<()> {
    save_snippets_to(&snippets_file(), entries)
}

pub fn save_snippets_to(path: &Path, entries: &[SnippetEntry]) -> std::io::Result<()> {
    let clean: Vec<SnippetEntry> = entries
        .iter()
        .filter(|s| !s.trigger.trim().is_empty() && !s.expansion.trim().is_empty())
        .map(|s| SnippetEntry {
            trigger: s.trigger.trim().to_string(),
            expansion: s.expansion.trim().to_string(),
        })
        .collect();
    let json = serde_json::to_string_pretty(&clean)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write(path, json.as_bytes(), 0o600)
}

/// Expansión de snippets 100 % local (<1 ms), insensible a tildes y mayúsculas.
pub fn apply_snippets(text: &str, snippets: &[SnippetEntry]) -> String {
    if snippets.is_empty() || text.trim().is_empty() {
        return text.to_string();
    }
    let norm_text = normalize_search(text)
        .trim()
        .trim_end_matches(['.', ',', '!', '?'])
        .to_string();
    for s in snippets {
        if norm_text == normalize_search(&s.trigger).trim() {
            return s.expansion.clone();
        }
    }
    let mut sorted: Vec<&SnippetEntry> = snippets.iter().collect();
    sorted.sort_by(|a, b| b.trigger.len().cmp(&a.trigger.len()));
    let mut out = text.to_string();
    for s in sorted {
        let pattern = build_accent_insensitive_word_regex(&s.trigger);
        if let Ok(re) = RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .unicode(true)
            .build()
        {
            out = re
                .replace_all(&out, regex::NoExpand(s.expansion.as_str()))
                .into_owned();
        }
    }
    out
}

fn build_accent_insensitive_word_regex(phrase: &str) -> String {
    let norm = normalize_search(phrase);
    let mut sb = String::from(r"\b");
    for ch in norm.trim().chars() {
        match ch {
            'a' => sb.push_str("[aáàäâ]"),
            'e' => sb.push_str("[eéèëê]"),
            'i' => sb.push_str("[iíìïî]"),
            'o' => sb.push_str("[oóòöô]"),
            'u' => sb.push_str("[uúùüû]"),
            'n' => sb.push_str("[nñ]"),
            c if c.is_whitespace() => sb.push_str(r"\s+"),
            c => sb.push_str(&regex::escape(&c.to_string())),
        }
    }
    sb.push_str(r"\b");
    sb
}

pub fn load_styles() -> StyleConfig {
    load_styles_from(&styles_file())
}

pub fn load_styles_from(path: &Path) -> StyleConfig {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn save_styles(cfg: &StyleConfig) -> std::io::Result<()> {
    save_styles_to(&styles_file(), cfg)
}

pub fn save_styles_to(path: &Path, cfg: &StyleConfig) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(cfg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write(path, json.as_bytes(), 0o600)
}

/// Formato determinista local (funciona también 100 % offline con Parakeet).
pub fn apply_local_style(text: &str, style: WritingStyle) -> String {
    let t = text.trim();
    if t.is_empty() {
        return String::new();
    }
    match style {
        WritingStyle::Casual => {
            let dot_count = t.chars().filter(|&c| c == '.').count();
            if dot_count == 1 && t.ends_with('.') && !t.ends_with("...") && t.chars().count() <= 120
            {
                t.trim_end_matches('.').to_string()
            } else {
                t.to_string()
            }
        }
        _ => t.to_string(),
    }
}
