use std::{
    io,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32, RichText, Stroke};
use winit::window::Window;

use crate::{
    config::ImageFit,
    protocol::{self, Action, Output, Snapshot},
};

mod image;
mod keyboard;

#[derive(Clone, Copy)]
struct Screen {
    #[cfg(target_os = "linux")]
    position: [f32; 2],
    size: [f32; 2],
    #[cfg(target_os = "macos")]
    frame: objc2_foundation::NSRect,
    #[cfg(target_os = "linux")]
    physical_position: (i32, i32),
    #[cfg(target_os = "linux")]
    physical_size: (u32, u32),
}

#[derive(Debug, PartialEq, Eq)]
enum Readiness {
    Ready,
    Retry,
    DropPending,
    Fail,
}

fn readiness(root_ready: bool, pending: bool, exhausted: bool) -> Readiness {
    if !root_ready {
        if exhausted {
            Readiness::Fail
        } else {
            Readiness::Retry
        }
    } else if pending {
        if exhausted {
            Readiness::DropPending
        } else {
            Readiness::Retry
        }
    } else {
        Readiness::Ready
    }
}

#[cfg(any(target_os = "linux", test))]
fn physical_to_logical(origin: (i32, i32), size: (u32, u32), scale: f64) -> ([f32; 2], [f32; 2]) {
    (
        [
            origin.0 as f32 / scale as f32,
            origin.1 as f32 / scale as f32,
        ],
        [size.0 as f32 / scale as f32, size.1 as f32 / scale as f32],
    )
}

fn screens(root: &Window) -> Result<Vec<Screen>, String> {
    #[cfg(target_os = "macos")]
    {
        let _ = root;
        crate::macos_window::screens().map(|frames| {
            frames
                .into_iter()
                .map(|frame| Screen {
                    size: [frame.size.width as f32, frame.size.height as f32],
                    frame,
                })
                .collect()
        })
    }
    #[cfg(target_os = "linux")]
    {
        let mut monitors: Vec<_> = root.available_monitors().collect();
        if let Some(primary) = root.primary_monitor()
            && let Some(index) = monitors.iter().position(|monitor| *monitor == primary)
        {
            monitors.swap(0, index);
        }
        if monitors.is_empty() {
            return Err("no X11 displays are available".into());
        }
        Ok(monitors
            .into_iter()
            .map(|monitor| {
                let origin = monitor.position();
                let size = monitor.size();
                let physical_position = (origin.x, origin.y);
                let physical_size = (size.width, size.height);
                let (position, size) =
                    physical_to_logical(physical_position, physical_size, monitor.scale_factor());
                Screen {
                    position,
                    size,
                    physical_position,
                    physical_size,
                }
            })
            .collect())
    }
}

fn place_root(root: &Window, screen: Screen) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        crate::macos_window::configure_root(root, screen.frame)
    }
    #[cfg(target_os = "linux")]
    {
        use winit::dpi::{PhysicalPosition, PhysicalSize};
        let _ = root.request_inner_size(PhysicalSize::new(
            screen.physical_size.0,
            screen.physical_size.1,
        ));
        root.set_outer_position(PhysicalPosition::new(
            screen.physical_position.0,
            screen.physical_position.1,
        ));
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn root_ready(root: &Window, screen: Screen) -> bool {
    root.outer_position().is_ok_and(|position| {
        (position.x, position.y) == screen.physical_position && {
            let size = root.inner_size();
            (size.width, size.height) == screen.physical_size
        }
    })
}

#[cfg(target_os = "linux")]
fn align_child(context: &egui::Context, screen: Screen) -> bool {
    let pixels_per_point = context.pixels_per_point();
    let (position, size) = physical_to_logical(
        screen.physical_position,
        screen.physical_size,
        f64::from(pixels_per_point),
    );
    let (outer, inner) = context.input(|input| {
        let viewport = input.viewport();
        (viewport.outer_rect, viewport.inner_rect)
    });
    let near = |actual: f32, expected: f32| ((actual - expected) * pixels_per_point).abs() <= 1.0;
    let aligned = outer
        .is_some_and(|rect| near(rect.min.x, position[0]) && near(rect.min.y, position[1]))
        && inner.is_some_and(|rect| near(rect.width(), size[0]) && near(rect.height(), size[1]));
    if !aligned {
        context.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
            position[0],
            position[1],
        )));
        context.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
            size[0], size[1],
        )));
    }
    aligned
}

fn child_title(index: usize) -> String {
    format!("Break reminder {} screen {index}", std::process::id())
}

fn base_viewport(size: [f32; 2], title: String) -> egui::ViewportBuilder {
    let viewport = egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size(size)
        .with_decorations(false)
        .with_transparent(true)
        .with_has_shadow(false)
        .with_resizable(false)
        .with_active(false)
        .with_always_on_top();
    #[cfg(target_os = "linux")]
    let viewport = viewport
        .with_window_type(egui::X11WindowType::Notification)
        .with_override_redirect(true);
    viewport
}

fn viewport(screen: Screen, title: String) -> egui::ViewportBuilder {
    let viewport = base_viewport(screen.size, title);
    #[cfg(target_os = "macos")]
    {
        viewport.with_visible(false)
    }
    #[cfg(target_os = "linux")]
    {
        viewport.with_position(screen.position)
    }
}

