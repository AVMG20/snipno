//! `snipno capture`: freezes the screen under the cursor, shows it full-screen with a drawing
//! toolbar on top, and copies the selected region (annotations included) to the clipboard. A
//! copy also goes to the screenshots folder if saving is on.
//!
//! `snipno capture --text` is the same overlay without the drawing tools: the selected area's
//! text is read with Vision (`src/ocr.rs`) and copied as plain text.

use crate::{
    adjust::{self, Grip},
    annotate::{self, Kind, Mosaic, Shape, TextInk, Tool},
    config::{self, Save},
    drag::DragGuard,
    hotkey, macos, ocr,
    snap::{self, Snap, Targets},
    store, theme,
    toolbar::{self, Action},
};
use eframe::egui::{
    self, Color32, CursorIcon, Event, FontId, Id, Key, KeyboardShortcut, Margin, Modifiers, PointerButton, Pos2,
    RawInput, Rect, Sense, Stroke, StrokeKind, TextureFilter, TextureHandle, TextureOptions, ViewportCommand, pos2, vec2,
};
use std::{
    borrow::Cow,
    error::Error,
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use xcap::{Monitor, image::RgbaImage};

/// How long the "drag to capture" hint stays up before fading.
const HINT_SECS: f32 = 3.5;
/// How often to check the mouse and keyboard while another display's overlay has them.
const POLL_AWAY: Duration = Duration::from_millis(30);

/// `monitor`: display id to cover (the daemon starts one overlay per display); `None` means the
/// display under the cursor. `text`: copy the text in the selection instead of the image.
pub fn run(monitor: Option<u32>, text: bool) -> Result<(), Box<dyn Error>> {
    let monitor = match monitor {
        Some(id) => Monitor::all()?
            .into_iter()
            .find(|m| m.id().ok() == Some(id))
            .ok_or_else(|| format!("display {id} not found"))?,
        None => monitor_under_cursor()?,
    };
    let (x, y) = (monitor.x()? as f32, monitor.y()? as f32);
    let (w, h) = (monitor.width()? as f32, monitor.height()? as f32);
    // Capture before our window exists so it isn't in the shot.
    let shot = Arc::new(monitor.capture_image()?);
    // Seed the hover position only on the display the cursor is actually on.
    let cursor = macos::cursor_position()
        .map(|(cx, cy)| pos2(cx as f32 - x, cy as f32 - y))
        .filter(|p| Rect::from_min_size(Pos2::ZERO, egui::vec2(w, h)).contains(*p));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("snipno")
            .with_decorations(false)
            .with_resizable(false)
            .with_has_shadow(false)
            .with_position([x, y])
            .with_inner_size([w, h])
            .with_window_level(egui::WindowLevel::AlwaysOnTop)
            .with_active(true),
        event_loop_builder: Some(Box::new(|builder| {
            #[cfg(target_os = "macos")]
            {
                use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
                builder
                    .with_activation_policy(ActivationPolicy::Accessory)
                    .with_activate_ignoring_other_apps(true);
            }
            let _ = builder;
        })),
        persist_window: false,
        // Don't wait for vsync. Above the menu bar (NSScreenSaverWindowLevel) a vsynced 5K
        // surface with two drawables runs at 30 fps and shows a mouse sample ~70 ms later:
        // the frame blocks a whole 33 ms in nextDrawable *after* egui read the pointer.
        // Without display sync it's ~30-40 ms. WindowServer still composites the window, so it
        // shouldn't tear. We only repaint on input, so it doesn't spin while idle.
        wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
            surface: eframe::egui_wgpu::SurfaceConfig {
                present_mode: eframe::wgpu::PresentMode::AutoNoVsync,
                desired_maximum_frame_latency: Some(1),
            },
            ..Default::default()
        },
        ..Default::default()
    };

    // Saving (and reading text) runs off the UI thread so the overlay closes at once; the
    // process waits for it before it exits.
    let jobs: Jobs = Arc::default();
    if text && cursor.is_some() {
        // Load Vision while you pick an area, so the read itself is quick. Only on the display
        // you're on; one load per display at once would just compete.
        if let Ok(mut jobs) = jobs.lock() {
            jobs.push(std::thread::spawn(ocr::warm_up));
        }
    }
    let overlay_jobs = jobs.clone();
    let result = eframe::run_native(
        "snipno-capture",
        options,
        Box::new(move |cc| {
            macos::float_above_everything(cc);
            theme::apply(&cc.egui_ctx);
            // Find snap targets in the background so the overlay appears instantly.
            let (tx, rx) = mpsc::channel();
            let (img, ctx) = (shot.clone(), cc.egui_ctx.clone());
            std::thread::spawn(move || {
                let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(w, h));
                let windows = snap::windows_on_monitor(pos2(x, y), screen);
                let _ = tx.send(Snap::new(&img, img.width() as f32 / w, screen, windows));
                ctx.request_repaint();
            });
            let overlay = Overlay::new(&cc.egui_ctx, shot, pos2(x, y), cursor, rx, config::load(), overlay_jobs, text);
            Ok(Box::new(overlay))
        }),
    );
    // Tell the daemon we're done, so it closes the other displays' overlays now rather than
    // after the save.
    if result.is_ok() {
        use std::io::Write;
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{}", crate::daemon::MSG_CAPTURE_DONE).and_then(|()| out.flush());
    }
    let pending: Vec<_> = jobs.lock().map(|mut j| j.drain(..).collect()).unwrap_or_default();
    for job in pending {
        let _ = job.join();
    }
    result?;
    Ok(())
}

type Jobs = Arc<Mutex<Vec<JoinHandle<()>>>>;

fn monitor_under_cursor() -> Result<Monitor, Box<dyn Error>> {
    if let Some((cx, cy)) = macos::cursor_position()
        && let Ok(m) = Monitor::from_point(cx as i32, cy as i32)
    {
        return Ok(m);
    }
    let monitors = Monitor::all()?;
    let primary = monitors.iter().position(|m| m.is_primary().unwrap_or(false)).unwrap_or(0);
    monitors.into_iter().nth(primary).ok_or_else(|| "no monitors found".into())
}

