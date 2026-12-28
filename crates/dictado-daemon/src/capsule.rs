use ab_glyph::{Font, FontArc, PxScale, ScaleFont};
use std::collections::VecDeque;
use std::fs;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, PathBuilder, Pixmap,
    Point, RadialGradient, SpreadMode, Stroke, Transform,
};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

// Dimensiones lógicas (dp a 96 DPI); se escalan automáticamente al DPI real (ej. 1.5x en 144 DPI).
const LOGICAL_W: f32 = 680.0;
const LOGICAL_H: f32 = 88.0;
const BODY_H: f32 = 42.0;
const BOTTOM_GAP: f32 = 14.0;
const REC_W: f32 = 192.0;
const DROP_W: f32 = 50.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    #[allow(dead_code)]
    Inserted,
    Pasted,
    Clipboard,
    Neutral,
    Microphone,
    Alert,
}

impl NoticeKind {
    fn defaults(self) -> (&'static str, f32, u8) {
        match self {
            Self::Inserted => ("Escrito", 1.1, 0),
            Self::Neutral => ("Cancelado", 1.3, 0),
            Self::Pasted => ("Pegado", 2.4, 1),
            Self::Clipboard => ("Copiado al portapapeles", 4.5, 2),
            Self::Microphone => ("Revisa el micrófono", 5.5, 3),
            Self::Alert => ("Aviso", 5.5, 3),
        }
    }
}

#[derive(Debug, Clone)]
struct Notice {
    kind: NoticeKind,
    text: String,
    expires_at: Instant,
    priority: u8,
}

#[derive(Default)]
struct SharedScene {
    recording: bool,
    processing: usize,
    levels: Option<Arc<Mutex<VecDeque<f32>>>>,
    notice: Option<Notice>,
    shutdown: bool,
}

#[derive(Clone)]
pub struct CapsuleController {
    state: Arc<(Mutex<SharedScene>, Condvar)>,
}

impl CapsuleController {
    pub fn spawn() -> Self {
        let state = Arc::new((Mutex::new(SharedScene::default()), Condvar::new()));
        let cloned = state.clone();
        thread::spawn(move || {
            if let Err(e) = run_capsule_loop(cloned) {
                dictado_core::paths::append_log("capsule", &format!("error: {e}"));
            }
        });
        Self { state }
    }

    pub fn set_activity(
        &self,
        recording: bool,
        processing: usize,
        levels: Option<Arc<Mutex<VecDeque<f32>>>>,
    ) {
        let (lock, cv) = &*self.state;
        if let Ok(mut st) = lock.lock() {
            st.recording = recording;
            st.processing = processing;
            st.levels = levels;
            cv.notify_all();
        }
    }

    pub fn notify(&self, kind: NoticeKind, custom_text: Option<&str>) {
        let (def_text, dur, prio) = kind.defaults();
        let text = custom_text.unwrap_or(def_text).to_string();
        let (lock, cv) = &*self.state;
        if let Ok(mut st) = lock.lock() {
            let keep_old = st
                .notice
                .as_ref()
                .map(|n| n.expires_at > Instant::now() && n.priority > prio)
                .unwrap_or(false);
            if !keep_old {
                st.notice = Some(Notice {
                    kind,
                    text,
                    expires_at: Instant::now() + Duration::from_secs_f32(dur),
                    priority: prio,
                });
            }
            cv.notify_all();
        }
    }

    pub fn shutdown(&self) {
        let (lock, cv) = &*self.state;
        if let Ok(mut st) = lock.lock() {
            st.shutdown = true;
            cv.notify_all();
        }
    }
}

fn load_system_font() -> Option<FontArc> {
    let candidates = [
        "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/opentype/noto/NotoSans-Regular.ttf",
    ];
    for p in candidates {
        if let Ok(bytes) = fs::read(p) {
            if let Ok(font) = FontArc::try_from_vec(bytes) {
                return Some(font);
            }
        }
    }
    None
}

