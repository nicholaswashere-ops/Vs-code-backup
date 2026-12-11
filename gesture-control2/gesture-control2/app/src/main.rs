//! Webcam Gesture Control for Windows.
//! Swipe your hand in the air in front of the camera; the app detects the
//! direction from motion and presses the key you choose for it.

#![windows_subsystem = "windows"] // no console window

use eframe::egui;
use nokhwa::pixel_format::RgbFormat;
use nokhwa::utils::{CameraIndex, RequestedFormat, RequestedFormatType};
use nokhwa::Camera;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::keybd_event;

const W: usize = 64; // motion grid size
const H: usize = 48;
const GESTURES: [&str; 4] = ["UP", "DOWN", "LEFT", "RIGHT"];

struct Action {
    name: &'static str,
    vk: u8,
    extended: bool,
}

const ACTIONS: [Action; 13] = [
    Action { name: "Do nothing", vk: 0, extended: false },
    Action { name: "Volume up", vk: 0xAF, extended: false },
    Action { name: "Volume down", vk: 0xAE, extended: false },
    Action { name: "Mute", vk: 0xAD, extended: false },
    Action { name: "Play / pause", vk: 0xB3, extended: false },
    Action { name: "Next track", vk: 0xB0, extended: false },
    Action { name: "Previous track", vk: 0xB1, extended: false },
    Action { name: "Arrow left", vk: 0x25, extended: true },
    Action { name: "Arrow right", vk: 0x27, extended: true },
    Action { name: "Arrow up", vk: 0x26, extended: true },
    Action { name: "Arrow down", vk: 0x28, extended: true },
    Action { name: "Page up", vk: 0x21, extended: true },
    Action { name: "Page down", vk: 0x22, extended: true },
];

fn press(a: &Action) {
    if a.vk == 0 {
        return;
    }
    let flags: u32 = if a.extended { 0x1 } else { 0 }; // KEYEVENTF_EXTENDEDKEY
    unsafe {
        keybd_event(a.vk, 0, flags, 0);
        keybd_event(a.vk, 0, flags | 0x2, 0); // KEYEVENTF_KEYUP
    }
}

enum Msg {
    Status(String),
    Frame(Vec<u8>),
    Gesture(&'static str),
}

/// Shared settings the UI changes and the camera thread reads.
struct Settings {
    distance_milli: AtomicU32, // swipe distance as a fraction of the frame x 1000
    swap_lr: AtomicBool,
}

/// RGB frame -> 64x48 grayscale grid.
fn shrink(raw: &[u8], w: usize, h: usize) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || raw.len() < w * h * 3 {
        return None;
    }
    let mut sum = vec![0u32; W * H];
    let mut cnt = vec![0u32; W * H];
    for y in (0..h).step_by(2) {
        let gy = y * H / h;
        for x in (0..w).step_by(2) {
            let i = (y * w + x) * 3;
            let g = (raw[i] as u32 * 30 + raw[i + 1] as u32 * 59 + raw[i + 2] as u32 * 11) / 100;
            let k = gy * W + x * W / w;
            sum[k] += g;
            cnt[k] += 1;
        }
    }
    Some(sum.iter().zip(&cnt).map(|(s, c)| if *c == 0 { 0 } else { (s / c) as u8 }).collect())
}

/// Follows the centre of motion between frames and turns a quick sweep into a swipe.
struct Tracker {
    prev: Option<Vec<u8>>,
    track: Vec<(Instant, f32, f32)>,
    last_motion: Instant,
    cooldown_until: Instant,
}

impl Tracker {
    fn new() -> Self {
        let now = Instant::now();
        Tracker { prev: None, track: Vec::new(), last_motion: now, cooldown_until: now }
    }