struct Overlay {
    shot: Arc<RgbaImage>,
    texture: TextureHandle,
    origin: Pos2,
    tool: Tool,
    color: Color32,
    width: f32,
    shapes: Vec<Shape>,
    drawing: Option<Shape>,
    /// The text being typed.
    typing: Option<Typing>,
    /// Text pieces typed so far, for a fresh editor (with its own undo history) each time.
    typed: u32,
    /// Dragging a finished text: its index in `shapes` and where on it the mouse grabbed it.
    moving: Option<(usize, egui::Vec2)>,
    drag_guard: DragGuard,
    /// `drawing` with its end pushed slightly ahead of the cursor, for display only.
    preview: Option<Shape>,
    selecting: Option<(Pos2, Pos2)>,
    /// A selection kept open because ⌘ was held when it was made; copied when ⌘ is let go.
    adjusting: Option<Adjusting>,
    opened: Instant,
    frame: u32,
    /// The cursor was on this display when the overlay opened.
    cursor_here: bool,
    /// A focus request is outstanding for the current pointer visit.
    asked_focus: bool,
    closing: bool,
    debug: Option<FrameStats>,
    tool_keys: config::ToolKeys,
    snapshot: Option<crate::snapshot::Snapshot>,
    hover: Hover,
    /// Saving to the screenshots folder, when it's on.
    save: Option<Save>,
    jobs: Jobs,
    /// Block-averaged screenshot for pixelate boxes, with its texture; made on first use.
    mosaic: Option<(Mosaic, TextureHandle)>,
    /// Text capture: copy the text in the selection, no drawing tools.
    text: bool,
    /// The area whose text is being read, and where the result arrives.
    reading: Option<(Rect, mpsc::Receiver<Result<String, String>>)>,
    /// A message shown under the toolbar since the given moment, e.g. that no text was found.
    notice: Option<(String, Instant)>,
    /// Tests must not touch the clipboard: what would have been copied goes here instead.
    #[cfg(test)]
    copied: Option<Rect>,
}

struct Typing {
    shape: Shape,
    /// Where it goes in the list of shapes.
    index: usize,
    /// What it was when you clicked an existing text to change it; Esc puts it back.
    original: Option<Shape>,
}

struct Adjusting {
    rect: Rect,
    /// While dragging: what was grabbed, where the press was, and the selection at that moment.
    grab: Option<(Grip, Pos2, Rect)>,
}

/// Smart selection state: what's highlighted under the cursor in Select mode.
struct Hover {
    snap: Option<Snap>,
    pending: Option<mpsc::Receiver<Snap>>,
    /// Last known cursor position; seeded from the OS so it works before the mouse moves.
    pos: Option<Pos2>,
    /// Cursor position (rounded) the targets were computed for.
    key: Option<(i32, i32)>,
    /// Snap targets under the cursor.
    targets: Targets,
    /// Index into `targets.rects`; scrolling moves it.
    level: usize,
    scroll: f32,
    /// `level` was picked by scrolling.
    scrolled: bool,
}

impl Hover {
    fn update(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.pending
            && let Ok(snap) = rx.try_recv()
        {
            self.snap = Some(snap);
            self.pending = None;
            self.key = None;
        }
        let (hover, gone) =
            ctx.input(|i| (i.pointer.hover_pos(), i.events.iter().any(|e| matches!(e, Event::PointerGone))));
        if let Some(p) = hover {
            self.pos = Some(p);
        } else if gone {
            // The mouse moved to another display: drop this one's highlight.
            self.pos = None;
            self.key = None;
            self.targets = Targets::default();
        }
        let (Some(snap), Some(p)) = (&self.snap, self.pos) else { return };
        let key = (p.x.round() as i32, p.y.round() as i32);
        if self.key != Some(key) {
            let targets = snap.targets(p);
            // Keep the size you scrolled to until you point at something else.
            if !self.scrolled || targets.rects != self.targets.rects {
                self.level = targets.best;
                self.scrolled = false;
            }
            self.targets = targets;
            self.key = Some(key);
        }
        // Scroll up to grow to the enclosing area, down to shrink back.
        self.scroll += ctx.input(|i| {
            i.events
                .iter()
                .map(|e| match e {
                    Event::MouseWheel { unit, delta, .. } => match unit {
                        egui::MouseWheelUnit::Point => delta.y,
                        egui::MouseWheelUnit::Line => delta.y * 24.0,
                        egui::MouseWheelUnit::Page => delta.y * 400.0,
                    },
                    _ => 0.0,
                })
                .sum::<f32>()
        });
        if self.scroll.abs() >= 24.0 {
            if self.scroll > 0.0 {
                self.level = (self.level + 1).min(self.targets.rects.len().saturating_sub(1));
            } else {
                self.level = self.level.saturating_sub(1);
            }
            self.scroll = 0.0;
            self.scrolled = true;
        }
    }

    fn highlight(&self) -> Option<Rect> {
        self.targets.rects.get(self.level).copied()
    }
}

/// Darken the screen except for `sel`.
fn dim_outside(painter: &egui::Painter, screen: Rect, sel: Option<Rect>) {
    let dim = Color32::from_black_alpha(96);
    let Some(sel) = sel else {
        painter.rect_filled(screen, 0.0, dim);
        return;
    };
    for r in [
        Rect::from_min_max(screen.min, pos2(screen.max.x, sel.min.y)),
        Rect::from_min_max(pos2(screen.min.x, sel.max.y), screen.max),
        Rect::from_min_max(pos2(screen.min.x, sel.min.y), pos2(sel.min.x, sel.max.y)),
        Rect::from_min_max(pos2(sel.max.x, sel.min.y), pos2(screen.max.x, sel.max.y)),
    ] {
        painter.rect_filled(r, 0.0, dim);
    }
}

/// Slim dashed outline along the inside or outside edge of `r`, snapped to whole physical pixels
/// so the dashes stay crisp on both Retina and 1x displays.
fn dashed_outline(painter: &egui::Painter, r: Rect, kind: StrokeKind) {
    const WIDTH: f32 = 1.0;
    const DASH: f32 = 4.0;
    const GAP: f32 = 3.0;
    let ppp = painter.pixels_per_point();
    let r = match kind {
        StrokeKind::Inside => r.shrink(WIDTH / 2.0),
        StrokeKind::Outside => r.expand(WIDTH / 2.0),
        StrokeKind::Middle => r,
    };
    // A stroke an odd number of pixels wide is centred on a pixel centre, an even one on an edge.
    let odd = (WIDTH * ppp).round() as i32 % 2 == 1;
    let snap = |v: f32| {
        let px = v * ppp;
        let px = if odd { (px - 0.5).round() + 0.5 } else { px.round() };
        px / ppp
    };
    let (l, t, rr, b) = (snap(r.min.x), snap(r.min.y), snap(r.max.x), snap(r.max.y));
    let path = [pos2(l, t), pos2(rr, t), pos2(rr, b), pos2(l, b), pos2(l, t)];
    painter.extend(egui::Shape::dashed_line(&path, Stroke::new(WIDTH, theme::ACCENT), DASH, GAP));
}

