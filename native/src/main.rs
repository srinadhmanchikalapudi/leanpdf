#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod chat;
mod comments;
mod find;
mod llm;
mod nav;
mod print;
mod rag;
mod settings_ui;
mod side;
mod tabs;
mod update;
mod util;
mod view;

use std::sync::atomic::{AtomicU64, Ordering};

/// Milliseconds since process start at the last frame the UI actually ran.
static LAST_ACTIVE_MS: AtomicU64 = AtomicU64::new(0);
static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn now_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// When the app has been idle for a few seconds, hand unused pages back to Windows.
/// The data stays valid (pages simply fault back in on demand), but Task Manager's
/// Memory column drops to what the app is actually touching.
#[cfg(windows)]
fn spawn_idle_trimmer() {
    std::thread::Builder::new()
        .name("idle-trim".into())
        .spawn(|| {
            let mut trimmed_at = 0u64;
            loop {
                std::thread::sleep(Duration::from_millis(1000));
                let last = LAST_ACTIVE_MS.load(Ordering::Relaxed);
                if now_ms().saturating_sub(last) > 3000 && trimmed_at < last {
                    unsafe {
                        windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet(windows_sys::Win32::System::Threading::GetCurrentProcess());
                    }
                    trimmed_at = now_ms().max(last + 1);
                }
            }
        })
        .ok();
}

#[cfg(not(windows))]
fn spawn_idle_trimmer() {}

use eframe::egui;
use leanpdf_core::edit::Selection;
use leanpdf_core::index::{self, FileEntry, FileHits, IndexEvent, Indexer, Summary};
use leanpdf_core::pdf::{self, Annot, Cmd, DocInfo, FindMatch, OutlineItem, PageLink};
use leanpdf_core::settings::{self, Settings};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub type Rect4 = [f32; 4]; // left, bottom, right, top in PDF points

/// A rendered page that has finished on the worker thread.
pub struct RenderDone {
    pub doc: u32,
    pub page: usize,
    pub width: u32,
    pub ver: u32,
    pub image: Result<(u32, u32, Vec<u8>), String>,
}

pub struct PageTex {
    pub tex: egui::TextureHandle,
    pub width_px: u32,
    pub ver: u32,
}

pub struct SelState {
    pub page: usize,
    pub rects: Vec<Rect4>,
    pub text: String,
}

pub struct DragState {
    pub page: usize,
    pub start: [f32; 2],
    pub latest: [f32; 2],
    pub sent: Option<[f32; 2]>,
    pub moved: bool,
    pub finished: bool,
    pub end_screen: egui::Pos2,
}

pub struct Doc {
    pub id: u32,
    pub path: String,
    pub name: String,
    pub pages: Vec<[f32; 2]>,
    pub zoom: f32,
    pub fit: bool,
    pub tops: Vec<f32>,
    pub total_h: f32,
    pub tex: HashMap<usize, PageTex>,
    pub inflight: HashMap<usize, u32>,
    pub page_ver: HashMap<usize, u32>,
    pub scroll_y: f32,
    pub scroll_to: Option<f32>,
    pub cur_page: usize,
    pub viewport_w: f32,
    pub viewport_h: f32,
    pub zoom_changed: Instant,
    pub annots: Vec<Annot>,
    pub annots_next: u32,
    pub annots_at: Option<Instant>,
    pub sel: Option<SelState>,
    pub drag: Option<DragState>,
    pub found: HashMap<usize, Vec<Rect4>>,
    pub flash: Option<(usize, Rect4, Instant)>,
    /// Quarter turns clockwise the view is turned by (the file is not changed).
    pub rot: u8,
    pub outline: Option<Vec<OutlineItem>>,
    /// The links of the pages looked at so far; `None` while a page's links are being read.
    pub links: HashMap<usize, Option<Vec<PageLink>>>,
    pub outline_asked: bool,
    pub thumbs: HashMap<usize, egui::TextureHandle>,
    pub thumb_inflight: HashSet<usize>,
    pub thumb_seen_page: usize,
    pub find: find::FindState,
    /// A text box being drawn: page, start and current position as fractions of the page's width and height.
    pub box_drag: Option<(usize, [f32; 2], [f32; 2])>,
}

pub enum NoteCtx {
    Sticky { page: usize, x: f32, y: f32 },
    Highlight { page: usize, rects: Vec<Rect4> },
    Edit { page: usize, annot: u32 },
    /// A new text box of this size (left, bottom, right, top in PDF points).
    TextBox { page: usize, rect: Rect4 },
}

