//! The BlobTerm window (libcosmic).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use blobterm_ai::{Config as AiConfig, Controller, Notice, OpenRequest, Wake};
use blobterm_bridge::{Bridge, BridgeEvent, auth};
use blobterm_core::ansi::Style;
use blobterm_core::blob::Block;
use blobterm_core::feed::Feed;
use blobterm_core::history::{Entry, HistoryStore, default_path};
use blobterm_core::paste_guard::{is_dangerous, sanitize, visible_controls};
use blobterm_pty::PtyEvent;
use cosmic::iced::keyboard::{Key, Modifiers};
use cosmic::iced::widget::scrollable::{RelativeOffset, Viewport};
use cosmic::iced::widget::text::Span;
use cosmic::iced::widget::{rich_text, span};
use cosmic::iced::{self, Alignment, Background, Border, Color, Font, Length, Size, Subscription, event, keyboard, window};
use cosmic::widget::{self, text_editor};
use cosmic::{ApplicationExt, Core, Element, executor};
use futures::SinkExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};

use crate::colors::{ANSI_NAMES, COLORS, Colors, Rgb, colors_path, hex, parse_hex};
use crate::render::Rendered;
use crate::shell::{Note, UserShell};
use crate::keys;

pub const APP_ID: &str = "io.github.xeroomega.BlobTerm";
type Task = cosmic::app::Task<Message>;

const FONT_SIZE: f32 = 13.0;
const LINE_H: f32 = 17.0;
const CHAR_W: f32 = FONT_SIZE * 0.6;
const MAX_BODY_HEIGHT: f32 = 420.0;
const SHOW_BLOCKS: usize = 200;
const MAX_INPUT_LINES: usize = 10;

static INPUT_ID: LazyLock<widget::Id> = LazyLock::new(|| widget::Id::new("blobterm-input"));
static DIALOG_INPUT_ID: LazyLock<widget::Id> = LazyLock::new(|| widget::Id::new("blobterm-dialog-input"));
static FEED_ID: LazyLock<widget::Id> = LazyLock::new(|| widget::Id::new("blobterm-feed"));
/// Set by SIGINT / SIGTERM / SIGHUP: quit cleanly on the next tick.
pub static QUIT: AtomicBool = AtomicBool::new(false);

// -- events from other threads -----------------------------------------------------

/// Everything other threads hand to the app thread.
pub enum Incoming {
    Shell(u64, PtyEvent),
    Ai(Wake),
    Bridge(BridgeEvent),
    /// SIGINT / SIGTERM / SIGHUP arrived.
    Quit,
}

type ShellEvent = (u64, PtyEvent);

fn tag_shell(g: u64, ev: PtyEvent) -> ShellEvent {
    (g, ev)
}

fn wrap_shell((g, ev): ShellEvent) -> Incoming {
    Incoming::Shell(g, ev)
}

/// A bounded queue (the backpressure) plus one coalesced wake-up for the GUI.
#[derive(Clone)]
struct Inbox {
    tx: SyncSender<Incoming>,
    pinged: Arc<AtomicBool>,
    waker: Arc<Mutex<Option<UnboundedSender<()>>>>,
}

impl Inbox {
    fn ping(&self) {
        if !self.pinged.swap(true, Ordering::SeqCst) {
            if let Some(w) = self.waker.lock().ok().and_then(|w| w.clone()) {
                let _ = w.unbounded_send(());
            }
        }
    }

    /// Forward a channel to the app thread (blocks when the app is behind).
    fn forward<T: Send + 'static>(&self, rx: Receiver<T>, wrap: fn(T) -> Incoming, name: &str) {
        let me = self.clone();
        let _ = std::thread::Builder::new().name(name.into()).spawn(move || {
            for item in rx {
                if me.tx.send(wrap(item)).is_err() {
                    return;
                }
                me.ping();
            }
        });
    }
}

fn pump_stream() -> impl futures::Stream<Item = Message> {
    iced::stream::channel(8, async |mut out: futures::channel::mpsc::Sender<Message>| {
        let (tx, mut rx) = unbounded::<()>();
        let _ = out.send(Message::Waker(tx)).await;
        use futures::StreamExt;
        while rx.next().await.is_some() {
            if out.send(Message::Pump).await.is_err() {
                break;
            }
        }
    })
}

// -- messages ------------------------------------------------------------------------

/// `None` = your feed, `Some(sid)` = an AI session's feed.
type Which = Option<String>;

#[derive(Clone, Debug)]
pub enum Message {
    Waker(UnboundedSender<()>),
    Pump,
    Tick,
    Quit,
    Key { key: Key, mods: Modifiers, text: Option<String>, captured: bool },
    Modifiers(Modifiers),
    Resized(Size),
    Scrolled(Viewport),
    // input box
    Edit(text_editor::Action),
    Submit,
    HistPrev,
    HistNext,
    PasteClipboard,
    Pasted(Option<String>),
    RawPasted(Option<String>),
    CtrlC,
    CtrlD,
    CtrlZ,
    ClearFeed,
    Restart,
    DismissBanner,
    // modes / AI header
    ShowUser,
    ShowAi(String),
    AiNetwork(bool),
    AiInterrupt,
    AiEnd,
    // cards
    Copy(Which, u64),
    EditBlock(u64),
    RunBlock(u64),
    Save(Which, u64),
    /// The portal's file chooser answered (None = cancelled or no portal).
    SaveTo(Option<PathBuf>, String),
    Fold(Which, u64),
    Select(Which, u64),
    SelectAction(text_editor::Action),
    ShowOlder,
    // header
    OpenColors,
    OpenPair,
    OpenAiHistory,
    PasteToFile,
    PasteToFileText(Option<String>),
    CloseDrawer,
    // dialogs
    DialogInput(String),
    DialogToggle(bool),
    DialogPrimary,
    DialogSecondary,
    DialogTertiary,
    Browse,
    Browsed(Option<PathBuf>),
    CopyToken,
    // colors
    ColorEdit(String, String),
    ColorsReset,
    ColorsSave,
}

enum Dialog {
    RunConfirm { code: String },
    Pair { show: bool },
    Approval { req: OpenRequest, path: String, remember: bool, error: String },
    HostNetwork { sid: String, label: String },
    /// `insert`: paste-to-file (the name goes into the input box); false = 💾 Save without a file portal.
    PasteToFile { name: String, text: String, error: String, insert: bool },
    Overwrite { target: PathBuf, name: String, text: String, insert: bool },
}

enum Drawer {
    AiHistory(Vec<Entry>),
    Colors { draft: HashMap<String, String>, error: String },
}

pub struct Flags {
    pub shell: Option<String>,
    pub cwd: String,
}

pub struct App {
    core: Core,
    colors: Colors,
    color_problems: Vec<String>,
    user: UserShell<ShellEvent>,
    ai: Controller,
    _bridge: Option<Bridge>,
    bridge_status: String,
    token: String,
    inbox: Inbox,
    rx: Receiver<Incoming>,
    input: text_editor::Content,
    hist: Vec<String>,
    hist_pos: usize,
    draft: String,
    mode: Which,
    ai_order: Vec<String>,
    ai_labels: HashMap<String, String>,
    unseen: HashSet<String>,
    status: Option<(String, Instant)>,
    banner: Option<String>,
    caches: HashMap<Which, HashMap<u64, Rendered>>,
    folded: HashSet<(Which, u64)>,
    copied: Option<((Which, u64), Instant)>,
    selecting: Option<(Which, u64, text_editor::Content)>,
    show_limit: usize,
    at_bottom: bool,
    dialogs: VecDeque<Dialog>,
    drawer: Option<Drawer>,
    token_copied: Option<Instant>,
    modifiers: Modifiers,
    win: Size,
    quitting: bool,
}

// -- small helpers ---------------------------------------------------------------------

fn rgb((r, g, b): Rgb) -> Color {
    Color::from_rgb8(r, g, b)
}

fn mono() -> Font {
    cosmic::font::mono()
}

fn mono_bold() -> Font {
    Font { weight: iced::font::Weight::Bold, ..mono() }
}

fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn local(ts: i64) -> libc::tm {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = ts as libc::time_t;
    // SAFETY: valid pointers; localtime_r is thread-safe.
    unsafe { libc::localtime_r(&t, &mut tm) };
    tm
}

fn unix(t: SystemTime) -> i64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn hms(t: SystemTime) -> String {
    let tm = local(unix(t));
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn stamp(ts: i64, sep: &str) -> String {
    let tm = local(ts);
    format!(
        "{:04}-{:02}-{:02}{sep}{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn file_stamp() -> String {
    let tm = local(unix(SystemTime::now()));
    format!("{:04}{:02}{:02}_{:02}{:02}{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn expand_home(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => blobterm_core::history::home_dir().join(rest),
        None if p == "~" => blobterm_core::history::home_dir(),
        None => PathBuf::from(p),
    }
}

/// Write `text` to `target`, never following a symlink.
fn write_nofollow(target: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(d) = target.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(target)?;
    f.write_all(text.as_bytes())
}

fn card_style(accent: Color, bg: Color) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |_| iced::widget::container::Style {
        background: Some(Background::Color(bg)),
        border: Border { color: accent, width: 1.5, radius: 10.0.into() },
        ..Default::default()
    })
}

fn panel_style(bg: Color, border: Option<Color>) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |_| iced::widget::container::Style {
        background: Some(Background::Color(bg)),
        border: Border { color: border.unwrap_or(Color::TRANSPARENT), width: border.map_or(0.0, |_| 1.0), radius: 8.0.into() },
        ..Default::default()
    })
}