/// Even with vsync off, the screen shows a pointer sample ~2 frames late while the hardware
/// cursor is instant, so straight shapes visibly trail it. Draw their live end where the cursor
/// will be ~one frame from now. Display only: the real shape keeps the real point, so the
/// stored result never overshoots.
fn predicted_preview(shape: &Shape, p: Pos2, velocity: egui::Vec2, square: bool) -> Option<Shape> {
    const LEAD_SECS: f32 = 0.016;
    const MAX_LEAD_PT: f32 = 30.0;
    const MIN_SPEED: f32 = 60.0; // pt/s; slower than this, prediction only adds jitter
    // A marker follows the cursor exactly: leading it would make it jump back on release.
    if matches!(shape.kind, Kind::Pen(_) | Kind::Number(..)) || velocity.length() < MIN_SPEED {
        return None;
    }
    let lead = velocity * LEAD_SECS;
    let lead = if lead.length() > MAX_LEAD_PT { lead.normalized() * MAX_LEAD_PT } else { lead };
    let mut preview = shape.clone();
    preview.drag_to(p + lead, square);
    Some(preview)
}

/// `SNIPNO_DEBUG=1`: log frame rate and pointer samples per second to stderr.
struct FrameStats {
    since: Instant,
    frames: u32,
    moves: u32,
}