pub struct NoteEditor {
    pub ctx: NoteCtx,
    pub text: String,
    pub pos: egui::Pos2,
    pub focus: bool,
    /// Show the editor in a monospace font (code or a table).
    pub mono: bool,
}

pub struct OpenCtx {
    pub path: String,
    pub page: usize,
    pub terms: Vec<String>,
    pub hit_pages: Vec<usize>,
    pub quiet: bool,
    pub seq: u64,
    /// Replace the active tab instead of opening a new one (Prev/Next).
    pub replace: bool,
    pub activate: bool,
}

pub struct StepCtx {
    pub dir: i32,
    pub pos: i32,
    pub skipped: u32,
}

pub enum Job {
    Open(Receiver<Result<DocInfo, String>>, OpenCtx),
    Annots(Receiver<Result<Vec<Annot>, String>>, u32, Option<usize>),
    Select(Receiver<Result<Selection, String>>, u32),
    Edit(Receiver<Result<(), String>>, u32, usize),
    Save(Receiver<Result<bool, String>>, u32),
    Text(Receiver<Result<Vec<(u32, String)>, String>>, u32, u32),
    Find(Receiver<Result<Vec<Rect4>, String>>, u32, usize),
    Search(Receiver<Result<Vec<FileHits>, String>>, u64),
    FindRange(Receiver<Result<Vec<FindMatch>, String>>, u32, u64),
    Outline(Receiver<Result<Vec<OutlineItem>, String>>, u32),
    Links(Receiver<Result<Vec<PageLink>, String>>, u32, usize),
}

pub struct App {
    pub ctx: egui::Context,
    pub viewer: Sender<Cmd>,
    pub indexer: Indexer,
    pub index_rx: Receiver<IndexEvent>,
    pub renders: Arc<Mutex<Vec<RenderDone>>>,
    pub jobs: Vec<Job>,
    pub dir: PathBuf,
    pub settings: Settings,

    // sidebar
    pub side_open: bool,
    pub files: Vec<FileEntry>,
    pub tree: side::Tree,
    pub order: Vec<usize>,
    pub expanded: HashSet<String>,
    pub scope: String,
    pub query: String,
    pub search_at: Option<Instant>,
    pub search_seq: u64,
    pub results: Vec<FileHits>,
    pub results_query: String,
    pub results_more: HashSet<usize>,
    pub status: String,
    pub progress: Option<(usize, usize, String)>,
    pub indexing: bool,
    pub reveal: bool,
    pub focus_search: bool,
    pub open_seq: u64,
    pub view_rect: egui::Rect,
    pub side_tab: nav::SideTab,
    pub thumb_sink: Arc<Mutex<Vec<nav::ThumbDone>>>,
    pub print_rx: Option<Receiver<String>>,

    // viewer
    pub doc: Option<Doc>,
    pub tab_order: Vec<u32>,
    pub background: HashMap<u32, Doc>,
    pub tab_scroll: bool,
    pub restore_pending: Vec<(String, usize)>,
    pub restore_active: Option<String>,
    pub last_title: String,
    pub step: Option<StepCtx>,
    pub comments_open: bool,
    pub chat_open: bool,
    pub chats: HashMap<u32, chat::Chat>,
    pub ai: chat::AiUi,
    /// (page, index) of the comment last clicked, in the panel or on the page.
    pub comment_sel: Option<(u32, u32)>,
    pub comment_scroll: bool,
    pub settings_win: settings_ui::SettingsWin,
    pub whatsnew: Option<settings_ui::WhatsNew>,
    pub updater: update::Updater,
    pub quit: bool,
    pub note_tool: bool,
    /// The text-box tool: drag a rectangle on the page, then type.
    pub box_tool: bool,
    pub editor: Option<NoteEditor>,
    pub seltool: Option<egui::Pos2>,
    pub message: String,
    pub toast: Option<(String, Instant)>,
    pub dirty: bool,
    pub save_at: Option<Instant>,
    pub save_state: String,
    pub remember_at: Option<Instant>,
    pub last_rescan: Instant,
    pub colors: [egui::Color32; 4],

    // debugging aid: LEANPDF_SHOT=<path> saves a screenshot and exits
    pub shot_path: Option<String>,
    pub shot_after: Instant,
    pub shot_rx: Option<Receiver<Arc<egui::ColorImage>>>,
    pub started: Instant,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        let dir = PathBuf::from(std::env::var("APPDATA").unwrap_or_else(|_| ".".into())).join("app.leanpdf.desktop");
        let settings = settings::load(&dir);