pub fn run() -> Result<(), String> {
    let mut stdin = io::stdin();
    let snapshot = protocol::read_snapshot(&mut stdin)
        .map_err(|error| format!("invalid overlay settings: {error}"))?;
    let mut options = eframe::NativeOptions {
        viewport: base_viewport([900.0, 600.0], "Break reminder".into()),
        ..Default::default()
    };
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        options.event_loop_builder = Some(Box::new(|builder| {
            builder.with_activation_policy(ActivationPolicy::Accessory);
            builder.with_default_menu(false);
            builder.with_activate_ignoring_other_apps(false);
        }));
    }
    #[cfg(target_os = "linux")]
    {
        use winit::platform::x11::EventLoopBuilderExtX11;
        options.event_loop_builder = Some(Box::new(|builder| {
            builder.with_x11();
        }));
    }
    eframe::run_native(
        "break-reminder-overlay",
        options,
        Box::new(move |creation| {
            let root = creation
                .winit_window()
                .ok_or_else(|| io::Error::other("overlay root window is unavailable"))?
                .clone();
            let screens = screens(&root).map_err(io::Error::other)?;
            let shortcuts =
                keyboard::Shortcuts::new(creation.egui_ctx.clone()).map_err(io::Error::other)?;
            place_root(&root, screens[0]).map_err(io::Error::other)?;
            let context = creation.egui_ctx.clone();
            Overlay::install_fonts(&context);
            Overlay::install_visuals(&context, &snapshot);
            let (sender, receiver) = mpsc::channel();
            thread::spawn(move || {
                let result = protocol::read_start(&mut stdin).map_err(|error| error.to_string());
                let _ = sender.send(result);
                context.request_repaint();
            });
            Ok(Box::new(Overlay::new(
                snapshot, receiver, root, screens, shortcuts,
            )))
        }),
    )
    .map_err(|error| format!("cannot open reminder: {error}"))
}

/// Enlarges the popup's text, controls, and spacing together; sizes below are at 1.0.
const SCALE: f32 = 1.35;
const PROGRESS_WIDTH: f32 = 240.0 * SCALE;

/// Opaque tones derived from the configured colors.
#[derive(Clone, Copy)]
struct Palette {
    background: Color32,
    foreground: Color32,
    accent: Color32,
    /// Secondary text: 6:1 or better on the default background, even over a light window.
    muted: Color32,
    /// Decorative outlines only; too faint for text.
    faint: Color32,
    /// Progress track and button outlines; visible whatever shows through the background.
    hairline: Color32,
}

impl Palette {
    fn new(snapshot: &Snapshot) -> Self {
        let background = Overlay::color(&snapshot.background_color);
        let foreground = Overlay::color(&snapshot.text_color);
        Self {
            background,
            foreground,
            accent: Overlay::color(&snapshot.accent_color),
            muted: background.lerp_to_gamma(foreground, 0.70),
            faint: background.lerp_to_gamma(foreground, 0.46),
            hairline: background.lerp_to_gamma(foreground, 0.24),
        }
    }
}

struct Overlay {
    shortcuts: keyboard::Shortcuts,
    snapshot: Snapshot,
    image: Option<(egui::TextureHandle, ImageFit)>,
    image_attempted: bool,
    start: Receiver<Result<(), String>>,
    deadline: Option<Instant>,
    output: Output<io::Stdout>,
    root: std::sync::Arc<Window>,
    root_screen: Screen,
    secondary: Vec<(usize, Screen)>,
    first_frame: Option<u64>,
    readiness_attempts: u8,
    ready: bool,
    finished: bool,
}

impl Overlay {
    fn new(
        snapshot: Snapshot,
        start: Receiver<Result<(), String>>,
        root: std::sync::Arc<Window>,
        screens: Vec<Screen>,
        shortcuts: keyboard::Shortcuts,
    ) -> Self {
        Self {
            shortcuts,
            snapshot,
            image: None,
            image_attempted: false,
            start,
            deadline: None,
            output: Output::new(io::stdout()),
            root,
            root_screen: screens[0],
            secondary: screens.into_iter().enumerate().skip(1).collect(),
            first_frame: None,
            readiness_attempts: 0,
            ready: false,
            finished: false,
        }
    }