impl Overlay {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ctx: &egui::Context,
        shot: Arc<RgbaImage>,
        origin: Pos2,
        cursor: Option<Pos2>,
        snap: mpsc::Receiver<Snap>,
        cfg: config::Config,
        jobs: Jobs,
        text: bool,
    ) -> Self {
        let size = [shot.width() as usize, shot.height() as usize];
        // Captures are opaque, so premultiplied is the same, and a plain copy.
        let image = egui::ColorImage::from_rgba_premultiplied(size, shot.as_raw());
        // Nearest when magnified, so the loupe shows crisp pixels; shown 1:1 otherwise.
        let options = TextureOptions { magnification: TextureFilter::Nearest, ..TextureOptions::LINEAR };
        let texture = ctx.load_texture("screenshot", image, options);
        let mut overlay = Self {
            shot,
            texture,
            origin,
            tool: Tool::Select,
            color: toolbar::COLORS[0].0,
            width: toolbar::WIDTHS[1].0,
            shapes: Vec::new(),
            drawing: None,
            typing: None,
            typed: 0,
            moving: None,
            drag_guard: DragGuard::default(),
            preview: None,
            selecting: None,
            adjusting: None,
            opened: Instant::now(),
            frame: 0,
            cursor_here: cursor.is_some(),
            asked_focus: false,
            closing: false,
            debug: std::env::var_os("SNIPNO_DEBUG")
                .map(|_| FrameStats { since: Instant::now(), frames: 0, moves: 0 }),
            snapshot: crate::snapshot::Snapshot::from_env(),
            tool_keys: cfg.tool_keys,
            hover: Hover {
                snap: None,
                pending: Some(snap),
                // SNIPNO_HOVER=x,y pins the cursor, for snapshot checks of the highlight.
                pos: std::env::var("SNIPNO_HOVER")
                    .ok()
                    .and_then(|v| {
                        let (x, y) = v.split_once(',')?;
                        Some(pos2(x.trim().parse().ok()?, y.trim().parse().ok()?))
                    })
                    .or(cursor),
                key: None,
                targets: Targets::default(),
                level: 0,
                scroll: 0.0,
                scrolled: false,
            },
            save: (cfg.save.enabled && !text).then_some(cfg.save),
            jobs,
            mosaic: None,
            text,
            reading: None,
            notice: None,
            #[cfg(test)]
            copied: None,
        };
        // SNIPNO_TYPE=text opens the text tool with that typed at SNIPNO_HOVER, for snapshot checks.
        if let (Ok(typed), Some(at)) = (std::env::var("SNIPNO_TYPE"), overlay.hover.pos) {
            overlay.tool = Tool::Text;
            overlay.start_typing(at, ctx.content_rect());
            if let Some(Typing { shape: Shape { kind: Kind::Text { text, .. }, .. }, .. }) = &mut overlay.typing {
                *text = typed;
            }
        }
        overlay
    }

    /// Open the text editor at `at`.
    fn start_typing(&mut self, at: Pos2, screen: Rect) {
        self.finish_typing();
        let shape = Shape::text(at, self.color, self.width, screen);
        self.typing = Some(Typing { shape, index: self.shapes.len(), original: None });
        self.typed += 1;
    }

    /// Open finished text number `index` in the editor again.
    fn edit_text(&mut self, index: usize) {
        let shape = self.shapes.remove(index);
        (self.color, self.width) = (shape.color, shape.width);
        self.typing = Some(Typing { original: Some(shape.clone()), shape, index });
        self.typed += 1;
    }

    /// Keep what was typed as a shape; nothing typed leaves nothing behind.
    fn finish_typing(&mut self) {
        if let Some(Typing { shape, index, .. }) = self.typing.take()
            && !shape.is_trivial()
        {
            self.shapes.insert(index.min(self.shapes.len()), shape);
        }
    }

    /// Drop what was typed. Text that was there before goes back to what it was.
    fn cancel_typing(&mut self) {
        if let Some(Typing { index, original: Some(shape), .. }) = self.typing.take() {
            self.shapes.insert(index.min(self.shapes.len()), shape);
        }
    }

    /// The topmost finished text under `p`.
    fn text_at(&self, ctx: &egui::Context, p: Pos2) -> Option<usize> {
        const REACH: f32 = 4.0;
        ctx.fonts_mut(|f| self.shapes.iter().rposition(|s| s.text_rect(f).is_some_and(|r| r.expand(REACH).contains(p))))
    }

    /// The text being typed, edited right where it will end up and looking the same.
    fn show_editor(&mut self, ui: &mut egui::Ui) {
        let Some(typing) = &mut self.typing else { return };
        // The toolbar's colour and size apply while you type.
        (typing.shape.color, typing.shape.width) = (self.color, self.width);
        let (color, width) = (self.color, self.width);
        let Kind::Text { at, text, wrap } = &mut typing.shape.kind else { return };
        let (at, wrap) = (*at, *wrap);
        let mut layouter = |ui: &egui::Ui, text: &dyn egui::TextBuffer, _: f32| {
            ui.fonts_mut(|f| f.layout_job(annotate::text_job(text.as_str(), width, color, wrap)))
        };
        // Just as wide as the text plus some room, so a click beside it finishes it.
        let used = layouter(ui, text, wrap).size().x;
        let field = (used + annotate::font_size(width)).min(wrap);
        let id = Id::unique(("snipno-typing", self.typed));
        let area = Rect::from_min_size(at, vec2(field, annotate::font_size(width)));
        let rect = ui
            .scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
                ui.visuals_mut().text_cursor.stroke = Stroke::new(2.0, color);
                egui::TextEdit::multiline(text)
                    .id(id)
                    .frame(egui::Frame::NONE)
                    .margin(Margin::ZERO)
                    .desired_rows(1)
                    .desired_width(field)
                    .lock_focus(true)
                    // Plain ↩ finishes, see below.
                    .return_key(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter))
                    .layouter(&mut layouter)
                    .show(ui)
                    .response
                    .rect
            })
            .inner;
        dashed_outline(ui.painter(), rect.expand(4.0), StrokeKind::Outside);
        // Also after a click on the toolbar took it.
        if !ui.memory(|m| m.has_focus(id)) {
            ui.memory_mut(|m| m.request_focus(id));
        }
        // After the editor, so letters typed just before the key in the same frame count.
        let pressed = |key: Key| {
            ui.input(|i| {
                i.events.iter().any(
                    |e| matches!(e, Event::Key { key: k, pressed: true, modifiers, .. } if *k == key && !modifiers.shift),
                )
            })
        };
        if pressed(Key::Escape) {
            self.cancel_typing();
            ui.ctx().request_repaint();
        } else if pressed(Key::Enter) {
            self.finish_typing();
            ui.ctx().request_repaint();
        }
    }

    /// Is ⌘ held? egui forgets when another display's overlay takes the keyboard, so ask the
    /// system too.
    fn command_held(ctx: &egui::Context) -> bool {
        ctx.input(|i| i.modifiers.command) || macos::command_down()
    }

    fn ensure_mosaic(&mut self, ctx: &egui::Context, screen: Rect) {
        if self.mosaic.is_some() {
            return;
        }
        let mosaic = Mosaic::new(&self.shot, self.scale(screen));
        let size = [mosaic.small.width() as usize, mosaic.small.height() as usize];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, mosaic.small.as_raw());
        let texture = ctx.load_texture("mosaic", image, TextureOptions::NEAREST);
        self.mosaic = Some((mosaic, texture));
    }

    /// What the next numbered marker shows: one more than the markers placed so far.
    fn next_number(&self) -> u32 {
        self.shapes.iter().filter(|s| matches!(s.kind, Kind::Number(..))).count() as u32 + 1
    }

    /// Image pixels per window point (2.0 on Retina).
    fn scale(&self, screen: Rect) -> f32 {
        self.shot.width() as f32 / screen.width().max(1.0)
    }

    fn copy_and_close(&mut self, ctx: &egui::Context, selection: Rect, screen: Rect) {
        if self.text {
            self.start_reading(ctx, selection, screen);
            return;
        }
        self.finish_typing();
        #[cfg(test)]
        {
            self.copied = Some(selection);
            self.close(ctx);
        }
        #[cfg(not(test))]
        self.copy_image(ctx, selection, screen);
    }

    #[cfg_attr(test, allow(dead_code))]
    fn copy_image(&mut self, ctx: &egui::Context, selection: Rect, screen: Rect) {
        let text = ctx.fonts_mut(|f| TextInk::new(&self.shapes, f));
        let mosaic = self.mosaic.as_ref().map(|(m, _)| m);
        let image = annotate::render(&self.shot, &self.shapes, self.scale(screen), selection, mosaic, text.as_ref());
        let (w, h) = image.dimensions();
        let result = arboard::Clipboard::new().and_then(|mut cb| {
            cb.set_image(arboard::ImageData {
                width: w as usize,
                height: h as usize,
                bytes: Cow::Borrowed(image.as_raw()),
            })
        });
        if let Err(e) = result {
            eprintln!("snipno: copying to clipboard failed: {e}");
        }
        if let Some(save) = self.save.clone() {
            let job = std::thread::spawn(move || {
                if let Err(e) = store::save(&image, &save) {
                    eprintln!("snipno: could not save the screenshot: {e}");
                }
            });
            if let Ok(mut jobs) = self.jobs.lock() {
                jobs.push(job);
            }
        }
        self.close(ctx);
    }

    /// Read the text in `selection` on a background thread; [`Self::poll_reading`] copies it.
    fn start_reading(&mut self, ctx: &egui::Context, selection: Rect, screen: Rect) {
        let scale = self.scale(screen);
        let image = annotate::render(&self.shot, &[], scale, selection, None, None);
        let (tx, rx) = mpsc::channel();
        ctx.request_repaint(); // to show the area being read
        let ctx = ctx.clone();
        // Joined before the process exits, like saves: never quit with Vision mid-run.
        let job = std::thread::spawn(move || {
            let _ = tx.send(ocr::read(&image, scale));
            ctx.request_repaint();
        });
        if let Ok(mut jobs) = self.jobs.lock() {
            jobs.push(job);
        }
        self.adjusting = None;
        self.notice = None;
        self.reading = Some((selection, rx));
    }

    /// Copy the text once it's read and close. With nothing found, say so and stay open so
    /// you can pick another area.
    fn poll_reading(&mut self, ctx: &egui::Context) {
        let Some((_, rx)) = &self.reading else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("text recognition stopped".into()),
        };
        self.reading = None;
        let message = match result {
            Ok(text) if !text.trim().is_empty() => {
                match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)) {
                    Ok(()) => return self.close(ctx),
                    Err(e) => format!("Copying failed: {e}  ·"),
                }
            }
            Ok(_) => "No text found there. Select another area  ·".to_string(),
            Err(e) => format!("Couldn't read the text: {e}  ·"),
        };
        eprintln!("snipno: {}", message.trim_end_matches(" ·").trim());
        self.notice = Some((message, Instant::now()));
    }

    fn close(&mut self, ctx: &egui::Context) {
        self.closing = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn handle_keys(&mut self, ctx: &egui::Context, screen: Rect) {
        if self.typing.is_some() {
            return; // keys are text now, see `show_editor`
        }
        let keys = &self.tool_keys;
        let (esc, undo, enter, tool) = ctx.input(|i| {
            // Tool shortcuts from the config (S/P/A/R/E unless changed in Settings).
            let tool = i.events.iter().find_map(|e| match e {
                Event::Key { key, pressed: true, repeat: false, modifiers, .. } => toolbar::TOOL_ORDER
                    .into_iter()
                    .find(|t| hotkey::matches(keys.get(*t), *key, *modifiers)),
                _ => None,
            });
            (
                i.key_pressed(Key::Escape),
                i.modifiers.command && i.key_pressed(Key::Z),
                i.key_pressed(Key::Enter),
                tool,
            )
        });
        if esc {
            // First Esc drops a selection held open with ⌘, the next one closes the overlay.
            if self.adjusting.take().is_none() {
                self.close(ctx);
            }
        } else if enter {
            let area = self.adjusting.as_ref().map_or(screen, |a| a.rect);
            self.copy_and_close(ctx, area, screen);
        } else if undo {
            // Mid-drag or with a selection held open, ⌘Z drops that selection (or the shape being
            // dragged) so you can start over; otherwise it removes the last finished drawing.
            self.moving = None;
            if self.selecting.take().is_none()
                && self.drawing.take().is_none()
                && self.adjusting.take().is_none()
            {
                self.shapes.pop();
            }
            self.preview = None;
        } else if let Some(t) = tool
            && !self.text
        {
            self.tool = t;
        }
    }

    /// The area a click would capture: only in Select mode, while not dragging.
    fn highlight(&self) -> Option<Rect> {
        (self.tool == Tool::Select
            && self.selecting.is_none()
            && self.drawing.is_none()
            && self.adjusting.is_none())
            .then(|| self.hover.highlight())
            .flatten()
    }

    fn handle_pointer(&mut self, ui: &egui::Ui, canvas: &egui::Response, screen: Rect) {
        // Every PointerMoved since the last frame, not just the latest position: macOS delivers
        // mouse samples faster than we repaint, and dropping them is what made strokes angular.
        let (press_origin, shift, moves) = ui.input(|i| {
            let moves: Vec<Pos2> = i
                .events
                .iter()
                .filter_map(|e| match e {
                    Event::PointerMoved(p) => Some(*p),
                    _ => None,
                })
                .collect();
            (i.pointer.press_origin(), i.modifiers.shift, moves)
        });
        let command = (canvas.clicked() || canvas.drag_stopped()) && Self::command_held(ui.ctx());
        if let Some(stats) = &mut self.debug {
            stats.moves += moves.len() as u32;
        }
        let pos = canvas.interact_pointer_pos();
        // On another display mid-drag: stop at the edge of this one.
        let inside = |p: Pos2| p.clamp(screen.min, screen.max);

        // Click (no drag) in Select mode: take the highlighted area, or with ⌘ held keep it open.
        if canvas.clicked()
            && let Some(area) = self.highlight()
        {
            if command {
                self.adjusting = Some(Adjusting { rect: area, grab: None });
            } else {
                self.copy_and_close(ui.ctx(), area, screen);
            }
            return;
        }
        // Click with the marker tool: drop the next number there.
        if canvas.clicked()
            && self.tool == Tool::Number
            && let Some(p) = pos
            && let Some(shape) = Shape::start(Tool::Number, p, self.color, self.width, self.next_number())
        {
            self.shapes.push(shape);
            return;
        }
        // Click with the text tool: change the text there, or start a new one.
        if canvas.clicked()
            && self.tool == Tool::Text
            && let Some(p) = pos
        {
            self.finish_typing();
            match self.text_at(ui.ctx(), p) {
                Some(index) => self.edit_text(index),
                None => self.start_typing(p, screen),
            }
            return;
        }

        if canvas.drag_started()
            && let Some(start) = press_origin.or(pos)
        {
            if self.tool == Tool::Pixelate {
                self.ensure_mosaic(ui.ctx(), screen);
            }
            if self.tool == Tool::Text {
                self.finish_typing();
                self.moving = self.text_at(ui.ctx(), start).and_then(|index| match self.shapes[index].kind {
                    Kind::Text { at, .. } => Some((index, start - at)),
                    _ => None,
                });
            }
            // Pressing on a held-open selection moves or resizes it; anywhere else starts over.
            let grip = match &self.adjusting {
                Some(a) if self.tool == Tool::Select => Grip::at(a.rect, start),
                _ => None,
            };
            match (grip, self.tool) {
                (Some(grip), _) => {
                    if let Some(a) = &mut self.adjusting {
                        a.grab = Some((grip, start, a.rect));
                    }
                }
                (None, Tool::Select) => {
                    self.adjusting = None;
                    self.selecting = Some((start, start));
                }
                (None, tool) => {
                    self.drawing = Shape::start(tool, start, self.color, self.width, self.next_number())
                }
            }
        }
        // Also in the frame of the release: it can come with the last bit of movement.
        if (canvas.dragged() || canvas.drag_stopped())
            && let Some(p) = pos
        {
            if let Some(Adjusting { rect, grab: Some((grip, from, start)) }) = &mut self.adjusting {
                *rect = grip.apply(*start, p - *from, screen);
            }
            if let Some((_, end)) = &mut self.selecting {
                *end = inside(p);
            }
            if let Some((index, grabbed)) = self.moving
                && let Some(shape) = self.shapes.get_mut(index)
            {
                shape.drag_to(inside(p) - grabbed, false);
            }
            if let Some(shape) = &mut self.drawing {
                let marker = matches!(shape.kind, Kind::Number(..));
                for m in moves.iter().chain(std::iter::once(&p)) {
                    shape.drag_to(if marker { inside(*m) } else { *m }, shift);
                }
                self.preview = predicted_preview(shape, p, ui.input(|i| i.pointer.velocity()), shift);
            }
        }
        if canvas.drag_stopped() {
            self.preview = None;
            if let Some(a) = &mut self.adjusting {
                a.grab = None;
            }
            // Dragging on an empty spot with the text tool: type where you let go.
            if self.moving.take().is_none()
                && self.tool == Tool::Text
                && let Some(p) = pos
            {
                self.start_typing(inside(p), screen);
            }
            if let Some((a, b)) = self.selecting.take() {
                let selection = Rect::from_two_pos(a, b).intersect(screen);
                if selection.width() >= 3.0 && selection.height() >= 3.0 {
                    if command {
                        self.adjusting = Some(Adjusting { rect: selection, grab: None });
                    } else {
                        self.copy_and_close(ui.ctx(), selection, screen);
                    }
                }
            }
            if let Some(shape) = self.drawing.take()
                && !shape.is_trivial()
            {
                self.shapes.push(shape);
            }
        }
    }

    fn paint(&self, painter: &egui::Painter, screen: Rect, pointer: Option<Pos2>) {
        let uv = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        painter.image(self.texture.id(), screen, uv, Color32::WHITE);

        // Dim everything except the area being selected (or the hover highlight).
        let hover = self.highlight();
        let held = self.adjusting.as_ref().map(|a| a.rect);
        dim_outside(painter, screen, self.selecting.map(|(a, b)| Rect::from_two_pos(a, b)).or(held).or(hover));

        // Pixelate boxes first so drawings on top stay sharp, the same order as the copy.
        let shapes = || self.shapes.iter().chain(self.preview.as_ref().or(self.drawing.as_ref()));
        if let Some((mosaic, texture)) = &self.mosaic {
            let scale = self.scale(screen);
            for shape in shapes() {
                if let Kind::Pixelate(a, b) = shape.kind {
                    let r = Rect::from_two_pos(a, b);
                    painter.image(texture.id(), r, mosaic.uv(r, scale), Color32::WHITE);
                }
            }
        }
        for shape in shapes().filter(|s| !s.is_pixelate()) {
            shape.paint(painter);
        }

        if let Some(area) = hover {
            // Inside the area, so it stays visible when the area is the whole screen.
            dashed_outline(painter, area, StrokeKind::Inside);
            let scale = self.scale(screen);
            let label = format!("{} × {}", (area.width() * scale).round(), (area.height() * scale).round());
            toolbar::size_label(painter, area, screen, label);
        }

        if let Some((a, b)) = self.selecting {
            let sel = Rect::from_two_pos(a, b);
            dashed_outline(painter, sel, StrokeKind::Outside);
            let scale = self.scale(screen);
            let label = format!("{} × {}", (sel.width() * scale).round(), (sel.height() * scale).round());
            toolbar::size_label(painter, sel, screen, label);
        }

        if let Some(sel) = held {
            dashed_outline(painter, sel, StrokeKind::Outside);
            for c in adjust::handles(sel) {
                let handle = Rect::from_center_size(c, egui::Vec2::splat(adjust::HANDLE_SIZE));
                painter.rect_filled(handle, 2.0, Color32::WHITE);
                painter.rect_stroke(handle, 2.0, Stroke::new(1.0, theme::ACCENT), StrokeKind::Inside);
            }
            let scale = self.scale(screen);
            let label = format!("{} × {}", (sel.width() * scale).round(), (sel.height() * scale).round());
            toolbar::size_label(painter, sel, screen, label);
        }

        // Magnifier for pixel-exact edges: while dragging out or resizing a selection, and in
        // Select mode before you start, so you can line up the first corner too.
        let grab = self.adjusting.as_ref().and_then(|a| a.grab.map(|(grip, ..)| grip));
        let loupe_at = if self.selecting.is_some() || grab.is_some_and(|g| g != Grip::MOVE) {
            pointer
        } else if self.tool == Tool::Select && self.drawing.is_none() && grab.is_none() {
            // `hover.pos` starts at the OS cursor and clears when the mouse leaves this display.
            self.hover.pos
        } else {
            None
        };
        // Not while the cursor is over the toolbar or another panel.
        let over_ui = |p: Pos2| painter.ctx().layer_id_at(p).is_some_and(|l| l != painter.layer_id());
        if let Some(p) = loupe_at
            && !over_ui(p)
        {
            self.paint_loupe(painter, screen, p);
        }
    }

    /// Zoomed view of the screenshot pixels around `p`, with the pixel under it outlined.
    fn paint_loupe(&self, painter: &egui::Painter, screen: Rect, p: Pos2) {
        const CELLS: i32 = 15; // odd, so one pixel sits in the middle
        const CELL: f32 = 8.0; // points per screenshot pixel
        const OFFSET: f32 = 24.0;
        let (iw, ih) = (self.shot.width() as i32, self.shot.height() as i32);
        if iw < CELLS || ih < CELLS {
            return;
        }
        let scale = self.scale(screen);
        let px = ((p.x * scale).floor() as i32).clamp(0, iw - 1);
        let py = ((p.y * scale).floor() as i32).clamp(0, ih - 1);
        // The window of pixels shown, kept inside the image at the edges.
        let x0 = (px - CELLS / 2).clamp(0, iw - CELLS);
        let y0 = (py - CELLS / 2).clamp(0, ih - CELLS);

        let size = CELLS as f32 * CELL;
        let label_h = 22.0;
        // Below-right of the cursor, flipped to the other side near the screen edges.
        let mut min = p + vec2(OFFSET, OFFSET);
        if min.x + size > screen.max.x {
            min.x = p.x - OFFSET - size;
        }
        if min.y + size + label_h > screen.max.y {
            min.y = p.y - OFFSET - size - label_h;
        }
        let rect = Rect::from_min_size(min, egui::Vec2::splat(size));
        let (fw, fh) = (iw as f32, ih as f32);
        let uv = Rect::from_min_max(
            pos2(x0 as f32 / fw, y0 as f32 / fh),
            pos2((x0 + CELLS) as f32 / fw, (y0 + CELLS) as f32 / fh),
        );
        painter.rect_filled(rect.expand(3.0), 6.0, theme::SURFACE);
        painter.image(self.texture.id(), rect, uv, Color32::WHITE);
        let cell = Rect::from_min_size(
            rect.min + vec2((px - x0) as f32 * CELL, (py - y0) as f32 * CELL),
            egui::Vec2::splat(CELL),
        );
        // Black and white together stay visible on any pixel colour.
        painter.rect_stroke(cell, 0.0, Stroke::new(1.0, Color32::BLACK), StrokeKind::Outside);
        painter.rect_stroke(cell.expand(1.0), 0.0, Stroke::new(1.0, Color32::WHITE), StrokeKind::Outside);
        painter.rect_stroke(rect.expand(3.0), 6.0, Stroke::new(1.0, theme::BORDER_HI), StrokeKind::Inside);

        let text = format!("{px}, {py}");
        let galley = painter.layout_no_wrap(text, FontId::proportional(11.0), theme::MUTED);
        let label = Rect::from_center_size(
            pos2(rect.center().x, rect.max.y + 3.0 + label_h / 2.0),
            galley.size() + vec2(12.0, 4.0),
        );
        painter.rect_filled(label, 5.0, theme::SURFACE);
        painter.galley(label.min + vec2(6.0, 2.0), galley, theme::MUTED);
    }

    /// Crosshair, a move/resize cursor over a selection held open with ⌘, or the text tool's.
    fn cursor(&self, ctx: &egui::Context) -> CursorIcon {
        if self.tool == Tool::Text {
            let over_text = || ctx.input(|i| i.pointer.hover_pos()).is_some_and(|p| self.text_at(ctx, p).is_some());
            return match self.moving {
                Some(_) => CursorIcon::Grabbing,
                None if over_text() => CursorIcon::Grab,
                None => CursorIcon::Text,
            };
        }
        let Some(a) = &self.adjusting else { return CursorIcon::Crosshair };
        if let Some((grip, ..)) = a.grab {
            return grip.cursor(true);
        }
        match ctx.input(|i| i.pointer.hover_pos()) {
            Some(p) if self.tool == Tool::Select => {
                Grip::at(a.rect, p).map_or(CursorIcon::Crosshair, |g| g.cursor(false))
            }
            _ => CursorIcon::Crosshair,
        }
    }

    fn log_stats(&mut self) {
        let Some(stats) = &mut self.debug else { return };
        stats.frames += 1;
        let secs = stats.since.elapsed().as_secs_f32();
        if secs >= 1.0 {
            eprintln!(
                "snipno: {:.0} fps, {:.0} pointer samples/s",
                stats.frames as f32 / secs,
                stats.moves as f32 / secs
            );
            *stats = FrameStats { since: Instant::now(), frames: 0, moves: 0 };
        }
    }
}