        let (itx, index_rx) = channel::<IndexEvent>();
        let itx = Mutex::new(itx);
        let c2 = ctx.clone();
        let emit: index::Emit = Arc::new(move |ev| {
            let _ = itx.lock().unwrap().send(ev);
            c2.request_repaint();
        });
        let indexer = Indexer::new(emit, dir.join("index.db")).expect("index database");
        if let Some(f) = settings.folder.clone() {
            indexer.scan(f, true);
        }

        let mut app = App {
            ctx,
            viewer: pdf::spawn_worker(),
            indexer,
            index_rx,
            renders: Arc::new(Mutex::new(Vec::new())),
            jobs: Vec::new(),
            dir,
            settings,
            side_open: true,
            files: Vec::new(),
            tree: side::Tree::default(),
            order: Vec::new(),
            expanded: HashSet::new(),
            scope: String::new(),
            query: String::new(),
            search_at: None,
            search_seq: 0,
            results: Vec::new(),
            results_query: String::new(),
            results_more: HashSet::new(),
            status: String::new(),
            progress: None,
            indexing: true,
            reveal: false,
            focus_search: false,
            open_seq: 0,
            view_rect: egui::Rect::NOTHING,
            side_tab: nav::SideTab::Files,
            thumb_sink: Arc::new(Mutex::new(Vec::new())),
            print_rx: None,
            doc: None,
            tab_order: Vec::new(),
            background: HashMap::new(),
            tab_scroll: false,
            restore_pending: Vec::new(),
            restore_active: None,
            last_title: String::new(),
            step: None,
            comments_open: false,
            chat_open: false,
            chats: HashMap::new(),
            ai: chat::AiUi::default(),
            comment_sel: None,
            comment_scroll: false,
            settings_win: settings_ui::SettingsWin::default(),
            whatsnew: None,
            updater: update::Updater::new(),
            quit: false,
            note_tool: false,
            box_tool: false,
            editor: None,
            seltool: None,
            message: "Choose a PDF from the sidebar, or press Ctrl+O.".into(),
            toast: None,
            dirty: false,
            save_at: None,
            save_state: String::new(),
            remember_at: None,
            last_rescan: Instant::now(),
            colors: [
                egui::Color32::from_rgb(255, 225, 77),
                egui::Color32::from_rgb(123, 224, 107),
                egui::Color32::from_rgb(107, 196, 255),
                egui::Color32::from_rgb(255, 143, 184),
            ],
            shot_path: std::env::var("LEANPDF_SHOT").ok(),
            shot_after: Instant::now(),
            shot_rx: None,
            started: Instant::now(),
        };
        spawn_idle_trimmer();
        app.load_ui_state();
        app.apply_look();
        app.startup_update_tasks();
        app.refresh_files();
        let launch = std::env::args().skip(1).find(|a| a.to_lowercase().ends_with(".pdf") && PathBuf::from(a).is_file());
        let restore = std::env::var("LEANPDF_NO_RESTORE").is_err();
        let restore = restore && app.settings.reopen_tabs.unwrap_or(true);
        if restore {
            if app.restore_pending.is_empty() {
                // first run with tabs: resume the last file
                if let Some(p) = app.settings.last_file.clone() {
                    app.restore_pending.push((p.clone(), app.settings.last_page.unwrap_or(0) as usize));
                    app.restore_active = Some(p);
                }
            }
            app.restore_tabs();
        }
        if let Some(p) = launch {
            app.open_file(p, 0, Vec::new(), Vec::new(), false);
        }
        app
    }

    pub fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn ui_state_path(&self) -> PathBuf {
        self.dir.join("native-ui.json")
    }

    fn load_ui_state(&mut self) {
        if let Ok(s) = std::fs::read_to_string(self.ui_state_path()) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                if let Some(a) = v["tabs"].as_array() {
                    self.restore_pending = a
                        .iter()
                        .filter_map(|t| Some((t["path"].as_str()?.to_string(), t["page"].as_u64().unwrap_or(0) as usize)))
                        .collect();
                    self.restore_active = v["active"].as_str().map(str::to_string);
                }
                if v["folder"].as_str() == self.settings.folder.as_deref() {
                    self.scope = v["scope"].as_str().unwrap_or("").to_string();
                    if let Some(a) = v["expanded"].as_array() {
                        self.expanded = a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect();
                    }
                }
            }
        }
    }

    pub fn save_ui_state(&self) {
        let v = serde_json::json!({
            "folder": self.settings.folder,
            "scope": self.scope,
            "expanded": self.expanded.iter().collect::<Vec<_>>(),
            "tabs": self.tab_state().iter().map(|(p, pg)| serde_json::json!({"path": p, "page": pg})).collect::<Vec<_>>(),
            "active": self.doc.as_ref().map(|d| d.path.clone()),
        });
        let _ = std::fs::write(self.ui_state_path(), v.to_string());
    }

    /// Persists the open file and page so the next launch resumes there.
    pub fn remember(&mut self) {
        if let Some(d) = &self.doc {
            self.settings.last_file = Some(d.path.clone());
            self.settings.last_page = Some(d.cur_page as u32);
            let (path, page) = (d.path.clone(), d.cur_page as u32);
            self.settings.positions.retain(|(p, _)| *p != path);
            self.settings.positions.insert(0, (path, page));
            self.settings.positions.truncate(300);
            let _ = settings::save(&self.dir, &self.settings);
        }
    }

    // ---------- background results ----------

    fn poll(&mut self) {
        // indexer events
        while let Ok(ev) = self.index_rx.try_recv() {
            match ev {
                IndexEvent::Files => {
                    self.indexing = true;
                    self.refresh_files();
                }
                IndexEvent::Progress(p) => {
                    self.indexing = true;
                    self.progress = Some((p.done, p.total, p.current));
                }
                IndexEvent::Done(s) => {
                    self.indexing = false;
                    self.progress = None;
                    self.set_summary(&s);
                    self.refresh_files();
                    if !self.query.trim().is_empty() {
                        self.start_search();
                    }
                }
                IndexEvent::Error(e) => {
                    self.indexing = false;
                    self.progress = None;
                    self.status = e;
                }
            }
        }

        // finished page renders
        let done: Vec<RenderDone> = std::mem::take(&mut *self.renders.lock().unwrap());
        for r in done {
            self.accept_render(r);
        }

        // finished thumbnails
        let thumbs: Vec<nav::ThumbDone> = std::mem::take(&mut *self.thumb_sink.lock().unwrap());
        for t in thumbs {
            self.accept_thumb(t);
        }

        // jobs
        let jobs = std::mem::take(&mut self.jobs);
        for job in jobs {
            match job {
                Job::Open(rx, c) => match rx.try_recv() {
                    Ok(res) => self.finish_open(res, c),
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.jobs.push(Job::Open(rx, c)),
                    Err(_) => {}
                },
                Job::Annots(rx, doc, page) => match rx.try_recv() {
                    Ok(res) => self.finish_annots(res, doc, page),
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.jobs.push(Job::Annots(rx, doc, page)),
                    Err(_) => {}
                },
                Job::Select(rx, doc) => match rx.try_recv() {
                    Ok(res) => self.finish_select(res, doc),
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.jobs.push(Job::Select(rx, doc)),
                    Err(_) => {}
                },
                Job::Edit(rx, doc, page) => match rx.try_recv() {
                    Ok(res) => self.finish_edit(res, doc, page),
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.jobs.push(Job::Edit(rx, doc, page)),
                    Err(_) => {}
                },
                Job::Save(rx, doc) => match rx.try_recv() {
                    Ok(res) => self.finish_save(res, doc),
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.jobs.push(Job::Save(rx, doc)),
                    Err(_) => {}
                },
                Job::Text(rx, doc, from) => match rx.try_recv() {
                    Ok(res) => self.finish_text(res, doc, from),
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.jobs.push(Job::Text(rx, doc, from)),
                    Err(_) => {}
                },
                Job::Find(rx, doc, page) => match rx.try_recv() {
                    Ok(res) => self.finish_find(res, doc, page),
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.jobs.push(Job::Find(rx, doc, page)),
                    Err(_) => {}
                },
                Job::Search(rx, seq) => match rx.try_recv() {
                    Ok(res) => self.finish_search(res, seq),
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.jobs.push(Job::Search(rx, seq)),
                    Err(_) => {}
                },
                Job::FindRange(rx, doc, seq) => match rx.try_recv() {
                    Ok(res) => self.finish_find_range(res, doc, seq),
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.jobs.push(Job::FindRange(rx, doc, seq)),
                    Err(_) => {}
                },
                Job::Links(rx, doc, page) => match rx.try_recv() {
                    Ok(res) => {
                        if let Some(d) = self.doc_mut(doc) {
                            d.links.insert(page, Some(res.unwrap_or_default()));
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.jobs.push(Job::Links(rx, doc, page)),
                    Err(_) => {}
                },
                Job::Outline(rx, doc) => match rx.try_recv() {
                    Ok(res) => self.finish_outline(res, doc),
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.jobs.push(Job::Outline(rx, doc)),
                    Err(_) => {}
                },
            }
        }

        // timers
        let now = Instant::now();
        if self.search_at.is_some_and(|t| now >= t) {
            self.search_at = None;
            self.start_search();
        }
        if self.save_at.is_some_and(|t| now >= t) {
            self.save_at = None;
            self.start_save();
        }
        if self.remember_at.is_some_and(|t| now >= t) {
            self.remember_at = None;
            self.remember();
        }
        self.poll_chats();
        self.poll_print();
        self.poll_updates();
        self.maybe_load_annots();
        self.pump_selection();
        if let Some((_, t)) = &self.toast {
            if t.elapsed() > Duration::from_secs(5) {
                self.toast = None;
            }
        }
    }

    pub fn set_summary(&mut self, s: &Summary) {
        let mut parts = vec![format!("{} PDF{} indexed", s.total, if s.total == 1 { "" } else { "s" })];
        if s.no_text > 0 {
            parts.push(format!("{} scanned (no text)", s.no_text));
        }
        if s.errors > 0 {
            parts.push(format!("{} unreadable", s.errors));
        }
        self.status = parts.join(" · ");
    }

    fn busy(&self) -> bool {
        !self.jobs.is_empty()
            || self.search_at.is_some()
            || self.save_at.is_some()
            || self.remember_at.is_some()
            || self.doc.as_ref().is_some_and(|d| !d.inflight.is_empty() || d.annots_at.is_some() || d.drag.is_some())
            || self.toast.is_some()
            || self.chat_busy()
            || self.print_rx.is_some()
            || self.updater.busy()
    }
}

impl eframe::App for App {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        LAST_ACTIVE_MS.store(now_ms(), Ordering::Relaxed);
        let ctx = ui.ctx().clone();
        self.handle_keys(&ctx);

        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));
        if self.updater.show_banner() {
            egui::Panel::top("update").show(ui, |ui| self.update_banner(ui));
        }
        if !self.tab_order.is_empty() {
            egui::Panel::top("tabs").show(ui, |ui| self.tab_bar(ui));
        }
        if self.doc.as_ref().is_some_and(|d| d.find.open) {
            egui::Panel::top("findbar").show(ui, |ui| self.find_bar(ui));
        }
        let title = self.tab_title_for_window();
        if title != self.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }
        if self.side_open {
            egui::Panel::left("side").resizable(true).default_size(330.0).size_range(220.0..=640.0).show(ui, |ui| self.sidebar(ui));
        }
        if self.chat_open {
            egui::Panel::right("chat").resizable(true).default_size(380.0).size_range(280.0..=640.0).show(ui, |ui| self.chat_panel(ui));
        } else if self.comments_open {
            egui::Panel::right("comments").resizable(true).default_size(320.0).size_range(220.0..=560.0).show(ui, |ui| self.comments_panel(ui));
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(if ui.visuals().dark_mode { egui::Color32::from_gray(22) } else { egui::Color32::from_gray(200) })).show(ui, |ui| self.viewer_ui(ui));

        self.floating(&ctx);
        self.settings_window(&ctx);
        self.whats_new_window(&ctx);
        if self.quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.paint_toast(&ctx);

        // Re-run soon while anything is in flight; otherwise sleep (no idle CPU).
        if self.busy() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }

        // debugging aid
        if let Some(path) = self.shot_path.clone() {
            let after = std::env::var("LEANPDF_SHOT_MS").ok().and_then(|s| s.parse::<u64>().ok()).unwrap_or(2500);
            if self.started.elapsed() > Duration::from_millis(after) {
                if let Some(rx) = &self.shot_rx {
                    if let Ok(img) = rx.try_recv() {
                        save_png(&path, &img);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                } else {
                    let (tx, rx) = channel();
                    let c2 = ctx.clone();
                    self.shot_rx = Some(rx);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                        let _ = tx.send(img);
                        c2.request_repaint();
                    })));
                }
            }
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Closing with unsaved comments: write them first.
        if self.dirty {
            if let Some(d) = &self.doc {
                let (tx, rx) = channel();
                let _ = self.viewer.send(Cmd::Save { doc: d.id, reply: tx });
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
        }
        self.remember();
        self.save_ui_state();
    }
}

fn save_png(path: &str, img: &egui::ColorImage) {
    if let Ok(f) = std::fs::File::create(path) {
        let mut enc = png::Encoder::new(std::io::BufWriter::new(f), img.width() as u32, img.height() as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        if let Ok(mut w) = enc.write_header() {
            let bytes: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
            let _ = w.write_image_data(&bytes);
        }
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("LeanPDF")
            .with_inner_size([1280.0, 860.0])
            .with_min_inner_size([720.0, 480.0])
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png")).expect("app icon")),
        ..Default::default()
    };
    eframe::run_native("LeanPDF", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}
