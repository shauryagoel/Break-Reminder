use std::{
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use time::OffsetDateTime;
use tray_icon::{
    Icon, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu, TextStyle},
};
use winit::{
    application::ApplicationHandler,
    event::{StartCause, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::WindowId,
};

use crate::{
    config::{self, Config},
    media,
    protocol::{self, Action, Snapshot},
    stats::{self, DayStats, Outcome},
    timing::{Completion, Tick, Timer},
};

enum AppEvent {
    Menu(MenuEvent),
    Ready(u64),
    Finished(u64, Result<(Action, Stamp), String>),
    Opened(Result<(), String>),
    MediaPaused(Result<(), String>),
    /// The menu is opening or the local day changed; refresh the Today stats.
    Refresh,
}

struct Active {
    id: u64,
    snapshot: Snapshot,
    start: Sender<()>,
    cancel: Arc<AtomicBool>,
    pause_media: bool,
    shown_at: Option<Instant>,
}

struct AppState {
    config: Config,
    timer: Timer,
    active: Option<Active>,
    stats: DayStats,
}

impl AppState {
    fn new(config: Config, now: Instant) -> Self {
        let timer = Timer::new(config.interval, config.display, now);
        Self {
            config,
            timer,
            active: None,
            stats: DayStats::default(),
        }
    }

    fn begin(&mut self, id: u64, snapshot: Snapshot, start: Sender<()>) -> Arc<AtomicBool> {
        debug_assert!(self.active.is_none());
        let cancel = Arc::new(AtomicBool::new(false));
        self.active = Some(Active {
            id,
            snapshot,
            start,
            cancel: cancel.clone(),
            pause_media: self.config.pause_media,
            shown_at: None,
        });
        cancel
    }

    fn toggle_pause(&mut self, now: Instant) -> bool {
        if self.active.is_some() {
            return false;
        }
        if self.timer.is_paused() {
            self.timer.resume(now)
        } else {
            self.timer.pause(now)
        }
    }

    fn reload(&mut self, path: &Path) -> Result<(), String> {
        let replacement = config::load(path).map_err(|error| error.to_string())?;
        self.timer.reload(replacement.interval, replacement.display);
        self.config = replacement;
        Ok(())
    }

    fn restart(&mut self, now: Instant) -> bool {
        self.active.is_none() && self.timer.restart(now)
    }

    fn increase(&mut self, minutes: u64, now: Instant) -> bool {
        let Some(&delay) = self
            .config
            .postpone
            .iter()
            .find(|delay| delay.as_secs() / 60 == minutes)
        else {
            return false;
        };
        self.active.is_none() && self.timer.increase(delay, now)
    }

    fn take_break_now(&mut self) -> Option<Tick> {
        if self.active.is_some() {
            return None;
        }
        self.timer.take_break_now()
    }

    fn status_text(&self, now: Instant) -> String {
        if self.active.is_some() {
            return "Break in progress".into();
        }
        if self.timer.is_paused() {
            return "Paused".into();
        }
        let Some(deadline) = self.timer.deadline() else {
            return "Break in progress".into();
        };
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            "Next break now".into()
        } else {
            let seconds = remaining.as_nanos().div_ceil(1_000_000_000);
            format!("Next break in {}:{:02}", seconds / 60, seconds % 60)
        }
    }

    fn next_status_refresh(&self, now: Instant) -> Option<Instant> {
        let deadline = self.timer.deadline()?;
        let seconds = deadline
            .saturating_duration_since(now)
            .as_nanos()
            .div_ceil(1_000_000_000);
        if seconds == 0 {
            return Some(deadline);
        }
        Some(deadline - Duration::from_secs(seconds as u64 - 1))
    }

    fn ready(&mut self, id: u64, now: Instant, pause_media: impl FnOnce()) -> bool {
        let Some(active) = self.active.as_mut().filter(|active| active.id == id) else {
            return false;
        };
        if !self.timer.visible(id, now) {
            return false;
        }
        active.shown_at = Some(now);
        if active.start.send(()).is_err() {
            return false;
        }
        if active.pause_media {
            pause_media();
        }
        true
    }

    fn finish(
        &mut self,
        id: u64,
        action: Result<(Action, Stamp), String>,
        now: Instant,
    ) -> Option<Result<(), String>> {
        let active = self.active.as_ref().filter(|active| active.id == id)?;
        let (completion, outcome, mut result) = match action {
            Ok((Action::Elapsed, stamp)) => {
                (Completion::Elapsed, Some((Outcome::Taken, stamp)), Ok(()))
            }
            Ok((Action::Skip, stamp)) => {
                (Completion::Skip, Some((Outcome::Skipped, stamp)), Ok(()))
            }
            // `Action::parse_line` bounds the index by this same snapshot's choices.
            Ok((Action::Postpone(index), stamp)) => {
                let minutes = active.snapshot.postpone_minutes[index];
                (
                    Completion::Postpone(Duration::from_secs(u64::from(minutes) * 60)),
                    Some((Outcome::Postponed, stamp)),
                    Ok(()),
                )
            }
            Err(error) => {
                log::error!(target: "overlay_failed", "overlay {id}: {error}");
                (Completion::Failed, None, Err(error))
            }
        };
        let at = outcome.map_or(now, |(_, stamp)| stamp.at);
        if !self.timer.complete(id, completion, at) {
            let error = "outcome arrived before its display deadline".to_owned();
            log::error!(target: "overlay_failed", "overlay {id}: {error}");
            self.timer.complete(id, Completion::Failed, now);
            result = Err(error);
        } else if let (Some((outcome, stamp)), Some(shown_at)) = (outcome, active.shown_at) {
            // Bucket by when the action was read, not when the child finished exiting.
            let rested = stamp.at.saturating_duration_since(shown_at);
            self.stats.record(outcome, rested, stamp.local);
        }
        self.active = None;
        Some(result)
    }
}

struct App {
    state: AppState,
    proxy: EventLoopProxy<AppEvent>,
    executable: PathBuf,
    config_path: PathBuf,
    tray: Option<TrayIcon>,
    menu: Option<TrayMenu>,
    note: MenuNote,
    startup_config_error: Option<String>,
    quitting: bool,
    error: Option<String>,
}

struct MenuNote {
    persistent: Option<String>,
    current: String,
    break_note: bool,
}

impl Default for MenuNote {
    fn default() -> Self {
        Self {
            persistent: None,
            current: "Settings loaded".into(),
            break_note: false,
        }
    }
}

impl MenuNote {
    fn feedback(&mut self, message: &str) {
        self.current = self.persistent.as_deref().unwrap_or(message).into();
        self.break_note = false;
    }

    fn error(&mut self, message: String, break_note: bool) {
        self.current = message;
        self.break_note = break_note;
    }

    fn config_error(&mut self, message: String) {
        self.persistent = Some(message.clone());
        self.error(message, false);
    }

    fn reloaded(&mut self) {
        self.persistent = None;
        self.feedback("Settings reloaded");
    }

    fn begin_break(&mut self) {
        if self.break_note || self.persistent.is_some() {
            self.feedback("Settings loaded");
        }
    }
}

fn menu_error(prefix: &str, error: &str) -> String {
    let detail = error.replace('\n', " ");
    format!("{prefix}: {}", detail.chars().take(64).collect::<String>())
}

fn config_error_detail<'a>(path: &Path, error: &'a str) -> &'a str {
    error
        .strip_prefix(&format!("{}: ", path.display()))
        .unwrap_or(error)
}