impl eframe::App for Overlay {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.show(ui);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut RawInput) {
        self.guard_drag(ctx, raw_input, |button| match button {
            PointerButton::Primary => macos::mouse_down(0),
            PointerButton::Secondary => macos::mouse_down(1),
            PointerButton::Middle => macos::mouse_down(2),
            _ => true,
        });
    }
}

impl Overlay {
    /// Keep a drag going when the mouse moves on to another display.
    fn guard_drag(&mut self, ctx: &egui::Context, raw_input: &mut RawInput, is_down: impl Fn(PointerButton) -> bool) {
        let screen = raw_input.screen_rect.unwrap_or_else(|| ctx.content_rect());
        self.drag_guard.filter(&mut raw_input.events, screen, is_down);
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let screen = ctx.content_rect();

        // macOS may nudge a new window below the menu bar; put it back over the whole display.
        if self.frame < 3 {
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(self.origin));
            // With one overlay per display, only the cursor's display grabs keyboard focus at
            // start; otherwise whichever process starts last wins and ⌃1–5/Esc go to a screen
            // you're not looking at.
            if self.cursor_here {
                ctx.send_viewport_cmd(ViewportCommand::Focus);
            }
            self.frame += 1;
            ctx.request_repaint();
        }
        // Focus follows the mouse between displays, so shortcuts act on the screen you're on.
        let (pointer_here, focused) =
            ctx.input(|i| (i.pointer.hover_pos().is_some(), i.viewport().focused.unwrap_or(false)));
        if pointer_here && !focused {
            if !self.asked_focus {
                ctx.send_viewport_cmd(ViewportCommand::Focus);
                self.asked_focus = true;
            }
        } else {
            self.asked_focus = false;
        }
        if self.closing {
            return;
        }
        self.log_stats();
        if let Some(snap) = &mut self.snapshot {
            snap.tick(&ctx);
        }
        if self.debug.is_some() {
            ctx.request_repaint();
        }