fn colored<'a>(t: impl Into<String>, c: Color) -> widget::Text<'a, cosmic::Theme> {
    widget::text(t.into()).class(cosmic::theme::Text::Color(c))
}

fn small_button<'a>(label: impl Into<String>, msg: Option<Message>, c: &Colors) -> Element<'a, Message> {
    let (base, hover, text) = (rgb(c.get("button")), rgb(c.get("button_hover")), rgb(c.get("text")));
    let style = move |bg: Color| cosmic::widget::button::Style {
        background: Some(Background::Color(bg)),
        border_radius: 6.0.into(),
        text_color: Some(text),
        ..cosmic::widget::button::Style::new()
    };
    widget::button::custom(widget::text(label.into()).size(12))
        .padding([2, 8])
        .class(cosmic::theme::Button::Custom {
            active: Box::new(move |_, _| style(base)),
            disabled: Box::new(move |_| cosmic::widget::button::Style { text_color: Some(Color { a: 0.4, ..text }), ..style(base) }),
            hovered: Box::new(move |_, _| style(hover)),
            pressed: Box::new(move |_, _| style(hover)),
        })
        .on_press_maybe(msg)
        .into()
}

fn tip<'a>(content: impl Into<Element<'a, Message>>, text: &'a str) -> Element<'a, Message> {
    widget::tooltip(content, widget::text(text), widget::tooltip::Position::Bottom).into()
}

/// Spans for one card body.
fn body_spans<'a>(r: &'a Rendered, c: &Colors) -> Vec<Span<'a, (), Font>> {
    let text = rgb(c.get("text"));
    let muted = rgb(c.get("muted"));
    let bg = c.get("bg");
    let mut out: Vec<Span<'a, (), Font>> = Vec::new();
    if r.hidden_lines > 0 {
        out.push(
            span(format!("… {} earlier {} not shown – 📋 Copy / 💾 Save have all of it\n", thousands(r.hidden_lines), if r.hidden_lines == 1 { "line" } else { "lines" }))
                .color(muted)
                .font(Font { style: iced::font::Style::Italic, ..mono() }),
        );
    }
    let resolve = |st: &Style| {
        let mut fg = st.fg.map(|x| x.resolve(&c.ansi));
        let mut bgc = st.bg.map(|x| x.resolve(&c.ansi));
        if st.inverse {
            let f = fg.unwrap_or(c.get("text"));
            fg = Some(bgc.unwrap_or(bg));
            bgc = Some(f);
        }
        let fg = match fg {
            Some(x) => rgb(x),
            None if st.dim => muted,
            None => text,
        };
        (fg, bgc.map(rgb))
    };
    for (i, line) in r.visible().enumerate() {
        if i > 0 {
            out.push(span("\n"));
        }
        for (s, st) in line {
            let (fg, bgc) = resolve(st);
            let mut font = if st.bold { mono_bold() } else { mono() };
            if st.italic {
                font.style = iced::font::Style::Italic;
            }
            let mut sp = span(s.as_str()).color(fg).font(font).underline(st.underline).strikethrough(st.strike);
            if let Some(b) = bgc {
                sp = sp.background(b);
            }
            out.push(sp);
        }
    }
    out
}

impl App {
    fn feed(&self, w: &Which) -> Option<&Feed> {
        match w {
            None => Some(&self.user.feed),
            Some(sid) => self.ai.sessions.get(sid).map(|s| &s.feed),
        }
    }

    fn block(&self, w: &Which, id: u64) -> Option<&Block> {
        self.feed(w).and_then(|f| f.get(id))
    }

    fn flash(&mut self, text: impl Into<String>, ms: u64) {
        self.status = Some((text.into(), Instant::now() + Duration::from_millis(ms)));
    }

    fn input_text(&self) -> String {
        self.input.text().trim_end_matches('\n').to_string()
    }

    fn set_input(&mut self, text: &str) -> Task {
        self.input = text_editor::Content::with_text(text);
        self.input.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
        self.focus_input()
    }

