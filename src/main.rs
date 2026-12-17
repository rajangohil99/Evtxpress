// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod csv;
mod event;
mod filters;
mod load;
mod query;
mod raw;
mod winevt;

use eframe::egui::{self, Align, Color32, Key, Modifiers, RichText, TextEdit, TextFormat};
use egui::text::LayoutJob;
use egui_extras::{Column, DatePickerButton, TableBuilder};
use event::{Field, LEVELS, Segment, format_time};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use load::{Detail, Msg, Source};
use query::Query;
use rayon::prelude::*;
use regex::Regex;
use winevt::Server;
use std::cmp::Ordering;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};

const ROW_HEIGHT: f32 = 20.0;

/// Usage: evtxpress [file or log name] [filter]
fn main() -> eframe::Result {
    let filter = std::env::args_os().nth(2);
    let source = std::env::args_os().nth(1).map(|arg| {
        let path = PathBuf::from(&arg);
        let is_file = path.exists() || path.extension().is_some_and(|e| e == "evtx");
        if is_file { Source::File(path) } else { Source::local_channel(&arg.to_string_lossy()) }
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 800.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Evtxpress",
        options,
        Box::new(|cc| {
            // Without a graphics card, filling a panel takes 0.1 s. `clear_color` is free.
            cc.egui_ctx.all_styles_mut(|style| style.visuals.panel_fill = Color32::TRANSPARENT);
            // The default dark theme is too dim to read a dense table in.
            cc.egui_ctx.style_mut_of(egui::Theme::Dark, |style| {
                style.visuals.widgets.noninteractive.fg_stroke.color = Color32::from_gray(205);
                style.visuals.error_fg_color = Color32::from_rgb(255, 120, 110);
            });
            let mut app = App::new(&cc.egui_ctx);
            app.software = cc.wgpu_render_state.as_ref().is_some_and(|state| {
                state.adapter.get_info().device_type == eframe::wgpu::DeviceType::Cpu
            });
            if app.software {
                cc.egui_ctx.all_styles_mut(|style| style.animation_time = 0.0);
            }
            if let Some(filter) = filter {
                app.query = filter.to_string_lossy().into_owned();
            }
            if let Some(source) = source {
                app.open(source);
            }
            Ok(Box::new(app))
        }),
    )
}

/// Segment index and row index.
type RowRef = (u32, u32);

#[derive(Clone, Copy, PartialEq)]
enum Col {
    Time,
    Level,
    Id,
    Text(Field),
    Message,
}

const COLUMNS: [(Col, &str, f32); 8] = [
    (Col::Time, "Time", 165.0),
    (Col::Level, "Level", 90.0),
    (Col::Id, "Event ID", 70.0),
    (Col::Text(Field::Provider), "Provider", 220.0),
    (Col::Text(Field::Channel), "Channel", 120.0),
    (Col::Text(Field::Computer), "Computer", 130.0),
    (Col::Text(Field::User), "User", 150.0),
    (Col::Message, "Message", 0.0),
];

/// What background threads other than the loader and the filter report.
enum Note {
    Open(PathBuf),
    /// Name and record count of each channel that has events. No count means no access.
    Channels(Option<Arc<Server>>, Vec<(String, Option<u64>)>),
    ConnectFailed(String),
    Status(String),
    Error(String),
}

struct Loading {
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    progress: f32,
    start: Instant,
    /// How long it took until all rows were there.
    took: Option<Duration>,
    /// Waits for new events and ends only when stopped.
    live: bool,
}

struct FilterJob {
    rx: Receiver<Vec<RowRef>>,
    cancel: Arc<AtomicBool>,
    /// How many segments the result covers.
    covers: usize,
}

/// The fields of the time range window.
struct TimeRange {
    open: bool,
    from: Date,
    from_time: String,
    to: Date,
    to_time: String,
}

/// The fields of the sign-in window.
#[derive(Default)]
struct SignIn {
    open: bool,
    name: String,
    /// Sign in with `user` and `password` instead of as the Windows user.
    other_account: bool,
    user: String,
    password: String,
    busy: bool,
    error: Option<String>,
}

struct App {
    ctx: egui::Context,
    /// There is no graphics card, so each painted pixel costs time.
    software: bool,
    notes: (Sender<Note>, Receiver<Note>),
    channels: Vec<(String, Option<u64>)>,
    channel_search: String,
    /// Whose logs `channels` lists. `None` is this computer.
    server: Option<Arc<Server>>,
    sign_in: SignIn,
    /// Open the log list in the next frame.
    show_logs: bool,
    /// How far back to read a server's log, in hours.
    hours: Option<u32>,

    /// The filters that the user saved, and the name for the next one.
    saved: filters::Saved,
    save_name: String,

    source: Option<Source>,
    /// Describes what the table holds.
    title: String,
    loading: Option<Loading>,
    segments: Vec<Arc<Segment>>,
    total: usize,
    status: String,
    error: Option<String>,

    search: String,
    regex: bool,
    query: String,
    /// The inputs that `filter` was made from.
    applied: (String, bool, String),
    search_error: Option<String>,
    query_error: Option<String>,
    filter: Arc<Query>,
    range: TimeRange,

    /// The matching rows in display order.
    view: Arc<Vec<RowRef>>,
    /// How many segments `view` covers.
    covered: usize,
    job: Option<FilterJob>,
    last_filter: Instant,
    sort: (Col, bool),

    selected: Option<RowRef>,
    /// Where `selected` is in `view`.
    position: Option<usize>,
    scroll: bool,
    show_xml: bool,
    detail: Option<(RowRef, Detail)>,
    detail_job: Option<(RowRef, Receiver<Detail>)>,
}

impl Drop for App {
    fn drop(&mut self) {
        self.stop_work();
        let mut servers: Vec<_> = self.server.take().into_iter().collect();
        if let Some(Source::Channel { server: Some(server), .. }) = self.source.take() {
            servers.push(server);
        }
        // Without a network this can hang, and then the program should still end.
        let (done, closed) = channel();
        thread::spawn(move || {
            servers.iter().for_each(|s| s.close_share());
            let _ = done.send(());
        });
        let _ = closed.recv_timeout(Duration::from_secs(2));
    }
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let now = Timestamp::now().to_zoned_datetime(TimeZone::system()).datetime();
        let mut app = Self {
            ctx: ctx.clone(),
            software: false,
            notes: channel(),
            channels: Vec::new(),
            channel_search: String::new(),
            server: None,
            sign_in: SignIn::default(),
            show_logs: false,
            hours: Some(24),
            saved: Vec::new(),
            save_name: String::new(),
            source: None,
            title: String::new(),
            loading: None,
            segments: Vec::new(),
            total: 0,
            status: String::new(),
            error: None,
            search: String::new(),
            regex: false,
            query: String::new(),
            applied: Default::default(),
            search_error: None,
            query_error: None,
            filter: Default::default(),
            range: TimeRange {
                open: false,
                from: now.date(),
                from_time: "00:00".into(),
                to: now.date(),
                to_time: "23:59:59".into(),
            },
            view: Default::default(),
            covered: 0,
            job: None,
            last_filter: Instant::now(),
            sort: (Col::Time, true),
            selected: None,
            position: None,
            scroll: false,
            show_xml: false,
            detail: None,
            detail_job: None,
        };
        app.use_this_computer();
        app.set_saved(filters::read());
        app
    }

    fn use_this_computer(&self) {
        self.background(|| {
            Some(Note::Channels(None, list_channels(None).unwrap_or_default()))
        });
    }

    fn connect(&mut self) {
        let form = &mut self.sign_in;
        (form.busy, form.error) = (true, None);
        let name = form.name.trim().to_owned();
        let password = std::mem::take(&mut form.password);
        let user = if form.other_account { form.user.trim().to_owned() } else { String::new() };
        self.background(move || {
            let server = match Server::connect(&name, &user, &password) {
                Ok(s) => s,
                Err(e) => return Some(Note::ConnectFailed(winevt::error_text(e))),
            };
            Some(match list_channels(Some(&server)) {
                Ok(channels) => {
                    let server = Arc::new(server);
                    // Not before the sign-in worked, or a wrong password would count twice
                    // towards a lockout.
                    let shared = server.clone();
                    thread::spawn(move || shared.open_share(&user, &password));
                    Note::Channels(Some(server), channels)
                }
                Err(e) => Note::ConnectFailed(load::explain(Some(&server), "its logs", e)),
            })
        });
    }

    /// Runs `f` on its own thread and delivers what it returns.
    fn background(&self, f: impl FnOnce() -> Option<Note> + Send + 'static) {
        let (tx, ctx) = (self.notes.0.clone(), self.ctx.clone());
        thread::spawn(move || {
            if let Some(note) = f() {
                let _ = tx.send(note);
                ctx.request_repaint();
            }
        });
    }

    /// Asks the loader to end. What it has read stays.
    fn stop_loading(&self) {
        if let Some(loading) = &self.loading {
            loading.cancel.store(true, Relaxed);
        }
    }

    fn stop_work(&mut self) {
        if let Some(loading) = self.loading.take() {
            loading.cancel.store(true, Relaxed);
        }
        if let Some(job) = self.job.take() {
            job.cancel.store(true, Relaxed);
        }
    }

    fn set_saved(&mut self, saved: std::io::Result<filters::Saved>) {
        match saved {
            Ok(saved) => self.saved = saved,
            Err(e) => self.error = Some(format!("Cannot read or write your saved filters: {e}")),
        }
    }

    fn open(&mut self, source: Source) {
        self.start(source, false);
    }

    /// Loads `source`, or shows only its new events if `live`.
    fn start(&mut self, source: Source, live: bool) {
        self.stop_work();
        self.segments.clear();
        (self.total, self.covered) = (0, 0);
        self.view = Default::default();
        (self.selected, self.position) = (None, None);
        (self.detail, self.detail_job) = (None, None);
        self.error = None;
        self.status.clear();
        self.title = match &source {
            Source::Channel { name, server, .. } if live => {
                let all = Source::Channel { name: name.clone(), server: server.clone(), hours: None };
                let now = format_time(Timestamp::now().as_microsecond());
                format!("{}, new events since {}", all.name(), &now[11..19])
            }
            _ => source.name(),
        };
        let title = format!("{} - Evtxpress", self.title);
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));

        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.loading = Some(Loading {
            rx,
            cancel: cancel.clone(),
            progress: 0.0,
            start: Instant::now(),
            took: None,
            live,
        });
        self.source = Some(source.clone());
        let ctx = self.ctx.clone();
        let run = if live { load::watch } else { load::load };
        thread::spawn(move || run(&source, &cancel, &tx, &|| ctx.request_repaint()));
    }

    fn pick_file(&self) {
        self.background(|| {
            let dialog = rfd::FileDialog::new().add_filter("Event logs", &["evtx"]);
            dialog.add_filter("All files", &["*"]).pick_file().map(Note::Open)
        });
    }

    fn export(&mut self) {
        let (segments, view) = (self.segments.clone(), self.view.clone());
        self.background(move || {
            let dialog = rfd::FileDialog::new().add_filter("CSV", &["csv"]);
            let path = dialog.set_file_name("events.csv").save_file()?;
            Some(match csv::export(&path, &segments, &view) {
                Ok(()) => {
                    Note::Status(format!("Exported {} rows to {}", view.len(), path.display()))
                }
                Err(e) => Note::Error(format!(
                    "Export to {} failed, the file is incomplete: {e}",
                    path.display()
                )),
            })
        });
    }

    /// Takes in everything the background threads have produced.
    fn receive(&mut self) {
        while let Ok(note) = self.notes.1.try_recv() {
            match note {
                Note::Open(path) => self.open(Source::File(path)),
                Note::Channels(server, channels) => {
                    if server.is_some() {
                        self.sign_in = SignIn::default();
                        self.show_logs = true;
                    }
                    (self.server, self.channels) = (server, channels);
                }
                Note::ConnectFailed(text) => {
                    (self.sign_in.busy, self.sign_in.error) = (false, Some(text));
                }
                Note::Status(text) => self.status = text,
                Note::Error(text) => self.error = Some(text),
            }
        }
        let mut finished = None;
        if let Some(loading) = &mut self.loading {
            for msg in loading.rx.try_iter() {
                match msg {
                    Msg::Segment(s) => {
                        self.total += s.rows.len();
                        self.segments.push(Arc::new(s));
                    }
                    Msg::Progress(p) => {
                        loading.progress = loading.progress.max(p);
                        if p >= 1.0 && !loading.cancel.load(Relaxed) {
                            loading.took = Some(loading.start.elapsed());
                        }
                    }
                    Msg::Done(result) => finished = Some(result),
                }
            }
        }
        if let Some(result) = finished
            && let Some(loading) = self.loading.take()
        {
            // Rows got their message texts after the filter saw them, so it has to look again.
            if !self.search.is_empty() || !self.query.is_empty() {
                self.start_filter(true);
            }
            self.status = match loading.took {
                _ if loading.live => "Live view stopped. Reload shows the whole log again".into(),
                Some(took) => format!("Loaded in {:.2} s", took.as_secs_f32()),
                None => format!("Cancelled after {:.2} s", loading.start.elapsed().as_secs_f32()),
            };
            if loading.took.is_some() && loading.cancel.load(Relaxed) {
                self.status += ", without some message texts";
            }
            match result {
                Ok(0) => {}
                Ok(bad) => self.status += &format!(", {bad} damaged records or blocks skipped"),
                Err(e) => {
                    self.status.clear();
                    self.error = Some(e);
                }
            }
        }
        if let Some(job) = &self.job
            && let Ok(rows) = job.rx.try_recv()
        {
            self.covered = job.covers;
            self.view = Arc::new(rows);
            self.job = None;
            self.position =
                self.selected.and_then(|s| self.view.par_iter().position_any(|&r| r == s));
        }
        if let Some((row, rx)) = &self.detail_job
            && let Ok(detail) = rx.try_recv()
        {
            self.detail = Some((*row, detail));
            self.detail_job = None;
        }
    }

    /// Rebuilds the filter if its inputs changed, then starts filtering what is not yet done.
    fn update_filter(&mut self) {
        let inputs = (self.search.clone(), self.regex, self.query.clone());
        if inputs != self.applied {
            self.applied = inputs;
            let query = Query::parse(&self.query);
            let regex = match self.search.is_empty() {
                true => Ok(None),
                false => query::text_regex(&self.search, self.regex).map(Some),
            };
            self.query_error = query.as_ref().err().cloned();
            self.search_error = regex.as_ref().err().cloned();
            // While an input is invalid, the last good filter stays.
            if let (Ok(mut query), Ok(regex)) = (query, regex) {
                if let Some(regex) = regex {
                    query.add_text(regex);
                }
                self.filter = Arc::new(query);
                self.start_filter(true);
            }
        }
        if self.job.is_none() && self.covered < self.segments.len() {
            // New rows arrive all the time while loading. Take them in a few times a second.
            let wait = Duration::from_millis(200).saturating_sub(self.last_filter.elapsed());
            if self.loading.as_ref().is_none_or(|l| l.took.is_some()) || wait.is_zero() {
                self.start_filter(false);
            } else {
                self.ctx.request_repaint_after(wait);
            }
        }
    }

    fn start_filter(&mut self, from_scratch: bool) {
        if let Some(job) = self.job.take() {
            job.cancel.store(true, Relaxed);
        }
        let (done, old) =
            if from_scratch { (0, Arc::default()) } else { (self.covered, self.view.clone()) };
        let (segments, filter, sort) = (self.segments.clone(), self.filter.clone(), self.sort);
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.job = Some(FilterJob { rx, cancel: cancel.clone(), covers: segments.len() });
        self.last_filter = Instant::now();
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let mut rows: Vec<RowRef> = old.to_vec();
            rows.par_extend((done..segments.len()).into_par_iter().flat_map_iter(|s| {
                let hits = if cancel.load(Relaxed) { vec![] } else { filter.filter(&segments[s]) };
                hits.into_iter().map(move |row| (s as u32, row))
            }));
            if cancel.load(Relaxed) {
                return;
            }
            sort_rows(&mut rows, &segments, sort);
            let _ = tx.send(rows);
            ctx.request_repaint();
        });
    }

    fn select(&mut self, position: usize, scroll: bool) {
        if let Some(&row) = self.view.get(position) {
            self.selected = Some(row);
            self.position = Some(position);
            self.scroll = scroll;
        }
    }

    /// Loads the selected event's details, one request at a time.
    fn update_detail(&mut self) {
        let (Some(row), Some(source)) = (self.selected, self.source.clone()) else { return };
        if self.detail_job.is_some() || self.detail.as_ref().is_some_and(|(r, _)| *r == row) {
            return;
        }
        let (segment, index) = (self.segments[row.0 as usize].clone(), row.1 as usize);
        let (tx, rx) = channel();
        self.detail_job = Some((row, rx));
        let ctx = self.ctx.clone();
        thread::spawn(move || {
            let r = &segment.rows[index];
            let provider = segment.text(index, Field::Provider);
            let _ = tx.send(load::detail(&source, r.chunk, r.record_id, provider));
            ctx.request_repaint();
        });
    }

    fn keys(&mut self, ui: &egui::Ui) {
        let pressed = |modifiers, key| ui.input_mut(|i| i.consume_key(modifiers, key));
        if pressed(Modifiers::CTRL, Key::O) {
            self.pick_file();
        }
        if pressed(Modifiers::CTRL, Key::F) {
            ui.memory_mut(|m| m.request_focus(egui::Id::unique("search")));
        }
        if pressed(Modifiers::NONE, Key::F5)
            && let Some(source) = self.source.clone()
        {
            self.open(source);
        }
        if ui.memory(|m| m.focused().is_some()) || self.view.is_empty() {
            return;
        }
        let last = self.view.len() - 1;
        let at = self.position;
        for (key, target) in [
            (Key::ArrowDown, at.map_or(0, |p| p + 1)),
            (Key::ArrowUp, at.map_or(0, |p| p.saturating_sub(1))),
            (Key::PageDown, at.map_or(0, |p| p + 20)),
            (Key::PageUp, at.map_or(0, |p| p.saturating_sub(20))),
            (Key::Home, 0),
            (Key::End, last),
        ] {
            if pressed(Modifiers::NONE, key) {
                self.select(target.min(last), true);
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("Open file...").on_hover_text("Ctrl+O, or drop a file here").clicked() {
                self.pick_file();
            }
            let computer = match &self.server {
                Some(server) => format!("Server: {}", server.name),
                None => "This computer".to_owned(),
            };
            let servers = ui.button(computer).on_hover_text("Connect to a server");
            if servers.clicked() {
                self.sign_in.open = true;
            }
            let button = ui.button("Open log ▼");
            let popup = egui::Popup::from_toggle_button_response(&button);
            if std::mem::take(&mut self.show_logs) {
                egui::Popup::open_id(ui.ctx(), popup.get_id());
            }
            popup
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| self.channel_list(ui));
            let reload = egui::Button::new("Reload");
            if ui.add_enabled(self.source.is_some(), reload).on_hover_text("F5").clicked()
                && let Some(source) = self.source.clone()
            {
                self.open(source);
            }
            let is_log = matches!(self.source, Some(Source::Channel { .. }));
            let live = self.loading.as_ref().is_some_and(|l| l.live);
            let button = ui.add_enabled(is_log, egui::Button::new("Live view").selected(live));
            let button = button.on_hover_text("Show only events that arrive from now on");
            if button.on_disabled_hover_text("Open a log of a computer first").clicked()
                && let Some(source) = self.source.clone()
            {
                match live {
                    true => self.stop_loading(),
                    false => self.start(source, true),
                }
            }
            let export = egui::Button::new("Export CSV...");
            // Until loading ends, rows and message texts can be missing.
            let ready = live || (self.loading.is_none() && self.job.is_none());
            let button = ui.add_enabled(ready && !self.view.is_empty(), export);
            if button.on_disabled_hover_text("There must be events, and loading must end").clicked() {
                self.export();
            }
            ui.add(egui::Label::new(RichText::new(&self.title).strong()).truncate());
        });
        ui.horizontal(|ui| {
            ui.label("Search");
            let search = TextEdit::singleline(&mut self.search).id(egui::Id::unique("search"));
            ui.add(search.desired_width(260.0).hint_text("Text in message, provider, user"));
            ui.toggle_value(&mut self.regex, ".*").on_hover_text("Regular expression");
            ui.separator();
            let button = ui.button("Filter ▼").on_hover_text("Ready-made and saved filters");
            egui::Popup::from_toggle_button_response(&button)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| self.filter_list(ui));
            let width = (ui.available_width() - 160.0).max(200.0);
            let filter = TextEdit::singleline(&mut self.query).desired_width(width);
            ui.add(filter.hint_text("id:4624,4625 level:error -provider:veeam after:2h"));
            ui.toggle_value(&mut self.range.open, "Time range");
            let help = ui.button("?");
            egui::Popup::from_toggle_button_response(&help).show(|ui| {
                ui.set_min_width(430.0);
                ui.monospace(query::HELP);
            });
        });
        for error in [&self.search_error, &self.query_error].into_iter().flatten() {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if let Some(error) = self.error.clone() {
            ui.horizontal_wrapped(|ui| {
                if error.ends_with(load::NEEDS_ADMIN)
                    && let Some(Source::Channel { name, .. }) = &self.source
                    && ui.button("Restart as administrator").clicked()
                    && winevt::run_as_admin(&[name, &self.query])
                {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.small_button("Dismiss").clicked() {
                    self.error = None;
                }
                ui.colored_label(ui.visuals().error_fg_color, error);
            });
        }
    }

    fn filter_list(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(340.0);
        let entry = |ui: &mut egui::Ui, name: &str, query: &str| {
            ui.add(egui::Button::new(name).frame(false)).on_hover_text(query).clicked()
        };
        let mut picked = None;
        let mut change = None;
        ui.horizontal(|ui| {
            let name = TextEdit::singleline(&mut self.save_name).desired_width(200.0);
            ui.add(name.hint_text("Name for this filter"));
            let ready = !self.save_name.trim().is_empty()
                && !self.query.trim().is_empty()
                && self.query_error.is_none();
            let save = ui.add_enabled(ready, egui::Button::new("Save"));
            if save.on_disabled_hover_text("Type a filter and a name first").clicked() {
                change = Some((std::mem::take(&mut self.save_name), Some(self.query.clone())));
            }
            if ui.button("Clear filter").clicked() {
                picked = Some(("", String::new()));
            }
        });
        egui::ScrollArea::vertical().max_height(480.0).min_scrolled_height(480.0).show(ui, |ui| {
            if !self.saved.is_empty() {
                ui.separator();
                ui.strong("Saved");
            }
            for (name, query) in &self.saved {
                ui.horizontal(|ui| {
                    if ui.small_button("✖").on_hover_text("Delete this filter").clicked() {
                        change = Some((name.clone(), None));
                    }
                    if entry(ui, name, query) {
                        picked = Some(("", query.clone()));
                    }
                });
            }
            let mut log = None;
            for f in filters::BUILT_IN {
                if log != Some(f.log) {
                    log = Some(f.log);
                    ui.separator();
                    ui.strong(if f.log.is_empty() { "Any log" } else { f.log });
                }
                if entry(ui, f.name, f.query) {
                    picked = Some((f.log, f.query.to_owned()));
                }
            }
        });
        if let Some((name, query)) = change {
            self.set_saved(filters::change(&name, query.as_deref()));
        }
        if let Some((log, query)) = picked {
            self.query = query;
            ui.close();
            // A file may hold any log, so it stays open.
            let elsewhere = match &self.source {
                Some(Source::Channel { name, .. }) => !name.eq_ignore_ascii_case(log),
                Some(Source::File(_)) => false,
                None => true,
            };
            if elsewhere && !log.is_empty() {
                self.open_channel(log.to_owned());
            }
        }
    }

    fn channel_list(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(420.0);
        if self.server.is_some() {
            ui.horizontal(|ui| {
                ui.label("Read the last");
                for (label, hours) in
                    [("hour", Some(1)), ("24 hours", Some(24)), ("7 days", Some(168)), ("all", None)]
                {
                    ui.selectable_value(&mut self.hours, hours, label);
                }
            });
        }
        ui.add(TextEdit::singleline(&mut self.channel_search).hint_text("Find a log"));
        let want = self.channel_search.to_lowercase();
        let mut picked = None;
        egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
            if self.channels.is_empty() {
                ui.weak("Reading the list of logs...");
            }
            for (name, count) in &self.channels {
                if !name.to_lowercase().contains(&want) {
                    continue;
                }
                let count = match count {
                    Some(n) => n.to_string(),
                    None if self.server.is_some() => String::new(),
                    None => "needs administrator".into(),
                };
                let button = egui::Button::new(name).right_text(RichText::new(count).weak());
                if ui.add(button.frame(false).min_size([400.0, 0.0].into())).clicked() {
                    picked = Some(name.clone());
                    ui.close();
                }
            }
        });
        if let Some(name) = picked {
            self.open_channel(name);
        }
    }

    /// Opens a log of the computer that the log list shows.
    fn open_channel(&mut self, name: String) {
        let server = self.server.clone();
        let hours = self.hours.filter(|_| server.is_some());
        self.open(Source::Channel { name, server, hours });
    }

    fn sign_in_window(&mut self, ctx: &egui::Context) {
        let mut open = self.sign_in.open;
        let (mut connect, mut local) = (false, false);
        let window = egui::Window::new("Connect to a server").open(&mut open).resizable(false);
        window.default_pos([100.0, 60.0]).show(ctx, |ui| {
            let form = &mut self.sign_in;
            let mut enter = false;
            ui.add_enabled_ui(!form.busy, |ui| {
                egui::Grid::new("sign in").show(ui, |ui| {
                    let fields = [
                        ("Server", "srv1.example.com", &mut form.name),
                        ("User", "DOMAIN\\user or SERVER\\user", &mut form.user),
                        ("Password", "", &mut form.password),
                    ];
                    let shown = if form.other_account { 3 } else { 1 };
                    for (label, hint, text) in fields.into_iter().take(shown) {
                        ui.label(label);
                        let edit = TextEdit::singleline(text).password(label == "Password");
                        let edit = ui.add_sized([280.0, 20.0], edit.hint_text(hint));
                        enter |= edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        ui.end_row();
                    }
                });
                ui.checkbox(&mut form.other_account, "Use another account");
                ui.weak(match form.other_account {
                    true => "The password is not saved.",
                    false => "Connects with your Windows sign-in.",
                });
                ui.horizontal(|ui| {
                    let ready = !form.name.trim().is_empty()
                        && !(form.other_account && form.user.trim().is_empty());
                    let button = ui.add_enabled(ready, egui::Button::new("Connect"));
                    connect = button.clicked() || enter && ready;
                    if self.server.is_some() {
                        local = ui.button("Back to this computer").clicked();
                    }
                });
            });
            if form.busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Connecting...");
                });
            }
            if let Some(error) = &form.error {
                ui.set_max_width(380.0);
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        });
        self.sign_in.open = open && !local;
        if connect {
            self.connect();
        }
        if local {
            (self.server, self.channels) = (None, Vec::new());
            self.use_this_computer();
        }
    }

    fn time_range(&mut self, ctx: &egui::Context) {
        let mut open = self.range.open;
        let mut set = None;
        egui::Window::new("Time range").open(&mut open).resizable(false).show(ctx, |ui| {
            ui.horizontal(|ui| {
                for (label, value) in
                    [("Last hour", "1h"), ("24 hours", "24h"), ("7 days", "7d"), ("30 days", "30d")]
                {
                    if ui.button(label).clicked() {
                        set = Some((Some(value.to_owned()), None));
                    }
                }
                if ui.button("All").clicked() {
                    set = Some((None, None));
                }
            });
            ui.separator();
            let r = &mut self.range;
            egui::Grid::new("range").show(ui, |ui| {
                for (label, date, time) in
                    [("From", &mut r.from, &mut r.from_time), ("To", &mut r.to, &mut r.to_time)]
                {
                    ui.label(label);
                    ui.add(DatePickerButton::new(date).id_salt(label).highlight_weekends(false));
                    ui.add_sized([80.0, 20.0], TextEdit::singleline(time).hint_text("HH:MM"));
                    ui.end_row();
                }
            });
            if ui.button("Apply").clicked() {
                let join = |date: Date, time: &str| Some(format!("{date} {}", time.trim()));
                set = Some((join(r.from, &r.from_time), join(r.to, &r.to_time)));
            }
        });
        self.range.open = open;
        if let Some((after, before)) = set {
            query::set_time(&mut self.query, "after", after.as_deref());
            query::set_time(&mut self.query, "before", before.as_deref());
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let (shown, total) = (group(self.view.len()), group(self.total));
            ui.label(format!("{shown} of {total} events match"));
            if self.loading.as_ref().is_some_and(|l| l.live) {
                ui.colored_label(tint(0.38, ui.visuals()), "● Live");
                ui.weak(format!("checking every {} s", load::WATCH_INTERVAL.as_secs()));
                if ui.button("Stop").clicked() {
                    self.stop_loading();
                }
            } else if let Some(loading) = &self.loading {
                let text = if loading.took.is_some() { "Looking up message texts" } else { "" };
                let bar = egui::ProgressBar::new(loading.progress).desired_width(200.0);
                ui.add(bar.text(text));
                if ui.button("Cancel").clicked() {
                    self.stop_loading();
                }
            } else if self.job.is_some() {
                ui.spinner();
            }
            ui.weak(&self.status);
        });
    }

    fn table(&mut self, ui: &mut egui::Ui) {
        let (view, segments, filter) =
            (self.view.clone(), self.segments.clone(), self.filter.clone());
        let highlights: Vec<&Regex> = filter.highlights().collect();
        let mut clicked = None;
        let mut sort = self.sort;

        let mut table = TableBuilder::new(ui)
            .striped(!self.software)
            .sense(egui::Sense::click())
            .auto_shrink(false)
            .animate_scrolling(false)
            .cell_layout(egui::Layout::left_to_right(Align::Center));
        for (col, _, width) in COLUMNS {
            table = table.column(match col {
                Col::Message => Column::remainder().at_least(200.0).clip(true),
                _ => Column::initial(width).at_least(40.0).resizable(true).clip(true),
            });
        }
        if std::mem::take(&mut self.scroll)
            && let Some(position) = self.position
        {
            table = table.scroll_to_row(position, None);
        }
        let table = table.header(22.0, |mut header| {
            for (col, name, _) in COLUMNS {
                let arrow = match sort {
                    (c, descending) if c == col => if descending { " ▼" } else { " ▲" },
                    _ => "",
                };
                let (_, cell) = header.col(|ui| {
                    ui.add(label(RichText::new(format!("{name}{arrow}")).strong()));
                });
                // Sorting by message would build every message several times.
                if cell.clicked() && col != Col::Message {
                    sort = (col, if sort.0 == col { !sort.1 } else { col == Col::Time });
                }
            }
        });
        table.body(|mut body| {
            let body_clip = body.ui_mut().clip_rect();
            body.rows(ROW_HEIGHT, view.len(), |mut table_row| {
                let position = table_row.index();
                let reference = view[position];
                let (s, i) = (&*segments[reference.0 as usize], reference.1 as usize);
                let row = &s.rows[i];
                table_row.set_selected(self.selected == Some(reference));
                for (col, ..) in COLUMNS {
                    let (_, cell) = table_row.col(|ui| {
                        let text_color = ui.visuals().text_color();
                        if self.selected != Some(reference)
                            && let Some(color) = row_color(row.level, ui.visuals())
                        {
                            // Cells do not touch, so paint over half of each gap.
                            let area = ui.max_rect().expand2(ui.spacing().item_spacing * 0.5);
                            let painter = ui.painter().with_clip_rect(area.intersect(body_clip));
                            painter.rect_filled(area, 0.0, color);
                        }
                        match col {
                            Col::Time => {
                                let color = ui.visuals().weak_text_color().lerp_to_gamma(text_color, 0.5);
                                ui.add(label(RichText::new(format_time(row.time)).color(color)))
                            }
                            Col::Level => {
                                let color = level_color(row.level, ui.visuals());
                                let name = LEVELS[row.level as usize];
                                ui.add(label(RichText::new(name).color(color)))
                            }
                            Col::Id => {
                                let color = tint(0.52, ui.visuals());
                                ui.add(label(RichText::new(row.id.to_string()).color(color)))
                            }
                            Col::Text(field) => {
                                let text = s.text(i, field);
                                let color = match field {
                                    Field::Provider => name_color(text, ui.visuals()),
                                    _ => text_color,
                                };
                                ui.add(label(highlight(text, &highlights, color)))
                            }
                            Col::Message => {
                                let text = summary(&s.message(i), &highlights);
                                ui.add(label(highlight(&text, &highlights, text_color)))
                            }
                        };
                    });
                    cell.context_menu(|ui| cell_menu(ui, &mut self.query, s, i, col));
                }
                let response = table_row.response();
                if response.clicked() || response.secondary_clicked() {
                    clicked = Some(position);
                }
            });
        });
        if let Some(position) = clicked {
            self.select(position, false);
        }
        if sort != self.sort {
            self.sort = sort;
            self.start_filter(true);
        }
    }

    fn detail_pane(&mut self, ui: &mut egui::Ui) {
        let Some(selected) = self.selected else { return };
        let (s, i) = (self.segments[selected.0 as usize].clone(), selected.1 as usize);
        let row = &s.rows[i];
        let detail = self.detail.as_ref().filter(|(r, _)| *r == selected).map(|(_, d)| d);
        let message = detail.and_then(|d| d.message.clone()).unwrap_or_else(|| s.message(i));
        let highlights: Vec<&Regex> = self.filter.highlights().collect();

        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.show_xml, false, "Details");
            ui.selectable_value(&mut self.show_xml, true, "XML");
            if ui.button("Copy").clicked() {
                let text = match detail {
                    Some(d) if self.show_xml => d.xml.clone(),
                    _ => message.clone(),
                };
                ui.copy_text(text);
            }
            ui.strong(format!("Event {}", row.id));
            ui.label(s.text(i, Field::Provider));
            ui.weak(format!("{}  record {}", format_time(row.time), row.record_id));
        });
        ui.separator();
        // A new scroll position for each event and tab.
        let scroll = egui::ScrollArea::vertical().id_salt((selected, self.show_xml));
        scroll.auto_shrink(false).show(ui, |ui| {
            let Some(detail) = detail.filter(|_| self.show_xml) else {
                if self.show_xml {
                    ui.spinner();
                    return;
                }
                let no_message = detail.is_some_and(|d| d.message.is_none());
                if no_message && !s.has_template(i) {
                    ui.weak("This computer has no message text for this event. Its data:");
                } else {
                    ui.label(highlight(&message, &highlights, ui.visuals().text_color()));
                    ui.separator();
                }
                egui::Grid::new("fields").num_columns(2).striped(true).show(ui, |ui| {
                    for (name, value) in s.fields(i) {
                        ui.strong(name);
                        let text = highlight(value, &highlights, ui.visuals().text_color());
                        ui.add(egui::Label::new(text).wrap()).context_menu(|ui| {
                            phrase_menu(ui, &mut self.query, value);
                        });
                        ui.end_row();
                    }
                });
                return;
            };
            let text = &mut detail.xml.as_str();
            ui.add(TextEdit::multiline(text).code_editor().desired_width(f32::INFINITY));
        });
    }

    fn welcome(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.35);
            ui.heading("Drop an .evtx file here, or open a log");
            ui.add_space(12.0);
            for name in ["System", "Application", "Security"] {
                if ui.add(egui::Button::new(name).min_size([160.0, 28.0].into())).clicked() {
                    self.open_channel(name.into());
                }
            }
        });
    }
}