    fn step(&mut self, img: &[u8], dist: f32) -> Option<&'static str> {
        let now = Instant::now();
        let mut result = None;
        if let Some(prev) = &self.prev {
            let (mut n, mut sx, mut sy) = (0u32, 0u32, 0u32);
            for y in 0..H {
                for x in 0..W {
                    let i = y * W + x;
                    if (img[i] as i16 - prev[i] as i16).abs() > 25 {
                        n += 1;
                        sx += x as u32;
                        sy += y as u32;
                    }
                }
            }
            if n as usize > W * H / 30 && now >= self.cooldown_until {
                let cx = sx as f32 / n as f32 / W as f32;
                let cy = sy as f32 / n as f32 / H as f32;
                self.track.push((now, cx, cy));
                self.last_motion = now;
            } else if !self.track.is_empty()
                && now.duration_since(self.last_motion) > Duration::from_millis(150)
            {
                result = self.evaluate(dist);
                self.track.clear();
                if result.is_some() {
                    self.cooldown_until = now + Duration::from_millis(800);
                }
            }
            // Long continuous movement (walking past, shifting in your seat) isn't a swipe.
            if let Some(&(t0, _, _)) = self.track.first() {
                if now.duration_since(t0) > Duration::from_millis(1500) {
                    self.track.clear();
                }
            }
        }
        self.prev = Some(img.to_vec());
        result
    }

    fn evaluate(&self, dist: f32) -> Option<&'static str> {
        if self.track.len() < 3 {
            return None;
        }
        let (_, x0, y0) = self.track[0];
        let (_, x1, y1) = *self.track.last().unwrap();
        let (dx, dy) = (x1 - x0, y1 - y0);
        if dx.abs() < dist && dy.abs() < dist {
            return None;
        }
        // The camera sees you mirrored: motion to the image's right is your left.
        Some(if dx.abs() > dy.abs() {
            if dx > 0.0 { "LEFT" } else { "RIGHT" }
        } else if dy < 0.0 {
            "UP"
        } else {
            "DOWN"
        })
    }
}