struct TrayMenu {
    status: MenuItem,
    today: Submenu,
    stats: [MenuItem; 7],
    pause: MenuItem,
    restart: MenuItem,
    increase: Submenu,
    take_break: MenuItem,
    note: MenuItem,
}

impl TrayMenu {
    fn new(postpone: &[Duration]) -> Result<(Self, Menu), String> {
        let status = MenuItem::with_id("status", "Next break", false, None);
        let today = Submenu::with_id("today", "Today", true);
        // Enabled so macOS does not dim them; clicks on these ids are ignored.
        let stats = std::array::from_fn(|index| {
            MenuItem::with_id(format!("today_{index}"), "", true, None)
        });
        for item in &stats {
            today.append(item).map_err(|error| error.to_string())?;
        }
        let pause = MenuItem::with_id("pause", "Pause", true, None);
        let restart = MenuItem::with_id("restart", "Restart Timer", true, None);
        let increase = Submenu::with_id("increase", "Increase Timer", true);
        for delay in postpone {
            let minutes = delay.as_secs() / 60;
            increase
                .append(&MenuItem::with_id(
                    format!("increase_{minutes}"),
                    format!("Add {minutes} min"),
                    true,
                    None,
                ))
                .map_err(|error| error.to_string())?;
        }
        let take_break = MenuItem::with_id("take_break", "Take Break Now", true, None);
        let reload = MenuItem::with_id("reload", "Reload Config", true, None);
        let open = MenuItem::with_id("open", "Open Config", true, None);
        let note = MenuItem::with_id("note", "Settings loaded", false, None);
        let quit = MenuItem::with_id("quit", "Quit Break Reminder", true, None);
        let menu = Menu::with_items(&[
            &status,
            &today,
            &PredefinedMenuItem::separator(),
            &pause,
            &restart,
            &increase,
            &take_break,
            &PredefinedMenuItem::separator(),
            &reload,
            &open,
            &note,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .map_err(|error| error.to_string())?;
        Ok((
            Self {
                status,
                today,
                stats,
                pause,
                restart,
                increase,
                take_break,
                note,
            },
            menu,
        ))
    }
}

impl App {
    fn initialize_tray(&mut self) -> Result<(), String> {
        let (items, menu) = TrayMenu::new(&self.state.config.postpone)?;
        let icon = tray_icon()?;
        self.tray = Some(
            TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip("Break Reminder")
                .with_icon(icon)
                .with_icon_as_template(cfg!(target_os = "macos"))
                .build()
                .map_err(|error| format!("cannot create tray icon: {error}"))?,
        );
        self.menu = Some(items);
        if let Some(error) = self.startup_config_error.take() {
            self.report_config_error("Config error", &error);
        }
        self.refresh_menu(Instant::now());
        Ok(())
    }

    fn refresh_menu(&self, now: Instant) {
        let Some(menu) = &self.menu else {
            return;
        };
        if menu.note.text() != self.note.current {
            menu.note.set_text(&self.note.current);
        }
        let status = if self.quitting {
            "Closing reminder...".into()
        } else {
            self.state.status_text(now)
        };
        if menu.status.text() != status {
            menu.status.set_text(status);
        }
        let (title, rows) = self.state.stats.rows(stats::local_now().date());
        if menu.today.text() != title {
            menu.today.set_text(title);
        }
        for (item, row) in menu.stats.iter().zip(rows) {
            if item.text() != row {
                let (label, value) = row.split_at(row.find(": ").map_or(0, |index| index + 2));
                item.set_styled_text([(label, TextStyle::Secondary), (value, TextStyle::Default)]);
            }
        }
        let pause = if self.state.timer.is_paused() {
            "Resume"
        } else {
            "Pause"
        };
        if menu.pause.text() != pause {
            menu.pause.set_text(pause);
        }
        let enabled = !self.quitting && self.state.active.is_none();
        for item in [&menu.pause, &menu.restart, &menu.take_break] {
            if item.is_enabled() != enabled {
                item.set_enabled(enabled);
            }
        }
        if menu.increase.is_enabled() != enabled {
            menu.increase.set_enabled(enabled);
        }
    }

    fn report_error(&mut self, prefix: &str, error: &str) {
        log::error!(target: "app_error", "{prefix}: {error}");
        self.note.error(menu_error(prefix, error), false);
    }

    fn report_break_error(&mut self, prefix: &str, error: &str) {
        log::error!(target: "break_error", "{prefix}: {error}");
        self.note.error(menu_error(prefix, error), true);
    }

    fn report_config_error(&mut self, prefix: &str, error: &str) {
        log::error!(target: "config_error", "{prefix}: {error}");
        self.note.config_error(menu_error(
            prefix,
            config_error_detail(&self.config_path, error),
        ));
    }

    fn open_config(&self) {
        let proxy = self.proxy.clone();
        let path = self.config_path.clone();
        thread::spawn(move || {
            #[cfg(target_os = "macos")]
            let opener = "open";
            #[cfg(target_os = "linux")]
            let opener = "xdg-open";
            let result = Command::new(opener)
                .arg(path)
                .stdout(Stdio::null())
                .status()
                .map_err(|error| format!("cannot start {opener}: {error}"))
                .and_then(|status| {
                    if status.success() {
                        Ok(())
                    } else {
                        Err(format!("{opener} exited with {status}"))
                    }
                });
            let _ = proxy.send_event(AppEvent::Opened(result));
        });
    }

    fn quit(&mut self, event_loop: &ActiveEventLoop) {
        self.quitting = true;
        if let Some(active) = &self.state.active {
            active.cancel.store(true, Ordering::Relaxed);
            self.refresh_menu(Instant::now());
        } else {
            event_loop.exit();
        }
    }

    fn launch(&mut self, id: u64) {
        self.note.begin_break();
        let snapshot = Snapshot::from_config(&self.state.config);
        let (sender, receiver) = mpsc::channel();
        let cancel = self.state.begin(id, snapshot.clone(), sender);
        let executable = self.executable.clone();
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let result = run_child(
                &executable,
                id,
                &snapshot,
                receiver,
                cancel.as_ref(),
                WorkerTimeouts::default(),
                || {
                    proxy
                        .send_event(AppEvent::Ready(id))
                        .map_err(|_| "parent event loop closed".to_owned())
                },
            );
            let _ = proxy.send_event(AppEvent::Finished(id, result));
        });
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if matches!(cause, StartCause::Init)
            && let Err(error) = self.initialize_tray()
        {
            self.error = Some(error);
            event_loop.exit();
        }
    }

    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        _event: WindowEvent,
    ) {
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::Menu(event) if event.id() == "quit" => self.quit(event_loop),
            AppEvent::Menu(event) if !self.quitting => match event.id().0.as_str() {
                "pause" => {
                    self.state.toggle_pause(Instant::now());
                }
                "restart" => {
                    self.state.restart(Instant::now());
                }
                "take_break" => {
                    if let Some(Tick::LaunchOverlay(id)) = self.state.take_break_now() {
                        self.launch(id);
                    }
                }
                "reload" => match self.state.reload(&self.config_path) {
                    Ok(()) => match TrayMenu::new(&self.state.config.postpone) {
                        Ok((items, menu)) => {
                            if let Some(tray) = &self.tray {
                                tray.set_menu(Some(Box::new(menu)));
                            }
                            self.menu = Some(items);
                            self.note.reloaded();
                        }
                        Err(error) => self.report_error("Menu update failed", &error),
                    },
                    Err(error) => self.report_config_error("Reload failed", &error),
                },
                "open" => self.open_config(),
                id => {
                    if let Some(Ok(minutes)) = id.strip_prefix("increase_").map(str::parse) {
                        self.state.increase(minutes, Instant::now());
                    }
                }
            },
            AppEvent::Menu(_) => {}
            AppEvent::Ready(id) => {
                if !self.quitting {
                    let proxy = self.proxy.clone();
                    self.state.ready(id, Instant::now(), || {
                        thread::spawn(move || {
                            let _ = proxy.send_event(AppEvent::MediaPaused(media::pause()));
                        });
                    });
                }
            }
            AppEvent::Finished(id, action) => {
                if self.quitting {
                    if self
                        .state
                        .active
                        .as_ref()
                        .is_some_and(|active| active.id == id)
                    {
                        self.state.active = None;
                        event_loop.exit();
                    }
                } else if let Some(Err(error)) = self.state.finish(id, action, Instant::now()) {
                    self.report_break_error("Break failed", &error);
                }
            }
            AppEvent::Opened(result) => match result {
                Ok(()) => self.note.feedback("Configuration opened"),
                Err(error) => self.report_error("Open failed", &error),
            },
            AppEvent::MediaPaused(result) => {
                if let Err(error) = result {
                    self.report_break_error("Media pause failed", &error);
                }
            }
            AppEvent::Refresh => {}
        }
        self.refresh_menu(Instant::now());
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if !self.quitting
            && self.state.active.is_none()
            && let Some(Tick::LaunchOverlay(id)) = self.state.timer.tick(now)
        {
            self.launch(id);
        }
        self.refresh_menu(now);
        let refresh = self.state.next_status_refresh(now);
        // No day-change notification here: while paused or mid-break, wake each minute
        // so the Today stats still reset at local midnight, even after sleep.
        #[cfg(target_os = "linux")]
        let refresh = refresh.or(Some(now + Duration::from_secs(60)));
        event_loop.set_control_flow(match refresh {
            Some(deadline) => ControlFlow::WaitUntil(deadline),
            None => ControlFlow::Wait,
        });
    }
}

