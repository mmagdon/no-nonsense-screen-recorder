// Release builds have no console; debug builds keep one so panics are visible.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod capture;
mod config;
mod region;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use capture::{Recorder, Screenshot, Source, Supported};
use config::{Codec, Config, FPS_CHOICES, SourceKind};
use eframe::egui;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use region::{Pick, Picker};
use windows_capture::{monitor::Monitor, window::Window};

/// Sized to fit every control at 100% scaling, so the scroll area inside never
/// actually scrolls unless the user runs a larger system font.
const WINDOW_SIZE: [f32; 2] = [440.0, 700.0];

/// How long to wait for Windows to report the root window out of fullscreen
/// before painting the form anyway. The transition normally takes one frame.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(1);

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(WINDOW_SIZE)
            .with_resizable(false)
            .with_title("NNSR"),
        ..Default::default()
    };
    eframe::run_native("NNSR", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

/// An enumerated capture target and the label shown for it.
#[derive(Debug)]
struct Listed<T> {
    label: String,
    item: T,
}

#[derive(Debug)]
enum Status {
    Saved(String),
    Problem(String),
}

/// Global record/stop key.
///
/// The listener thread exists only to wake the UI. Without it the window would
/// not repaint while minimised, so a press would sit unnoticed until the user
/// clicked something, which defeats the point of a global hotkey.
struct Hotkey {
    manager: GlobalHotKeyManager,
    pressed: Arc<AtomicBool>,
    registered: Option<(String, HotKey)>,
}

impl std::fmt::Debug for Hotkey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hotkey")
            .field("registered", &self.registered.as_ref().map(|(s, _)| s))
            .finish_non_exhaustive()
    }
}

impl Hotkey {
    fn new(ctx: &egui::Context) -> Option<Self> {
        let manager = GlobalHotKeyManager::new().ok()?;
        let pressed = Arc::new(AtomicBool::new(false));
        std::thread::spawn({
            let ctx = ctx.clone();
            let pressed = Arc::clone(&pressed);
            move || {
                for event in GlobalHotKeyEvent::receiver() {
                    if event.state == HotKeyState::Pressed {
                        pressed.store(true, Ordering::Relaxed);
                        ctx.request_repaint();
                    }
                }
            }
        });
        Some(Self {
            manager,
            pressed,
            registered: None,
        })
    }

    /// Re-registers whenever the user edits the text. Returns a short complaint
    /// when the combination cannot be claimed, which is shown next to the field
    /// rather than in the status line: a half-typed "Ctrl+" is not an error the
    /// user needs shouting about.
    fn sync(&mut self, wanted: &str) -> Option<&'static str> {
        let wanted = wanted.trim();
        if self.registered.as_ref().is_some_and(|(s, _)| s == wanted) {
            return None;
        }
        if let Some((_, previous)) = self.registered.take() {
            let _ = self.manager.unregister(previous);
        }
        let Ok(parsed) = wanted.parse::<HotKey>() else {
            return Some("not a key");
        };
        if self.manager.register(parsed).is_err() {
            // Almost always another application holding the same combination.
            return Some("in use");
        }
        self.registered = Some((wanted.to_owned(), parsed));
        None
    }

    /// True at most once per press.
    fn take_press(&self) -> bool {
        self.pressed.swap(false, Ordering::Relaxed)
    }
}