/// Detecta el factor de escala real de X11 (`Xft.dpi / 96.0`) para pantallas HiDPI (ej. 1.5x o 2.0x).
fn detect_dpi_scale(conn: &RustConnection, root: Window) -> f32 {
    if let Ok(prop) = conn
        .get_property(
            false,
            root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            0,
            4096,
        )
        .and_then(|c| c.reply().map_err(|_| x11rb::errors::ConnectionError::UnknownError))
    {
        let text = String::from_utf8_lossy(&prop.value);
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Xft.dpi:") {
                if let Ok(dpi) = rest.trim().parse::<f32>() {
                    if (72.0..=384.0).contains(&dpi) {
                        return (dpi / 96.0).clamp(1.0, 2.5);
                    }
                }
            }
        }
    }
    1.0
}

fn find_argb_visual(screen: &Screen) -> Option<(u8, Visualid)> {
    for depth in &screen.allowed_depths {
        if depth.depth == 32 {
            for v in &depth.visuals {
                if v.class == VisualClass::TRUE_COLOR {
                    return Some((32, v.visual_id));
                }
            }
        }
    }
    None
}

fn workarea(conn: &RustConnection, root: Window, screen: &Screen) -> (i16, i16, u16, u16) {
    if let Ok(atom_c) = conn.intern_atom(false, b"_NET_WORKAREA") {
        if let Ok(atom_r) = atom_c.reply() {
            if let Ok(prop_c) =
                conn.get_property(false, root, atom_r.atom, AtomEnum::CARDINAL, 0, 4)
            {
                if let Ok(prop) = prop_c.reply() {
                    if let Some(mut it) = prop.value32() {
                        if let (Some(x), Some(y), Some(w), Some(h)) =
                            (it.next(), it.next(), it.next(), it.next())
                        {
                            if w > 200 && h > 200 {
                                return (x as i16, y as i16, w as u16, h as u16);
                            }
                        }
                    }
                }
            }
        }
    }
    (0, 0, screen.width_in_pixels, screen.height_in_pixels)
}

