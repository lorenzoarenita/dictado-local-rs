mod mic_meter;

use chrono::{Local, TimeZone};
use dictado_core::config::{AppConfig, CorrectionMode, SpeedProfile};
use dictado_core::groq;
use dictado_core::history::{HistoryEntry, HistoryStore};
use dictado_core::ipc::{send_request, DaemonStatus, IpcRequest, IpcResponse};
use dictado_core::mem_policy::RamPolicy;
use dictado_core::models::{install_model, is_installed, remove_model, CATALOG};
use dictado_core::paths::{autostart_enabled, set_autostart, APP_NAME};
use dictado_core::user_data::{
    load_dictionary, load_snippets, load_styles, save_dictionary, save_snippets, save_styles,
    AppCategory, DictionaryEntry, SnippetEntry, StyleConfig, WritingStyle,
};
use eframe::egui::{self, Color32, RichText, Rounding, Stroke, Vec2};
use mic_meter::{list_mic_sources, LiveMicMeter};
use std::env;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Home,
    Dictionary,
    Style,
    Snippets,
    Settings,
}

#[derive(Default, Clone)]
struct DownloadProgress {
    active_model: Option<String>,
    phase: String,
    done: u64,
    total: u64,
    error: Option<String>,
}

struct DictadoUiApp {
    section: Section,
    cfg: AppConfig,
    history: Option<HistoryStore>,
    entries: Vec<HistoryEntry>,
    search: String,
    total_words: u64,

    dictionary: Vec<DictionaryEntry>,
    new_term: String,
    new_alias: String,

    styles: StyleConfig,
    selected_category: AppCategory,

    snippets: Vec<SnippetEntry>,
    new_trigger: String,
    new_expansion: String,

    groq_key_input: String,
    autostart: bool,
    mics: Vec<(String, String)>,
    mic_meter: Option<LiveMicMeter>,

    daemon_status: Option<DaemonStatus>,
    last_status_poll: Instant,
    toast: Option<(String, Instant)>,

    dl_progress: Arc<Mutex<DownloadProgress>>,
    dl_cancel: Arc<AtomicBool>,
}

fn detect_cinnamon_dark() -> bool {
    if let Ok(out) = Command::new("gsettings")
        .args(["get", "org.cinnamon.desktop.interface", "gtk-theme"])
        .output()
    {
        return String::from_utf8_lossy(&out.stdout)
            .to_lowercase()
            .contains("dark");
    }
    false
}

fn apply_theme(ctx: &egui::Context, theme: &str) {
    let dark = match theme {
        "dark" => true,
        "system" => detect_cinnamon_dark(),
        _ => false,
    };
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        let mut v = egui::Visuals::light();
        v.panel_fill = Color32::from_rgb(251, 251, 252);
        v.window_fill = Color32::from_rgb(255, 255, 255);
        v.extreme_bg_color = Color32::from_rgb(255, 255, 255);
        v.faint_bg_color = Color32::from_rgb(245, 246, 248);
        v.override_text_color = Some(Color32::from_rgb(29, 34, 48));
        v.widgets.noninteractive.bg_fill = Color32::from_rgb(251, 251, 252);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(233, 235, 239));
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(29, 34, 48));
        v.widgets.inactive.bg_fill = Color32::from_rgb(245, 246, 248);
        v.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(217, 220, 227));
        v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(42, 47, 59));
        v.widgets.hovered.bg_fill = Color32::from_rgb(238, 241, 247);
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(238, 242, 251);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(91, 141, 245));
        v.widgets.active.bg_fill = Color32::from_rgb(237, 243, 255);
        v.widgets.active.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(79, 127, 240));
        v.selection.bg_fill = Color32::from_rgb(237, 243, 255);
        v.selection.stroke = Stroke::new(1.0_f32, Color32::from_rgb(79, 127, 240));
        v
    };
    if dark {
        visuals.selection.bg_fill = Color32::from_rgb(65, 112, 224);
    }
    visuals.widgets.active.rounding = Rounding::same(7.0);
    visuals.widgets.inactive.rounding = Rounding::same(7.0);
    visuals.widgets.hovered.rounding = Rounding::same(7.0);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 7.0);
    style.spacing.button_padding = Vec2::new(11.0, 5.0);
    ctx.set_style(style);
}