    fn insert_input(&mut self, text: &str) -> Task {
        self.input.perform(text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(text.to_string()))));
        self.focus_input()
    }

    fn focus_input(&self) -> Task {
        iced::widget::operation::focus(INPUT_ID.clone())
    }

    fn raw_active(&self) -> bool {
        self.mode.is_none() && self.user.alt
    }

    fn sync_size(&mut self) {
        let w = self.win.width.max(400.0);
        let h = self.win.height.max(300.0);
        if self.user.alt {
            let cols = ((w - 40.0) / CHAR_W).floor() as u16;
            let rows = ((h - 150.0) / LINE_H).floor() as u16;
            self.user.resize(rows, cols);
        } else {
            // feed mode: the width of a card body
            let cols = ((w - 80.0) / CHAR_W).floor().max(40.0) as u16;
            let rows = ((h - 260.0) / LINE_H).floor().max(10.0) as u16;
            self.user.resize(rows, cols);
        }
    }

    fn update_title(&mut self) -> Task {
        let title = format!("BlobTerm — {}", self.user.cwd);
        match self.core.main_window_id() {
            Some(id) => self.set_window_title(title, id),
            None => Task::none(),
        }
    }

    fn bring_to_front(&self) -> Task {
        match self.core.main_window_id() {
            Some(id) => Task::batch([window::minimize(id, false), window::gain_focus(id)]),
            None => Task::none(),
        }
    }

    /// Notes from your shell, notices from the AI controller, caches, scrolling.
    fn after(&mut self) -> Task {
        let mut tasks = Vec::new();
        for n in self.user.take_notes() {
            match n {
                Note::Flash(t, ms) => self.flash(t, ms),
                Note::Banner(b) => self.banner = Some(b),
                Note::HideBanner => self.banner = None,
                Note::Alt(on) => {
                    self.sync_size();
                    if !on {
                        tasks.push(self.focus_input());
                    }
                }
                Note::Cwd(_) => tasks.push(self.update_title()),
                Note::Restore(t) => tasks.push(self.set_input(&t)),
            }
        }
        for n in self.ai.take_notices() {
            match n {
                Notice::ApprovalNeeded(req) => {
                    let path = req.workdir.to_string_lossy().into_owned();
                    self.dialogs.push_back(Dialog::Approval { req, path, remember: false, error: String::new() });
                    tasks.push(self.bring_to_front());
                }
                Notice::Opened(sid) => {
                    if let Some(s) = self.ai.sessions.get(&sid) {
                        let msg = format!("🤖 {} connected (sandbox: {})", s.label, s.workdir.display());
                        self.ai_labels.insert(sid.clone(), s.label.clone());
                        self.flash(msg, 6000);
                    }
                    self.ai_order.push(sid);
                }
                Notice::Activity(sid) => {
                    // Auto-switch to the AI – unless that gets in the way of what you're doing.
                    let you_busy = self.mode.is_none() && (self.user.alt || self.user.busy || !self.input_text().trim().is_empty());
                    if you_busy {
                        if self.mode.as_ref() != Some(&sid) {
                            self.unseen.insert(sid);
                        }
                    } else {
                        tasks.push(self.show_ai(sid));
                    }
                }
                Notice::Changed(_) => {}
                Notice::Warning(_, msg) => self.banner = Some(msg),
                Notice::Closed(sid) => {
                    if self.mode.as_ref() == Some(&sid) {
                        self.mode = None;
                    }
                    self.ai_order.retain(|s| *s != sid);
                    self.unseen.remove(&sid);
                    self.caches.remove(&Some(sid.clone()));
                    let label = self.ai_labels.remove(&sid).unwrap_or_else(|| "AI".into());
                    self.flash(format!("🤖 {label}: session ended"), 4000);
                }
            }
        }
        if self.sync_caches() && self.at_bottom {
            tasks.push(self.snap());
        }
        Task::batch(tasks)
    }

    fn snap(&self) -> Task {
        iced::widget::operation::snap_to(FEED_ID.clone(), RelativeOffset::END)
    }

    /// Bring the render caches of the shown feeds up to date; true if anything changed.
    fn sync_caches(&mut self) -> bool {
        let mut changed = false;
        let mut whiches: Vec<Which> = vec![None];
        whiches.extend(self.ai_order.iter().cloned().map(Some));
        for w in whiches {
            let feed = match &w {
                None => &self.user.feed,
                Some(sid) => match self.ai.sessions.get(sid) {
                    Some(s) => &s.feed,
                    None => continue,
                },
            };
            let cache = self.caches.entry(w.clone()).or_default();
            let skip = feed.blocks.len().saturating_sub(self.show_limit);
            let mut live = HashSet::new();
            for b in feed.blocks.iter().skip(skip) {
                live.insert(b.id);
                changed |= cache.entry(b.id).or_default().sync(b);
            }
            let before = cache.len();
            cache.retain(|id, _| live.contains(id));
            changed |= before != cache.len();
        }
        changed
    }

    fn show_ai(&mut self, sid: String) -> Task {
        if !self.ai.sessions.contains_key(&sid) {
            return Task::none();
        }
        self.unseen.remove(&sid);
        if self.mode.as_ref() == Some(&sid) {
            return Task::none();
        }
        // The input box keeps *your* history: an AI's commands never get one Enter away
        // from running unsandboxed in your shell. AI commands are under 📜 AI history.
        self.mode = Some(sid);
        self.selecting = None;
        self.at_bottom = true;
        self.snap()
    }

    fn show_user(&mut self) -> Task {
        if self.mode.is_none() {
            return Task::none();
        }
        self.mode = None;
        self.selecting = None;
        self.at_bottom = true;
        Task::batch([self.snap(), self.focus_input()])
    }

    fn submit(&mut self) -> Task {
        let text = self.input_text();
        let t = self.show_user(); // the input box always drives *your* shell
        self.hist_pos = self.hist.len();
        self.draft.clear();
        self.input = text_editor::Content::new();
        if self.user.busy {
            self.user.submit(&text);
        } else if self.user.run_command(&text) {
            self.add_hist(&text);
        }
        self.at_bottom = true;
        Task::batch([t, self.after(), self.snap()])
    }

    fn add_hist(&mut self, cmd: &str) {
        let cmd = cmd.trim_matches('\n');
        if !cmd.trim().is_empty() && self.hist.last().map(String::as_str) != Some(cmd) {
            self.hist.push(cmd.to_string());
            let n = self.hist.len().saturating_sub(5000);
            self.hist.drain(..n);
        }
        self.hist_pos = self.hist.len();
    }

    fn ctrl_c(&mut self) -> Task {
        let empty = self.input_text().is_empty();
        if empty {
            if let Some(sid) = &self.mode {
                // Ctrl+C while an AI's view is shown stops the AI's command, not your hidden one.
                if let Some(s) = self.ai.sessions.get(sid) {
                    s.interrupt();
                }
                return Task::none();
            }
        }
        if self.user.busy || empty {
            self.user.interrupt();
            Task::none()
        } else {
            self.input = text_editor::Content::new();
            Task::none()
        }
    }

    fn clear_feed(&mut self) {
        match self.mode.clone() {
            None => self.user.clear(),
            Some(sid) => {
                if let Some(s) = self.ai.sessions.get_mut(&sid) {
                    s.feed.on_event(&blobterm_core::osc::Event::Clear);
                }
            }
        }
        self.selecting = None;
        self.sync_caches();
    }

    fn on_bridge_payload(&mut self, code: String, action: String) -> Task {
        let code = code.replace("\r\n", "\n");
        match action.as_str() {
            "load" => {
                let (clean, removed) = sanitize(&code);
                let t = self.show_user();
                let t2 = self.set_input(&clean);
                let extra = if removed > 0 { format!(" (removed {removed} hidden control characters)") } else { String::new() };
                self.flash(format!("📥 Loaded blob from the browser{extra}"), 4000);
                Task::batch([t, t2, self.bring_to_front()])
            }
            "run" => {
                // The page controls this text (hidden spans, swapped content…):
                // always show exactly what will run and let the user decide.
                self.dialogs.push_back(Dialog::RunConfirm { code });
                self.bring_to_front()
            }
            "save_file" => match self.save_blob(&code) {
                Ok(path) => {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let t = self.insert_input(&name);
                    self.flash(format!("💾 Saved {} chars from the browser → {}", thousands(code.chars().count()), path.display()), 4000);
                    Task::batch([t, self.bring_to_front()])
                }
                Err(e) => {
                    self.flash(format!("✗ Could not save the browser blob: {e}"), 8000);
                    Task::none()
                }
            },
            _ => Task::none(),
        }
    }

    fn save_blob(&self, code: &str) -> std::io::Result<PathBuf> {
        use std::io::Write;
        let stem = format!("blob_{}", file_stamp());
        let dir = PathBuf::from(&self.user.cwd);
        for n in 0..10_000 {
            let name = if n == 0 { format!("{stem}.txt") } else { format!("{stem}_{n}.txt") };
            let path = dir.join(name);
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    f.write_all(code.as_bytes())?;
                    return Ok(path);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::other("no free file name"))
    }

    fn paste_target(&self, name: &str) -> PathBuf {
        let t = expand_home(name);
        if t.is_absolute() { t } else { PathBuf::from(&self.user.cwd).join(t) }
    }

    fn finish_paste_to_file(&mut self, target: &Path, name: &str, text: &str, insert: bool) -> Result<Task, String> {
        write_nofollow(target, &text.replace("\r\n", "\n")).map_err(|e| e.to_string())?;
        let t = if insert { self.insert_input(name) } else { Task::none() };
        self.flash(format!("✓ Saved {} chars → {}", thousands(text.chars().count()), target.display()), 4000);
        Ok(t)
    }

    /// Handle what other threads queued (bounded per call so the GUI can draw).
    fn drain(&mut self) -> Task {
        self.inbox.pinged.store(false, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_millis(12);
        let mut tasks = Vec::new();
        let mut more = false;
        loop {
            match self.rx.try_recv() {
                Ok(Incoming::Shell(g, ev)) => self.user.on_pty(g, ev),
                Ok(Incoming::Ai(w)) => self.ai.on_wake(w),
                Ok(Incoming::Bridge(BridgeEvent::Ai(req))) => self.ai.handle(req),
                Ok(Incoming::Bridge(BridgeEvent::Payload { code, action })) => {
                    tasks.push(self.on_bridge_payload(code, action));
                }
                Ok(Incoming::Quit) => {
                    self.shutdown();
                    return iced::exit();
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
            if Instant::now() >= deadline {
                more = true; // let the GUI draw; continue right after
                break;
            }
        }
        tasks.push(self.after());
        if more {
            self.inbox.pinged.store(true, Ordering::SeqCst);
            tasks.push(cosmic::task::message(cosmic::Action::App(Message::Pump)));
        }
        return Task::batch(tasks);
    }

    fn shutdown(&mut self) {
        if self.quitting {
            return;
        }
        self.quitting = true;
        if let Some(b) = &mut self._bridge {
            b.stop();
        }
        self.ai.close_all();
        self.user.shutdown();
    }

    // -- dialogs -------------------------------------------------------------------------

    fn dialog_action(&mut self, which: u8) -> Task {
        let Some(d) = self.dialogs.pop_front() else { return Task::none() };
        match (d, which) {
            (Dialog::RunConfirm { code }, 0) => {
                if self.user.busy {
                    let t = self.set_input(&sanitize(&code).0);
                    self.flash("A command is still running – the browser blob was loaded into the input instead", 6000);
                    return t;
                }
                let t = self.show_user();
                self.user.run_command(&code); // PasteGuard stages multi-line / large blobs
                self.flash("▶ Running blob from the browser", 4000);
                Task::batch([t, self.after()])
            }
            (Dialog::RunConfirm { code }, 1) => self.on_bridge_payload(code, "load".into()),
            (Dialog::RunConfirm { .. }, _) => {
                self.flash("Browser blob not run", 4000);
                Task::none()
            }
            (Dialog::Pair { .. }, _) => Task::none(),
            (Dialog::Approval { req, path, remember, .. }, 0) => {
                let checked = blobterm_sandbox::validate_workdir(path.trim(), &self.ai.shared.home, &self.ai.shared.protected);
                match checked {
                    Ok(w) => {
                        self.ai.approve(&req.key, Some(w), remember);
                        self.after()
                    }
                    Err(e) => {
                        self.dialogs.push_front(Dialog::Approval { req, path, remember, error: format!("✗ {e}") });
                        Task::none()
                    }
                }
            }
            (Dialog::Approval { req, .. }, _) => {
                self.ai.approve(&req.key, None, false);
                self.after()
            }
            (Dialog::HostNetwork { sid, label }, 0) => {
                self.ai.set_network(&sid, true, true);
                self.flash(format!("🌐 Network ON for {label} (shared with your computer)"), 6000);
                self.after()
            }
            (Dialog::HostNetwork { .. }, _) => Task::none(),
            (Dialog::PasteToFile { name, text, insert, .. }, 0) => {
                let name = name.trim().to_string();
                if name.is_empty() {
                    return Task::none();
                }
                let target = self.paste_target(&name);
                let err = |e: String, name: String, text: String| Dialog::PasteToFile { name, text, error: e, insert };
                if target.is_symlink() {
                    self.dialogs.push_front(err(format!("{} is a symbolic link – choose another name.", target.display()), name, text));
                    return Task::none();
                }
                if target.exists() {
                    self.dialogs.push_front(Dialog::Overwrite { target, name, text, insert });
                    return Task::none();
                }
                match self.finish_paste_to_file(&target, &name, &text, insert) {
                    Ok(t) => t,
                    Err(e) => {
                        self.dialogs.push_front(err(format!("Save failed: {e}"), name, text));
                        Task::none()
                    }
                }
            }
            (Dialog::PasteToFile { name, text, insert: false, .. }, 2) => {
                let dir = PathBuf::from(&self.user.cwd);
                cosmic::task::future(async move {
                    let mut d = cosmic::dialog::file_chooser::save::Dialog::new().title("Save output".to_string()).file_name(name);
                    if dir.is_dir() {
                        d = d.directory(dir);
                    }
                    let path = d.save_file().await.ok().and_then(|r| r.url().and_then(|u| u.to_file_path().ok()));
                    Message::SaveTo(path, text)
                })
            }
            (Dialog::PasteToFile { .. }, _) => Task::none(),
            (Dialog::Overwrite { target, name, text, insert }, 0) => match self.finish_paste_to_file(&target, &name, &text, insert) {
                Ok(t) => t,
                Err(e) => {
                    self.dialogs.push_front(Dialog::PasteToFile { name, text, error: format!("Save failed: {e}"), insert });
                    Task::none()
                }
            },
            (Dialog::Overwrite { name, text, insert, .. }, _) => {
                self.dialogs.push_front(Dialog::PasteToFile { name, text, error: String::new(), insert });
                Task::none()
            }
        }
    }

    fn dialog_view<'a>(&'a self, d: &'a Dialog) -> Element<'a, Message> {
        let c = &self.colors;
        let warn = rgb(c.get("warn"));
        let err = rgb(c.get("error"));
        let sp = cosmic::theme::spacing();
        match d {
            Dialog::RunConfirm { code } => {
                let lines = code.lines().count().max(1);
                let mut col = widget::column::with_capacity(5).spacing(sp.space_xs);
                col = col.push(widget::text(format!(
                    "A web page asked BlobTerm to run this ({}, {} chars) in:\n{}",
                    plural(lines, "line"),
                    thousands(code.chars().count()),
                    self.user.cwd
                )));
                col = col.push(colored(
                    "Review it carefully: the page decides what is sent, including text that may have been invisible on the page.",
                    warn,
                ));
                let shown = visible_controls(code);
                if shown != *code {
                    col = col.push(colored("⚠ Contains hidden control / bidi characters (shown as ␀ or ⟦U+…⟧).", err).font(cosmic::font::bold()));
                }
                if is_dangerous(code) {
                    col = col.push(colored("⚠ Contains exit / exec / errexit – it will run in a separate shell.", err).font(cosmic::font::bold()));
                }
                let view = widget::container(widget::scrollable(widget::text(shown).font(mono()).size(FONT_SIZE)).height(Length::Fixed(280.0)))
                    .padding(8)
                    .width(Length::Fill)
                    .class(panel_style(rgb(c.get("panel")), Some(err)));
                col = col.push(view);
                widget::dialog()
                    .title("Run blob from the browser?")
                    .control(col)
                    .primary_action(widget::button::destructive("▶ Run").on_press(Message::DialogPrimary))
                    .secondary_action(widget::button::standard("Cancel").on_press(Message::DialogTertiary))
                    .tertiary_action(widget::button::suggested("📥 Load into input").on_press(Message::DialogSecondary))
                    .width(Length::Fixed(780.0))
                    .into()
            }
            Dialog::Pair { show } => {
                let shown = if *show { self.token.clone() } else { "•".repeat(32) };
                let copied = self.token_copied.is_some_and(|t| t > Instant::now());
                let row = widget::row::with_capacity(3)
                    .spacing(sp.space_xs)
                    .align_y(Alignment::Center)
                    .push(widget::container(widget::text(shown).font(mono()).size(12)).width(Length::Fill))
                    .push(widget::button::standard(if *show { "🙈 Hide" } else { "👁 Show" }).on_press(Message::DialogToggle(!show)))
                    .push(widget::button::standard(if copied { "✓ Copied" } else { "📋 Copy" }).on_press(Message::CopyToken));
                let body = widget::column::with_capacity(3)
                    .spacing(sp.space_s)
                    .push(widget::text(
                        "1. Open the Send to BlobTerm extension's settings: in Firefox via Add-ons → Send to BlobTerm → \
                         Preferences, in Chrome via the extension's Options (or click its toolbar button).\n\
                         2. Paste this pairing code and press Save. The extension checks it right away.\n\n\
                         Keep it private: anyone with this code can send commands to BlobTerm.",
                    ))
                    .push(row)
                    .push(colored(format!("Stored in {}\n{}", auth::default_token_path().display(), self.bridge_status), rgb(c.get("muted"))));
                widget::dialog()
                    .title("🔗 Pair a browser")
                    .control(body)
                    .primary_action(widget::button::suggested("Close").on_press(Message::DialogSecondary))
                    .width(Length::Fixed(680.0))
                    .into()
            }
            Dialog::Approval { req, path, remember, error } => {
                let who = if !req.client.is_empty() && req.client != req.label {
                    format!("🤖 {}   ({})", req.label, req.client)
                } else {
                    format!("🤖 {}", req.label)
                };
                let body = widget::column::with_capacity(5)
                    .spacing(sp.space_s)
                    .push(colored(who, rgb(c.get("ai"))).font(cosmic::font::bold()).size(15))
                    .push(widget::text(
                        "wants to run commands in BlobTerm. Its commands run in a sandbox: only this work directory is \
                         visible and writable in your home, system folders are read-only, and the network is off until \
                         you turn it on.",
                    ))
                    .push(
                        widget::row::with_capacity(2)
                            .spacing(sp.space_xs)
                            .align_y(Alignment::Center)
                            .push(widget::text_input("", path.as_str()).on_input(Message::DialogInput).font(mono()).width(Length::Fill))
                            .push(widget::button::standard("📂 Choose…").on_press(Message::Browse)),
                    )
                    .push(colored(error.clone(), err))
                    .push(
                        widget::checkbox(*remember)
                            .label("Always allow AI sessions in this folder without asking")
                            .on_toggle(Message::DialogToggle),
                    );
                widget::dialog()
                    .title("AI wants a BlobTerm session")
                    .control(body)
                    .primary_action(widget::button::suggested("🤖 Allow").on_press(Message::DialogPrimary))
                    .secondary_action(widget::button::standard("Deny").on_press(Message::DialogSecondary))
                    .width(Length::Fixed(680.0))
                    .into()
            }
            Dialog::HostNetwork { label, .. } => widget::dialog()
                .title("Network without isolation")
                .body(format!(
                    "pasta (package 'passt') isn't installed, so BlobTerm can only give the AI your computer's own network.\n\n\
                     Then the AI can also reach services that listen only on this machine (other AI servers, databases, the \
                     OpenCode server) and your X display.\n\nInstall it with:  sudo apt install passt   – then the AI gets \
                     internet only.\n\nShare your network with {label} anyway?"
                ))
                .primary_action(widget::button::destructive("Share anyway").on_press(Message::DialogPrimary))
                .secondary_action(widget::button::standard("Cancel").on_press(Message::DialogSecondary))
                .into(),
            Dialog::PasteToFile { name, text, error, insert } => {
                let lines = text.lines().count().max(1);
                let body = widget::column::with_capacity(3)
                    .spacing(sp.space_s)
                    .push(widget::text(format!(
                        "Save {} chars ({}) to a file in\n{}:",
                        thousands(text.chars().count()),
                        plural(lines, "line"),
                        self.user.cwd
                    )))
                    .push(
                        widget::text_input("", name.as_str())
                            .id(DIALOG_INPUT_ID.clone())
                            .on_input(Message::DialogInput)
                            .on_submit(|_| Message::DialogPrimary)
                            .font(mono()),
                    )
                    .push(colored(error.clone(), err));
                let d = widget::dialog()
                    .title(if *insert { "Paste blob to file" } else { "Save output" })
                    .control(body)
                    .primary_action(widget::button::suggested("💾 Save").on_press(Message::DialogPrimary))
                    .secondary_action(widget::button::standard("Cancel").on_press(Message::DialogSecondary));
                if *insert {
                    d.into()
                } else {
                    d.tertiary_action(widget::button::text("📂 Browse…").on_press(Message::DialogTertiary)).into()
                }
            }
            Dialog::Overwrite { target, .. } => widget::dialog()
                .title("Overwrite?")
                .body(format!("{} exists. Overwrite it?", target.display()))
                .primary_action(widget::button::destructive("Overwrite").on_press(Message::DialogPrimary))
                .secondary_action(widget::button::standard("Cancel").on_press(Message::DialogSecondary))
                .into(),
        }
    }

    // -- views ---------------------------------------------------------------------------

    fn card<'a>(&'a self, w: &Which, b: &'a Block, running: bool) -> Element<'a, Message> {
        let c = &self.colors;
        let muted = rgb(c.get("muted"));
        let input = b.is_input();
        let (accent, bg, kind) = match (input, b.author.as_ref()) {
            (true, Some(a)) => (rgb(c.get("ai")), rgb(c.get("ai_bg")), format!("🤖 {a}")),
            (true, None) => (rgb(c.get("input")), rgb(c.get("input_bg")), "👤 YOU".to_string()),
            (false, _) => (rgb(c.get("output")), rgb(c.get("output_bg")), "◆ OUTPUT".to_string()),
        };
        let (mut badge, badge_c) = if !b.finished && (input || running) {
            ((if input { "● running" } else { "streaming…" }).to_string(), rgb(c.get("warn")))
        } else if !b.finished {
            (String::new(), muted) // text outside any command (rc files, background jobs)
        } else {
            match b.exit_code {
                None => (String::new(), muted),
                Some(0) => ("✓ 0".into(), rgb(c.get("ok"))),
                Some(n) => (format!("✗ {n}"), rgb(c.get("error"))),
            }
        };
        if b.finished && input {
            if let Some(d) = b.duration.filter(|d| d.as_secs_f32() >= 0.5) {
                badge.push_str(&format!("  {:.1}s", d.as_secs_f32()));
            }
        }
        let key = (w.clone(), b.id);
        let copied = self.copied.as_ref().is_some_and(|(k, t)| *k == key && *t > Instant::now());
        let folded = self.folded.contains(&key);
        let selecting = self.selecting.as_ref().filter(|(sw, id, _)| sw == w && *id == b.id);
        let mut header = widget::row::with_capacity(10)
            .spacing(10)
            .align_y(Alignment::Center)
            .push(colored(kind, accent).font(cosmic::font::bold()))
            .push(colored(format!("📁 {}", b.cwd), muted).size(12))
            .push(colored(hms(b.started), muted).size(12))
            .push(colored(badge, badge_c).font(cosmic::font::bold()).size(12))
            .push(widget::space::horizontal());
        header = header.push(small_button(if copied { "✓ Copied!" } else { "📋 Copy" }, Some(Message::Copy(w.clone(), b.id)), c));
        header = header.push(small_button(
            if selecting.is_some() { "✓ Done" } else { "✂ Select" },
            Some(Message::Select(w.clone(), b.id)),
            c,
        ));
        if input && !b.is_ai() {
            // Not on AI cards: re-running AI-written text in *your* shell would skip the sandbox.
            header = header.push(small_button("✎ Edit", Some(Message::EditBlock(b.id)), c));
            header = header.push(small_button("▶ Run", Some(Message::RunBlock(b.id)), c));
        } else if !input {
            header = header.push(small_button("💾 Save", Some(Message::Save(w.clone(), b.id)), c));
            header = header.push(small_button(if folded { "▸" } else { "▾" }, Some(Message::Fold(w.clone(), b.id)), c));
        }
        let mut col = widget::column::with_capacity(2).spacing(4).push(header);
        if !folded {
            if let Some((_, _, content)) = selecting {
                let text = rgb(c.get("text"));
                let sel = rgb(c.get("selection"));
                col = col.push(
                    text_editor::text_editor(content)
                        .on_action(Message::SelectAction)
                        .font(mono())
                        .size(FONT_SIZE)
                        .height(Length::Shrink)
                        .max_height(MAX_BODY_HEIGHT)
                        .style(move |_, _| text_editor::Style {
                            background: Background::Color(Color::TRANSPARENT),
                            border: Border::default(),
                            placeholder: text,
                            value: text,
                            selection: sel,
                        }),
                );
            } else if let Some(r) = self.caches.get(w).and_then(|m| m.get(&b.id)) {
                if !r.is_empty() || input {
                    let body = rich_text(body_spans(r, c))
                        .font(mono())
                        .size(FONT_SIZE)
                        .line_height(iced::widget::text::LineHeight::Absolute(LINE_H.into()))
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .width(Length::Fill);
                    let mut sc = widget::scrollable(body).height(Length::Shrink);
                    if !input {
                        sc = sc.anchor_bottom(); // newest output stays in view
                    }
                    col = col.push(widget::container(sc).max_height(MAX_BODY_HEIGHT));
                }
            }
        }
        widget::container(col).padding([6, 10, 8, 10]).width(Length::Fill).class(card_style(accent, bg)).into()
    }

    fn feed_view<'a>(&'a self, w: &Which) -> Element<'a, Message> {
        let Some(feed) = self.feed(w) else { return widget::space::vertical().into() };
        let skip = feed.blocks.len().saturating_sub(self.show_limit);
        let mut col = widget::column::with_capacity(feed.blocks.len() - skip + 1).spacing(8).padding([4, 14, 4, 4]);
        if skip > 0 {
            col = col.push(small_button(format!("⬆ Show {} older blobs", thousands(skip.min(SHOW_BLOCKS))), Some(Message::ShowOlder), &self.colors));
        }
        for b in feed.blocks.iter().skip(skip) {
            col = col.push(self.card(w, b, feed.running()));
        }
        widget::scrollable(col).id(FEED_ID.clone()).on_scroll(Message::Scrolled).height(Length::Fill).width(Length::Fill).into()
    }

    fn raw_view(&self) -> Element<'_, Message> {
        let c = &self.colors;
        let rows = self.user.raw.rows(&c.ansi, c.get("text"), c.get("bg"));
        let mut col = widget::column::with_capacity(rows.len());
        for row in rows {
            let spans: Vec<Span<'static, (), Font>> = row
                .into_iter()
                .map(|(s, st)| {
                    let mut font = if st.bold { mono_bold() } else { mono() };
                    if st.italic {
                        font.style = iced::font::Style::Italic;
                    }
                    let mut sp = span(s).color(rgb(st.fg)).font(font).underline(st.underline).strikethrough(st.strike);
                    if let Some(b) = st.bg {
                        sp = sp.background(rgb(b));
                    }
                    sp
                })
                .collect();
            col = col.push(
                rich_text(spans)
                    .font(mono())
                    .size(FONT_SIZE)
                    .line_height(iced::widget::text::LineHeight::Absolute(LINE_H.into()))
                    .wrapping(iced::widget::text::Wrapping::None),
            );
        }
        widget::container(col)
            .padding(6)
            .width(Length::Fill)
            .height(Length::Fill)
            .class(panel_style(rgb(c.get("bg")), Some(rgb(c.get("output")))))
            .into()
    }

    fn mode_bar(&self) -> Element<'_, Message> {
        let c = &self.colors;
        let mut row = widget::row::with_capacity(4 + self.ai_order.len()).spacing(6).align_y(Alignment::Center);
        let you = if self.mode.is_none() { widget::button::suggested("👤 You") } else { widget::button::standard("👤 You") };
        row = row.push(tip(you.on_press(Message::ShowUser), "Your terminal (switches back automatically when you type)"));
        for sid in &self.ai_order {
            let Some(s) = self.ai.sessions.get(sid) else { continue };
            let dot = if self.unseen.contains(sid) { "● " } else { "" };
            let label = format!("{dot}🤖 {}", s.label);
            let b = if self.mode.as_ref() == Some(sid) { widget::button::suggested(label) } else { widget::button::standard(label) };
            row = row.push(b.on_press(Message::ShowAi(sid.clone())));
        }
        if self._bridge.is_none() {
            row = row.push(widget::container(colored(format!("⚠ {}", self.bridge_status), rgb(c.get("warn")))).width(Length::Shrink));
        } else if self.ai_order.is_empty() {
            row = row.push(colored("No AI connected – see README “AI agents (OpenCode)”", rgb(c.get("muted"))));
        }
        row = row.push(widget::space::horizontal());
        row = row.push(tip(
            widget::button::standard("📜 AI history").on_press(Message::OpenAiHistory),
            "Every command an AI ran: when, which AI, which work dir",
        ));
        row.into()
    }

    fn ai_header(&self, sid: &str) -> Element<'_, Message> {
        let c = &self.colors;
        let Some(s) = self.ai.sessions.get(sid) else { return widget::space::vertical().into() };
        let state = if !s.failed.is_empty() {
            "✗ stopped"
        } else if !s.ready && !s.busy() {
            "starting…"
        } else if s.busy() {
            "● running"
        } else {
            "ready"
        };
        let mut where_ = format!("🔒 sandbox: {}   📁 {}", s.workdir.display(), s.cwd);
        if !s.last_error.is_empty() {
            where_.push_str(&format!("   ⚠ {}", s.last_error));
        }
        let row = widget::row::with_capacity(5)
            .spacing(10)
            .align_y(Alignment::Center)
            .push(colored(format!("🤖 {}  ·  {state}", s.label), rgb(c.get("ai"))).font(cosmic::font::bold()))
            .push(colored(where_, rgb(c.get("muted"))).size(12).width(Length::Fill))
            .push(tip(
                widget::toggler(s.network).label("🌐 Network".to_string()).on_toggle(Message::AiNetwork),
                "Allow this AI's commands to use the network (restarts its sandboxed shell)",
            ))
            .push(tip(
                widget::button::standard("⏹ Interrupt").on_press_maybe(s.busy().then_some(Message::AiInterrupt)),
                "Send Ctrl+C to the AI's running command",
            ))
            .push(tip(
                widget::button::destructive("✕ End session").on_press(Message::AiEnd),
                "Stop this AI's sandboxed shell; it can't run commands until it reconnects",
            ));
        widget::container(row).padding([4, 10]).width(Length::Fill).class(panel_style(rgb(c.get("ai_bg")), Some(rgb(c.get("ai"))))).into()
    }

    fn input_bar(&self) -> Element<'_, Message> {
        let c = &self.colors;
        let muted = rgb(c.get("muted"));
        let text = self.input.text();
        let lines = self.input.line_count().max(1);
        let n = text.trim_end_matches('\n').chars().count();
        let busy = self.user.busy;
        let mut top = widget::row::with_capacity(4)
            .spacing(12)
            .align_y(Alignment::Center)
            .push(colored(format!("📁 {}", self.user.cwd), rgb(c.get("input"))).size(12));
        if busy {
            top = top.push(colored("● running – Enter sends input to the program, Ctrl+C interrupts", rgb(c.get("warn"))).size(12));
        }
        if let Some((s, _)) = &self.status {
            top = top.push(colored(s.clone(), rgb(c.get("text"))).size(12));
        }
        top = top.push(widget::space::horizontal());
        if lines > 1 || n > 200 {
            top = top.push(colored(format!("{} · {} chars", plural(lines, "line"), thousands(n)), muted).size(12));
        }
        let cur = self.input.cursor().position.line;
        let (first, last) = (cur == 0, cur + 1 >= lines);
        let has_sel = self.input.selection().is_some();
        let empty = n == 0;
        let tcol = rgb(c.get("text"));
        let sel = rgb(c.get("selection"));
        let editor = text_editor::text_editor(&self.input)
            .context_menu(false) // its wrapper breaks the id-based widget state
            .id(INPUT_ID.clone())
            .placeholder(if busy { "stdin for the running program…" } else { "Enter a command or paste an AI blob…  (Shift+Enter = newline)" })
            .on_action(Message::Edit)
            .font(mono())
            .size(14)
            .padding(8)
            .height(Length::Shrink)
            .max_height(20.0 * MAX_INPUT_LINES as f32 + 16.0)
            .style(move |_, _| text_editor::Style {
                background: Background::Color(Color::TRANSPARENT),
                border: Border::default(),
                placeholder: muted,
                value: tcol,
                selection: sel,
            })
            .key_binding(move |kp: text_editor::KeyPress| {
                use keyboard::key::Named;
                let m = kp.modifiers;
                let plain = !m.control() && !m.alt() && !m.logo();
                let ch = |s: &str| matches!(&kp.key, Key::Character(c) if c.eq_ignore_ascii_case(s));
                match &kp.key {
                    Key::Named(Named::Enter) if m.shift() => Some(text_editor::Binding::Enter),
                    Key::Named(Named::Enter) if plain => Some(text_editor::Binding::Custom(Message::Submit)),
                    Key::Named(Named::ArrowUp) if m.is_empty() && first => Some(text_editor::Binding::Custom(Message::HistPrev)),
                    Key::Named(Named::ArrowDown) if m.is_empty() && last => Some(text_editor::Binding::Custom(Message::HistNext)),
                    Key::Named(Named::Insert) if m.shift() => Some(text_editor::Binding::Custom(Message::PasteClipboard)),
                    _ if m.control() && ch("v") => Some(text_editor::Binding::Custom(Message::PasteClipboard)),
                    _ if m.control() && m.shift() && ch("c") => Some(text_editor::Binding::Copy),
                    _ if m.control() && ch("c") && has_sel => Some(text_editor::Binding::Copy),
                    _ if m.control() && ch("c") => Some(text_editor::Binding::Custom(Message::CtrlC)),
                    _ if m.control() && ch("b") => Some(text_editor::Binding::Custom(Message::PasteToFile)),
                    _ if m.control() && ch("d") && empty => Some(text_editor::Binding::Custom(Message::CtrlD)),
                    _ if m.control() && ch("l") => Some(text_editor::Binding::Custom(Message::ClearFeed)),
                    _ if m.control() && ch("z") && busy => Some(text_editor::Binding::Custom(Message::CtrlZ)),
                    _ => text_editor::Binding::from_key_press(kp),
                }
            });
        let buttons = widget::row::with_capacity(2)
            .spacing(6)
            .push(tip(widget::button::standard("📋 Paste").on_press(Message::PasteClipboard), "Paste the clipboard into the input box (Ctrl+V)"))
            .push(widget::button::suggested(if busy { "⏎ Send" } else { "▶ Run" }).on_press(Message::Submit));
        let row = widget::row::with_capacity(2).spacing(8).align_y(Alignment::Center).push(widget::container(editor).width(Length::Fill)).push(buttons);
        widget::container(widget::column::with_capacity(2).spacing(4).push(top).push(row))
            .padding([6, 8])
            .width(Length::Fill)
            .class(panel_style(rgb(c.get("panel")), Some(rgb(c.get("input")))))
            .into()
    }

    fn drawer_view(&self) -> Option<(String, Element<'_, Message>)> {
        let c = &self.colors;
        let muted = rgb(c.get("muted"));
        match self.drawer.as_ref()? {
            Drawer::AiHistory(entries) => {
                let mut col = widget::column::with_capacity(entries.len().min(1000) + 1).spacing(6);
                col = col.push(widget::text(format!("{} AI commands (newest first; hover a command for the full text)", thousands(entries.len()))));
                for e in entries.iter().rev().take(1000) {
                    let first = e.cmd.lines().next().unwrap_or("");
                    let first: String = first.chars().take(300).collect();
                    let more = e.cmd.matches('\n').count();
                    let more = if more > 0 { format!("  (+{})", plural(more, "line")) } else { String::new() };
                    let extra = |k: &str| e.extra.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone());
                    let workdir = extra("workdir").unwrap_or_else(|| e.cwd.clone());
                    let client = extra("client").unwrap_or_default();
                    let full: String = e.cmd.chars().take(4000).collect();
                    let meta = format!("{}   {}{}   {}", stamp(e.ts as i64, " "), e.by, if client.is_empty() { String::new() } else { format!(" ({client})") }, workdir);
                    let item = widget::column::with_capacity(2)
                        .push(colored(meta, muted).size(11))
                        .push(widget::tooltip(
                            widget::text(format!("{first}{more}")).font(mono()).size(12),
                            widget::text(full).font(mono()).size(11),
                            widget::tooltip::Position::Bottom,
                        ));
                    col = col.push(widget::container(item).padding(6).width(Length::Fill).class(panel_style(rgb(c.get("ai_bg")), None)));
                }
                Some(("AI command history".into(), col.into()))
            }
            Drawer::Colors { draft, error } => {
                let mut col = widget::column::with_capacity(40).spacing(6);
                col = col.push(colored(format!("Saved to {}", colors_path().display()), muted).size(11));
                let row = |key: String, label: String, value: &str| -> Element<'_, Message> {
                    let swatch = parse_hex(value).map(rgb).unwrap_or(Color::TRANSPARENT);
                    widget::row::with_capacity(3)
                        .spacing(8)
                        .align_y(Alignment::Center)
                        .push(widget::container(widget::space::horizontal()).width(Length::Fixed(22.0)).height(Length::Fixed(22.0)).class(panel_style(swatch, Some(muted))))
                        .push(widget::text(label).width(Length::Fill).size(13))
                        .push(
                            widget::text_input("#rrggbb", value.to_string())
                                .on_input(move |s| Message::ColorEdit(key.clone(), s))
                                .font(mono())
                                .width(Length::Fixed(110.0)),
                        )
                        .into()
                };
                for (k, _, label) in COLORS {
                    col = col.push(row(k.to_string(), label.to_string(), draft.get(k).map(String::as_str).unwrap_or("")));
                }
                col = col.push(widget::text("Terminal colors (ANSI)").font(cosmic::font::bold()));
                for (i, name) in ANSI_NAMES.iter().enumerate() {
                    let k = format!("ansi{i}");
                    let v = draft.get(&k).map(String::as_str).unwrap_or("");
                    col = col.push(row(k.clone(), name.to_string(), v));
                }
                col = col.push(colored(error.clone(), rgb(c.get("error"))));
                col = col.push(
                    widget::row::with_capacity(3)
                        .spacing(8)
                        .push(widget::button::standard("↺ Reset to defaults").on_press(Message::ColorsReset))
                        .push(widget::space::horizontal())
                        .push(widget::button::standard("Cancel").on_press(Message::CloseDrawer))
                        .push(widget::button::suggested("✓ Save").on_press(Message::ColorsSave)),
                );
                Some(("BlobTerm colors".into(), col.into()))
            }
        }
    }

    /// Timers only while something time-based is pending: an idle window never wakes up.
    fn tick_interval(&self) -> Option<Duration> {
        let soon = self.status.is_some()
            || self.copied.is_some()
            || self.token_copied.is_some()
            || self.user.waiting_for_prompt();
        if soon {
            Some(Duration::from_millis(250))
        } else if !self.ai.sessions.is_empty() {
            Some(Duration::from_secs(1)) // waiter timeouts, restarts, the 15 s marker scan
        } else {
            None
        }
    }

    fn colors_draft(c: &Colors) -> HashMap<String, String> {
        let mut d: HashMap<String, String> = COLORS.iter().map(|(k, _, _)| (k.to_string(), hex(c.get(k)))).collect();
        for (i, v) in c.ansi.iter().enumerate() {
            d.insert(format!("ansi{i}"), hex(*v));
        }
        d
    }
}