        self.poll_reading(&ctx);
        if self.closing {
            return;
        }
        if let Some((area, _)) = &self.reading {
            // Waiting for the text: show the area being read, only Esc does anything.
            let area = *area;
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                return self.close(&ctx);
            }
            let painter = ui.painter();
            painter.image(self.texture.id(), screen, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
            dim_outside(painter, screen, Some(area));
            dashed_outline(painter, area, StrokeKind::Outside);
            toolbar::hint(&ctx, "Reading text…  ·", "Esc", 1.0);
            return;
        }

        self.handle_keys(&ctx, screen);
        if self.closing {
            return; // before a drag cut short by Esc counts as finished, and gets copied
        }
        if self.tool == Tool::Pixelate {
            // Build the mosaic as soon as the tool is picked, not on the first drag.
            self.ensure_mosaic(&ctx, screen);
        }
        self.hover.update(&ctx);
        let canvas = ui.interact(screen, ui.scope_id().with("canvas"), Sense::click_and_drag());
        if self.reading.is_none() {
            self.handle_pointer(ui, &canvas, screen);
        }
        if self.drag_guard.outside() {
            ctx.request_repaint_after(POLL_AWAY);
        }
        if self.closing {
            return;
        }
        if canvas.hovered() || canvas.dragged() {
            ctx.set_cursor_icon(self.cursor(&ctx));
        }