    fn finish(&mut self, action: Action, context: &egui::Context) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Err(error) = self.output.terminal(action) {
            log::error!(target: "overlay_action", "cannot send reminder action: {error}");
        }
        context.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
    }

    fn drop_pending(&mut self, pending: &[usize], context: &egui::Context) {
        if pending.is_empty() {
            return;
        }
        for index in pending {
            log::warn!(target: "overlay_display_skipped",
                "skipping reminder display {index}: window did not stay at its display bounds"
            );
        }
        self.secondary.retain(|(index, _)| !pending.contains(index));
        // Egui closes omitted immediate viewports on the next parent pass.
        context.request_repaint();
    }

    fn color(hex: &str) -> Color32 {
        Color32::from_rgb(
            u8::from_str_radix(&hex[1..3], 16).expect("validated color"),
            u8::from_str_radix(&hex[3..5], 16).expect("validated color"),
            u8::from_str_radix(&hex[5..7], 16).expect("validated color"),
        )
    }

    /// Uses the macOS system font (SF Pro) when present; otherwise egui's bundled font.
    fn install_fonts(context: &egui::Context) {
        #[cfg(target_os = "macos")]
        match std::fs::read("/System/Library/Fonts/SFNS.ttf") {
            Ok(bytes) => {
                let mut fonts = egui::FontDefinitions::default();
                fonts.font_data.insert(
                    "system-ui".into(),
                    std::sync::Arc::new(egui::FontData::from_owned(bytes)),
                );
                fonts
                    .families
                    .entry(egui::FontFamily::Proportional)
                    .or_default()
                    .insert(0, "system-ui".into());
                context.set_fonts(fonts);
            }
            Err(error) => {
                log::warn!(target: "overlay_font", "cannot load the system font: {error}");
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = context;
    }

    /// `size` is before [`SCALE`]. Weight and optical size only take effect with the
    /// variable system font.
    fn text(text: impl Into<String>, size: f32, weight: f32, color: Color32) -> RichText {
        let size = size * SCALE;
        RichText::new(text)
            .size(size)
            .color(color)
            .variation(b"wght", weight)
            .variation(b"opsz", size.clamp(17.0, 96.0))
    }

    fn eyebrow(text: &str, color: Color32) -> RichText {
        Self::text(text, 12.0, 600.0, color).extra_letter_spacing(1.6 * SCALE)
    }

    fn install_visuals(context: &egui::Context, snapshot: &Snapshot) {
        let Palette {
            background,
            foreground,
            accent,
            hairline,
            ..
        } = Palette::new(snapshot);
        let mut visuals = egui::Visuals::dark();
        visuals.override_text_color = Some(foreground);
        visuals.widgets.inactive.bg_fill = background.lerp_to_gamma(foreground, 0.16);
        visuals.widgets.inactive.weak_bg_fill = visuals.widgets.inactive.bg_fill;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, hairline);
        visuals.widgets.hovered.bg_fill = background.lerp_to_gamma(accent, 0.22);
        visuals.widgets.hovered.weak_bg_fill = visuals.widgets.hovered.bg_fill;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.5, accent);
        visuals.widgets.active.bg_fill = background.lerp_to_gamma(accent, 0.34);
        visuals.widgets.active.weak_bg_fill = visuals.widgets.active.bg_fill;
        visuals.widgets.active.bg_stroke = Stroke::new(1.5, accent);
        visuals.selection.stroke = Stroke::new(1.5, accent);
        context.set_visuals(visuals);
    }

    fn image_slot(ui: &mut egui::Ui, (texture, fit): &(egui::TextureHandle, ImageFit)) {
        let bounds = egui::vec2(ui.available_width().min(640.0), 280.0);
        let (rect, _) = ui.allocate_exact_size(bounds, egui::Sense::hover());
        let (size, uv) = image::geometry(texture.size_vec2(), bounds, *fit);
        egui::Image::from_texture(texture)
            .fit_to_exact_size(size)
            .maintain_aspect_ratio(false)
            .uv(uv)
            .corner_radius(12)
            .paint_at(ui, egui::Rect::from_center_size(rect.center(), size));
    }

    fn galley(ui: &egui::Ui, text: RichText) -> std::sync::Arc<egui::Galley> {
        egui::WidgetText::from(text).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Body,
        )
    }

    /// Paints `m:ss` in equal-width digit cells so the readout holds still as it ticks;
    /// egui cannot select the font's tabular figures.
    fn countdown(ui: &mut egui::Ui, seconds: u64, color: Color32) -> egui::Response {
        let label = format!("{}:{:02}", seconds / 60, seconds % 60);
        let glyph = |c: char| Self::galley(ui, Self::text(c, 132.0, 200.0, color));
        let digit = ('0'..='9').map(|c| glyph(c).size().x).fold(0.0, f32::max);
        let cells: Vec<_> = label
            .chars()
            .map(|c| {
                let galley = glyph(c);
                let width = if c.is_ascii_digit() {
                    digit
                } else {
                    galley.size().x
                };
                (galley, width)
            })
            .collect();
        let size = egui::vec2(
            cells.iter().map(|(_, width)| width).sum(),
            cells[0].0.size().y,
        );
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
        let mut left = rect.left();
        for (galley, width) in cells {
            let position = egui::pos2(left + (width - galley.size().x) / 2.0, rect.top());
            ui.painter().galley(position, galley, color);
            left += width;
        }
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &label));
        response
    }

    fn progress(ui: &mut egui::Ui, remaining_fraction: f32, palette: Palette) {
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(PROGRESS_WIDTH, 3.0 * SCALE),
            egui::Sense::hover(),
        );
        ui.painter()
            .rect_filled(rect, 1.5 * SCALE, palette.hairline);
        let mut filled = rect;
        filled.set_width(PROGRESS_WIDTH * remaining_fraction.clamp(0.0, 1.0));
        ui.painter()
            .rect_filled(filled, 1.5 * SCALE, palette.accent);
    }

    /// About one repaint per physical pixel of progress, capped at 60 fps and at the
    /// 250 ms the seconds readout needs.
    fn repaint_interval(duration_seconds: u32, pixels_per_point: f32) -> Duration {
        Duration::from_secs_f32(duration_seconds as f32 / (PROGRESS_WIDTH * pixels_per_point))
            .clamp(Duration::from_millis(16), Duration::from_millis(250))
    }

    fn focus_ring(ui: &egui::Ui, response: &egui::Response, accent: Color32, scroll: bool) {
        if response.enabled() && ui.memory(|memory| memory.has_focus(response.id)) {
            if scroll && response.gained_focus() {
                response.scroll_to_me(None);
            }
            ui.painter().rect_stroke(
                response.rect.shrink(1.0),
                10.0 * SCALE,
                Stroke::new(2.0, accent),
                egui::StrokeKind::Inside,
            );
        }
    }

    fn background_fill(snapshot: &Snapshot) -> Color32 {
        let background = Self::color(&snapshot.background_color);
        let opacity_percent = 100 - snapshot.background_transparency_percent;
        let alpha = ((opacity_percent * 255 + 50) / 100) as u8;
        Color32::from_rgba_unmultiplied(background.r(), background.g(), background.b(), alpha)
    }

    fn centered_column(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) -> egui::Rect {
        let available = ui.available_rect_before_wrap();
        let width = (available.width() - 40.0).clamp(1.0, 680.0);
        let left = available.center().x - width / 2.0;
        let rect = egui::Rect::from_min_size(
            egui::pos2(left, available.top()),
            egui::vec2(width, available.height()),
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Center)),
            add_contents,
        )
        .response
        .rect
    }

    fn actions(ui: &mut egui::Ui, snapshot: &Snapshot, enabled: bool) -> Option<Action> {
        // Native shortcuts enforce the delay; egui must not activate focused buttons by key.
        ui.input_mut(|input| {
            input.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
            input.consume_key(egui::Modifiers::NONE, egui::Key::Space);
        });
        let width = ui.available_width();
        let palette = Palette::new(snapshot);
        let mut choice = None;
        ui.add_enabled_ui(enabled, |ui| {
            ui.label(Self::eyebrow("POSTPONE", palette.muted));
            ui.add_space(12.0 * SCALE);
            let chip = egui::vec2(112.0, 40.0) * SCALE;
            let gap = 10.0 * SCALE;
            let columns = (((width + gap) / (chip.x + gap)) as usize)
                .clamp(1, 4)
                .min(snapshot.postpone_minutes.len());
            for (row_index, row) in snapshot.postpone_minutes.chunks(columns).enumerate() {
                if row_index > 0 {
                    ui.add_space(gap);
                }
                let row_width = chip.x * row.len() as f32 + gap * (row.len() - 1) as f32;
                ui.allocate_ui_with_layout(
                    egui::vec2(row_width, chip.y),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for (offset, minutes) in row.iter().enumerate() {
                            let label = format!("{minutes} min");
                            let button = ui.add_sized(
                                chip,
                                egui::Button::new(Self::text(
                                    label,
                                    15.0,
                                    500.0,
                                    palette.foreground,
                                ))
                                .corner_radius(10.0 * SCALE),
                            );
                            Self::focus_ring(ui, &button, palette.accent, true);
                            if button.clicked() {
                                choice = Some(Action::Postpone(row_index * columns + offset));
                            }
                        }
                    },
                );
            }
            ui.add_space(20.0 * SCALE);
            let keycap = egui::Id::new("skip-keycap");
            let hint = Self::galley(ui, Self::text("esc", 11.0, 500.0, palette.muted));
            // The atom includes a lead that separates the keycap from the label.
            let keycap_size = egui::vec2(hint.size().x + 18.0 * SCALE, 20.0 * SCALE);
            let skip = ui
                .allocate_ui_with_layout(
                    egui::vec2(232.0, 40.0) * SCALE,
                    egui::Layout::centered_and_justified(egui::Direction::TopDown),
                    |ui| {
                        egui::Button::new((
                            Self::text("Skip this break", 15.0, 500.0, palette.muted),
                            egui::Atom::custom(keycap, keycap_size),
                        ))
                        .frame_when_inactive(false)
                        .corner_radius(10.0 * SCALE)
                        .atom_ui(ui)
                    },
                )
                .inner;
            if let Some(rect) = skip.rect(keycap) {
                let cap = egui::Rect::from_min_max(
                    egui::pos2(rect.left() + 6.0 * SCALE, rect.top()),
                    rect.max,
                );
                ui.painter().rect_stroke(
                    cap,
                    5.0 * SCALE,
                    Stroke::new(1.0, palette.faint),
                    egui::StrokeKind::Inside,
                );
                ui.painter()
                    .galley(cap.center() - hint.size() / 2.0, hint, palette.muted);
            }
            let skip = skip.response;
            let focus_id = egui::Id::new(("initial-skip-focus", ui.ctx().viewport_id()));
            let initial =
                enabled && !ui.data(|data| data.get_temp::<bool>(focus_id).unwrap_or(false));
            if initial {
                skip.request_focus();
                ui.data_mut(|data| data.insert_temp(focus_id, true));
            }
            // Highlighting Skip at START must not scroll the countdown off a short display.
            Self::focus_ring(ui, &skip, palette.accent, !initial);
            if skip.clicked() {
                choice = Some(Action::Skip);
            }
        });
        choice
    }

    fn paint(&self, ui: &mut egui::Ui, now: Instant) -> Option<Action> {
        let remaining = self
            .deadline
            .map(|deadline| deadline.saturating_duration_since(now));
        let mut choice = None;
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Self::background_fill(&self.snapshot)))
            .show(ui, |ui| {
                choice = Self::content(ui, &self.snapshot, self.image.as_ref(), remaining);
            });
        choice
    }

    /// `remaining` is `None` until START; the readout then shows the full duration.
    fn content(
        ui: &mut egui::Ui,
        snapshot: &Snapshot,
        image: Option<&(egui::TextureHandle, ImageFit)>,
        remaining: Option<Duration>,
    ) -> Option<Action> {
        let palette = Palette::new(snapshot);
        let total = Duration::from_secs(u64::from(snapshot.duration_seconds));
        let left = remaining.unwrap_or(total);
        let viewport_height = ui.available_height();
        let height_id = egui::Id::new(("reminder-content-height", ui.ctx().viewport_id()));
        let measured = ui
            .data(|data| data.get_temp::<f32>(height_id))
            .unwrap_or(0.0);
        let mut height = measured;
        let mut choice = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Slightly above center reads as centered.
                ui.add_space(((viewport_height - measured) / 2.0 - 16.0).max(32.0));
                height = Self::centered_column(ui, |ui| {
                    // Spacing below is explicit.
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(Self::eyebrow("BREAK REMINDER", palette.muted));
                    ui.add_space(14.0 * SCALE);
                    Self::countdown(
                        ui,
                        left.as_millis().div_ceil(1000) as u64,
                        palette.foreground,
                    );
                    ui.add_space(14.0 * SCALE);
                    Self::progress(ui, left.as_secs_f32() / total.as_secs_f32(), palette);
                    ui.add_space(48.0 * SCALE);
                    if let Some(image) = image {
                        Self::image_slot(ui, image);
                        ui.add_space(40.0 * SCALE);
                    }
                    ui.add(
                        egui::Label::new(Self::text(
                            &snapshot.title,
                            34.0,
                            600.0,
                            palette.foreground,
                        ))
                        .wrap(),
                    );
                    ui.add_space(10.0 * SCALE);
                    ui.add(
                        egui::Label::new(Self::text(&snapshot.message, 18.0, 400.0, palette.muted))
                            .wrap(),
                    );
                    ui.add_space(48.0 * SCALE);
                    choice = Self::actions(ui, snapshot, remaining.is_some());
                })
                .height();
                ui.add_space(32.0);
            });
        if (height - measured).abs() > 0.5 {
            ui.data_mut(|data| data.insert_temp(height_id, height));
            // Re-run the pass with the measured height so the first painted frame is centered.
            ui.ctx().request_discard("center reminder content");
        }
        choice
    }
}