impl cosmic::Application for App {
    type Executor = executor::Default;
    type Flags = Flags;
    type Message = Message;
    const APP_ID: &'static str = APP_ID;

    fn core(&self) -> &Core {
        &self.core
    }
    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, flags: Flags) -> (Self, Task) {
        let (tx, rx) = sync_channel::<Incoming>(256);
        let inbox = Inbox { tx: tx.clone(), pinged: Arc::new(AtomicBool::new(false)), waker: Arc::new(Mutex::new(None)) };
        let (colors, color_problems) = Colors::load(&colors_path());
        let mut history = HistoryStore::new(default_path());
        let hist = history.commands();
        // every producer goes through a forwarder: it queues *and* wakes the GUI
        let (shell_tx, shell_rx) = sync_channel::<ShellEvent>(64);
        inbox.forward(shell_rx, wrap_shell, "shell-events");
        drop(tx);
        let user = UserShell::new(flags.shell, &flags.cwd, history, shell_tx, tag_shell);
        let (ai, wake_rx) = Controller::new(AiConfig::from_env());
        inbox.forward(wake_rx, Incoming::Ai, "ai-wake");
        {
            // signals: the handler only sets QUIT; this wakes the GUI (no idle timer needed)
            let inbox = inbox.clone();
            let _ = std::thread::Builder::new().name("signals".into()).spawn(move || {
                while !QUIT.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(200));
                }
                let _ = inbox.tx.send(Incoming::Quit);
                inbox.ping();
            });
        }
        let token = auth::load_or_create_token(&auth::default_token_path()).unwrap_or_else(|_| auth::random_hex(32));
        let port = std::env::var("BLOBTERM_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(blobterm_bridge::DEFAULT_PORT);
        let (bridge, bridge_status) = match Bridge::start(port, token.clone()) {
            Ok((b, brx)) => {
                inbox.forward(brx, Incoming::Bridge, "bridge-events");
                let s = format!("Bridge listening on 127.0.0.1:{}", b.port());
                (Some(b), s)
            }
            Err(e) => {
                let e = e.to_string();
                let why = if e.to_ascii_lowercase().contains("in use") {
                    format!("port {port} is in use (another BlobTerm window gets the AI and browser requests)")
                } else {
                    format!("port {port}: {e}")
                };
                (None, format!("Bridge is OFF: {why}"))
            }
        };
        let hist_pos = hist.len();
        let mut app = App {
            core,
            colors,
            color_problems,
            user,
            ai,
            _bridge: bridge,
            bridge_status,
            token,
            inbox,
            rx,
            input: text_editor::Content::new(),
            hist,
            hist_pos,
            draft: String::new(),
            mode: None,
            ai_order: Vec::new(),
            ai_labels: HashMap::new(),
            unseen: HashSet::new(),
            status: None,
            banner: None,
            caches: HashMap::new(),
            folded: HashSet::new(),
            copied: None,
            selecting: None,
            show_limit: SHOW_BLOCKS,
            at_bottom: true,
            dialogs: VecDeque::new(),
            drawer: None,
            token_copied: None,
            modifiers: Modifiers::empty(),
            win: Size::new(1120.0, 780.0),
            quitting: false,
        };
        if app._bridge.is_none() {
            let s = app.bridge_status.clone();
            app.flash(format!("Browser bridge off: {s}"), 8000);
        }
        if !app.color_problems.is_empty() {
            let p: String = app.color_problems.join("; ").chars().take(300).collect();
            app.flash(format!("🎨 colors.json: {p}"), 10000);
        }
        app.sync_size();
        app.user.start();
        let t = app.after();
        let title = app.update_title();
        let focus = app.focus_input();
        (app, Task::batch([t, title, focus]))
    }

    fn header_start(&self) -> Vec<Element<'_, Message>> {
        let c = &self.colors;
        let legend = widget::row::with_capacity(3)
            .spacing(10)
            .push(colored("■ you", rgb(c.get("input"))))
            .push(colored("■ AI", rgb(c.get("ai"))))
            .push(colored("■ output", rgb(c.get("output"))));
        vec![legend.into()]
    }

    fn header_end(&self) -> Vec<Element<'_, Message>> {
        vec![
            tip(widget::button::text("🎨 Colors").on_press(Message::OpenColors), "Choose the colors of blobs, output and the window"),
            tip(widget::button::text("🔗 Pair browser").on_press(Message::OpenPair), "Show the pairing code for the Send to BlobTerm extension (Firefox / Chrome)"),
            tip(widget::button::text("📄 Paste to file").on_press(Message::PasteToFile), "Save the clipboard to a file and insert its name (Ctrl+B)"),
            tip(widget::button::text("🧹 Clear").on_press(Message::ClearFeed), "Clear the feed (Ctrl+L)"),
            tip(widget::button::text("↻ Restart").on_press(Message::Restart), "Restart your shell"),
        ]
    }

    fn on_close_requested(&self, _id: window::Id) -> Option<Message> {
        Some(Message::Quit)
    }

    fn on_escape(&mut self) -> Task {
        if !self.dialogs.is_empty() {
            let secondary = matches!(self.dialogs.front(), Some(Dialog::RunConfirm { .. }));
            return self.dialog_action(if secondary { 2 } else { 1 });
        }
        if self.drawer.take().is_some() {
            self.core.set_show_context(false);
        }
        Task::none()
    }

    fn dialog(&self) -> Option<Element<'_, Message>> {
        self.dialogs.front().map(|d| self.dialog_view(d))
    }

    fn context_drawer(&self) -> widget::ContextDrawer<'_, Message> {
        match self.drawer_view() {
            Some((title, body)) => widget::context_drawer(widget::scrollable(body), Message::CloseDrawer).title(title),
            None => widget::context_drawer_disabled(),
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            Subscription::run(pump_stream),
            match self.tick_interval() {
                Some(d) => iced::time::every(d).map(|_| Message::Tick),
                None => Subscription::none(),
            },
            event::listen_with(|e, status, _id| match e {
                iced::Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, text, .. }) => Some(Message::Key {
                    key,
                    mods: modifiers,
                    text: text.map(|t| t.to_string()),
                    captured: status == event::Status::Captured,
                }),
                iced::Event::Keyboard(keyboard::Event::ModifiersChanged(m)) => Some(Message::Modifiers(m)),
                iced::Event::Window(window::Event::Resized(size)) => Some(Message::Resized(size)),
                _ => None,
            }),
        ])
    }

    fn update(&mut self, message: Message) -> Task {
        match message {
            Message::Waker(w) => {
                if let Ok(mut g) = self.inbox.waker.lock() {
                    *g = Some(w);
                }
                return self.update(Message::Pump);
            }
            Message::Pump => return self.drain(),
            Message::Tick => {
                let now = Instant::now();
                self.user.tick(now);
                self.ai.tick(now);
                if self.status.as_ref().is_some_and(|(_, t)| *t <= now) {
                    self.status = None;
                }
                if self.copied.as_ref().is_some_and(|(_, t)| *t <= now) {
                    self.copied = None;
                }
                if self.token_copied.is_some_and(|t| t <= now) {
                    self.token_copied = None;
                }
                return self.drain(); // also a safety net for a lost wake-up
            }
            Message::Quit => {
                self.shutdown();
                return iced::exit();
            }
            Message::Modifiers(m) => self.modifiers = m,
            Message::Resized(size) => {
                self.win = size;
                self.sync_size();
            }
            Message::Scrolled(v) => {
                let b = v.bounds();
                let content = v.content_bounds();
                self.at_bottom = content.height <= b.height + 1.0 || v.relative_offset().y >= 0.995;
            }
            Message::Key { key, mods, text, captured } => {
                if !self.dialogs.is_empty() || self.drawer.is_some() {
                    return Task::none();
                }
                if self.raw_active() {
                    // the full-screen program gets every key
                    if mods.control() && mods.shift() && matches!(&key, Key::Character(c) if c.eq_ignore_ascii_case("v")) {
                        return iced::clipboard::read().map(|t| cosmic::Action::App(Message::RawPasted(t)));
                    }
                    if let Some(bytes) = keys::key_bytes(&key, mods, text.as_deref(), self.user.raw.app_cursor()) {
                        self.user.write(&bytes);
                    }
                    return Task::none();
                }
                if captured {
                    return Task::none();
                }
                let ch = |s: &str| matches!(&key, Key::Character(c) if c.eq_ignore_ascii_case(s));
                if mods.control() {
                    return match () {
                        _ if ch("c") && !mods.shift() => self.ctrl_c(),
                        _ if ch("b") => self.update(Message::PasteToFile),
                        _ if ch("d") && self.input_text().is_empty() => {
                            self.user.eof();
                            Task::none()
                        }
                        _ if ch("l") => self.update(Message::ClearFeed),
                        _ if ch("z") && self.user.busy => {
                            self.user.suspend();
                            Task::none()
                        }
                        _ if ch("v") => self.update(Message::PasteClipboard),
                        _ => Task::none(),
                    };
                }
                // typing while a card has focus goes to the input box
                if let Some(t) = text.filter(|t| !t.is_empty() && !t.chars().any(char::is_control)) {
                    if !mods.alt() && !mods.logo() && self.selecting.is_none() {
                        let t1 = self.show_user();
                        let t2 = self.insert_input(&t);
                        return Task::batch([t1, t2]);
                    }
                }
            }
            Message::Edit(action) => {
                let edit = action.is_edit();
                self.input.perform(action);
                if edit && self.mode.is_some() && !self.input_text().is_empty() {
                    return self.show_user(); // you typed: back to your terminal
                }
            }
            Message::Submit => return self.submit(),
            Message::HistPrev => {
                if !self.hist.is_empty() && self.hist_pos > 0 {
                    if self.hist_pos == self.hist.len() {
                        self.draft = self.input_text();
                    }
                    self.hist_pos -= 1;
                    let t = self.hist[self.hist_pos].clone();
                    return self.set_input(&t);
                }
            }
            Message::HistNext => {
                if self.hist_pos < self.hist.len() {
                    self.hist_pos += 1;
                    let t = if self.hist_pos == self.hist.len() { self.draft.clone() } else { self.hist[self.hist_pos].clone() };
                    return self.set_input(&t);
                }
            }
            Message::PasteClipboard => return iced::clipboard::read().map(|t| cosmic::Action::App(Message::Pasted(t))),
            Message::Pasted(t) => {
                let Some(t) = t.filter(|t| !t.is_empty()) else {
                    self.flash("Clipboard is empty – nothing to paste", 3000);
                    return Task::none();
                };
                // line endings → \n, NBSP → space, control / bidi characters removed
                let (clean, removed) = sanitize(&t.replace('\u{a0}', " "));
                if removed > 0 {
                    self.flash(format!("⚠ Removed {removed} hidden control/bidi character(s) from the pasted text"), 5000);
                }
                let t1 = if self.mode.is_some() { self.show_user() } else { Task::none() };
                return Task::batch([t1, self.insert_input(&clean)]);
            }
            Message::RawPasted(t) => {
                if let Some(t) = t {
                    let (clean, _) = sanitize(&t);
                    let bytes = keys::paste_bytes(&clean, self.user.raw.bracketed_paste());
                    self.user.write(&bytes);
                }
            }
            Message::CtrlC => return self.ctrl_c(),
            Message::CtrlD => self.user.eof(),
            Message::CtrlZ => self.user.suspend(),
            Message::ClearFeed => self.clear_feed(),
            Message::Restart => {
                self.user.restart();
                self.sync_size();
                return self.after();
            }
            Message::DismissBanner => self.banner = None,
            Message::ShowUser => return self.show_user(),
            Message::ShowAi(sid) => return self.show_ai(sid),
            Message::AiNetwork(on) => {
                let Some(sid) = self.mode.clone() else { return Task::none() };
                let Some(label) = self.ai.sessions.get(&sid).map(|s| s.label.clone()) else { return Task::none() };
                if on && !blobterm_sandbox::net::isolated_network_available() {
                    self.dialogs.push_back(Dialog::HostNetwork { sid, label });
                    return Task::none();
                }
                self.ai.set_network(&sid, on, false);
                self.flash(format!("🌐 Network {} for {label}", if on { "ON" } else { "OFF" }), 4000);
                return self.after();
            }
            Message::AiInterrupt => {
                if let Some(s) = self.mode.as_ref().and_then(|sid| self.ai.sessions.get(sid)) {
                    s.interrupt();
                }
            }
            Message::AiEnd => {
                if let Some(sid) = self.mode.clone() {
                    self.ai.close(&sid, true);
                    let t = self.after();
                    return Task::batch([t, self.show_user()]);
                }
            }
            Message::Copy(w, id) => {
                if let Some(b) = self.block(&w, id) {
                    let text = b.clean_text();
                    self.copied = Some(((w, id), Instant::now() + Duration::from_millis(1500)));
                    return iced::clipboard::write(text);
                }
            }
            Message::EditBlock(id) => {
                if let Some(t) = self.block(&None, id).map(Block::clean_text) {
                    return self.set_input(&t);
                }
            }
            Message::RunBlock(id) => {
                if let Some(t) = self.block(&None, id).map(Block::clean_text) {
                    if self.modifiers.shift() {
                        return self.set_input(&t); // Shift+click: load into the input
                    }
                    if self.user.run_command(&t) {
                        self.add_hist(&t);
                    }
                    self.at_bottom = true;
                    return Task::batch([self.after(), self.snap()]);
                }
            }
            Message::Save(w, id) => {
                if let Some(b) = self.block(&w, id) {
                    let tm = local(unix(b.started));
                    let name = format!(
                        "output_{:04}{:02}{:02}_{:02}{:02}{:02}.txt",
                        tm.tm_year + 1900,
                        tm.tm_mon + 1,
                        tm.tm_mday,
                        tm.tm_hour,
                        tm.tm_min,
                        tm.tm_sec
                    );
                    // in-app first: works without a file-chooser portal; 📂 Browse… opens the portal
                    let text = b.clean_text();
                    self.dialogs.push_back(Dialog::PasteToFile { name, text, error: String::new(), insert: false });
                    return Task::batch([
                        widget::text_input::focus(DIALOG_INPUT_ID.clone()),
                        widget::text_input::select_all(DIALOG_INPUT_ID.clone()),
                    ]);
                }
            }
            Message::SaveTo(path, text) => {
                let Some(path) = path else { return Task::none() };
                match std::fs::write(&path, text.replace("\r\n", "\n")) {
                    Ok(()) => self.flash(format!("💾 Saved → {}", path.display()), 4000),
                    Err(e) => self.flash(format!("✗ Could not save: {e}"), 8000),
                }
            }
            Message::Fold(w, id) => {
                if !self.folded.remove(&(w.clone(), id)) {
                    self.folded.insert((w, id));
                }
            }
            Message::Select(w, id) => {
                if self.selecting.as_ref().is_some_and(|(sw, sid, _)| *sw == w && *sid == id) {
                    self.selecting = None;
                } else if let Some(b) = self.block(&w, id) {
                    let text = b.clean_text();
                    self.selecting = Some((w, id, text_editor::Content::with_text(text.trim_end_matches('\n'))));
                }
            }
            Message::SelectAction(a) => {
                if let Some((_, _, content)) = &mut self.selecting {
                    if !a.is_edit() {
                        content.perform(a); // read-only: select, move, copy
                    }
                }
            }
            Message::ShowOlder => {
                self.show_limit += SHOW_BLOCKS;
                self.sync_caches();
            }
            Message::OpenColors => {
                self.drawer = Some(Drawer::Colors { draft: Self::colors_draft(&self.colors), error: String::new() });
                self.core.set_show_context(true);
            }
            Message::OpenAiHistory => {
                let entries = self.ai.shared.history.as_mut().map(|h| h.load()).unwrap_or_default();
                self.drawer = Some(Drawer::AiHistory(entries));
                self.core.set_show_context(true);
            }
            Message::CloseDrawer => {
                self.drawer = None;
                self.core.set_show_context(false);
            }
            Message::OpenPair => self.dialogs.push_back(Dialog::Pair { show: false }),
            Message::CopyToken => {
                self.token_copied = Some(Instant::now() + Duration::from_millis(1500));
                return iced::clipboard::write(self.token.clone());
            }
            Message::PasteToFile => return iced::clipboard::read().map(|t| cosmic::Action::App(Message::PasteToFileText(t))),
            Message::PasteToFileText(t) => match t.filter(|t| !t.is_empty()) {
                None => self.flash("Clipboard is empty – nothing to save", 3000),
                Some(text) => {
                    self.dialogs.push_back(Dialog::PasteToFile { name: format!("blob_{}.txt", file_stamp()), text, error: String::new(), insert: true });
                    return Task::batch([
                        widget::text_input::focus(DIALOG_INPUT_ID.clone()),
                        widget::text_input::select_all(DIALOG_INPUT_ID.clone()),
                    ]);
                }
            },
            Message::DialogInput(s) => match self.dialogs.front_mut() {
                Some(Dialog::Approval { path, error, .. }) => {
                    *path = s;
                    error.clear();
                }
                Some(Dialog::PasteToFile { name, error, .. }) => {
                    *name = s;
                    error.clear();
                }
                _ => {}
            },
            Message::DialogToggle(on) => match self.dialogs.front_mut() {
                Some(Dialog::Approval { remember, .. }) => *remember = on,
                Some(Dialog::Pair { show }) => *show = on,
                _ => {}
            },
            Message::DialogPrimary => return self.dialog_action(0),
            Message::DialogSecondary => return self.dialog_action(1),
            Message::DialogTertiary => return self.dialog_action(2),
            Message::Browse => {
                let start = match self.dialogs.front() {
                    Some(Dialog::Approval { path, .. }) => PathBuf::from(path.trim()),
                    _ => return Task::none(),
                };
                return cosmic::task::future(async move {
                    let mut d = cosmic::dialog::file_chooser::open::Dialog::new().title("AI work directory".to_string());
                    if start.is_dir() {
                        d = d.directory(start);
                    }
                    let path = match d.open_folder().await {
                        Ok(r) => r.url().to_file_path().ok(),
                        Err(_) => None,
                    };
                    Message::Browsed(path)
                });
            }
            Message::Browsed(p) => {
                if let (Some(p), Some(Dialog::Approval { path, error, .. })) = (p, self.dialogs.front_mut()) {
                    *path = p.to_string_lossy().into_owned();
                    error.clear();
                }
            }
            Message::ColorEdit(k, v) => {
                if let Some(Drawer::Colors { draft, error }) = &mut self.drawer {
                    draft.insert(k, v.trim().to_string());
                    error.clear();
                }
            }
            Message::ColorsReset => {
                if let Some(Drawer::Colors { draft, .. }) = &mut self.drawer {
                    *draft = Self::colors_draft(&Colors::default());
                }
            }
            Message::ColorsSave => {
                let Some(Drawer::Colors { draft, error }) = &mut self.drawer else { return Task::none() };
                let mut c = Colors::default();
                let mut bad = Vec::new();
                for (k, _, label) in COLORS {
                    match draft.get(k).and_then(|v| parse_hex(v)) {
                        Some(v) => c.set(k, v),
                        None => bad.push(label.to_string()),
                    }
                }
                for (i, name) in ANSI_NAMES.iter().enumerate() {
                    match draft.get(&format!("ansi{i}")).and_then(|v| parse_hex(v)) {
                        Some(v) => c.ansi[i] = v,
                        None => bad.push(format!("ANSI {name}")),
                    }
                }
                if !bad.is_empty() {
                    *error = format!("✗ Not a #rrggbb color: {}", bad.join(", "));
                    return Task::none();
                }
                if let Err(e) = c.save(&colors_path()) {
                    *error = format!("✗ Could not save: {e}");
                    return Task::none();
                }
                self.colors = c;
                self.drawer = None;
                self.core.set_show_context(false);
                self.flash("🎨 Colors saved", 3000);
            }
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let c = &self.colors;
        let mut col = widget::column::with_capacity(6).spacing(8).padding([4, 10, 10, 10]);
        if let Some(b) = &self.banner {
            let mut row = widget::row::with_capacity(3).spacing(10).align_y(Alignment::Center).push(colored(b.clone(), rgb(c.get("warn"))).width(Length::Fill));
            if !self.user.running() && self.mode.is_none() {
                row = row.push(widget::button::suggested("↻ Restart Shell").on_press(Message::Restart));
            }
            row = row.push(widget::button::text("✕").on_press(Message::DismissBanner));
            col = col.push(widget::container(row).padding([6, 10]).width(Length::Fill).class(panel_style(rgb(c.get("panel")), Some(rgb(c.get("warn"))))));
        }
        col = col.push(self.mode_bar());
        if let Some(sid) = &self.mode {
            col = col.push(self.ai_header(sid));
        }
        if self.raw_active() {
            col = col.push(self.raw_view());
            col = col.push(colored("Full-screen program – every key goes to it (Ctrl+Shift+V pastes)", rgb(c.get("muted"))).size(12));
        } else {
            col = col.push(self.feed_view(&self.mode));
            col = col.push(self.input_bar());
        }
        widget::container(col).width(Length::Fill).height(Length::Fill).class(panel_style(rgb(c.get("bg")), None)).into()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Window settings for [`cosmic::app::run`].
pub fn settings() -> cosmic::app::Settings {
    cosmic::app::Settings::default().size(Size::new(1120.0, 780.0)).size_limits(iced::Limits::NONE.min_width(560.0).min_height(380.0))
}

pub fn install_signal_handlers() {
    extern "C" fn on_signal(_: libc::c_int) {
        QUIT.store(true, Ordering::SeqCst);
    }
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores to an atomic (async-signal-safe).
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
}

/// "1 line", "2 lines"
fn plural(n: usize, word: &str) -> String {
    if n == 1 { format!("1 {word}") } else { format!("{} {word}s", thousands(n)) }
}