fn tray_icon() -> Result<Icon, String> {
    let mut rgba = Vec::with_capacity(32 * 32 * 4);
    for y in 0_i32..32 {
        for x in 0_i32..32 {
            let dx = x - 16;
            let dy = y - 16;
            let radius = dx * dx + dy * dy;
            let ring = (69..=144).contains(&radius);
            let hands = (x == 16 && (9..=17).contains(&y)) || (y == 16 && (16..=22).contains(&x));
            rgba.extend_from_slice(&[24, 143, 118, if ring || hands { 255 } else { 0 }]);
        }
    }
    Icon::from_rgba(rgba, 32, 32).map_err(|error| error.to_string())
}

fn read_line(reader: &mut impl BufRead) -> Result<Option<String>, String> {
    let mut bytes = Vec::new();
    let count = (&mut *reader)
        .take(128)
        .read_until(b'\n', &mut bytes)
        .map_err(|error| error.to_string())?;
    if count == 0 {
        return Ok(None);
    }
    if bytes.last() != Some(&b'\n') {
        return Err("overlay closed without a complete protocol line".into());
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| error.to_string())
}

#[derive(Clone, Copy)]
struct WorkerTimeouts {
    ready: Duration,
    action_grace: Duration,
    exit_grace: Duration,
}

impl Default for WorkerTimeouts {
    fn default() -> Self {
        Self {
            ready: Duration::from_secs(30),
            action_grace: Duration::from_secs(30),
            exit_grace: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LineEvent {
    Ready,
    Action,
    Ignored,
    Invalid,
}

struct ChildObservation {
    postpone_count: usize,
    display: Duration,
    timeouts: WorkerTimeouts,
    ready: bool,
    first: Option<(Action, Stamp)>,
    fault: Option<String>,
    invalid_output: bool,
    eof: bool,
    abandoned_output: bool,
    exit_success: Option<bool>,
    deadline: Instant,
    timed_out: bool,
}

impl ChildObservation {
    fn new(
        postpone_count: usize,
        display: Duration,
        now: Instant,
        timeouts: WorkerTimeouts,
    ) -> Self {
        Self {
            postpone_count,
            display,
            timeouts,
            ready: false,
            first: None,
            fault: None,
            invalid_output: false,
            eof: false,
            abandoned_output: false,
            exit_success: None,
            deadline: now + timeouts.ready,
            timed_out: false,
        }
    }

    fn line(&mut self, line: &str, stamp: Stamp) -> LineEvent {
        let now = stamp.at;
        if self.first.is_some() || self.invalid_output {
            return LineEvent::Ignored;
        }
        if now >= self.deadline {
            self.timed_out = true;
            self.invalid_output = true;
            self.fail_timeout();
            return LineEvent::Invalid;
        }
        if !self.ready {
            if line != "READY\n" {
                self.invalid_output = true;
                self.fail("overlay did not report READY".into());
                return LineEvent::Invalid;
            }
            self.ready = true;
            self.timed_out = false;
            self.deadline = now + self.display + self.timeouts.action_grace;
            return LineEvent::Ready;
        }
        match Action::parse_line(line, self.postpone_count) {
            Ok(action) => {
                self.first = Some((action, stamp));
                self.timed_out = false;
                self.deadline = now + self.timeouts.exit_grace;
                LineEvent::Action
            }
            Err(error) => {
                self.invalid_output = true;
                self.fail(format!("invalid overlay output: {error}"));
                LineEvent::Invalid
            }
        }
    }

    fn fail(&mut self, error: String) {
        if self.fault.is_none() {
            self.fault = Some(error);
        }
    }

    fn fail_timeout(&mut self) {
        let phase = if self.ready { "action" } else { "READY" };
        self.fail(format!("overlay timed out waiting for {phase}"));
    }

    fn eof(&mut self) {
        self.eof = true;
    }

    fn abandon_output(&mut self) {
        self.abandoned_output = true;
        self.fail("overlay stdout remained open after process exit".into());
    }

    fn exited(&mut self, success: bool) {
        self.exit_success = Some(success);
    }

    fn outcome(&self) -> Option<Result<(Action, Stamp), String>> {
        if !(self.eof || self.abandoned_output) || self.exit_success.is_none() {
            return None;
        }
        Some(match self.first {
            Some(action) => Ok(action),
            None => Err(self
                .fault
                .clone()
                .unwrap_or_else(|| match self.exit_success {
                    Some(false) => "overlay process failed without an action".into(),
                    _ if !self.ready => "overlay closed before READY".into(),
                    _ => "overlay closed without an action".into(),
                })),
        })
    }

    fn timeout(&mut self, now: Instant) -> bool {
        if self.timed_out || now < self.deadline {
            return false;
        }
        self.timed_out = true;
        if self.first.is_none() {
            self.fail_timeout();
        }
        true
    }
}

/// When the parent read an overlay line: `at` for timing, `local` for the Today stats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    at: Instant,
    local: OffsetDateTime,
}

impl Stamp {
    fn now() -> Self {
        Self {
            at: Instant::now(),
            local: stats::local_now(),
        }
    }
}

enum PipeEvent {
    Line(String, Stamp),
    ReadError(String),
    Eof,
    WriteError(String),
}

const MAX_PROTOCOL_LINES: usize = 16;

fn read_stdout(stdout: ChildStdout, events: Sender<PipeEvent>) {
    let mut stdout = BufReader::new(stdout);
    let mut lines = 0;
    loop {
        if lines == MAX_PROTOCOL_LINES {
            let _ = events.send(PipeEvent::ReadError(
                "overlay sent too many protocol lines".into(),
            ));
            break;
        }
        match read_line(&mut stdout) {
            Ok(Some(line)) => {
                lines += 1;
                if events.send(PipeEvent::Line(line, Stamp::now())).is_err() {
                    return;
                }
            }
            Ok(None) => break,
            Err(error) => {
                let _ = events.send(PipeEvent::ReadError(error));
                break;
            }
        }
    }
    let _ = events.send(PipeEvent::Eof);
}

fn write_stdin(
    mut stdin: ChildStdin,
    snapshot: Snapshot,
    start: Receiver<()>,
    events: Sender<PipeEvent>,
) {
    let write = (|| {
        protocol::write_snapshot(&mut stdin, &snapshot)?;
        if start.recv().is_err() {
            return Ok(());
        }
        stdin.write_all(b"START\n")?;
        stdin.flush()
    })();
    if let Err(error) = write {
        let _ = events.send(PipeEvent::WriteError(error.to_string()));
    }
}

fn run_child(
    executable: &Path,
    id: u64,
    snapshot: &Snapshot,
    start: Receiver<()>,
    cancel: &AtomicBool,
    timeouts: WorkerTimeouts,
    mut on_ready: impl FnMut() -> Result<(), String>,
) -> Result<(Action, Stamp), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("overlay cancelled for Quit".into());
    }
    let mut child = Command::new(executable)
        .arg("--overlay")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot launch overlay: {error}"))?;
    let stdin = child.stdin.take().expect("piped child stdin");
    let stdout = child.stdout.take().expect("piped child stdout");
    let (events, received) = mpsc::channel();
    thread::spawn({
        let events = events.clone();
        move || read_stdout(stdout, events)
    });
    thread::spawn({
        let events = events.clone();
        let snapshot = snapshot.clone();
        move || write_stdin(stdin, snapshot, start, events)
    });
    drop(events);