impl eframe::App for Overlay {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        Color32::TRANSPARENT.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let context = ui.ctx().clone();
        if !self.image_attempted {
            self.image_attempted = true;
            if let Some(configured) = &self.snapshot.image {
                match image::load(
                    &configured.path,
                    context.input(|input| input.max_texture_side),
                ) {
                    Ok(pixels) => {
                        self.image = Some((
                            context.load_texture(
                                "break-reminder-image",
                                pixels,
                                egui::TextureOptions::LINEAR
                                    .with_mipmap_mode(Some(egui::TextureFilter::Linear)),
                            ),
                            configured.fit,
                        ));
                    }
                    Err(error) => {
                        log::warn!(target: "overlay_image", "cannot display {}: {error}", configured.path.display());
                    }
                }
            }
        }
        if self.ready && self.deadline.is_none() {
            match self.start.try_recv() {
                Ok(Ok(())) => {
                    self.deadline = Some(
                        Instant::now()
                            + Duration::from_secs(u64::from(self.snapshot.duration_seconds)),
                    );
                }
                Ok(Err(error)) => {
                    log::error!(target: "overlay_control", "invalid overlay control: {error}");
                    context.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                Err(TryRecvError::Disconnected) => {
                    log::error!(target: "overlay_control", "overlay control pipe closed before START");
                    context.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        let now = Instant::now();
        let started = self.deadline.map(|deadline| {
            deadline - Duration::from_secs(u64::from(self.snapshot.duration_seconds))
        });
        let mut choice = match self.shortcuts.poll(started) {
            Ok(true) => Some(Action::Skip),
            Ok(false) => None,
            Err(error) => {
                log::error!(target: "overlay_keyboard", "{error}");
                context.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        };
        choice = choice.or_else(|| self.paint(ui, now));
        let mut failed = Vec::new();
        let mut pending = Vec::new();
        for (index, screen) in self.secondary.iter().copied() {
            let title = child_title(index);
            let mut child_error = None;
            #[cfg(target_os = "linux")]
            let mut child_ready = true;
            context.show_viewport_immediate(
                egui::ViewportId::from_hash_of(("break-reminder-screen", index)),
                viewport(screen, title.clone()),
                |ui, class| {
                    if class != egui::ViewportClass::Immediate {
                        child_error = Some("multi-monitor viewports are unavailable".to_owned());
                        return;
                    }
                    #[cfg(target_os = "macos")]
                    if let Err(error) = crate::macos_window::configure_child(&title, screen.frame) {
                        child_error = Some(error);
                        return;
                    }
                    #[cfg(target_os = "linux")]
                    {
                        child_ready = align_child(ui.ctx(), screen);
                    }
                    choice = choice.or_else(|| self.paint(ui, now));
                },
            );
            if let Some(error) = child_error {
                log::warn!(target: "overlay_display_skipped", "skipping reminder display {index}: {error}");
                failed.push(index);
                continue;
            }
            #[cfg(target_os = "macos")]
            let child_ready = match crate::macos_window::show_child(&title, screen.frame) {
                Ok(visible) => visible,
                Err(error) => {
                    log::warn!(target: "overlay_display_skipped", "skipping reminder display {index}: {error}");
                    failed.push(index);
                    continue;
                }
            };
            if !child_ready {
                pending.push(index);
            }
        }
        if !failed.is_empty() {
            self.secondary.retain(|(index, _)| !failed.contains(index));
            // A child shown in this pass is removed after a following pass omits it.
            context.request_repaint();
        }
        if self.ready {
            self.drop_pending(&pending, &context);
        }

        if let Some(action) = choice {
            self.finish(action, &context);
            return;
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.finish(Action::Elapsed, &context);
            return;
        }
        if self.first_frame.is_none() {
            self.first_frame = Some(context.cumulative_frame_nr_for(egui::ViewportId::ROOT));
            context.request_repaint();
        } else if !self.ready
            && self.first_frame.is_some_and(|first| {
                context.cumulative_frame_nr_for(egui::ViewportId::ROOT) > first
            })
        {
            #[cfg(target_os = "macos")]
            let root_ready = crate::macos_window::root_ready(&self.root, self.root_screen.frame);
            #[cfg(target_os = "linux")]
            let root_ready = root_ready(&self.root, self.root_screen);
            if root_ready {
                self.shortcuts.visible(now);
            }
            let exhausted = self.readiness_attempts >= 8;
            match readiness(root_ready, !pending.is_empty(), exhausted) {
                Readiness::Retry => {
                    self.readiness_attempts += 1;
                    if let Err(error) = place_root(&self.root, self.root_screen) {
                        log::error!(target: "overlay_position", "cannot reposition reminder root: {error}");
                        context.send_viewport_cmd_to(
                            egui::ViewportId::ROOT,
                            egui::ViewportCommand::Close,
                        );
                        return;
                    }
                    context.request_repaint_after(Duration::from_millis(50));
                    return;
                }
                Readiness::DropPending => self.drop_pending(&pending, &context),
                Readiness::Fail => {
                    log::error!(target: "overlay_readiness", "reminder root did not become ready at its display bounds");
                    context
                        .send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
                    return;
                }
                Readiness::Ready => {}
            }
            if let Err(error) = self.output.ready() {
                log::error!(target: "overlay_readiness", "cannot send reminder readiness: {error}");
                context.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            self.ready = true;
            context.request_repaint();
        } else if !self.ready {
            context.request_repaint();
        }
        if let Some(deadline) = self.deadline {
            context.request_repaint_after(deadline.saturating_duration_since(Instant::now()).min(
                Self::repaint_interval(self.snapshot.duration_seconds, context.pixels_per_point()),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use eframe::egui::{self, Rect, pos2, vec2};

    use super::{Overlay, Readiness, physical_to_logical, readiness};
    use crate::{
        config::Config,
        protocol::{Action, Snapshot},
    };

    fn action_frame(
        context: &egui::Context,
        enabled: bool,
        events: Vec<egui::Event>,
    ) -> Option<Action> {
        let snapshot = Snapshot::from_config(&Config::default());
        let mut action = None;
        let output = context.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                events,
                ..Default::default()
            },
            |ui| {
                Overlay::centered_column(ui, |ui| {
                    action = Overlay::actions(ui, &snapshot, enabled);
                });
            },
        );
        output.drop_without_applying_deltas();
        action
    }

    /// Moves egui's selection from Skip, the last control, to the action before it.
    /// egui applies Shift+Tab on the following pass.
    fn select_previous_action(context: &egui::Context) {
        let shift_tab = egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        };
        action_frame(context, true, vec![shift_tab]);
        action_frame(context, true, vec![]);
    }

    fn press(key: egui::Key) -> Vec<egui::Event> {
        vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]
    }

    #[test]
    fn skip_is_highlighted_without_local_keyboard_activation() {
        for key in [egui::Key::Enter, egui::Key::Space] {
            let context = egui::Context::default();
            assert_eq!(action_frame(&context, true, press(key)), None);
            let context = egui::Context::default();
            assert_eq!(action_frame(&context, true, vec![]), None);
            assert!(context.memory(|memory| memory.focused().is_some()));
            assert_eq!(action_frame(&context, true, press(key)), None);
        }
    }

    #[test]
    fn skip_uses_hover_and_pressed_styles_without_changing_keyboard_selection() {
        let context = egui::Context::default();
        let snapshot = Snapshot::from_config(&Config::default());
        Overlay::install_visuals(&context, &snapshot);
        action_frame(&context, true, vec![]);
        let skip_id = context.memory(|memory| memory.focused()).unwrap();
        select_previous_action(&context);
        let selected_id = context.memory(|memory| memory.focused()).unwrap();
        assert_ne!(selected_id, skip_id);
        let skip_rect = context.read_response(skip_id).unwrap().rect;

        for pressed in [false, true] {
            let mut events = vec![egui::Event::PointerMoved(skip_rect.center())];
            if pressed {
                events.push(egui::Event::PointerButton {
                    pos: skip_rect.center(),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            // Button styles use the preceding pass's response.
            action_frame(&context, true, events);
            let output = context.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                    ..Default::default()
                },
                |ui| {
                    Overlay::centered_column(ui, |ui| {
                        assert_eq!(Overlay::actions(ui, &snapshot, true), None);
                    });
                },
            );
            let style = context.global_style();
            let expected = if pressed {
                &style.visuals.widgets.active
            } else {
                &style.visuals.widgets.hovered
            };
            assert!(
                output.shapes.iter().any(|shape| {
                    matches!(&shape.shape, egui::epaint::Shape::Rect(rect)
                    if rect.rect.contains(skip_rect.center()) && rect.fill == expected.weak_bg_fill
                        && rect.stroke == expected.bg_stroke)
                }),
                "Skip did not use the expected style with pressed={pressed}"
            );
            if !pressed {
                assert_eq!(context.memory(|memory| memory.focused()), Some(selected_id));
            }
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn mouse_movement_and_native_focus_updates_keep_the_selected_action_highlighted() {
        let context = egui::Context::default();
        let snapshot = Snapshot::from_config(&Config::default());
        let accent = Overlay::color(&snapshot.accent_color);
        action_frame(&context, true, vec![]);
        let skip_id = context.memory(|memory| memory.focused()).unwrap();
        let skip_rect = context.read_response(skip_id).unwrap().rect;

        for stage in 0..2 {
            if stage == 1 {
                select_previous_action(&context);
            }
            let selected_id = context.memory(|memory| memory.focused()).unwrap();
            if stage == 1 {
                assert_ne!(selected_id, skip_id);
            }
            for (focused, position) in [
                (true, skip_rect.center()),
                (
                    false,
                    pos2(skip_rect.center().x, skip_rect.bottom() + 100.0),
                ),
                (true, pos2(20.0, 20.0)),
                (false, pos2(40.0, 40.0)),
                (true, skip_rect.center()),
            ] {
                let mut choice = None;
                let output = context.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                        focused,
                        events: vec![
                            egui::Event::PointerMoved(position),
                            egui::Event::WindowFocused(focused),
                        ],
                        ..Default::default()
                    },
                    |ui| {
                        Overlay::centered_column(ui, |ui| {
                            choice = Overlay::actions(ui, &snapshot, true);
                        });
                    },
                );
                assert_eq!(choice, None);
                assert_eq!(context.memory(|memory| memory.focused()), Some(selected_id));
                let selected_rect = context.read_response(selected_id).unwrap().rect.shrink(1.0);
                assert!(output.shapes.iter().any(|shape| {
                    matches!(&shape.shape, egui::epaint::Shape::Rect(rect)
                        if rect.rect == selected_rect && rect.stroke == egui::Stroke::new(2.0, accent))
                }), "selection ring disappeared with native focused={focused}");
                output.drop_without_applying_deltas();
            }
        }
        assert_eq!(action_frame(&context, true, press(egui::Key::Enter)), None);
    }

    #[test]
    fn background_transparency_changes_alpha_and_preserves_the_default() {
        let mut snapshot = Snapshot::from_config(&Config::default());
        assert_eq!(Overlay::background_fill(&snapshot).a(), 217);
        for (percent, alpha) in [(0, 255), (15, 217), (35, 166), (50, 128), (100, 0)] {
            snapshot.background_transparency_percent = percent;
            assert_eq!(
                Overlay::background_fill(&snapshot).a(),
                alpha,
                "transparency={percent}%"
            );
        }
    }

    #[test]
    fn every_postpone_row_is_centered_at_all_column_counts() {
        for width in [240.0, 360.0, 480.0, 800.0] {
            for count in 1..=12 {
                let context = egui::Context::default();
                let mut snapshot = Snapshot::from_config(&Config::default());
                snapshot.postpone_minutes = (1..=count).collect();
                let mut center = 0.0;
                let output = context.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(width, 900.0))),
                        ..Default::default()
                    },
                    |ui| {
                        Overlay::centered_column(ui, |ui| {
                            center = ui.max_rect().center().x;
                            Overlay::actions(ui, &snapshot, true);
                        });
                    },
                );
                let labels: Vec<_> = output
                    .shapes
                    .iter()
                    .filter_map(|shape| {
                        if let egui::epaint::Shape::Text(text) = &shape.shape
                            && text.galley.text().ends_with(" min")
                        {
                            Some(text.pos + text.galley.size() / 2.0)
                        } else {
                            None
                        }
                    })
                    .collect();
                assert_eq!(labels.len(), count as usize);
                for label in &labels {
                    let row: Vec<_> = labels
                        .iter()
                        .filter(|other| (other.y - label.y).abs() < 1.0)
                        .collect();
                    let row_center = (row.first().unwrap().x + row.last().unwrap().x) / 2.0;
                    assert!(
                        (row_center - center).abs() < 1.0,
                        "width={width}, choices={count}, row center={row_center}, column center={center}"
                    );
                }
                output.drop_without_applying_deltas();
            }
        }
    }

    /// Renders the whole reminder once and returns each painted text with its rectangle.
    fn page(
        context: &egui::Context,
        size: egui::Vec2,
        snapshot: &Snapshot,
        image: Option<&(egui::TextureHandle, crate::config::ImageFit)>,
        remaining: Option<Duration>,
    ) -> Vec<(String, Rect)> {
        let output = context.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), size)),
                ..Default::default()
            },
            |ui| {
                Overlay::content(ui, snapshot, image, remaining);
            },
        );
        let texts = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(text) => Some((
                    text.galley.text().to_owned(),
                    Rect::from_min_size(text.pos, text.galley.size()),
                )),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        texts
    }

    fn top(texts: &[(String, Rect)], wanted: &str) -> f32 {
        texts
            .iter()
            .find(|(text, _)| text == wanted)
            .unwrap_or_else(|| panic!("{wanted:?} was not painted"))
            .1
            .top()
    }

    #[test]
    fn image_area_appears_only_with_an_image_and_content_is_centered_on_first_pass() {
        let context = egui::Context::default();
        let snapshot = Snapshot::from_config(&Config::default());
        let texture = context.load_texture(
            "test-image",
            egui::ColorImage::filled([1600, 1200], egui::Color32::WHITE),
            egui::TextureOptions::LINEAR,
        );
        let picture = (texture, crate::config::ImageFit::Contain);
        let mut title_offsets = Vec::new();
        for image in [None, Some(&picture)] {
            let context = egui::Context::default();
            let texts = page(&context, vec2(1280.0, 1200.0), &snapshot, image, None);
            let eyebrow = top(&texts, "BREAK REMINDER");
            title_offsets.push(top(&texts, &snapshot.title) - eyebrow);
            // One run_ui call: the discarded measuring pass must already center the content.
            let height = context
                .data(|data| {
                    data.get_temp::<f32>(egui::Id::new((
                        "reminder-content-height",
                        egui::ViewportId::ROOT,
                    )))
                })
                .unwrap();
            let expected = (1200.0 - height) / 2.0 - 16.0;
            assert!(
                (eyebrow - expected).abs() < 0.5,
                "image={}: top {eyebrow}, expected {expected}",
                image.is_some()
            );
        }
        assert!(
            (title_offsets[1] - title_offsets[0] - (280.0 + 40.0 * super::SCALE)).abs() < 0.5,
            "{title_offsets:?}"
        );
    }

    #[test]
    fn initial_skip_highlight_keeps_the_countdown_in_view_on_short_displays() {
        let context = egui::Context::default();
        let mut snapshot = Snapshot::from_config(&Config::default());
        snapshot.postpone_minutes = (1..=12).collect();
        for pass in 0..3 {
            let texts = page(
                &context,
                vec2(800.0, 600.0),
                &snapshot,
                None,
                Some(Duration::from_secs(20)),
            );
            assert_eq!(top(&texts, "BREAK REMINDER"), 32.0, "pass {pass} scrolled");
        }
        let height = context
            .data(|data| {
                data.get_temp::<f32>(egui::Id::new((
                    "reminder-content-height",
                    egui::ViewportId::ROOT,
                )))
            })
            .unwrap();
        assert!(
            height + 64.0 > 600.0,
            "content must overflow for this check to mean anything"
        );
        assert!(context.memory(|memory| memory.focused().is_some()));
    }

    #[test]
    fn countdown_digits_keep_a_fixed_width() {
        let context = egui::Context::default();
        Overlay::install_fonts(&context);
        let mut widths = Vec::new();
        for seconds in [0, 11, 18, 41, 59, 61] {
            let output = context.run_ui(egui::RawInput::default(), |ui| {
                widths.push(
                    Overlay::countdown(ui, seconds, egui::Color32::WHITE)
                        .rect
                        .width(),
                );
            });
            output.drop_without_applying_deltas();
        }
        assert!(
            widths.iter().all(|width| (width - widths[0]).abs() < 0.01),
            "{widths:?}"
        );
    }

    #[test]
    fn repaint_interval_tracks_progress_pixels_within_bounds() {
        let retina = Overlay::repaint_interval(20, 2.0);
        assert!(retina > Duration::from_millis(16) && retina < Overlay::repaint_interval(20, 1.0));
        assert_eq!(Overlay::repaint_interval(1, 2.0), Duration::from_millis(16));
        assert_eq!(
            Overlay::repaint_interval(3600, 1.0),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn focused_skip_allows_scrolling_back_to_top_on_short_displays() {
        let context = egui::Context::default();
        let snapshot = Snapshot::from_config(&Config::default());
        let mut offset = 0.0;
        for _ in 0..2 {
            let output = context.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                    ..Default::default()
                },
                |ui| {
                    let scroll = egui::ScrollArea::vertical()
                        .animated(false)
                        .vertical_scroll_offset(0.0)
                        .show(ui, |ui| {
                            ui.add_space(700.0);
                            Overlay::centered_column(ui, |ui| {
                                Overlay::actions(ui, &snapshot, true);
                            });
                        });
                    offset = scroll.state.offset.y;
                },
            );
            output.drop_without_applying_deltas();
        }
        assert!(context.memory(|memory| memory.focused().is_some()));
        assert_eq!(
            offset, 0.0,
            "focused Skip must not undo scrolling to the top"
        );
    }

    #[test]
    fn skip_focus_waits_until_start_and_does_not_override_tab_navigation() {
        let context = egui::Context::default();
        assert_eq!(action_frame(&context, false, press(egui::Key::Enter)), None);
        assert!(context.memory(|memory| memory.focused().is_none()));
        action_frame(&context, true, vec![]);
        let skip_id = context.memory(|memory| memory.focused()).unwrap();
        select_previous_action(&context);
        assert_ne!(context.memory(|memory| memory.focused()), Some(skip_id));
        assert_eq!(action_frame(&context, true, press(egui::Key::Enter)), None);
    }

    #[test]
    fn readiness_drops_pending_secondaries_only_after_root_is_ready() {
        for pending in [false, true] {
            assert_eq!(readiness(false, pending, false), Readiness::Retry);
            assert_eq!(readiness(false, pending, true), Readiness::Fail);
        }
        assert_eq!(readiness(true, true, false), Readiness::Retry);
        assert_eq!(readiness(true, true, true), Readiness::DropPending);
        for exhausted in [false, true] {
            assert_eq!(readiness(true, false, exhausted), Readiness::Ready);
        }
    }

    #[test]
    fn reminder_column_is_centered_in_800_point_viewport() {
        let context = egui::Context::default();
        let mut available = Rect::NOTHING;
        let mut column = Rect::NOTHING;
        let output = context.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))),
                ..Default::default()
            },
            |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_space(48.0);
                        available = ui.available_rect_before_wrap();
                        Overlay::centered_column(ui, |ui| {
                            column = ui.max_rect();
                            ui.label("Break reminder");
                        });
                    });
            },
        );
        output.drop_without_applying_deltas();
        assert!((column.center().x - available.center().x).abs() < 1.0);
        assert!(column.width() <= 680.0);
    }

    #[test]
    fn x11_monitor_geometry_preserves_negative_origin_and_scale() {
        let (position, size) = physical_to_logical((-2400, 900), (2400, 1350), 1.5);
        assert_eq!(position, [-1600.0, 600.0]);
        assert_eq!(size, [1600.0, 900.0]);
        let (position, size) = physical_to_logical((-2400, 900), (2400, 1350), 2.0);
        assert_eq!(position, [-1200.0, 450.0]);
        assert_eq!(size, [1200.0, 675.0]);
    }
}