fn run_capsule_loop(state: Arc<(Mutex<SharedScene>, Condvar)>) -> Result<(), String> {
    let (conn, screen_num) = RustConnection::connect(None).map_err(|e| e.to_string())?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;

    let scale = detect_dpi_scale(&conn, root);
    let win_w = (LOGICAL_W * scale).round() as u16;
    let win_h = (LOGICAL_H * scale).round() as u16;

    let (depth, visual) = find_argb_visual(screen).unwrap_or((screen.root_depth, screen.root_visual));
    let colormap = conn.generate_id().map_err(|e| e.to_string())?;
    conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual)
        .map_err(|e| e.to_string())?;

    let win = conn.generate_id().map_err(|e| e.to_string())?;
    let (wx, wy, ww, wh) = workarea(&conn, root, screen);
    let pos_x = wx + (ww as i16 - win_w as i16) / 2;
    let pos_y = wy + wh as i16 - win_h as i16;

    let aux = CreateWindowAux::new()
        .background_pixel(0)
        .border_pixel(0)
        .override_redirect(1)
        .colormap(colormap);

    conn.create_window(
        depth,
        win,
        root,
        pos_x,
        pos_y,
        win_w,
        win_h,
        0,
        WindowClass::INPUT_OUTPUT,
        visual,
        &aux,
    )
    .map_err(|e| e.to_string())?;

    // Transparente al ratón (XShape input region vacía)
    let _ = conn.shape_rectangles(
        shape::SO::SET,
        shape::SK::INPUT,
        ClipOrdering::UNSORTED,
        win,
        0,
        0,
        &[],
    );

    let gc = conn.generate_id().map_err(|e| e.to_string())?;
    conn.create_gc(gc, win, &CreateGCAux::new())
        .map_err(|e| e.to_string())?;
    let _ = conn.flush();

    let font = load_system_font();
    let mut pixmap = Pixmap::new(win_w as u32, win_h as u32).ok_or("Pixmap alloc")?;
    let mut bgra_buf = vec![0u8; (win_w as usize) * (win_h as usize) * 4];

    let mut mapped = false;
    let mut left_w = 0.0f32;
    let mut right_w = 0.0f32;
    let mut opacity = 0.0f32;
    let mut level_smooth = 0.0f32;
    let mut anim_t = 0.0f32;
    let mut last_tick = Instant::now();

    // Envolvente espacial suavizada de 48 puntos (se actualiza de forma continua sin saltos)
    const WAVE_PTS: usize = 48;
    let mut env_smooth = [0.0f32; WAVE_PTS];

    loop {
        let (recording, processing, levels_arc, notice, shutdown) = {
            let (lock, cv) = &*state;
            let mut st = lock.lock().unwrap();
            if let Some(ref n) = st.notice {
                if Instant::now() >= n.expires_at {
                    st.notice = None;
                }
            }
            let active = st.recording || st.processing > 0 || st.notice.is_some();
            if !active && !mapped && !st.shutdown {
                st = cv.wait(st).unwrap();
                last_tick = Instant::now();
            }
            (
                st.recording,
                st.processing,
                st.levels.clone(),
                st.notice.clone(),
                st.shutdown,
            )
        };

        if shutdown {
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
            return Ok(());
        }

        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f32().clamp(0.004, 0.05);
        last_tick = now;
        anim_t += dt;

        let active = recording || processing > 0 || notice.is_some();
        let left_target = if recording { REC_W } else { 0.0 };
        let right_target = if let Some(ref n) = notice {
            let tw = measure_text(font.as_ref(), &n.text, 14.0);
            let extra = if matches!(n.kind, NoticeKind::Clipboard | NoticeKind::Pasted) {
                measure_text(font.as_ref(), "Ctrl+V", 12.0) + 32.0
            } else {
                0.0
            };
            52.0 + tw + 24.0 + extra
        } else if processing > 0 {
            if recording {
                DROP_W
            } else {
                let lbl = if processing > 1 {
                    format!("Transcribiendo · {processing}")
                } else {
                    "Transcribiendo".to_string()
                };
                DROP_W + measure_text(font.as_ref(), &lbl, 14.0) + 22.0
            }
        } else {
            0.0
        };

        let (lt, rt) = if active {
            (left_target, right_target)
        } else {
            (left_w, right_w)
        };

        let k_size = 1.0 - (-dt / 0.075).exp();
        let k_op = 1.0 - (-dt / 0.07).exp();
        left_w += (lt - left_w) * k_size;
        right_w += (rt - right_w) * k_size;
        opacity += ((if active { 1.0 } else { 0.0 }) - opacity) * k_op;

        let recent_levels: Vec<f32> = levels_arc
            .as_ref()
            .and_then(|arc| arc.lock().ok().map(|q| q.iter().copied().collect()))
            .unwrap_or_default();
        let cur_lvl = recent_levels.last().copied().unwrap_or(0.0);
        // Ataque rápido al hablar, caída suave al callar
        let k_lvl = if cur_lvl > level_smooth {
            1.0 - (-dt / 0.025).exp()
        } else {
            1.0 - (-dt / 0.09).exp()
        };
        level_smooth += (cur_lvl - level_smooth) * k_lvl;

        // Actualizar envolvente espacial de la onda suavemente (sin saltos discretos)
        let hist_len = recent_levels.len();
        let k_env = 1.0 - (-dt / 0.045).exp();
        for (i, slot) in env_smooth.iter_mut().enumerate() {
            let target_env = if hist_len > 0 {
                // Mapear los últimos ~45 bloques (0.9 s) a lo largo de la onda (lo más reciente a la derecha)
                let window_samples = 45.0f32;
                let frac = i as f32 / (WAVE_PTS - 1) as f32;
                let offset_from_end = (1.0 - frac) * window_samples;
                let pos = (hist_len as f32 - 1.0) - offset_from_end;
                if pos >= 0.0 {
                    let idx0 = (pos.floor() as usize).min(hist_len - 1);
                    let idx1 = (idx0 + 1).min(hist_len - 1);
                    let t_lerp = pos - pos.floor();
                    let raw = recent_levels[idx0] * (1.0 - t_lerp) + recent_levels[idx1] * t_lerp;
                    // Realce perceptivo para voz normal
                    raw.powf(0.85)
                } else {
                    level_smooth * frac * 0.4
                }
            } else {
                0.0
            };
            *slot += (target_env - *slot) * k_env;
        }

        if active && !mapped {
            let (wx, wy, ww, wh) = workarea(&conn, root, screen);
            let px = wx + (ww as i16 - win_w as i16) / 2;
            let py = wy + wh as i16 - win_h as i16;
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(px as i32)
                    .y(py as i32)
                    .stack_mode(StackMode::ABOVE),
            );
            let _ = conn.map_window(win);
            mapped = true;
        }

        if !active && opacity <= 0.01 {
            if mapped {
                let _ = conn.unmap_window(win);
                let _ = conn.flush();
                mapped = false;
                left_w = 0.0;
                right_w = 0.0;
                opacity = 0.0;
                env_smooth = [0.0; WAVE_PTS];
            }
            continue;
        }

        // Render frame HiDPI
        pixmap.fill(Color::TRANSPARENT);
        draw_capsule(
            &mut pixmap,
            scale,
            font.as_ref(),
            left_w,
            right_w,
            opacity,
            anim_t,
            level_smooth,
            &env_smooth,
            processing,
            notice.as_ref(),
        );

        // Premultiplied RGBA -> BGRA para X11 32-bit TrueColor (little-endian)
        let src = pixmap.data();
        for (s, d) in src.chunks_exact(4).zip(bgra_buf.chunks_exact_mut(4)) {
            d[0] = s[2]; // B
            d[1] = s[1]; // G
            d[2] = s[0]; // R
            d[3] = s[3]; // A
        }

        // Enviar por bandas horizontales (máx. ~65 KB/banda) para no superar nunca el límite de request X11 en HiDPI
        let stride = (win_w as usize) * 4;
        let band_h = 16usize;
        let mut y = 0usize;
        while y < win_h as usize {
            let h = band_h.min(win_h as usize - y);
            let slice = &bgra_buf[y * stride..(y + h) * stride];
            if let Err(e) = conn.put_image(
                ImageFormat::Z_PIXMAP,
                win,
                gc,
                win_w,
                h as u16,
                0,
                y as i16,
                0,
                depth,
                slice,
            ) {
                dictado_core::paths::append_log("capsule", &format!("put_image error: {e}"));
                break;
            }
            y += h;
        }
        let _ = conn.flush();

        while let Ok(Some(_)) = conn.poll_for_event() {}

        thread::sleep(Duration::from_millis(16));
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_capsule(
    pixmap: &mut Pixmap,
    scale: f32,
    font: Option<&FontArc>,
    left_w: f32,
    right_w: f32,
    opacity: f32,
    t: f32,
    level: f32,
    env_smooth: &[f32],
    processing: usize,
    notice: Option<&Notice>,
) {
    let ts = Transform::from_scale(scale, scale);
    let width = (left_w + right_w).max(BODY_H).min(LOGICAL_W - 24.0);
    let x0 = (LOGICAL_W - width) * 0.5;
    let rise = (1.0 - opacity) * 5.0;
    let y0 = LOGICAL_H - BOTTOM_GAP - BODY_H + rise;
    let r = BODY_H * 0.5;

    // 1. Sombra multicapa suave
    for i in (1..=6).rev() {
        let fi = i as f32;
        if let Some(p) = rounded_rect_path(
            x0 - fi,
            y0 - fi + 3.0,
            width + 2.0 * fi,
            BODY_H + 2.0 * fi,
            r + fi,
        ) {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba(0.02, 0.03, 0.07, 0.038 * opacity).unwrap());
            paint.anti_alias = true;
            pixmap.fill_path(&p, &paint, FillRule::Winding, ts, None);
        }
    }

    // 2. Cuerpo grafito con degradado vertical
    if let Some(body) = rounded_rect_path(x0, y0, width, BODY_H, r) {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        if let Some(sh) = LinearGradient::new(
            Point::from_xy(0.0, y0),
            Point::from_xy(0.0, y0 + BODY_H),
            vec![
                GradientStop::new(0.0, Color::from_rgba(0.153, 0.165, 0.196, opacity).unwrap()),
                GradientStop::new(0.5, Color::from_rgba(0.106, 0.114, 0.141, opacity).unwrap()),
                GradientStop::new(1.0, Color::from_rgba(0.078, 0.086, 0.106, opacity).unwrap()),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            paint.shader = sh;
        }
        pixmap.fill_path(&body, &paint, FillRule::Winding, ts, None);

        // Borde sutil especular
        let mut stroke_paint = Paint::default();
        stroke_paint.anti_alias = true;
        stroke_paint.set_color(Color::from_rgba(1.0, 1.0, 1.0, 0.095 * opacity).unwrap());
        let stroke = Stroke {
            width: 1.0,
            ..Stroke::default()
        };
        pixmap.stroke_path(&body, &stroke_paint, &stroke, ts, None);
    }

    let cy = y0 + BODY_H * 0.5;

    // 3. Onda reactiva continua + punto de grabación
    if left_w > 12.0 {
        let presence = (left_w / REC_W).clamp(0.0, 1.0);
        let dot_x = x0 + left_w - 20.0;
        let x_start = x0 + 18.0;
        let x_end = dot_x - 15.0;
        if x_end > x_start + 8.0 && env_smooth.len() >= 4 {
            let count = env_smooth.len();
            let span = x_end - x_start;
            let max_amp = 15.0 * presence.powf(1.2);

            // Onda secundaria sutil de fondo (profundidad)
            let mut pb_back = PathBuilder::new();
            let mut pts_back = Vec::with_capacity(count);
            for (i, &env) in env_smooth.iter().enumerate() {
                let f = i as f32 / (count - 1) as f32;
                let taper = (std::f32::consts::PI * f).sin().max(0.0).powf(0.8);
                let carrier = (f * 11.0 + t * 5.2 + 1.2).sin() * 0.7
                    + (f * 19.0 - t * 3.1).sin() * 0.3;
                let energy = 0.09 + env * 0.72;
                let y = cy + max_amp * energy * carrier * taper;
                pts_back.push((x_start + span * f, y));
            }
            trace_smooth_curve(&mut pb_back, &pts_back);
            if let Some(path_back) = pb_back.finish() {
                let mut p_back = Paint::default();
                p_back.anti_alias = true;
                p_back.set_color(
                    Color::from_rgba(0.357, 0.553, 0.961, 0.32 * opacity * presence).unwrap(),
                );
                let st_back = Stroke {
                    width: 1.6,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Stroke::default()
                };
                pixmap.stroke_path(&path_back, &p_back, &st_back, ts, None);
            }

            // Onda principal brillante
            let mut pb = PathBuilder::new();
            let mut pts = Vec::with_capacity(count);
            for (i, &env) in env_smooth.iter().enumerate() {
                let f = i as f32 / (count - 1) as f32;
                let taper = (std::f32::consts::PI * f).sin().max(0.0).powf(0.75);
                let carrier = (f * 14.0 - t * 7.6).sin() * 0.75
                    + (f * 23.0 + t * 4.8).sin() * 0.25;
                let energy = 0.12 + env * 0.96;
                let y = cy + max_amp * energy * carrier * taper;
                pts.push((x_start + span * f, y));
            }
            trace_smooth_curve(&mut pb, &pts);
            if let Some(path) = pb.finish() {
                // Halo suave
                let mut glow_paint = Paint::default();
                glow_paint.anti_alias = true;
                glow_paint.set_color(
                    Color::from_rgba(0.42, 0.62, 1.0, 0.26 * opacity * presence).unwrap(),
                );
                let glow_stroke = Stroke {
                    width: 4.8,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Stroke::default()
                };
                pixmap.stroke_path(&path, &glow_paint, &glow_stroke, ts, None);

                // Trazo nítido principal
                let mut paint = Paint::default();
                paint.anti_alias = true;
                if let Some(sh) = LinearGradient::new(
                    Point::from_xy(x_start, 0.0),
                    Point::from_xy(x_end, 0.0),
                    vec![
                        GradientStop::new(0.0, Color::from_rgba(0.357, 0.553, 0.961, 0.45 * opacity).unwrap()),
                        GradientStop::new(0.16, Color::from_rgba(0.38, 0.58, 0.98, opacity).unwrap()),
                        GradientStop::new(0.78, Color::from_rgba(0.58, 0.75, 1.0, opacity).unwrap()),
                        GradientStop::new(1.0, Color::from_rgba(0.58, 0.75, 1.0, 0.35 * opacity).unwrap()),
                    ],
                    SpreadMode::Pad,
                    Transform::identity(),
                ) {
                    paint.shader = sh;
                }
                let stroke = Stroke {
                    width: 2.3,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Stroke::default()
                };
                pixmap.stroke_path(&path, &paint, &stroke, ts, None);
            }
        }

        // Punto de grabación pulsante
        let fade = ((left_w - 60.0) / 50.0).clamp(0.0, 1.0) * opacity;
        if fade > 0.02 {
            let pulse = 0.5 + 0.5 * (t * 4.2).sin();
            let rad = 3.7 + 0.5 * pulse + 1.2 * level;
            if let Some(glow_p) = PathBuilder::from_circle(dot_x, cy, rad + 8.0) {
                let mut paint = Paint::default();
                paint.anti_alias = true;
                if let Some(sh) = RadialGradient::new(
                    Point::from_xy(dot_x, cy),
                    Point::from_xy(dot_x, cy),
                    rad + 8.0,
                    vec![
                        GradientStop::new(0.0, Color::from_rgba(0.357, 0.553, 0.961, (0.45 + 0.25 * pulse) * fade).unwrap()),
                        GradientStop::new(1.0, Color::from_rgba(0.357, 0.553, 0.961, 0.0).unwrap()),
                    ],
                    SpreadMode::Pad,
                    Transform::identity(),
                ) {
                    paint.shader = sh;
                }
                pixmap.fill_path(&glow_p, &paint, FillRule::Winding, ts, None);
            }
            if let Some(dot_p) = PathBuilder::from_circle(dot_x, cy, rad) {
                let mut paint = Paint::default();
                paint.anti_alias = true;
                paint.set_color(Color::from_rgba(0.55, 0.72, 1.0, fade).unwrap());
                pixmap.fill_path(&dot_p, &paint, FillRule::Winding, ts, None);
            }
        }
    }

    // Separador si hay izquierda y derecha
    if left_w > 40.0 && right_w > 12.0 {
        let mut pb = PathBuilder::new();
        pb.move_to(x0 + left_w, y0 + 9.0);
        pb.line_to(x0 + left_w, y0 + BODY_H - 9.0);
        if let Some(p) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba(1.0, 1.0, 1.0, 0.17 * opacity).unwrap());
            pixmap.stroke_path(
                &p,
                &paint,
                &Stroke {
                    width: 1.0,
                    ..Stroke::default()
                },
                ts,
                None,
            );
        }
    }

    // 4. Sección derecha: aviso o gota de transcripción
    if right_w > 10.0 {
        let rx = x0 + left_w;
        if let Some(n) = notice {
            let icon_cx = rx + 26.0;
            draw_notice_badge(pixmap, ts, n.kind, icon_cx, cy, opacity);
            draw_text(
                pixmap,
                scale,
                font,
                &n.text,
                rx + 46.0,
                cy,
                14.0,
                [241, 243, 248],
                opacity,
            );
            if matches!(n.kind, NoticeKind::Clipboard | NoticeKind::Pasted) {
                let tw = measure_text(font, &n.text, 14.0);
                let kx = rx + 46.0 + tw + 14.0;
                let kw = measure_text(font, "Ctrl+V", 12.0) + 14.0;
                if let Some(pill) = rounded_rect_path(kx, cy - 11.0, kw, 22.0, 5.0) {
                    let mut p = Paint::default();
                    p.anti_alias = true;
                    p.set_color(Color::from_rgba(1.0, 1.0, 1.0, 0.10 * opacity).unwrap());
                    pixmap.fill_path(&pill, &p, FillRule::Winding, ts, None);
                    p.set_color(Color::from_rgba(1.0, 1.0, 1.0, 0.24 * opacity).unwrap());
                    pixmap.stroke_path(
                        &pill,
                        &p,
                        &Stroke {
                            width: 1.0,
                            ..Stroke::default()
                        },
                        ts,
                        None,
                    );
                }
                draw_text(
                    pixmap,
                    scale,
                    font,
                    "Ctrl+V",
                    kx + 7.0,
                    cy,
                    12.0,
                    [241, 243, 248],
                    0.9 * opacity,
                );
            }
        } else if processing > 0 {
            let cx = rx + (right_w * 0.5).min(26.0);
            let sc = (right_w / DROP_W).clamp(0.0, 1.0);
            let wobble = 1.0 + 0.045 * (t * 3.4).sin();
            draw_drop(pixmap, ts, cx, cy, 19.0 * sc * wobble, opacity);
            if right_w > DROP_W + 8.0 {
                let lbl = if processing > 1 {
                    format!("Transcribiendo · {processing}")
                } else {
                    "Transcribiendo".to_string()
                };
                let ta = opacity * ((right_w - DROP_W) / 40.0).clamp(0.0, 1.0);
                draw_text(pixmap, scale, font, &lbl, rx + 50.0, cy, 14.0, [241, 243, 248], ta);
            }
        }
    }
}