    let mut observed = ChildObservation::new(
        snapshot.postpone_minutes.len(),
        Duration::from_secs(u64::from(snapshot.duration_seconds)),
        Instant::now(),
        timeouts,
    );
    let mut exited_at = None;
    let mut post_exit_drained = 0;
    loop {
        if cancel.load(Ordering::Relaxed) && observed.exit_success.is_none() {
            let _ = child.kill();
        }
        if observed.exit_success.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        log::error!(target: "overlay_exit", "overlay {id} exited with {status}");
                    }
                    observed.exited(status.success());
                    exited_at = Some(Instant::now());
                }
                Ok(None) => {}
                Err(error) => observed.fail(format!("cannot inspect overlay process: {error}")),
            }
        }
        if cancel.load(Ordering::Relaxed) && observed.exit_success.is_some() {
            return Err("overlay cancelled for Quit".into());
        }
        if let Some(result) = observed.outcome() {
            return result;
        }
        if observed.timeout(Instant::now()) {
            log::error!(target: "overlay_timeout",
                "overlay {id}: {}",
                observed
                    .fault
                    .as_deref()
                    .unwrap_or("did not exit after its action")
            );
            if observed.exit_success.is_none() {
                let _ = child.kill();
            }
        }
        let wait = if observed.timed_out {
            Duration::from_millis(50)
        } else {
            observed
                .deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50))
        };
        if observed.eof {
            thread::sleep(wait);
            continue;
        }
        let next = if exited_at.is_some_and(|at| Instant::now() >= at + timeouts.exit_grace) {
            match (post_exit_drained < MAX_PROTOCOL_LINES)
                .then(|| received.try_recv().ok())
                .flatten()
            {
                Some(event) => {
                    post_exit_drained += 1;
                    Ok(event)
                }
                None => {
                    log::error!(target: "overlay_output", "overlay {id}: stdout remained open after process exit");
                    // ponytail: only a descendant can hold this pipe; its reader thread ends
                    // when that descendant closes stdout. Use cancellable I/O if children fork.
                    observed.abandon_output();
                    continue;
                }
            }
        } else {
            received.recv_timeout(wait)
        };
        match next {
            Ok(PipeEvent::Line(line, stamp)) => match observed.line(&line, stamp) {
                LineEvent::Ready => {
                    if let Err(error) = on_ready() {
                        observed.fail(error);
                        let _ = child.kill();
                    }
                }
                LineEvent::Invalid => {
                    let _ = child.kill();
                }
                LineEvent::Action | LineEvent::Ignored => {}
            },
            Ok(PipeEvent::ReadError(error)) => {
                observed.fail(error);
                let _ = child.kill();
            }
            Ok(PipeEvent::Eof) => {
                observed.eof();
                if observed.first.is_none() && observed.exit_success.is_none() {
                    let _ = child.kill();
                }
            }
            Ok(PipeEvent::WriteError(error)) => {
                observed.fail(format!("cannot write to overlay: {error}"));
                let _ = child.kill();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                observed.fail("overlay pipes disconnected unexpectedly".into());
                observed.eof();
                let _ = child.kill();
            }
        }
    }
}

fn initial_config(path: &Path) -> (Config, Option<String>) {
    match config::load(path) {
        Ok(config) => (config, None),
        Err(error) => {
            log::warn!(target: "config_fallback", "Using default settings: {error}");
            (Config::default(), Some(error.to_string()))
        }
    }
}