#[derive(Debug)]
struct App {
    cfg: Config,
    monitors: Vec<Listed<Monitor>>,
    windows: Vec<Listed<Window>>,
    window_pick: usize,
    recorder: Option<Recorder>,
    status: Option<Status>,
    hotkey: Option<Hotkey>,
    hotkey_problem: Option<&'static str>,
    picker: Option<Picker>,
    /// Set while the root window is coming back from fullscreen, so the form is
    /// not painted at picker size for a frame. `Instant` rather than a flag:
    /// waiting forever on a window state that never arrives would be the very
    /// freeze this replaced.
    picker_restoring: Option<Instant>,
    primary_monitor: usize,
    /// The display screenshot being taken off the UI thread, so the message
    /// loop stays responsive while Windows starts and stops the capture session.
    shot: Option<mpsc::Receiver<Result<Screenshot, String>>>,
    supported: Supported,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        style(&cc.egui_ctx);
        let primary_monitor = cc
            .winit_window()
            .and_then(|window| {
                let primary = window.primary_monitor()?;
                window
                    .available_monitors()
                    .position(|monitor| monitor == primary)
            })
            .unwrap_or(0);
        let mut app = Self {
            cfg: Config::load(),
            monitors: Vec::new(),
            windows: Vec::new(),
            window_pick: 0,
            recorder: None,
            status: None,
            hotkey: Hotkey::new(&cc.egui_ctx),
            hotkey_problem: None,
            picker: None,
            picker_restoring: None,
            primary_monitor,
            shot: None,
            supported: Supported::probe(),
        };
        app.refresh_monitors();
        app.refresh_windows();
        // A config written while a second display was attached must not point
        // past the end of today's monitor list.
        app.cfg.monitor = app.cfg.monitor.min(app.monitors.len().saturating_sub(1));
        app
    }

    fn refresh_monitors(&mut self) {
        self.monitors = Monitor::enumerate()
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(i, m)| {
                let (w, h) = (m.width().unwrap_or(0), m.height().unwrap_or(0));
                let name = m.name().unwrap_or_else(|_| format!("Display {}", i + 1));
                Listed {
                    label: format!("{name}  ({w}\u{d7}{h})"),
                    item: m,
                }
            })
            .collect();
    }

    fn refresh_windows(&mut self) {
        self.windows = Window::enumerate()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|w| {
                let label = w.title().ok()?;
                (!label.trim().is_empty()).then_some(Listed { label, item: w })
            })
            .collect();
        self.window_pick = self.window_pick.min(self.windows.len().saturating_sub(1));
    }

    fn is_recording(&self) -> bool {
        self.recorder.is_some()
    }

    /// Region setup is in flight. Every route that can start recording uses
    /// this guard so a hotkey cannot race the screenshot or picker.
    fn busy(&self) -> bool {
        self.shot.is_some() || self.picker.is_some() || self.picker_restoring.is_some()
    }

    /// Which target the current settings point at, or why they do not point at
    /// anything usable.
    fn source(&self) -> Result<Source, String> {
        match self.cfg.source {
            SourceKind::Screen => self
                .monitors
                .get(self.cfg.monitor)
                .map(|m| Source::Screen(m.item))
                .ok_or_else(|| "Pick a display first.".to_owned()),
            SourceKind::Window => self
                .windows
                .get(self.window_pick)
                .map(|w| Source::Window(w.item))
                .ok_or_else(|| "Pick a window first.".to_owned()),
            SourceKind::Region => {
                if self.cfg.region.is_empty() {
                    return Err("Choose an area first.".to_owned());
                }
                Monitor::primary()
                    .map(|m| Source::Region(m, self.cfg.region))
                    .map_err(|e| format!("No primary display: {e}"))
            }
        }
    }

    /// Paints the root viewport exclusively while it is acting as the picker.
    /// Returns whether the normal form must be skipped for this pass, including
    /// the pass that restores the window after a choice or cancellation.
    fn run_picker(&mut self, ctx: &egui::Context) -> bool {
        if let Some(since) = self.picker_restoring {
            let restored = ctx.input(|i| i.viewport().fullscreen == Some(false));
            if restored || since.elapsed() > RESTORE_TIMEOUT {
                self.picker_restoring = None;
                return false;
            }
            // Do not expose clickable form controls during the short native
            // fullscreen transition; the first click after dismissal must not
            // be swallowed by Windows restoring the window.
            ctx.request_repaint_after(Duration::from_millis(16));
            return true;
        }

        let Some(picker) = self.picker.as_mut() else {
            return false;
        };
        match picker.show(ctx, self.primary_monitor) {
            Pick::Picking => {}
            Pick::Cancelled => self.picker = None,
            Pick::Chosen(region) => {
                self.cfg.region = region;
                self.cfg.source = SourceKind::Region;
                self.picker = None;
            }
        }
        // The root restores itself before returning. Schedule the normal form
        // only after the fullscreen picker pass is over.
        if self.picker.is_none() {
            self.picker_restoring = Some(Instant::now());
            ctx.request_repaint();
        }
        true
    }

    fn start(&mut self) {
        // Persist now, so settings survive a crash during the recording itself.
        let _ = self.cfg.save();
        self.status = None;
        match self
            .source()
            .and_then(|source| Recorder::start(&self.cfg, source))
        {
            Ok(recorder) => self.recorder = Some(recorder),
            Err(problem) => self.status = Some(Status::Problem(problem)),
        }
    }

    /// Picks up the screenshot once its worker finishes and keeps repainting in
    /// the meantime (egui otherwise sleeps until the next input event).
    fn poll_screenshot(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.shot else { return };
        let outcome = match rx.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(50));
                return;
            }
            // A worker that dies without sending must not leave the UI busy
            // forever.
            Err(TryRecvError::Disconnected) => {
                Err("The screenshot task stopped unexpectedly.".to_owned())
            }
        };
        self.shot = None;
        match outcome {
            Ok(shot) => self.picker = Some(Picker::new(shot)),
            Err(problem) => self.status = Some(Status::Problem(problem)),
        }
    }

    fn stop(&mut self) {
        let Some(rec) = self.recorder.take() else {
            return;
        };
        self.status = Some(match rec.stop() {
            Ok(path) => Status::Saved(
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            ),
            Err(problem) => Status::Problem(problem),
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // The capture thread ends by itself if the target window closes or the
        // encoder fails; notice that and finalise the file.
        if self.recorder.as_ref().is_some_and(Recorder::ended) {
            self.stop();
        }

        self.hotkey_problem = self
            .hotkey
            .as_mut()
            .and_then(|h| h.sync(&self.cfg.hotkey.clone()));
        if self.hotkey.as_ref().is_some_and(Hotkey::take_press) && !self.busy() {
            if self.is_recording() {
                self.stop();
            } else {
                self.start();
            }
        }
        if self.is_recording() {
            // Keep the elapsed time and file size ticking without spinning.
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        self.poll_screenshot(ui.ctx());
        if self.run_picker(ui.ctx()) {
            return;
        }

        // Bottom panel first so it reserves its space; the settings then get
        // whatever is left rather than sliding underneath the button.
        egui::Panel::bottom("record")
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(14, 10)))
            .show_separator_line(false)
            .show(ui, |ui| {
                self.footer(ui);
                self.record_button(ui);
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(14, 0)))
            .show(ui, |ui| {
                // The window is sized to fit at 100% scaling. A scroll area means
                // larger system font or DPI settings degrade to scrolling rather
                // than silently clipping the last control.
                egui::ScrollArea::vertical().show(ui, |ui| {
                    // Settings are locked while recording or choosing a region:
                    // none of them can safely take effect in either phase.
                    let locked = self.is_recording() || self.busy();
                    ui.add_enabled_ui(!locked, |ui| {
                        self.source_section(ui);
                        self.video_section(ui);
                        self.audio_section(ui);
                        self.options_section(ui);
                        self.output_section(ui);
                    });
                    ui.add_space(6.0);
                });
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Dropping the recorder finalises the file; saving after means a
        // recording in progress is still playable if the app is closed.
        self.stop();
        let _ = self.cfg.save();
    }
}

impl App {
    fn source_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Source");
        grid(ui, "source", |ui| {
            ui.radio_value(&mut self.cfg.source, SourceKind::Screen, "Full screen");
            let names: Vec<&str> = self.monitors.iter().map(|m| m.label.as_str()).collect();
            combo(
                ui,
                "monitor",
                &mut self.cfg.monitor,
                &names,
                "No displays found",
            );
            ui.end_row();

            ui.radio_value(&mut self.cfg.source, SourceKind::Window, "Window");
            ui.horizontal(|ui| {
                let names: Vec<&str> = self.windows.iter().map(|w| w.label.as_str()).collect();
                combo(ui, "window", &mut self.window_pick, &names, "No windows");
                if ui
                    .button("\u{21bb}")
                    .on_hover_text("Refresh window list")
                    .clicked()
                {
                    self.refresh_windows();
                }
            });
            ui.end_row();

            ui.radio_value(&mut self.cfg.source, SourceKind::Region, "Region");
            ui.horizontal(|ui| {
                let capturing = self.shot.is_some();
                let label = if capturing {
                    "Capturing\u{2026}"
                } else {
                    "Select area\u{2026}"
                };
                if ui
                    .add_enabled(!capturing, egui::Button::new(label))
                    .on_hover_text("Drag a rectangle on your primary display")
                    .clicked()
                {
                    // Screenshot first: it is the overlay's backdrop, since a
                    // see-through window is not something the glow backend can
                    // deliver on Windows. See region.rs. Off the UI thread: the
                    // underlying capture-session start has no timeout of its
                    // own, so blocking here would freeze the window on a bad
                    // driver day.
                    let (tx, rx) = mpsc::channel();
                    std::thread::spawn(move || {
                        let shot = Monitor::primary()
                            .map_err(|e| format!("No primary display: {e}"))
                            .and_then(capture::screenshot);
                        let _ = tx.send(shot);
                    });
                    self.shot = Some(rx);
                }
                let region = self.cfg.region;
                if region.is_empty() {
                    ui.weak("none selected");
                } else {
                    ui.weak(format!("{}\u{d7}{}", region.w, region.h));
                }
            });
            ui.end_row();
        });
    }

    fn video_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Video");
        grid(ui, "video", |ui| {
            ui.label("Frame rate");
            enum_combo(ui, "fps", &mut self.cfg.fps, &FPS_CHOICES, |v| {
                format!("{v} fps")
            });
            ui.end_row();

            ui.label("Codec");
            enum_combo(ui, "codec", &mut self.cfg.codec, &Codec::ALL, |c| {
                c.label().to_owned()
            });
            ui.end_row();

            ui.label("Quality");
            ui.add(
                egui::Slider::new(&mut self.cfg.bitrate_mbps, 1.0..=100.0)
                    .suffix(" Mbps")
                    .logarithmic(true)
                    .fixed_decimals(0),
            )
            .on_hover_text("Recording is always at the source's own resolution");
            ui.end_row();
        });
    }

    fn audio_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Audio");
        ui.checkbox(&mut self.cfg.system_audio, "System audio");
        ui.checkbox(&mut self.cfg.microphone, "Microphone");
    }

    fn options_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Options");
        toggle(
            ui,
            &mut self.cfg.cursor,
            "Capture mouse cursor",
            self.supported.cursor,
        );
        toggle(
            ui,
            &mut self.cfg.border,
            "Show capture border while recording",
            self.supported.border,
        );
        ui.horizontal(|ui| {
            ui.label("Hotkey");
            ui.add(egui::TextEdit::singleline(&mut self.cfg.hotkey).desired_width(90.0))
                .on_hover_text("For example: F9, or Ctrl+Shift+R");
            if let Some(problem) = self.hotkey_problem {
                ui.colored_label(ui.visuals().error_fg_color, problem);
            }
        });
    }

    fn output_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Output");
        ui.horizontal(|ui| {
            let dir = self.cfg.output_dir.display().to_string();
            ui.add(
                egui::Label::new(egui::RichText::new(&dir).monospace())
                    .truncate()
                    .selectable(false),
            )
            .on_hover_text(&dir);
            if ui.button("Browse\u{2026}").clicked()
                && let Some(picked) = rfd::FileDialog::new()
                    .set_directory(&self.cfg.output_dir)
                    .pick_folder()
            {
                self.cfg.output_dir = picked;
            }
        });
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.cfg.filename).desired_width(190.0))
                .on_hover_text("{date} and {time} are replaced when recording starts");
            ui.weak(self.cfg.preview_name());
        });
    }

    /// One line above the button: live stats while recording, otherwise the
    /// outcome of the last one.
    fn footer(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.set_height(18.0);
            match (&self.recorder, &self.status) {
                (Some(rec), _) => {
                    let secs = rec.elapsed().as_secs();
                    ui.label(
                        egui::RichText::new(format!("{:02}:{:02}", secs / 60, secs % 60))
                            .monospace()
                            .strong(),
                    );
                    ui.weak(format!(
                        "{:.1} MB",
                        rec.size_bytes() as f64 / (1024.0 * 1024.0)
                    ));
                }
                (None, Some(Status::Saved(name))) => {
                    ui.label("Saved");
                    ui.weak(name);
                }
                (None, Some(Status::Problem(problem))) => {
                    ui.colored_label(ui.visuals().error_fg_color, problem);
                }
                (None, None) => {}
            }
        });
        ui.add_space(6.0);
    }

    fn record_button(&mut self, ui: &mut egui::Ui) {
        let live = self.is_recording();
        let busy = self.busy();
        let (text, fill) = if live {
            ("STOP", egui::Color32::from_rgb(0x4a, 0x4a, 0x4a))
        } else if busy {
            (
                "SELECTING\u{2026}",
                egui::Color32::from_rgb(0x4a, 0x4a, 0x4a),
            )
        } else {
            ("RECORD", egui::Color32::from_rgb(0xc0, 0x39, 0x2b))
        };

        let button = egui::Button::new(
            egui::RichText::new(text)
                .size(17.0)
                .strong()
                .color(egui::Color32::WHITE),
        )
        .fill(fill)
        .corner_radius(6.0);

        let resp = ui
            .add_enabled_ui(live || !busy, |ui| {
                ui.add_sized([ui.available_width(), 46.0], button)
            })
            .inner;

        // Painted, not typed: the default font has no glyph for U+25CF or
        // U+25A0 and renders them as tofu boxes.
        let centre = resp.rect.left_center() + egui::vec2(28.0, 0.0);
        let painter = ui.painter();
        if live {
            painter.rect_filled(
                egui::Rect::from_center_size(centre, egui::vec2(11.0, 11.0)),
                1.0,
                egui::Color32::WHITE,
            );
        } else {
            painter.circle_filled(centre, 6.0, egui::Color32::WHITE);
        }

        if resp.clicked() && !busy {
            if live {
                self.stop();
            } else {
                self.start();
            }
        }
    }
}