        // A selection held open with ⌘ is copied as soon as ⌘ is let go (and the mouse is up).
        if let Some(Adjusting { rect, grab: None }) = self.adjusting
            && !ctx.input(|i| i.pointer.any_down())
        {
            if !Self::command_held(&ctx) {
                self.copy_and_close(&ctx, rect, screen);
                return;
            }
            if !focused {
                ctx.request_repaint_after(POLL_AWAY); // letting go of ⌘ isn't reported here
            }
        }

        let pointer = ctx.input(|i| i.pointer.latest_pos()).map(|p| p.clamp(screen.min, screen.max));
        self.paint(ui.painter(), screen, pointer);
        self.show_editor(ui);
        if self.adjusting.is_some() {
            let release = if self.text { "Release ⌘ to copy the text" } else { "Release ⌘ to copy" };
            toolbar::hint(&ctx, &format!("{release}  ·  drag to move or resize  ·"), "⌘Z", 1.0);
            return;
        }
        if self.selecting.is_some() || self.drawing.is_some() || self.moving.is_some() {
            return; // keep the screen clear while dragging
        }

        let action = toolbar::show(
            &ctx,
            toolbar::State {
                tool: &mut self.tool,
                color: &mut self.color,
                width: &mut self.width,
                can_undo: !self.shapes.is_empty() || self.typing.is_some(),
                keys: &self.tool_keys,
                text: self.text,
            },
        );
        match action {
            Some(Action::Undo) if self.typing.is_some() => self.cancel_typing(),
            Some(Action::Undo) => {
                self.shapes.pop();
            }
            Some(Action::FullScreen) => self.copy_and_close(&ctx, screen, screen),
            Some(Action::Close) => self.close(&ctx),
            None => {}
        }
        if self.typing.is_some() {
            if self.tool == Tool::Text {
                toolbar::hint(&ctx, "Enter when you're done, ⇧ Enter for a new line  ·", "Esc", 1.0);
                return;
            }
            self.finish_typing(); // picked another tool
        }

        // A notice (no text found) replaces the usual hint and fades the same way.
        let since = self.notice.as_ref().map_or(self.opened, |(_, at)| *at);
        let age = since.elapsed().as_secs_f32();
        let opacity = (1.0 - (age - HINT_SECS) / 0.4).clamp(0.0, 1.0);
        let text = match self.tool {
            _ if self.notice.is_some() => self.notice.as_ref().map(|(m, _)| m.clone()).unwrap_or_default(),
            _ if self.text => "Click to copy the text in the highlight, drag for your own, scroll to resize  ·".to_string(),
            Tool::Select => "Click to capture the highlight, drag for your own, scroll to resize  ·".to_string(),
            tool => {
                let what = match tool {
                    Tool::Number => "Click to place 1, 2, 3…",
                    Tool::Pixelate => "Drag over anything private",
                    Tool::Text => "Click to type, drag text to move it",
                    _ => "Draw",
                };
                format!("{what}, then press {} and drag to capture  ·", hotkey::pretty(self.tool_keys.get(Tool::Select)))
            }
        };
        toolbar::hint(&ctx, &text, "Esc", opacity);
        // Nothing changes until the fade starts, so don't draw frames for nothing before that.
        if opacity >= 1.0 {
            ctx.request_repaint_after(Duration::from_secs_f32((HINT_SECS - age).max(0.0)));
        } else if opacity > 0.0 {
            ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcap::image::Rgba;

    /// An overlay on a 1000×600 display, driven with made-up input.
    struct Rig {
        ctx: egui::Context,
        overlay: Overlay,
        time: f64,
        button: bool,
    }

    impl Rig {
        fn new() -> Rig {
            let ctx = egui::Context::default();
            theme::apply(&ctx);
            let shot = Arc::new(RgbaImage::from_pixel(1000, 600, Rgba([255, 255, 255, 255])));
            let (_, snap) = mpsc::channel();
            let cfg = config::Config { save: Save { enabled: false, ..Default::default() }, ..Default::default() };
            let overlay = Overlay::new(&ctx, shot, Pos2::ZERO, None, snap, cfg, Jobs::default(), false);
            let mut rig = Rig { ctx, overlay, time: 0.0, button: false };
            rig.frame(vec![]);
            rig.frame(vec![]);
            rig
        }

        fn frame(&mut self, events: Vec<Event>) {
            self.time += 0.02;
            let mut raw = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 600.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let down = self.button;
            self.overlay.guard_drag(&self.ctx, &mut raw, |_| down);
            let mut out = self.ctx.clone().run_ui(raw, |ui| self.overlay.show(ui));
            out.textures_delta.clear();
        }

        fn mouse(&mut self, pressed: bool, x: f32, y: f32) {
            self.button = pressed;
            let event =
                Event::PointerButton { pos: pos2(x, y), button: PointerButton::Primary, pressed, modifiers: Modifiers::default() };
            self.frame(vec![Event::PointerMoved(pos2(x, y)), event]);
        }

        fn moved(&mut self, x: f32, y: f32) {
            self.frame(vec![Event::PointerMoved(pos2(x, y))]);
        }

        fn click(&mut self, x: f32, y: f32) {
            self.moved(x, y);
            self.mouse(true, x, y);
            self.mouse(false, x, y);
            self.time += 1.0; // not a double click
            self.frame(vec![]);
        }

        fn key(&mut self, key: Key, modifiers: Modifiers) {
            let event = Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers };
            self.frame(vec![Event::ModifiersChanged(modifiers), event]);
            let up = Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers };
            self.frame(vec![up, Event::ModifiersChanged(Modifiers::default())]);
        }