impl eframe::App for App {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        let theme = if visuals.dark_mode { egui::Visuals::dark() } else { egui::Visuals::light() };
        theme.panel_fill.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.receive();
        self.keys(ui);
        let dropped = ui.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_owned()));
        if let Some(path) = dropped {
            self.open(Source::File(path));
        }

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            self.toolbar(ui);
            ui.add_space(2.0);
        });
        self.time_range(&ui.ctx().clone());
        self.sign_in_window(&ui.ctx().clone());
        self.update_filter();
        self.update_detail();
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        if self.selected.is_some() {
            let pane = egui::Panel::bottom("detail").resizable(true).default_size(260.0);
            pane.show(ui, |ui| self.detail_pane(ui));
        }
        egui::CentralPanel::default().show(ui, |ui| match self.source {
            Some(_) => self.table(ui),
            None => self.welcome(ui),
        });
        // A right-click in the table edits the query after it was read.
        if self.query != self.applied.2 {
            self.ctx.request_repaint();
        }
    }
}

fn list_channels(server: Option<&Server>) -> winevt::Result<Vec<(String, Option<u64>)>> {
    let names = winevt::channels(server)?.into_par_iter();
    let mut channels: Vec<_> = names
        .filter_map(|name| {
            if server.is_some() {
                // Counting takes a server about 0.1 s per log, and it has over a thousand.
                return Some((name, None));
            }
            match winevt::record_count(None, &name) {
                Ok(0) => None,
                Ok(n) => Some((name, Some(n))),
                Err(winevt::ACCESS_DENIED) => Some((name, None)),
                Err(_) => None,
            }
        })
        .collect();
    // The three that everybody wants go first.
    let rank = |name: &str| {
        let top = ["System", "Application", "Security"];
        top.iter().position(|t| *t == name).unwrap_or(top.len())
    };
    channels.sort_by_cached_key(|(name, _)| (rank(name), name.to_lowercase()));
    Ok(channels)
}