pub fn run(config_path: &Path) -> Result<(), String> {
    let config_path = std::path::absolute(config_path).map_err(|error| error.to_string())?;
    let (config, startup_config_error) = initial_config(&config_path);
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut builder = EventLoop::<AppEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        builder
            .with_activation_policy(ActivationPolicy::Accessory)
            .with_default_menu(false)
            .with_activate_ignoring_other_apps(false);
    }
    #[cfg(target_os = "linux")]
    {
        use winit::platform::x11::EventLoopBuilderExtX11;
        builder.with_x11();
    }
    let event_loop = builder.build().map_err(|error| error.to_string())?;
    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some({
        let proxy = proxy.clone();
        move |event| {
            let _ = proxy.send_event(AppEvent::Menu(event));
        }
    }));
    // On macOS this arrives just before the menu opens. The event loop handles it
    // inside the menu's tracking loop, so the open menu shows the current day.
    TrayIconEvent::set_event_handler(Some({
        let proxy = proxy.clone();
        move |event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button_state: MouseButtonState::Down,
                    ..
                }
            ) {
                let _ = proxy.send_event(AppEvent::Refresh);
            }
        }
    }));
    #[cfg(target_os = "macos")]
    crate::macos_window::observe_day_change({
        let proxy = proxy.clone();
        move || {
            let _ = proxy.send_event(AppEvent::Refresh);
        }
    });
    let mut app = App {
        state: AppState::new(config, Instant::now()),
        proxy,
        executable,
        config_path,
        tray: None,
        menu: None,
        note: MenuNote::default(),
        startup_config_error,
        quitting: false,
        error: None,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|error| error.to_string())?;
    if let Some(error) = app.error {
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::Cursor,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use time::{Date, Month, OffsetDateTime};

    use crate::{
        config::{self, Config},
        protocol::{Action, Snapshot},
        timing::Tick,
    };

    use super::{
        AppState, ChildObservation, LineEvent, MenuNote, Stamp, WorkerTimeouts,
        config_error_detail, initial_config, menu_error, read_line, run_child,
    };

    /// A read time for tests that do not check the Today stats.
    fn stamp(at: Instant) -> Stamp {
        Stamp {
            at,
            local: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn temp_path(name: &str) -> PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "break-reminder-{name}-{}-{suffix}",
            std::process::id()
        ))
    }

    #[test]
    fn config_menu_errors_survive_feedback_and_breaks_until_successful_reload() {
        for prefix in ["Config error", "Reload failed"] {
            let mut note = MenuNote::default();
            let diagnostic = format!("{prefix}: interval_minutes: must be between 1 and 1440");
            note.config_error(diagnostic.clone());
            note.feedback("Configuration opened");
            assert_eq!(note.current, diagnostic);
            note.error("Break failed: overlay process failed".into(), true);
            assert!(note.current.starts_with("Break failed:"));
            note.begin_break();
            assert_eq!(note.current, diagnostic);
            note.error("Open failed: open exited with exit status: 1".into(), false);
            assert!(note.current.starts_with("Open failed:"));
            note.begin_break();
            assert_eq!(note.current, diagnostic);
            note.reloaded();
            assert_eq!(note.current, "Settings reloaded");
            note.feedback("Configuration opened");
            assert_eq!(note.current, "Configuration opened");
        }
    }

    #[test]
    fn break_menu_errors_clear_at_the_next_break() {
        let mut note = MenuNote::default();
        for prefix in ["Break failed", "Media pause failed"] {
            note.error(format!("{prefix}: test failure"), true);
            note.begin_break();
            assert_eq!(note.current, "Settings loaded");
        }
        note.feedback("Settings reloaded");
        note.begin_break();
        assert_eq!(note.current, "Settings reloaded");
        note.error("Open failed: test failure".into(), false);
        note.begin_break();
        assert_eq!(note.current, "Open failed: test failure");
    }

    #[test]
    fn menu_errors_strip_only_the_matching_config_path() {
        let path = std::path::Path::new("/tmp/settings: test/config.yaml");
        let config_error = format!("{}: interval_minutes: invalid", path.display());
        assert_eq!(
            menu_error("Config error", config_error_detail(path, &config_error)),
            "Config error: interval_minutes: invalid"
        );
        let process_error = "exit status: 1: permission denied\ntry again";
        assert_eq!(config_error_detail(path, process_error), process_error);
        assert_eq!(
            menu_error("Open failed", process_error),
            "Open failed: exit status: 1: permission denied try again"
        );
        assert_eq!(
            config_error_detail(path, "/tmp/other.yaml: interval_minutes: invalid"),
            "/tmp/other.yaml: interval_minutes: invalid"
        );
    }

    #[test]
    fn initial_config_falls_back_to_defaults_on_invalid_yaml() {
        let path = temp_path("initial-config");
        fs::write(&path, "interval_minutes: 0\n").unwrap();
        let (config, error) = initial_config(&path);
        assert_eq!(config, Config::default());
        assert!(error.unwrap().contains("interval_minutes"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "interval_minutes: 0\n");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn initial_config_uses_valid_settings_without_an_error() {
        let path = temp_path("valid-initial-config");
        fs::write(&path, "interval_minutes: 25\n").unwrap();
        let (config, error) = initial_config(&path);
        assert_eq!(config.interval, Duration::from_secs(25 * 60));
        assert_eq!(config, config::load(&path).unwrap());
        assert!(error.is_none());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn protocol_lines_are_bounded_and_newline_delimited() {
        let mut input = Cursor::new(b"READY\nSKIP\n");
        assert_eq!(read_line(&mut input).unwrap().as_deref(), Some("READY\n"));
        assert_eq!(read_line(&mut input).unwrap().as_deref(), Some("SKIP\n"));
        assert_eq!(read_line(&mut input).unwrap(), None);
        assert!(read_line(&mut Cursor::new(b"READY")).is_err());
        assert!(read_line(&mut Cursor::new(vec![b'x'; 128])).is_err());
    }

    #[test]
    fn media_pauses_once_on_ready_using_the_launch_setting() {
        for (enabled, connected) in [(false, true), (true, true), (true, false)] {
            let config = Config {
                pause_media: enabled,
                ..Config::default()
            };
            let start = Instant::now();
            let due = start + config.interval;
            let mut app = AppState::new(config, start);
            let Some(Tick::LaunchOverlay(id)) = app.timer.tick(due) else {
                panic!("break was not due");
            };
            let (sender, receiver) = mpsc::channel();
            app.begin(id, Snapshot::from_config(&app.config), sender);
            // A reload during launch must only change future breaks.
            app.config.pause_media = !enabled;
            let mut pauses = 0;
            assert!(!app.ready(id + 1, due, || pauses += 1));
            assert_eq!(pauses, 0);
            let receiver = connected.then_some(receiver);
            assert_eq!(app.ready(id, due, || pauses += 1), connected);
            assert_eq!(pauses, usize::from(enabled && connected));
            assert!(!app.ready(id, due, || pauses += 1));
            assert_eq!(
                app.finish(id, Ok((Action::Skip, stamp(due))), due),
                Some(Ok(()))
            );
            assert!(!app.ready(id, due, || pauses += 1));
            assert_eq!(pauses, usize::from(enabled && connected));
            drop(receiver);
        }
    }

    #[test]
    fn ready_starts_child_and_postpone_uses_launch_snapshot() {
        let config = Config {
            interval: Duration::from_secs(60),
            display: Duration::from_secs(30),
            ..Config::default()
        };
        let start = Instant::now();
        let mut app = AppState::new(config, start);
        let Some(Tick::LaunchOverlay(id)) = app.timer.tick(start + Duration::from_secs(60)) else {
            panic!("break was not due");
        };
        let snapshot = Snapshot::from_config(&app.config);
        let (sender, receiver) = mpsc::channel();
        app.begin(id, snapshot, sender);

        assert!(app.ready(id, start + Duration::from_secs(63), || {}));
        assert_eq!(receiver.try_recv(), Ok(()));
        assert_eq!(
            app.finish(
                id,
                Ok((Action::Postpone(1), stamp(start + Duration::from_secs(65)))),
                start + Duration::from_secs(70),
            ),
            Some(Ok(()))
        );
        assert_eq!(app.timer.deadline(), Some(start + Duration::from_secs(965)));
    }

    /// Shows one due break, then applies `action` read `seconds_after_ready` after it
    /// became visible, at local time `read_local`. The parent applies outcomes after
    /// the child exits, so processing happens five seconds after the read.
    fn run_break(
        app: &mut AppState,
        action: Result<Action, String>,
        seconds_after_ready: u64,
        read_local: OffsetDateTime,
    ) {
        let due = app.timer.deadline().unwrap();
        let Some(Tick::LaunchOverlay(id)) = app.timer.tick(due) else {
            panic!("break was not due");
        };
        let (sender, _receiver) = mpsc::channel();
        app.begin(id, Snapshot::from_config(&app.config), sender);
        let ready = due + Duration::from_secs(1);
        assert!(app.ready(id, ready, || {}));
        let read = ready + Duration::from_secs(seconds_after_ready);
        let stamp = Stamp {
            at: read,
            local: read_local,
        };
        app.finish(
            id,
            action.map(|action| (action, stamp)),
            read + Duration::from_secs(5),
        );
    }

    #[test]
    fn todays_stats_use_the_local_time_each_action_was_read() {
        let config = Config {
            interval: Duration::from_secs(60),
            display: Duration::from_secs(30),
            ..Config::default()
        };
        let mut app = AppState::new(config, Instant::now());
        let day = |number| Date::from_calendar_date(2026, Month::December, number).unwrap();
        let local = |number, hour, minute, second| {
            day(number)
                .with_hms(hour, minute, second)
                .unwrap()
                .assume_utc()
        };

        // Read before midnight and processed after it: counts for the earlier day.
        run_break(&mut app, Ok(Action::Elapsed), 30, local(6, 23, 59, 58));
        let (title, rows) = app.stats.rows(day(6));
        assert_eq!(title, "Today: 1 of 1 taken");
        assert_eq!(
            rows[4..],
            ["Rested: 30s", "Last taken: 23:59", "Streak: 1 in a row"]
        );
        assert_eq!(app.stats.rows(day(7)).0, "Today: no breaks yet");

        run_break(&mut app, Ok(Action::Skip), 5, local(7, 0, 0, 20));
        run_break(&mut app, Ok(Action::Postpone(0)), 2, local(7, 0, 1, 0));
        let failure = Err("overlay closed without an action".to_owned());
        run_break(&mut app, failure, 9, local(7, 0, 2, 0));
        // Rejected: elapsed before the display deadline counts as a failure.
        run_break(&mut app, Ok(Action::Elapsed), 3, local(7, 0, 3, 0));
        let (title, rows) = app.stats.rows(day(7));
        assert_eq!(title, "Today: 0 of 2 taken");
        assert_eq!(
            rows,
            [
                "Shown: 2",
                "Taken: 0",
                "Skipped: 1",
                "Postponed: 1",
                "Rested: 7s",
                "Last taken: none",
                "Streak: 0 in a row",
            ]
        );
        assert_eq!(app.stats.rows(day(6)).0, "Today: no breaks yet");
    }

    #[test]
    fn menu_status_and_pause_follow_the_remaining_interval() {
        let config = Config {
            interval: Duration::from_secs(120),
            ..Config::default()
        };
        let start = Instant::now();
        let mut app = AppState::new(config, start);
        assert_eq!(app.status_text(start), "Next break in 2:00");
        assert_eq!(
            app.next_status_refresh(start),
            Some(start + Duration::from_secs(1))
        );
        assert_eq!(
            app.status_text(start + Duration::from_secs(60)),
            "Next break in 1:00"
        );
        assert_eq!(
            app.status_text(start + Duration::from_millis(1)),
            "Next break in 2:00"
        );
        assert_eq!(
            app.status_text(start + Duration::from_secs(1)),
            "Next break in 1:59"
        );
        assert_eq!(
            app.next_status_refresh(start + Duration::from_millis(1)),
            Some(start + Duration::from_secs(1))
        );
        assert_eq!(
            app.status_text(start + Duration::from_secs(119)),
            "Next break in 0:01"
        );
        assert_eq!(
            app.status_text(start + Duration::from_secs(120)),
            "Next break now"
        );
        assert_eq!(
            app.status_text(start + Duration::from_secs(121)),
            "Next break now"
        );

        assert!(app.toggle_pause(start + Duration::from_secs(70)));
        assert_eq!(app.status_text(start + Duration::from_secs(90)), "Paused");
        assert_eq!(
            app.next_status_refresh(start + Duration::from_secs(90)),
            None
        );
        assert!(app.toggle_pause(start + Duration::from_secs(500)));
        assert_eq!(app.timer.deadline(), Some(start + Duration::from_secs(550)));
        let Some(Tick::LaunchOverlay(id)) = app.timer.tick(start + Duration::from_secs(550)) else {
            panic!("break was not due");
        };
        let (sender, _receiver) = mpsc::channel();
        app.begin(id, Snapshot::from_config(&app.config), sender);
        assert_eq!(
            app.status_text(start + Duration::from_secs(550)),
            "Break in progress"
        );
        assert_eq!(
            app.next_status_refresh(start + Duration::from_secs(550)),
            None
        );
        assert!(!app.toggle_pause(start + Duration::from_secs(551)));
    }

    #[test]
    fn menu_restart_uses_current_settings_keeps_pause_and_rejects_active_breaks() {
        let config = Config {
            interval: Duration::from_secs(120),
            ..Config::default()
        };
        let start = Instant::now();
        let mut app = AppState::new(config, start);
        assert!(app.restart(start + Duration::from_secs(70)));
        assert_eq!(app.timer.deadline(), Some(start + Duration::from_secs(190)));
        assert_eq!(
            app.status_text(start + Duration::from_secs(70)),
            "Next break in 2:00"
        );
        assert_eq!(
            app.next_status_refresh(start + Duration::from_secs(70)),
            Some(start + Duration::from_secs(71))
        );

        assert!(app.toggle_pause(start + Duration::from_secs(80)));
        app.timer
            .reload(Duration::from_secs(60), app.config.display);
        assert!(app.restart(start + Duration::from_secs(90)));
        assert_eq!(app.status_text(start + Duration::from_secs(90)), "Paused");
        assert!(app.toggle_pause(start + Duration::from_secs(500)));
        assert_eq!(app.timer.deadline(), Some(start + Duration::from_secs(560)));
        let Some(Tick::LaunchOverlay(id)) = app.timer.tick(start + Duration::from_secs(560)) else {
            panic!("break was not due");
        };
        let (sender, _receiver) = mpsc::channel();
        app.begin(id, Snapshot::from_config(&app.config), sender);
        assert!(!app.restart(start + Duration::from_secs(561)));
        assert!(app.ready(id, start + Duration::from_secs(562), || {}));
        assert!(!app.restart(start + Duration::from_secs(563)));
        assert_eq!(
            app.status_text(start + Duration::from_secs(563)),
            "Break in progress"
        );
        assert_eq!(
            app.timer
                .display_remaining(start + Duration::from_secs(563)),
            Some(app.config.display - Duration::from_secs(1))
        );
    }

    #[test]
    fn menu_increase_uses_configured_minutes_and_preserves_pause() {
        let config = Config::default();
        let start = Instant::now();
        let interval = config.interval;
        let mut app = AppState::new(config, start);
        assert!(!app.increase(0, start));
        assert!(!app.increase(7, start));
        for minutes in [10, 15] {
            assert!(app.increase(minutes, start + Duration::from_secs(20)));
        }
        assert_eq!(
            app.timer.deadline(),
            Some(start + interval + Duration::from_secs(1500))
        );
        assert!(app.toggle_pause(start + Duration::from_secs(30)));
        app.config.postpone = vec![Duration::from_secs(300)];
        assert!(!app.increase(10, start + Duration::from_secs(40)));
        assert!(app.increase(5, start + Duration::from_secs(40)));
        assert!(app.timer.is_paused());
        assert!(app.toggle_pause(start + Duration::from_secs(500)));
        assert_eq!(
            app.timer.deadline(),
            Some(start + interval + Duration::from_secs(2270))
        );
    }

    #[test]
    fn menu_take_break_now_reuses_ready_and_finish_and_resets_the_interval() {
        for paused in [false, true] {
            let config = Config::default();
            let start = Instant::now();
            let mut app = AppState::new(config, start);
            if paused {
                assert!(app.toggle_pause(start));
            }
            let Some(Tick::LaunchOverlay(id)) = app.take_break_now() else {
                panic!("manual break did not launch");
            };
            let (sender, receiver) = mpsc::channel();
            app.begin(id, Snapshot::from_config(&app.config), sender);
            assert_eq!(app.take_break_now(), None);
            assert!(!app.increase(10, start));
            assert_eq!(app.next_status_refresh(start), None);
            assert!(app.ready(id, start + Duration::from_secs(2), || {}));
            assert_eq!(receiver.try_recv(), Ok(()));
            assert_eq!(app.take_break_now(), None);
            assert!(!app.increase(15, start));
            let finish = start + Duration::from_secs(2) + app.config.display;
            assert_eq!(
                app.finish(id, Ok((Action::Elapsed, stamp(finish))), finish),
                Some(Ok(()))
            );
            assert!(!app.timer.is_paused());
            assert_eq!(app.timer.deadline(), Some(finish + app.config.interval));
        }
    }

    #[test]
    fn reload_replaces_valid_config_but_keeps_invalid_settings_and_active_snapshot() {
        let path = temp_path("reload");
        fs::write(&path, "interval_minutes: 2\npostpone_minutes: [10, 15]\nappearance:\n  background_transparency_percent: 35\n").unwrap();
        let start = Instant::now();
        let config = config::load(&path).unwrap();
        let mut app = AppState::new(config, start);

        fs::write(&path, "interval_minutes: 0\n").unwrap();
        assert!(app.reload(&path).is_err());
        assert_eq!(app.timer.deadline(), Some(start + Duration::from_secs(120)));
        assert_eq!(app.config.postpone[1], Duration::from_secs(900));
        assert_eq!(app.config.appearance.background_transparency_percent, 35);

        fs::write(&path, "interval_minutes: 1\npostpone_minutes: [5, 20]\nappearance:\n  background_transparency_percent: 45\n").unwrap();
        app.reload(&path).unwrap();
        assert_eq!(app.config.interval, Duration::from_secs(60));
        assert_eq!(app.timer.deadline(), Some(start + Duration::from_secs(120)));
        let Some(Tick::LaunchOverlay(id)) = app.timer.tick(start + Duration::from_secs(120)) else {
            panic!("break was not due");
        };
        let (sender, receiver) = mpsc::channel();
        app.begin(id, Snapshot::from_config(&app.config), sender);
        fs::write(&path, "interval_minutes: 3\npostpone_minutes: [2, 7]\nappearance:\n  background_transparency_percent: 70\n").unwrap();
        app.reload(&path).unwrap();
        assert_eq!(app.config.postpone[1], Duration::from_secs(420));
        assert_eq!(app.config.appearance.background_transparency_percent, 70);
        assert_eq!(
            app.active
                .as_ref()
                .unwrap()
                .snapshot
                .background_transparency_percent,
            45
        );
        assert!(app.ready(id, start + Duration::from_secs(122), || {}));
        assert_eq!(receiver.try_recv(), Ok(()));
        assert_eq!(
            app.finish(
                id,
                Ok((Action::Postpone(1), stamp(start + Duration::from_secs(123)))),
                start + Duration::from_secs(123)
            ),
            Some(Ok(()))
        );
        assert_eq!(
            app.timer.deadline(),
            Some(start + Duration::from_secs(1323))
        );
        fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_stops_a_running_child_without_waiting_for_its_timeout() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp_path("cancel");
        fs::write(&path, "#!/bin/sh\nexec /bin/sleep 5\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let snapshot = Snapshot::from_config(&Config::default());
        let (_, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            signal.store(true, Ordering::Relaxed);
        });
        let begin = Instant::now();
        let result = run_child(
            &path,
            1,
            &snapshot,
            receiver,
            cancel.as_ref(),
            WorkerTimeouts::default(),
            || Ok(()),
        );
        fs::remove_file(path).unwrap();
        assert!(result.unwrap_err().contains("cancelled"));
        assert!(begin.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn skip_and_elapsed_schedule_full_intervals() {
        let config = Config {
            interval: Duration::from_secs(60),
            display: Duration::from_secs(30),
            ..Config::default()
        };
        let start = Instant::now();
        let mut app = AppState::new(config, start);
        for (due, ready, action_at, action, next_due) in [
            (60, 61, 62, Action::Skip, 122),
            (122, 123, 153, Action::Elapsed, 213),
        ] {
            let Some(Tick::LaunchOverlay(id)) = app.timer.tick(start + Duration::from_secs(due))
            else {
                panic!("break was not due");
            };
            let snapshot = Snapshot::from_config(&app.config);
            let (sender, receiver) = mpsc::channel();
            app.begin(id, snapshot, sender);
            assert!(app.ready(id, start + Duration::from_secs(ready), || {}));
            assert_eq!(receiver.try_recv(), Ok(()));
            assert_eq!(
                app.finish(
                    id,
                    Ok((action, stamp(start + Duration::from_secs(action_at)))),
                    start + Duration::from_secs(action_at),
                ),
                Some(Ok(()))
            );
            assert_eq!(
                app.timer.deadline(),
                Some(start + Duration::from_secs(next_due))
            );
        }
    }

    #[test]
    fn exit_before_buffered_action_waits_for_eof_and_preserves_first_choice() {
        let at = Instant::now();
        let mut child =
            ChildObservation::new(2, Duration::from_secs(30), at, WorkerTimeouts::default());
        child.exited(true);
        assert!(child.outcome().is_none());
        assert_eq!(child.line("READY\n", stamp(at)), LineEvent::Ready);
        assert_eq!(child.line("POSTPONE 1\n", stamp(at)), LineEvent::Action);
        assert_eq!(child.line("SKIP\n", stamp(at)), LineEvent::Ignored);
        assert!(child.outcome().is_none());
        child.eof();
        assert_eq!(child.outcome(), Some(Ok((Action::Postpone(1), stamp(at)))));
    }

    #[test]
    fn early_elapsed_falls_back_once_and_stale_events_do_not_move_deadline() {
        let config = Config {
            interval: Duration::from_secs(60),
            display: Duration::from_secs(30),
            ..Config::default()
        };
        let start = Instant::now();
        let mut app = AppState::new(config, start);
        let Some(Tick::LaunchOverlay(id)) = app.timer.tick(start + Duration::from_secs(60)) else {
            panic!("break was not due");
        };
        let (sender, _receiver) = mpsc::channel();
        app.begin(id, Snapshot::from_config(&app.config), sender);
        assert!(app.ready(id, start + Duration::from_secs(61), || {}));
        let error = app
            .finish(
                id,
                Ok((Action::Elapsed, stamp(start + Duration::from_secs(62)))),
                start + Duration::from_secs(63),
            )
            .unwrap()
            .unwrap_err();
        assert!(error.contains("display deadline"));
        assert_eq!(app.timer.deadline(), Some(start + Duration::from_secs(123)));
        assert!(
            app.finish(
                id,
                Ok((Action::Postpone(0), stamp(start + Duration::from_secs(64)))),
                start + Duration::from_secs(65),
            )
            .is_none()
        );
        assert!(!app.ready(id, start + Duration::from_secs(66), || {}));
        assert_eq!(app.timer.deadline(), Some(start + Duration::from_secs(123)));
    }

    #[test]
    fn missing_ready_and_malformed_output_resolve_after_eof_and_exit() {
        let at = Instant::now();
        let mut child =
            ChildObservation::new(2, Duration::from_secs(30), at, WorkerTimeouts::default());
        assert_eq!(child.line("SKIP\n", stamp(at)), LineEvent::Invalid);
        child.eof();
        assert!(child.outcome().is_none());
        child.exited(true);
        assert!(child.outcome().unwrap().is_err());

        let mut child =
            ChildObservation::new(2, Duration::from_secs(30), at, WorkerTimeouts::default());
        assert_eq!(child.line("READY\n", stamp(at)), LineEvent::Ready);
        assert_eq!(child.line("POSTPONE 9\n", stamp(at)), LineEvent::Invalid);
        child.eof();
        child.exited(true);
        assert!(child.outcome().unwrap().is_err());

        let mut child =
            ChildObservation::new(2, Duration::from_secs(30), at, WorkerTimeouts::default());
        assert_eq!(child.line("READY\n", stamp(at)), LineEvent::Ready);
        child.eof();
        child.exited(true);
        assert_eq!(
            child.outcome(),
            Some(Err("overlay closed without an action".into()))
        );

        let mut child =
            ChildObservation::new(2, Duration::from_secs(30), at, WorkerTimeouts::default());
        assert_eq!(child.line("READY\n", stamp(at)), LineEvent::Ready);
        child.eof();
        child.exited(false);
        assert_eq!(
            child.outcome(),
            Some(Err("overlay process failed without an action".into()))
        );
    }

    #[test]
    fn missing_ready_action_and_post_action_timeouts_are_bounded() {
        let at = Instant::now();
        let timeouts = WorkerTimeouts {
            ready: Duration::from_secs(2),
            action_grace: Duration::from_secs(5),
            exit_grace: Duration::from_secs(3),
        };
        let mut missing_ready = ChildObservation::new(2, Duration::from_secs(30), at, timeouts);
        assert!(!missing_ready.timeout(at + Duration::from_secs(1)));
        assert!(missing_ready.timeout(at + Duration::from_secs(2)));
        assert!(!missing_ready.timeout(at + Duration::from_secs(3)));
        missing_ready.eof();
        missing_ready.exited(false);
        assert!(missing_ready.outcome().unwrap().is_err());

        let mut no_action = ChildObservation::new(2, Duration::from_secs(30), at, timeouts);
        assert_eq!(no_action.line("READY\n", stamp(at)), LineEvent::Ready);
        assert!(!no_action.timeout(at + Duration::from_secs(34)));
        assert!(no_action.timeout(at + Duration::from_secs(35)));

        let mut no_exit = ChildObservation::new(2, Duration::from_secs(30), at, timeouts);
        assert_eq!(no_exit.line("READY\n", stamp(at)), LineEvent::Ready);
        assert_eq!(no_exit.line("SKIP\n", stamp(at)), LineEvent::Action);
        assert!(!no_exit.timeout(at + Duration::from_secs(2)));
        assert!(no_exit.timeout(at + Duration::from_secs(3)));
        no_exit.eof();
        no_exit.exited(false);
        assert_eq!(no_exit.outcome(), Some(Ok((Action::Skip, stamp(at)))));
    }

    #[test]
    fn late_action_is_rejected_but_predeadline_buffered_action_wins() {
        let at = Instant::now();
        let timeouts = WorkerTimeouts {
            ready: Duration::from_secs(2),
            action_grace: Duration::from_secs(5),
            exit_grace: Duration::from_secs(3),
        };
        let mut late = ChildObservation::new(2, Duration::from_secs(30), at, timeouts);
        assert_eq!(late.line("READY\n", stamp(at)), LineEvent::Ready);
        assert_eq!(
            late.line("SKIP\n", stamp(at + Duration::from_secs(35))),
            LineEvent::Invalid
        );
        late.eof();
        late.exited(true);
        assert!(late.outcome().unwrap().is_err());

        let mut buffered = ChildObservation::new(2, Duration::from_secs(30), at, timeouts);
        assert_eq!(buffered.line("READY\n", stamp(at)), LineEvent::Ready);
        assert!(buffered.timeout(at + Duration::from_secs(35)));
        assert_eq!(
            buffered.line("POSTPONE 1\n", stamp(at + Duration::from_secs(34))),
            LineEvent::Action
        );
        buffered.eof();
        buffered.exited(false);
        assert_eq!(
            buffered.outcome(),
            Some(Ok((
                Action::Postpone(1),
                stamp(at + Duration::from_secs(34))
            )))
        );
    }

    #[test]
    fn spawn_failure_schedules_one_full_interval() {
        let config = Config {
            interval: Duration::from_secs(60),
            ..Config::default()
        };
        let start = Instant::now();
        let mut app = AppState::new(config, start);
        let Some(Tick::LaunchOverlay(id)) = app.timer.tick(start + Duration::from_secs(60)) else {
            panic!("break was not due");
        };
        let (sender, _receiver) = mpsc::channel();
        app.begin(id, Snapshot::from_config(&app.config), sender);
        let error = app
            .finish(
                id,
                Err("cannot launch overlay".into()),
                start + Duration::from_secs(61),
            )
            .unwrap()
            .unwrap_err();
        assert!(error.contains("cannot launch overlay"));
        assert_eq!(app.timer.deadline(), Some(start + Duration::from_secs(121)));
        assert_eq!(app.timer.tick(start + Duration::from_secs(62)), None);
    }

    #[cfg(unix)]
    #[test]
    fn fake_child_failures_are_bounded_and_reaped() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp_path("hung-child");
        fs::write(&path, "#!/bin/sh\nprintf 'BROKEN\\n'\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let snapshot = Snapshot::from_config(&Config::default());
        let (start, receiver) = mpsc::channel();
        drop(start);
        assert!(
            run_child(
                &path,
                1,
                &snapshot,
                receiver,
                &AtomicBool::new(false),
                WorkerTimeouts::default(),
                || Ok(()),
            )
            .is_err()
        );

        fs::write(
            &path,
            "#!/bin/sh\nprintf 'READY\\nPOSTPONE 1\\n'\ni=0\nwhile [ \"$i\" -lt 1000 ]; do printf 'SKIP\\n'; i=$((i+1)); done\n",
        )
        .unwrap();
        let (start, receiver) = mpsc::channel();
        let outcome = run_child(
            &path,
            1,
            &snapshot,
            receiver,
            &AtomicBool::new(false),
            WorkerTimeouts::default(),
            || start.send(()).map_err(|error| error.to_string()),
        );
        assert!(matches!(outcome, Ok((Action::Postpone(1), _))));

        fs::write(&path, "#!/bin/sh\nexec /bin/sleep 5\n").unwrap();
        let (start, receiver) = mpsc::channel();
        drop(start);
        let begin = Instant::now();
        let outcome = run_child(
            &path,
            1,
            &snapshot,
            receiver,
            &AtomicBool::new(false),
            WorkerTimeouts {
                ready: Duration::from_millis(200),
                action_grace: Duration::from_millis(200),
                exit_grace: Duration::from_millis(200),
            },
            || Ok(()),
        );
        assert!(outcome.unwrap_err().contains("READY"));
        assert!(begin.elapsed() < Duration::from_secs(3));

        fs::write(
            &path,
            "#!/bin/sh\nprintf 'READY\\n'\n/bin/sleep 3 &\n/bin/sleep 1\n",
        )
        .unwrap();
        let (start, receiver) = mpsc::channel();
        let begin = Instant::now();
        let outcome = run_child(
            &path,
            2,
            &snapshot,
            receiver,
            &AtomicBool::new(false),
            WorkerTimeouts {
                ready: Duration::from_secs(2),
                action_grace: Duration::from_secs(5),
                exit_grace: Duration::from_millis(200),
            },
            || start.send(()).map_err(|error| error.to_string()),
        );
        fs::remove_file(&path).unwrap();
        assert!(outcome.unwrap_err().contains("stdout remained open"));
        assert!(begin.elapsed() < Duration::from_secs(2));
    }
}
