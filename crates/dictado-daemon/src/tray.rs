use ksni::blocking::TrayMethods;
use std::env;
use std::process::Command;
use std::sync::mpsc::Sender;

#[derive(Debug, Clone)]
pub enum TrayAction {
    OpenUi(Option<&'static str>),
    ToggleDictation,
    UnloadWorker,
    Quit,
}

pub struct DictadoTray {
    tx: Sender<TrayAction>,
    icon_data: Vec<u8>,
}

impl ksni::Tray for DictadoTray {
    fn id(&self) -> String {
        "dictado-local".into()
    }

    fn title(&self) -> String {
        "Dictado local".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![ksni::Icon {
            width: 32,
            height: 32,
            data: self.icon_data.clone(),
        }]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.tx.send(TrayAction::OpenUi(None));
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        vec![
            StandardItem {
                label: "Abrir Dictado local".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayAction::OpenUi(None));
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Ajustes".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayAction::OpenUi(Some("settings")));
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Dictar / Detener".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayAction::ToggleDictation);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Liberar RAM del modelo".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayAction::UnloadWorker);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Salir".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayAction::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Dibuja un icono ARGB32 32×32 (gota azul brillante sobre círculo oscuro).
fn build_tray_icon_argb32() -> Vec<u8> {
    let mut data = vec![0u8; 32 * 32 * 4];
    for y in 0..32 {
        for x in 0..32 {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * 32 + x) * 4;
            if dist <= 14.5 {
                let alpha = ((14.5 - dist).clamp(0.0, 1.0) * 255.0) as u8;
                // Gota interior aproximada
                let in_drop = (dx * dx + (dy - 2.5) * (dy - 2.5)) <= 28.0
                    || (dy >= -9.0 && dy <= 2.5 && dx.abs() <= (dy + 9.0) * 0.45);
                if in_drop {
                    // ARGB big-endian según especificación StatusNotifierItem
                    data[idx] = alpha;
                    data[idx + 1] = 126; // R
                    data[idx + 2] = 170; // G
                    data[idx + 3] = 255; // B
                } else {
                    data[idx] = alpha;
                    data[idx + 1] = 28;
                    data[idx + 2] = 32;
                    data[idx + 3] = 42;
                }
            }
        }
    }
    data
}

pub fn spawn_tray(tx: Sender<TrayAction>) -> Option<ksni::blocking::Handle<DictadoTray>> {
    let tray = DictadoTray {
        tx,
        icon_data: build_tray_icon_argb32(),
    };
    tray.spawn().ok()
}

pub fn launch_ui(section: Option<&str>) {
    let ui_bin = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("dictado-ui")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| std::path::PathBuf::from("dictado-ui"));
    let mut cmd = Command::new(ui_bin);
    if let Some(sec) = section {
        cmd.arg("--section").arg(sec);
    }
    let _ = cmd.spawn();
}