fn sort_rows(rows: &mut [RowRef], segments: &[Arc<Segment>], (col, descending): (Col, bool)) {
    let row = |r: &RowRef| &segments[r.0 as usize].rows[r.1 as usize];
    let by_time = |a: &RowRef, b: &RowRef| {
        (row(a).time, row(a).record_id, a).cmp(&(row(b).time, row(b).record_id, b))
    };
    let compare = |a: &RowRef, b: &RowRef| -> Ordering {
        let order = match col {
            Col::Time | Col::Message => Ordering::Equal,
            Col::Level => row(a).level.cmp(&row(b).level),
            Col::Id => row(a).id.cmp(&row(b).id),
            Col::Text(field) => {
                let text = |r: &RowRef| segments[r.0 as usize].text(r.1 as usize, field);
                text(a).cmp(text(b))
            }
        };
        let order = if descending { order.reverse() } else { order };
        // Equal rows stay newest first, except when sorting by time itself.
        let time = by_time(a, b);
        order.then(if col != Col::Time || descending { time.reverse() } else { time })
    };
    rows.par_sort_unstable_by(compare);
}

/// 1234567 as "1,234,567".
fn group(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn label(text: impl Into<egui::WidgetText>) -> egui::Label {
    egui::Label::new(text).selectable(false).truncate()
}

fn level_color(level: u8, visuals: &egui::Visuals) -> Color32 {
    match level {
        1 | 2 | 7 => visuals.error_fg_color,
        3 => visuals.warn_fg_color,
        4 => tint(0.58, visuals),
        5 => visuals.weak_text_color(),
        6 => tint(0.38, visuals),
        _ => visuals.text_color(),
    }
}

/// The background of rows that deserve attention.
fn row_color(level: u8, visuals: &egui::Visuals) -> Option<Color32> {
    let strength = match level {
        1 => 0.28,
        2 | 7 => 0.14,
        3 => 0.08,
        _ => return None,
    };
    Some(level_color(level, visuals).gamma_multiply(strength))
}

/// A readable text color of the given hue, from 0 to 1.
fn tint(hue: f32, visuals: &egui::Visuals) -> Color32 {
    let (saturation, value) = if visuals.dark_mode { (0.42, 0.92) } else { (0.95, 0.5) };
    egui::ecolor::Hsva::new(hue, saturation, value, 1.0).into()
}

/// The same name always gets the same color. Red and orange stay reserved for levels.
fn name_color(name: &str, visuals: &egui::Visuals) -> Color32 {
    let hash = name.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    tint(0.2 + (hash % 12) as f32 / 12.0 * 0.65, visuals)
}

/// A message on one line, cut to what a row can show. If the first match is further in, the
/// line starts shortly before it.
fn summary(message: &str, patterns: &[&Regex]) -> String {
    let hit = patterns.iter().filter_map(|p| p.find(message)).map(|m| m.start()).min();
    let (mut out, mut rest) = (String::new(), message);
    if let Some(hit) = hit.filter(|&hit| hit > 60) {
        let from = message[..hit].char_indices().rev().nth(30).map_or(0, |(i, _)| i);
        (out, rest) = ("...".to_owned(), &message[from..]);
    }
    for word in rest.split_whitespace() {
        if out.len() > 400 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.extend(word.chars().take(400));
    }
    out
}

/// Lays out `text` with the matches of each pattern marked.
fn highlight(text: &str, patterns: &[&Regex], color: Color32) -> LayoutJob {
    let mut hits: Vec<_> = patterns
        .iter()
        .flat_map(|p| p.find_iter(text).map(|m| m.range()))
        .filter(|r| !r.is_empty())
        .collect();
    hits.sort_by_key(|r| r.start);
    let font = egui::FontId::proportional(13.0);
    let normal = TextFormat::simple(font, color);
    let mut marked = normal.clone();
    (marked.background, marked.color) = (Color32::from_rgb(255, 214, 64), Color32::BLACK);
    let mut job = LayoutJob::default();
    let mut at = 0;
    for hit in hits {
        if hit.end <= at {
            continue;
        }
        let start = hit.start.max(at);
        job.append(&text[at..start], 0.0, normal.clone());
        job.append(&text[start..hit.end], 0.0, marked.clone());
        at = hit.end;
    }
    job.append(&text[at..], 0.0, normal);
    job
}

fn phrase_menu(ui: &mut egui::Ui, query: &mut String, text: &str) {
    // The query bar holds one line, so only a message's first line can go there.
    let line = text.trim().lines().next().unwrap_or("").trim();
    for (verb, exclude) in [("Include", false), ("Exclude", true)] {
        if ui.add_enabled(!line.is_empty(), egui::Button::new(format!("{verb} this text"))).clicked()
        {
            query::add_phrase(query, line, exclude);
        }
    }
    if ui.button("Copy").clicked() {
        ui.copy_text(text.to_owned());
    }
}

fn cell_menu(ui: &mut egui::Ui, query: &mut String, s: &Segment, i: usize, col: Col) {
    let row = &s.rows[i];
    let (field, value) = match col {
        Col::Message => return phrase_menu(ui, query, &s.message(i)),
        Col::Time => {
            // Keep the microseconds, so that this event itself stays in range.
            static FORMAT: LazyLock<TimeZone> = LazyLock::new(TimeZone::system);
            let Ok(time) = Timestamp::from_microsecond(row.time) else { return };
            let time = time.to_zoned_datetime(FORMAT.clone());
            let time = time.strftime("%Y-%m-%d %H:%M:%S%.6f").to_string();
            for (text, field) in [("From this time on", "after"), ("Up to this time", "before")] {
                if ui.button(text).clicked() {
                    query::set_time(query, field, Some(&time));
                }
            }
            return;
        }
        Col::Level => ("level", LEVELS[row.level as usize].to_lowercase()),
        Col::Id => ("id", row.id.to_string()),
        Col::Text(field) => {
            let name = match field {
                Field::Provider => "provider",
                Field::Channel => "channel",
                Field::Computer => "computer",
                Field::User => "user",
            };
            (name, s.text(i, field).to_owned())
        }
    };
    let shown = if value.is_empty() { "(empty)" } else { &value };
    for (verb, exclude) in [("Include", false), ("Exclude", true)] {
        if ui.button(format!("{verb} {shown}")).clicked() {
            query::add_value(query, field, &value, exclude);
        }
    }
    if ui.button("Copy").clicked() {
        ui.copy_text(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_helpers() {
        assert_eq!((group(7), group(1234567)), ("7".into(), "1,234,567".into()));
        assert_eq!(summary("a\r\n\r\n  b\tc", &[]), "a b c");
        let late = format!("{} needle end", "é ".repeat(100));
        let found = summary(&late, &[&Regex::new("needle").unwrap()]);
        assert!(found.starts_with("...") && found.ends_with("é needle end") && found.len() < 80);
    }

    #[test]
    fn highlights_overlapping_matches_without_losing_text() {
        let patterns = [Regex::new("bcd").unwrap(), Regex::new("de?").unwrap()];
        let job = highlight("abcdef", &patterns.iter().collect::<Vec<_>>(), Color32::WHITE);
        assert_eq!(job.text, "abcdef");
        assert_eq!(job.sections.iter().filter(|s| s.format.color == Color32::BLACK).count(), 2);
    }

    #[test]
    fn sorts_rows() {
        let mut b = event::Builder::new(None);
        for (minute, id) in [(1, 5), (2, 9), (3, 5)] {
            let time = format!("2026-12-01T10:0{minute}:00Z");
            b.push(&event::tests::xml(&time, id, 4, "P", &[]), 0);
        }
        let segments = [Arc::new(b.finish())];
        let sorted = |sort| {
            let mut rows = vec![(0, 1), (0, 0), (0, 2)];
            sort_rows(&mut rows, &segments, sort);
            rows.iter().map(|r| r.1).collect::<Vec<_>>()
        };
        assert_eq!(sorted((Col::Time, true)), [2, 1, 0]);
        assert_eq!(sorted((Col::Time, false)), [0, 1, 2]);
        assert_eq!(sorted((Col::Id, false)), [2, 0, 1]);
    }
}