        fn write(&mut self, text: &str) {
            self.frame(vec![Event::Text(text.into())]);
        }

        fn texts(&self) -> Vec<&str> {
            let text = |s: &'_ Shape| matches!(s.kind, Kind::Text { .. });
            self.overlay
                .shapes
                .iter()
                .filter(|s| text(s))
                .map(|s| match &s.kind {
                    Kind::Text { text, .. } => text.as_str(),
                    _ => unreachable!(),
                })
                .collect()
        }
    }

    #[test]
    fn a_selection_dragged_onto_another_display_stays_and_follows_along_the_edge() {
        let mut rig = Rig::new();
        rig.moved(600.0, 100.0);
        rig.mouse(true, 600.0, 100.0);
        rig.moved(900.0, 200.0);
        // What macOS sends when the mouse crosses over: "left the window", then more drags.
        rig.frame(vec![Event::PointerGone]);
        rig.moved(1200.0, 300.0);
        rig.moved(1300.0, 400.0);
        assert_eq!(rig.overlay.selecting, Some((pos2(600.0, 100.0), pos2(1000.0, 400.0))));
        rig.moved(800.0, 500.0);
        assert_eq!(rig.overlay.selecting, Some((pos2(600.0, 100.0), pos2(800.0, 500.0))), "and back again");
        rig.frame(vec![Event::PointerGone]);
        rig.mouse(false, 1100.0, 450.0);
        assert_eq!(rig.overlay.copied, Some(Rect::from_min_max(pos2(600.0, 100.0), pos2(1000.0, 450.0))));
    }

    #[test]
    fn a_release_on_another_display_that_is_never_reported_still_finishes() {
        let mut rig = Rig::new();
        rig.moved(600.0, 100.0);
        rig.mouse(true, 600.0, 100.0);
        rig.moved(1200.0, 300.0);
        rig.frame(vec![Event::PointerGone]);
        rig.button = false;
        rig.frame(vec![]);
        assert_eq!(rig.overlay.copied, Some(Rect::from_min_max(pos2(600.0, 100.0), pos2(1000.0, 300.0))));
    }

    #[test]
    fn esc_during_a_drag_cancels_without_copying() {
        let mut rig = Rig::new();
        rig.moved(100.0, 100.0);
        rig.mouse(true, 100.0, 100.0);
        rig.moved(300.0, 300.0);
        assert!(rig.overlay.selecting.is_some());
        rig.key(Key::Escape, Modifiers::default());
        assert!(rig.overlay.closing);
        assert_eq!(rig.overlay.copied, None);
    }

    #[test]
    fn typing_places_text_and_leaves_shortcuts_alone() {
        let mut rig = Rig::new();
        rig.key(Key::T, Modifiers::default());
        assert!(rig.overlay.tool == Tool::Text);
        rig.click(200.0, 200.0);
        // `P` is the pen's key; while typing it's a letter.
        rig.key(Key::P, Modifiers::default());
        rig.write("Pay");
        rig.key(Key::Enter, Modifiers::SHIFT);
        rig.write("here");
        assert!(rig.overlay.tool == Tool::Text && rig.texts().is_empty());
        rig.key(Key::Enter, Modifiers::default());
        assert_eq!(rig.texts(), ["Pay\nhere"]);
        assert_eq!(rig.overlay.copied, None, "↩ finished the text, not the capture");
        rig.key(Key::P, Modifiers::default());
        assert!(rig.overlay.tool == Tool::Pen, "shortcuts work again");
    }

    #[test]
    fn clicking_elsewhere_keeps_the_text_and_esc_drops_it() {
        let mut rig = Rig::new();
        rig.overlay.tool = Tool::Text;
        rig.click(200.0, 200.0);
        rig.write("one");
        rig.click(200.0, 400.0);
        assert_eq!(rig.texts(), ["one"]);
        rig.write("two");
        rig.key(Key::Escape, Modifiers::default());
        assert_eq!(rig.texts(), ["one"]);
        assert!(!rig.overlay.closing, "Esc only dropped the text");
    }

    #[test]
    fn existing_text_can_be_changed_and_moved() {
        let mut rig = Rig::new();
        rig.overlay.tool = Tool::Text;
        rig.click(200.0, 200.0);
        rig.write("one");
        rig.key(Key::Enter, Modifiers::default());
        rig.click(210.0, 200.0);
        rig.write(" more");
        rig.key(Key::Enter, Modifiers::default());
        assert_eq!(rig.texts(), ["one more"]);

        let at = |rig: &Rig| match rig.overlay.shapes[0].kind {
            Kind::Text { at, .. } => at,
            _ => unreachable!(),
        };
        let before = at(&rig);
        rig.moved(210.0, 200.0);
        rig.mouse(true, 210.0, 200.0);
        rig.moved(300.0, 260.0);
        rig.mouse(false, 310.0, 270.0);
        assert_eq!(at(&rig), before + vec2(100.0, 70.0));
        assert!(rig.overlay.typing.is_none());
    }

    #[test]
    fn capturing_while_typing_includes_the_text() {
        let mut rig = Rig::new();
        rig.overlay.tool = Tool::Text;
        rig.click(200.0, 200.0);
        rig.write("note");
        let ctx = rig.ctx.clone();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 600.0));
        rig.overlay.copy_and_close(&ctx, screen, screen);
        assert_eq!(rig.texts(), ["note"]);
    }
}