// -- small egui helpers ------------------------------------------------------

fn style(ctx: &egui::Context) {
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 7.0);
        s.spacing.button_padding = egui::vec2(8.0, 4.0);
        s.visuals.window_corner_radius = 6.0.into();
    });
}

/// A muted heading with a hairline rule. Sections are the only structure in the
/// window; there are deliberately no tabs, pages, or collapsibles.
fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(9.0);
    ui.label(
        egui::RichText::new(title.to_uppercase())
            .size(10.5)
            .strong()
            .color(ui.visuals().weak_text_color()),
    );
    ui.add_space(2.0);
    ui.separator();
}

/// A checkbox that greys itself out when this build of Windows has no way to
/// honour it. Recording still works; the toggle just cannot do anything, and a
/// control that silently ignores a click is worse than one that admits it.
fn toggle(ui: &mut egui::Ui, value: &mut bool, label: &str, supported: bool) {
    if supported {
        ui.checkbox(value, label);
    } else {
        ui.add_enabled(false, egui::Checkbox::new(value, label))
            .on_disabled_hover_text("Your version of Windows does not support this");
    }
}

fn grid(ui: &mut egui::Ui, id: &str, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([12.0, 7.0])
        .show(ui, contents);
}

/// Combo over a list of labels, storing the chosen position. Shows `empty` and
/// disables itself when there is nothing to choose from.
fn combo(ui: &mut egui::Ui, id: &str, index: &mut usize, labels: &[&str], empty: &str) {
    let selected = labels.get(*index).copied().unwrap_or(empty);
    ui.add_enabled_ui(!labels.is_empty(), |ui| {
        egui::ComboBox::from_id_salt(id)
            .selected_text(selected)
            .width(215.0)
            .show_ui(ui, |ui| {
                for (i, label) in labels.iter().enumerate() {
                    ui.selectable_value(index, i, *label);
                }
            });
    });
}

/// Combo over a fixed set of values, storing the value itself.
fn enum_combo<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id: &str,
    current: &mut T,
    choices: &[T],
    label: impl Fn(T) -> String,
) {
    egui::ComboBox::from_id_salt(id)
        .selected_text(label(*current))
        .width(120.0)
        .show_ui(ui, |ui| {
            for &choice in choices {
                ui.selectable_value(current, choice, label(choice));
            }
        });
}