fn trace_smooth_curve(pb: &mut PathBuilder, pts: &[(f32, f32)]) {
    if pts.len() < 2 {
        return;
    }
    pb.move_to(pts[0].0, pts[0].1);
    for i in 1..pts.len() - 1 {
        let mx = (pts[i].0 + pts[i + 1].0) * 0.5;
        let my = (pts[i].1 + pts[i + 1].1) * 0.5;
        pb.quad_to(pts[i].0, pts[i].1, mx, my);
    }
    let last = pts[pts.len() - 1];
    pb.line_to(last.0, last.1);
}

fn draw_drop(pixmap: &mut Pixmap, ts: Transform, cx: f32, cy: f32, size: f32, opacity: f32) {
    if size < 2.0 {
        return;
    }
    let r = size * 0.34;
    let top = cy - size * 0.5;
    let base = cy + size * 0.5 - r;
    let mut pb = PathBuilder::new();
    pb.move_to(cx, top);
    pb.cubic_to(cx + r * 0.35, top + size * 0.22, cx + r, base - r * 0.62, cx + r, base);
    pb.cubic_to(cx + r, base + r * 0.55, cx + r * 0.55, base + r, cx, base + r);
    pb.cubic_to(cx - r * 0.55, base + r, cx - r, base + r * 0.55, cx - r, base);
    pb.cubic_to(cx - r, base - r * 0.62, cx - r * 0.35, top + size * 0.22, cx, top);
    pb.close();
    if let Some(p) = pb.finish() {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        if let Some(sh) = LinearGradient::new(
            Point::from_xy(0.0, cy - size * 0.5),
            Point::from_xy(0.0, cy + size * 0.5),
            vec![
                GradientStop::new(0.0, Color::from_rgba(0.494, 0.667, 1.0, opacity).unwrap()),
                GradientStop::new(1.0, Color::from_rgba(0.263, 0.451, 0.886, opacity).unwrap()),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            paint.shader = sh;
        }
        pixmap.fill_path(&p, &paint, FillRule::Winding, ts, None);
    }
}

fn draw_notice_badge(
    pixmap: &mut Pixmap,
    ts: Transform,
    kind: NoticeKind,
    cx: f32,
    cy: f32,
    opacity: f32,
) {
    let color = match kind {
        NoticeKind::Inserted | NoticeKind::Pasted => Color::from_rgba(0.357, 0.553, 0.961, opacity).unwrap(),
        NoticeKind::Clipboard => Color::from_rgba(0.961, 0.694, 0.204, opacity).unwrap(),
        NoticeKind::Microphone | NoticeKind::Alert => Color::from_rgba(0.957, 0.447, 0.341, opacity).unwrap(),
        NoticeKind::Neutral => Color::from_rgba(0.655, 0.682, 0.733, opacity).unwrap(),
    };
    if let Some(circle) = PathBuilder::from_circle(cx, cy, 9.5) {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color(color);
        pixmap.fill_path(&circle, &paint, FillRule::Winding, ts, None);
    }
    let mut pb = PathBuilder::new();
    match kind {
        NoticeKind::Inserted | NoticeKind::Pasted => {
            pb.move_to(cx - 4.0, cy + 0.5);
            pb.line_to(cx - 1.0, cy + 3.5);
            pb.line_to(cx + 4.5, cy - 3.0);
        }
        NoticeKind::Neutral => {
            pb.move_to(cx - 4.0, cy);
            pb.line_to(cx + 4.0, cy);
        }
        _ => {
            pb.move_to(cx, cy - 4.0);
            pb.line_to(cx, cy + 1.5);
        }
    }
    if let Some(p) = pb.finish() {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color(Color::from_rgba(1.0, 1.0, 1.0, opacity).unwrap());
        let stroke = Stroke {
            width: 2.0,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&p, &paint, &stroke, ts, None);
    }
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w * 0.5).min(h * 0.5);
    let k = r * 0.55228475;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn measure_text(font: Option<&FontArc>, text: &str, size: f32) -> f32 {
    let Some(font) = font else {
        return text.chars().count() as f32 * size * 0.55;
    };
    let scaled = font.as_scaled(PxScale::from(size));
    let mut w = 0.0f32;
    let mut prev = None;
    for ch in text.chars() {
        let gid = scaled.glyph_id(ch);
        if let Some(p) = prev {
            w += scaled.kern(p, gid);
        }
        w += scaled.h_advance(gid);
        prev = Some(gid);
    }
    w
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    pixmap: &mut Pixmap,
    scale: f32,
    font: Option<&FontArc>,
    text: &str,
    x: f32,
    cy: f32,
    size: f32,
    rgb: [u8; 3],
    alpha: f32,
) {
    let Some(font) = font else {
        return;
    };
    let px_size = size * scale;
    let scaled = font.as_scaled(PxScale::from(px_size));
    let baseline = cy * scale + (scaled.ascent() + scaled.descent()) * 0.5;
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let data = pixmap.data_mut();

    let mut pen_x = x * scale;
    let mut prev = None;
    for ch in text.chars() {
        let gid = scaled.glyph_id(ch);
        if let Some(p) = prev {
            pen_x += scaled.kern(p, gid);
        }
        let glyph = gid.with_scale_and_position(
            PxScale::from(px_size),
            ab_glyph::point(pen_x, baseline),
        );
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, cov| {
                let px = bounds.min.x as i32 + gx as i32;
                let py = bounds.min.y as i32 + gy as i32;
                if px < 0 || py < 0 || px >= pw || py >= ph {
                    return;
                }
                let a = (cov * alpha).clamp(0.0, 1.0);
                if a <= 0.002 {
                    return;
                }
                let idx = ((py * pw + px) * 4) as usize;
                let inv = 1.0 - a;
                data[idx] = ((rgb[0] as f32 * a) + data[idx] as f32 * inv).min(255.0) as u8;
                data[idx + 1] =
                    ((rgb[1] as f32 * a) + data[idx + 1] as f32 * inv).min(255.0) as u8;
                data[idx + 2] =
                    ((rgb[2] as f32 * a) + data[idx + 2] as f32 * inv).min(255.0) as u8;
                data[idx + 3] = ((255.0 * a) + data[idx + 3] as f32 * inv).min(255.0) as u8;
            });
        }
        pen_x += scaled.h_advance(gid);
        prev = Some(gid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_capsule_preview_hidpi() {
        let scale = 1.5f32;
        let w = (LOGICAL_W * scale).round() as u32;
        let h = (LOGICAL_H * scale).round() as u32;
        let mut pixmap = Pixmap::new(w, h).unwrap();
        let font = load_system_font();
        let mut env = [0.0f32; 48];
        for (i, v) in env.iter_mut().enumerate() {
            let f = i as f32 / 47.0;
            *v = (0.25 + 0.65 * (f * 6.0).sin().abs()).min(1.0);
        }
        draw_capsule(
            &mut pixmap,
            scale,
            font.as_ref(),
            REC_W,
            0.0,
            1.0,
            1.2,
            0.65,
            &env,
            0,
            None,
        );
        pixmap.save_png("/tmp/capsule_check.png").unwrap();
        assert!(std::path::Path::new("/tmp/capsule_check.png").exists());
    }
}