fn copy_clipboard(text: &str) {
    if let Ok(mut child) = Command::new("xclip")
        .args(["-selection", "clipboard", "-in"])
        .stdin(Stdio::piped())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

fn launch_daemon_if_needed() {
    let bin = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("dictado-daemon")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| std::path::PathBuf::from("dictado-daemon"));
    let _ = Command::new(bin).spawn();
}

impl DictadoUiApp {
    fn new(cc: &eframe::CreationContext<'_>, initial_section: Section) -> Self {
        let cfg = AppConfig::load();
        apply_theme(&cc.egui_ctx, &cfg.theme);

        let history = HistoryStore::open_default().ok();
        let mut app = Self {
            section: initial_section,
            cfg,
            history,
            entries: Vec::new(),
            search: String::new(),
            total_words: 0,
            dictionary: load_dictionary(),
            new_term: String::new(),
            new_alias: String::new(),
            styles: load_styles(),
            selected_category: AppCategory::Personal,
            snippets: load_snippets(),
            new_trigger: String::new(),
            new_expansion: String::new(),
            groq_key_input: groq::load_api_key(),
            autostart: autostart_enabled(),
            mics: list_mic_sources(),
            mic_meter: None,
            daemon_status: None,
            last_status_poll: Instant::now() - Duration::from_secs(10),
            toast: None,
            dl_progress: Arc::new(Mutex::new(DownloadProgress::default())),
            dl_cancel: Arc::new(AtomicBool::new(false)),
        };
        app.refresh_history();
        app.poll_daemon();
        app
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs(2)));
    }

    fn refresh_history(&mut self) {
        if let Some(ref h) = self.history {
            if let Ok((rows, _)) = h.query(&self.search, 120) {
                self.entries = rows;
            }
            if let Ok((words, _)) = h.total_word_count() {
                self.total_words = words;
            }
        }
    }

    fn poll_daemon(&mut self) {
        self.last_status_poll = Instant::now();
        match send_request(&IpcRequest::Status) {
            Ok(IpcResponse::Status(st)) => self.daemon_status = Some(st),
            _ => self.daemon_status = None,
        }
    }

    fn save_cfg_and_notify(&mut self) {
        let _ = self.cfg.save();
        let _ = send_request(&IpcRequest::ReloadConfig);
    }

    fn start_download(&mut self, model_id: &'static str) {
        self.dl_cancel.store(false, Ordering::Relaxed);
        {
            let mut st = self.dl_progress.lock().unwrap();
            *st = DownloadProgress {
                active_model: Some(model_id.to_string()),
                phase: "Conectando…".into(),
                done: 0,
                total: 0,
                error: None,
            };
        }
        let prog = self.dl_progress.clone();
        let cancel = self.dl_cancel.clone();
        thread::spawn(move || {
            let res = install_model(model_id, &cancel, |phase, done, total| {
                if let Ok(mut st) = prog.lock() {
                    st.phase = match phase {
                        "download" => "Descargando…".into(),
                        "verify" => "Comprobando…".into(),
                        "extract" => "Instalando…".into(),
                        _ => "Listo".into(),
                    };
                    st.done = done;
                    st.total = total;
                }
            });
            if let Ok(mut st) = prog.lock() {
                st.active_model = None;
                if let Err(e) = res {
                    st.error = Some(e);
                }
            }
        });
    }
}