fn camera_thread(tx: Sender<Msg>, ctx: egui::Context, settings: Arc<Settings>) {
    let send = |m: Msg| {
        let ok = tx.send(m).is_ok();
        ctx.request_repaint();
        ok
    };
    loop {
        let format = RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestFrameRate);
        let mut camera = match Camera::new(CameraIndex::Index(0), format) {
            Ok(c) => c,
            Err(e) => {
                if !send(Msg::Status(format!("Camera not available: {e}. Retrying..."))) {
                    return;
                }
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
        };
        if let Err(e) = camera.open_stream() {
            if !send(Msg::Status(format!("Couldn't start camera: {e}. Is another app using it?"))) {
                return;
            }
            std::thread::sleep(Duration::from_secs(3));
            continue;
        }
        if !send(Msg::Status("Camera on - swipe your hand in front of the screen".into())) {
            return;
        }
        let mut tracker = Tracker::new();
        loop {
            let frame = match camera.frame().and_then(|f| f.decode_image::<RgbFormat>()) {
                Ok(f) => f,
                Err(_) => break,
            };
            let Some(small) = shrink(frame.as_raw(), frame.width() as usize, frame.height() as usize)
            else {
                continue;
            };
            let dist = settings.distance_milli.load(Ordering::Relaxed) as f32 / 1000.0;
            if let Some(mut g) = tracker.step(&small, dist) {
                if settings.swap_lr.load(Ordering::Relaxed) {
                    g = match g { "LEFT" => "RIGHT", "RIGHT" => "LEFT", other => other };
                }
                if !send(Msg::Gesture(g)) {
                    return;
                }
            }
            if !send(Msg::Frame(small)) {
                return;
            }
        }
        let _ = camera.stop_stream();
        if !send(Msg::Status("Camera stopped - reconnecting...".into())) {
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

struct App {
    rx: Receiver<Msg>,
    settings: Arc<Settings>,
    status: String,
    last: Option<(&'static str, Instant)>,
    log: Vec<String>,
    map: [usize; 4],
    enabled: bool,
    distance: f32,
    swap_lr: bool,
    preview: Option<egui::TextureHandle>,
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Status(s) => self.status = s,
                Msg::Frame(gray) => {
                    // Mirror the preview so it moves like a mirror.
                    let mut mirrored = vec![0u8; W * H];
                    for y in 0..H {
                        for x in 0..W {
                            mirrored[y * W + x] = gray[y * W + (W - 1 - x)];
                        }
                    }
                    let img = egui::ColorImage::from_gray([W, H], &mirrored);
                    match &mut self.preview {
                        Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                        None => {
                            self.preview = Some(ctx.load_texture("preview", img, egui::TextureOptions::LINEAR))
                        }
                    }
                }
                Msg::Gesture(g) => {
                    let i = GESTURES.iter().position(|x| *x == g).unwrap_or(0);
                    let a = &ACTIONS[self.map[i]];
                    if self.enabled {
                        press(a);
                        self.log.insert(0, format!("{g}  ->  {}", a.name));
                    } else {
                        self.log.insert(0, format!("{g}  (actions paused)"));
                    }
                    self.log.truncate(50);
                    self.last = Some((g, Instant::now()));
                }
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Gesture Control");
            ui.label(&self.status);
            ui.checkbox(&mut self.enabled, "Actions on");
            ui.separator();

            ui.horizontal(|ui| {
                if let Some(t) = &self.preview {
                    ui.add(egui::Image::new(egui::load::SizedTexture::new(t.id(), [192.0, 144.0])));
                }
                let shown = match self.last {
                    Some((g, t)) if t.elapsed() < Duration::from_secs(2) => {
                        ctx.request_repaint_after(Duration::from_millis(200));
                        g
                    }
                    _ => "-",
                };
                ui.vertical_centered(|ui| {
                    ui.add_space(40.0);
                    ui.label(egui::RichText::new(shown).size(48.0).strong());
                });
            });
            ui.separator();

            ui.label("What each swipe does:");
            egui::Grid::new("mapping").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                for i in 0..4 {
                    ui.label(GESTURES[i]);
                    egui::ComboBox::from_id_salt(i)
                        .selected_text(ACTIONS[self.map[i]].name)
                        .show_ui(ui, |ui| {
                            for (j, a) in ACTIONS.iter().enumerate() {
                                ui.selectable_value(&mut self.map[i], j, a.name);
                            }
                        });
                    ui.end_row();
                }
            });
            ui.separator();

            if ui
                .add(egui::Slider::new(&mut self.distance, 0.10..=0.50).text("swipe length needed"))
                .changed()
            {
                self.settings.distance_milli.store((self.distance * 1000.0) as u32, Ordering::Relaxed);
            }
            if ui.checkbox(&mut self.swap_lr, "Swap left and right").changed() {
                self.settings.swap_lr.store(self.swap_lr, Ordering::Relaxed);
            }
            ui.label("Tip: good lighting, hand 30-60 cm from the screen, one quick sweep.");
            ui.separator();

            ui.label("Log:");
            egui::ScrollArea::vertical().show(ui, |ui| {
                for l in &self.log {
                    ui.monospace(l);
                }
            });
        });
    }
}

fn main() {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([440.0, 640.0])
            .with_title("Gesture Control"),
        ..Default::default()
    };
    let _ = eframe::run_native(
        "Gesture Control",
        options,
        Box::new(|cc| {
            let (tx, rx) = channel();
            let settings = Arc::new(Settings {
                distance_milli: AtomicU32::new(250),
                swap_lr: AtomicBool::new(false),
            });
            let ctx = cc.egui_ctx.clone();
            let s = settings.clone();
            std::thread::spawn(move || camera_thread(tx, ctx, s));
            Ok(Box::new(App {
                rx,
                settings,
                status: "Starting camera...".into(),
                last: None,
                log: Vec::new(),
                map: [1, 2, 6, 5], // up=vol up, down=vol down, left=prev, right=next
                enabled: true,
                distance: 0.25,
                swap_lr: false,
                preview: None,
            }))
        }),
    );
}