impl eframe::App for DictadoUiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.last_status_poll.elapsed() >= Duration::from_secs(2) {
            self.poll_daemon();
        }

        if self.section == Section::Settings {
            if self.mic_meter.is_none() {
                self.mic_meter = LiveMicMeter::start(self.cfg.microphone.as_deref());
            }
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if self.mic_meter.is_some() {
            self.mic_meter = None;
        }

        if self
            .dl_progress
            .lock()
            .map(|p| p.active_model.is_some())
            .unwrap_or(false)
        {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        let is_dark = ctx.style().visuals.dark_mode;
        let sidebar_fill = if is_dark {
            Color32::from_rgb(24, 26, 32)
        } else {
            Color32::from_rgb(246, 247, 250)
        };
        let sep_color = if is_dark {
            Color32::from_rgb(45, 48, 56)
        } else {
            Color32::from_rgb(233, 235, 239)
        };

        egui::SidePanel::left("nav")
            .resizable(false)
            .exact_width(168.0)
            .frame(
                egui::Frame::none()
                    .fill(sidebar_fill)
                    .stroke(Stroke::new(1.0_f32, sep_color))
                    .inner_margin(egui::Margin::symmetric(12.0, 18.0)),
            )
            .show(ctx, |ui| {
                ui.label(RichText::new(APP_NAME).size(16.5).strong());
                ui.add_space(18.0);

                for (sec, label) in [
                    (Section::Home, "Inicio"),
                    (Section::Dictionary, "Diccionario"),
                    (Section::Style, "Estilo"),
                    (Section::Snippets, "Snippets"),
                    (Section::Settings, "Ajustes"),
                ] {
                    let selected = self.section == sec;
                    let text = if selected {
                        RichText::new(label).size(14.0).strong()
                    } else {
                        RichText::new(label).size(14.0)
                    };
                    if ui
                        .add_sized(Vec2::new(144.0, 32.0), egui::SelectableLabel::new(selected, text))
                        .clicked()
                    {
                        self.section = sec;
                        if sec == Section::Home {
                            self.refresh_history();
                        }
                    }
                    ui.add_space(2.0);
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    if self.daemon_status.is_some() {
                        ui.label(
                            RichText::new(format!("● Pulsa {}", self.cfg.talk.label))
                                .color(Color32::from_rgb(38, 152, 92))
                                .small(),
                        );
                    } else if ui.button("Activar dictado").clicked() {
                        launch_daemon_if_needed();
                    }
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(egui::Margin::symmetric(28.0, 22.0)),
            )
            .show(ctx, |ui| {
                if let Some((msg, until)) = self.toast.clone() {
                    if Instant::now() < until {
                        ui.label(
                            RichText::new(msg)
                                .small()
                                .color(Color32::from_rgb(59, 114, 232)),
                        );
                        ui.add_space(6.0);
                    } else {
                        self.toast = None;
                    }
                }

                match self.section {
                    Section::Home => self.render_home(ui, sep_color),
                    Section::Dictionary => self.render_dictionary(ui, sep_color),
                    Section::Style => self.render_style(ui, sep_color),
                    Section::Snippets => self.render_snippets(ui, sep_color),
                    Section::Settings => self.render_settings(ctx, ui, sep_color),
                }
            });
    }
}

impl DictadoUiApp {
    fn render_home(&mut self, ui: &mut egui::Ui, sep: Color32) {
        let saved_min = ((self.total_words as f64) * (1.0 / 38.0 - 1.0 / 130.0)).max(0.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Inicio").size(19.0).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.total_words > 0 {
                    ui.label(
                        RichText::new(format!("{} palabras · ~{:.0} min ahorrados", self.total_words, saved_min))
                            .small()
                            .weak(),
                    );
                }
            });
        });

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 95.0).max(200.0);
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Buscar…")
                    .desired_width(w),
            );
            if resp.changed() {
                self.refresh_history();
            }
            if !self.entries.is_empty() && ui.button("Vaciar").clicked() {
                if let Some(ref h) = self.history {
                    let _ = h.clear();
                    self.refresh_history();
                    self.show_toast("Historial vaciado");
                }
            }
        });

        ui.add_space(10.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            if self.entries.is_empty() {
                ui.add_space(36.0);
                ui.label(
                    RichText::new(format!("Pulsa {} para empezar a dictar.", self.cfg.talk.label))
                        .weak(),
                );
                return;
            }
            let mut to_delete = None;
            let mut to_copy = None;
            for entry in &self.entries {
                thin_divider(ui, sep);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let ts = Local
                        .timestamp_opt(entry.timestamp as i64, 0)
                        .single()
                        .map(|dt| dt.format("%d/%m · %H:%M").to_string())
                        .unwrap_or_default();
                    let dest = entry.destination.as_deref().unwrap_or("");
                    let meta = if dest.is_empty() {
                        ts
                    } else {
                        format!("{ts} · {dest}")
                    };
                    ui.label(RichText::new(meta).small().weak());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("×").on_hover_text("Eliminar").clicked() {
                            to_delete = Some(entry.id);
                        }
                        if ui.small_button("Copiar").clicked() {
                            to_copy = Some(entry.text.clone());
                        }
                    });
                });
                ui.add_space(3.0);
                ui.label(&entry.text);
                ui.add_space(8.0);
            }
            if let Some(txt) = to_copy {
                copy_clipboard(&txt);
                self.show_toast("Copiado");
            }
            if let Some(id) = to_delete {
                if let Some(ref h) = self.history {
                    let _ = h.delete(id);
                }
                self.refresh_history();
            }
        });
    }

    fn render_dictionary(&mut self, ui: &mut egui::Ui, sep: Color32) {
        ui.label(RichText::new("Diccionario").size(19.0).strong());
        ui.add_space(12.0);

        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.new_term)
                    .hint_text("Palabra")
                    .desired_width(210.0),
            );
            ui.add(
                egui::TextEdit::singleline(&mut self.new_alias)
                    .hint_text("Cómo suena (opcional)")
                    .desired_width(220.0),
            );
            if ui.button("Añadir").clicked() && !self.new_term.trim().is_empty() {
                self.dictionary.push(DictionaryEntry {
                    term: self.new_term.trim().to_string(),
                    alias: self.new_alias.trim().to_string(),
                });
                self.new_term.clear();
                self.new_alias.clear();
                let _ = save_dictionary(&self.dictionary);
            }
        });

        ui.add_space(12.0);
        let mut remove_idx = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (idx, item) in self.dictionary.iter().enumerate() {
                thin_divider(ui, sep);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&item.term).strong());
                    if !item.alias.is_empty() {
                        ui.label(RichText::new(format!("← {}", item.alias)).weak());
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("×").on_hover_text("Eliminar").clicked() {
                            remove_idx = Some(idx);
                        }
                    });
                });
                ui.add_space(6.0);
            }
        });
        if let Some(i) = remove_idx {
            self.dictionary.remove(i);
            let _ = save_dictionary(&self.dictionary);
        }
    }

    fn render_style(&mut self, ui: &mut egui::Ui, sep: Color32) {
        ui.label(RichText::new("Estilo").size(19.0).strong());
        ui.add_space(12.0);

        ui.horizontal(|ui| {
            for cat in AppCategory::ALL {
                if ui
                    .selectable_label(self.selected_category == cat, cat.label())
                    .clicked()
                {
                    self.selected_category = cat;
                }
            }
        });
        ui.add_space(10.0);

        let current_style = self.styles.for_category(self.selected_category);
        for st in WritingStyle::ALL {
            let selected = current_style == st;
            thin_divider(ui, sep);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.radio(selected, RichText::new(st.label()).strong()).clicked() {
                    self.styles.set_category(self.selected_category, st);
                    let _ = save_styles(&self.styles);
                }
                ui.label(RichText::new(st.description()).small().weak());
            });
            ui.add_space(3.0);
            ui.label(RichText::new(format!("«{}»", st.preview())).italics().weak());
            ui.add_space(10.0);
        }
    }

    fn render_snippets(&mut self, ui: &mut egui::Ui, sep: Color32) {
        ui.label(RichText::new("Snippets").size(19.0).strong());
        ui.add_space(12.0);

        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.new_trigger)
                    .hint_text("Al decir…")
                    .desired_width(190.0),
            );
            ui.add(
                egui::TextEdit::singleline(&mut self.new_expansion)
                    .hint_text("Escribir…")
                    .desired_width(250.0),
            );
            if ui.button("Añadir").clicked()
                && !self.new_trigger.trim().is_empty()
                && !self.new_expansion.trim().is_empty()
            {
                self.snippets.push(SnippetEntry {
                    trigger: self.new_trigger.trim().to_string(),
                    expansion: self.new_expansion.trim().to_string(),
                });
                self.new_trigger.clear();
                self.new_expansion.clear();
                let _ = save_snippets(&self.snippets);
            }
        });

        ui.add_space(12.0);
        let mut remove_idx = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            if self.snippets.is_empty() {
                ui.add_space(20.0);
                ui.label(RichText::new("Todavía no hay snippets.").weak());
                return;
            }
            for (idx, item) in self.snippets.iter().enumerate() {
                thin_divider(ui, sep);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&item.trigger).strong());
                    ui.label("→");
                    ui.label(&item.expansion);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("×").on_hover_text("Eliminar").clicked() {
                            remove_idx = Some(idx);
                        }
                    });
                });
                ui.add_space(6.0);
            }
        });
        if let Some(i) = remove_idx {
            self.snippets.remove(i);
            let _ = save_snippets(&self.snippets);
        }
    }

    fn render_settings(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, sep: Color32) {
        ui.label(RichText::new("Ajustes").size(19.0).strong());
        ui.add_space(10.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            // Tema
            section_heading(ui, "Tema");
            ui.horizontal(|ui| {
                for (id, label) in [("light", "Claro"), ("dark", "Oscuro"), ("system", "Sistema")] {
                    if ui.radio(self.cfg.theme == id, label).clicked() {
                        self.cfg.theme = id.to_string();
                        apply_theme(ctx, &self.cfg.theme);
                        self.save_cfg_and_notify();
                    }
                }
            });

            ui.add_space(12.0);
            thin_divider(ui, sep);
            ui.add_space(12.0);

            // Voz y corrección
            section_heading(ui, "Transcripción");
            ui.horizontal(|ui| {
                if ui.radio(self.cfg.backend == "local", "En este equipo").clicked() {
                    self.cfg.backend = "local".into();
                    self.save_cfg_and_notify();
                }
                if ui.radio(self.cfg.backend == "api", "Groq").clicked() {
                    self.cfg.backend = "api".into();
                    self.save_cfg_and_notify();
                }
            });
            if self.cfg.backend == "api" {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Clave:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.groq_key_input)
                            .password(true)
                            .desired_width(260.0),
                    );
                    if ui.button("Guardar").clicked() && groq::save_api_key(&self.groq_key_input).is_ok() {
                        self.show_toast("Clave guardada");
                    }
                });
                ui.horizontal(|ui| {
                    if ui.radio(self.cfg.speed_profile == SpeedProfile::Accurate, "Preciso").clicked() {
                        self.cfg.speed_profile = SpeedProfile::Accurate;
                        self.save_cfg_and_notify();
                    }
                    if ui.radio(self.cfg.speed_profile == SpeedProfile::Fast, "Rápido").clicked() {
                        self.cfg.speed_profile = SpeedProfile::Fast;
                        self.save_cfg_and_notify();
                    }
                });
            }

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("Corrección:");
                for m in [CorrectionMode::Off, CorrectionMode::Strict, CorrectionMode::Smart] {
                    if ui.radio(self.cfg.correction_mode == m, m.label()).clicked() {
                        self.cfg.correction_mode = m;
                        self.save_cfg_and_notify();
                    }
                }
            });

            ui.add_space(12.0);
            thin_divider(ui, sep);
            ui.add_space(12.0);

            // Modelos
            section_heading(ui, "Modelos");
            let dl_snapshot = self.dl_progress.lock().unwrap().clone();
            if let Some(ref err) = dl_snapshot.error {
                ui.label(RichText::new(err).small().color(Color32::from_rgb(190, 50, 40)));
            }
            for spec in &CATALOG {
                let installed = is_installed(spec.id);
                let is_active = self.cfg.model.as_deref() == Some(spec.id);
                let is_dl = dl_snapshot.active_model.as_deref() == Some(spec.id);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(spec.name).strong());
                    ui.label(RichText::new(format!("{} MB", spec.installed_mb)).small().weak());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if is_dl {
                            if ui.small_button("Cancelar").clicked() {
                                self.dl_cancel.store(true, Ordering::Relaxed);
                            }
                            let frac = if dl_snapshot.total > 0 {
                                (dl_snapshot.done as f32 / dl_snapshot.total as f32).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .desired_width(120.0)
                                    .text(&dl_snapshot.phase),
                            );
                        } else if installed {
                            if ui.small_button("×").on_hover_text("Eliminar").clicked() {
                                let _ = remove_model(spec.id);
                            }
                            if spec.id != "qwen3.5-0.8b" {
                                if is_active {
                                    ui.label(RichText::new("Activo").small().color(Color32::from_rgb(38, 152, 92)));
                                } else if ui.small_button("Usar").clicked() {
                                    self.cfg.model = Some(spec.id.to_string());
                                    self.save_cfg_and_notify();
                                }
                            } else {
                                ui.label(RichText::new("Instalado").small().color(Color32::from_rgb(38, 152, 92)));
                            }
                        } else if dl_snapshot.active_model.is_none() && ui.small_button("Descargar").clicked() {
                            self.start_download(spec.id);
                        }
                    });
                });
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Memoria:");
                for p in [RamPolicy::Auto, RamPolicy::AlwaysWarm, RamPolicy::MinRam] {
                    if ui.radio(self.cfg.ram_policy == p, p.label()).clicked() {
                        self.cfg.ram_policy = p;
                        self.save_cfg_and_notify();
                    }
                }
            });

            ui.add_space(12.0);
            thin_divider(ui, sep);
            ui.add_space(12.0);

            // Atajos y micrófono
            section_heading(ui, "Atajos y micrófono");
            let learning = self
                .daemon_status
                .as_ref()
                .and_then(|s| s.learning_action.clone());
            ui.horizontal(|ui| {
                ui.label(format!("Dictar: {}", self.cfg.talk.label));
                if learning.as_deref() == Some("talk") {
                    if ui.small_button("Pulsa una tecla…").clicked() {
                        let _ = send_request(&IpcRequest::CancelLearn);
                    }
                } else if ui.small_button("Cambiar").clicked() {
                    let _ = send_request(&IpcRequest::LearnKey { action: "talk".into() });
                }
                ui.add_space(16.0);
                ui.label(format!("Cancelar: {}", self.cfg.cancel.label));
                if learning.as_deref() == Some("cancel") {
                    if ui.small_button("Pulsa una tecla…").clicked() {
                        let _ = send_request(&IpcRequest::CancelLearn);
                    }
                } else if ui.small_button("Cambiar").clicked() {
                    let _ = send_request(&IpcRequest::LearnKey { action: "cancel".into() });
                }
            });

            ui.horizontal(|ui| {
                if ui.radio(self.cfg.mode == "toggle", "Al pulsar").clicked() {
                    self.cfg.mode = "toggle".into();
                    self.save_cfg_and_notify();
                }
                if ui.radio(self.cfg.mode == "hold", "Al mantener").clicked() {
                    self.cfg.mode = "hold".into();
                    self.save_cfg_and_notify();
                }
            });

            if ui.checkbox(&mut self.cfg.auto_paste, "Pegar al terminar").changed() {
                self.save_cfg_and_notify();
            }
            if ui.checkbox(&mut self.autostart, "Abrir al iniciar sesión").changed() {
                let _ = set_autostart(self.autostart);
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Micrófono:");
                let current_label = self
                    .cfg
                    .microphone
                    .as_deref()
                    .and_then(|m| self.mics.iter().find(|(n, _)| n == m).map(|(_, l)| l.as_str()))
                    .unwrap_or("Predeterminado");
                egui::ComboBox::from_id_salt("mic_combo")
                    .selected_text(current_label)
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(self.cfg.microphone.is_none(), "Predeterminado").clicked() {
                            self.cfg.microphone = None;
                            self.mic_meter = LiveMicMeter::start(None);
                            self.save_cfg_and_notify();
                        }
                        for (name, label) in self.mics.clone() {
                            if ui.selectable_label(self.cfg.microphone.as_deref() == Some(&name), &label).clicked() {
                                self.cfg.microphone = Some(name.clone());
                                self.mic_meter = LiveMicMeter::start(Some(&name));
                                self.save_cfg_and_notify();
                            }
                        }
                    });
                if ui.small_button("↻").clicked() {
                    self.mics = list_mic_sources();
                }
            });

            let level = self.mic_meter.as_ref().map(|m| m.current_level()).unwrap_or(0.0);
            ui.add(egui::ProgressBar::new(level).desired_height(5.0).desired_width(260.0));

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label("Conservar historial (días):");
                let mut days = self.cfg.retention_days;
                if ui.add(egui::DragValue::new(&mut days).range(0..=3650)).changed() {
                    self.cfg.retention_days = days;
                    self.save_cfg_and_notify();
                }
            });
        });
    }
}

fn section_heading(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).size(14.5).strong());
    ui.add_space(4.0);
}

fn thin_divider(ui: &mut egui::Ui, color: Color32) {
    let rect = ui.allocate_space(Vec2::new(ui.available_width(), 1.0)).1;
    ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0_f32, color));
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = env::args().collect();
    let initial = if args.iter().any(|a| a == "settings") {
        Section::Settings
    } else {
        Section::Home
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(APP_NAME)
            .with_inner_size([800.0, 560.0])
            .with_min_inner_size([640.0, 440.0]),
        ..Default::default()
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| Ok(Box::new(DictadoUiApp::new(cc, initial)))),
    )
}
