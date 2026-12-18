//! The comic reader window: given a folder of images, display them one page at
//! a time with navigation, zoom, rotation and fit controls. It has no knowledge
//! of where the images came from — a host process (the Komasabi app) downloads a
//! chapter's pages into a folder and launches a reader process pointed at it.
//!
//! Arguments (see [`run`]): `<dir> [--page N] [--events <socket-name>]`
//! - `<dir>`: folder of page image files named `{index:05}.img`.
//! - `--page N`: 0-based page to open on (clamped).
//! - `--events <socket-name>`: `interprocess` namespaced socket the host is
//!   listening on. Its presence selects **hosted** mode: the reader opens a
//!   duplex channel over it, learns the session (title, page count) from an
//!   `OpenSession` command, loads each page as the host reports it ready with
//!   `PageReady`, and reports what's on screen back with `ShowingPage`. Omitted
//!   for **standalone** runs, which just enumerate `<dir>` in filename order.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iced::animation::{Animation, Easing};
use iced::futures::{SinkExt, Stream, StreamExt};
use iced::keyboard::{self, Key, key::Named};
use iced::mouse::ScrollDelta;
use iced::time::{Duration, Instant};
use iced::widget::operation::{self, AbsoluteOffset, RelativeOffset};
use iced::widget::scrollable::{Direction as ScrollDirection, Scrollbar};
use iced::widget::{
    Id, Row, button, column, container, float, image, mouse_area, opaque, pick_list, progress_bar,
    responsive, row, scrollable, space, stack, svg, text,
};
use iced::window;
use iced::{
    Border, Color, ContentFit, Element, Length::Fill, Radians, Rectangle, Rotation, Size,
    Subscription, Task, Vector,
};

mod swipe;

use swipe::swipe;

use crate::panels::{Panel, ReadingDirection, detect_panels};
use crate::{
    AdjacentEntry, Direction, EntryKind, EventSender, ReaderCommand, ReaderEvent, ReaderLink,
};

const ZOOM_STEP: f32 = 1.25;
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 10.0;
/// How many pages ahead of the current one to decode in the background. Reading
/// moves forward, so we warm the next pages more aggressively than the previous.
const PREFETCH_AHEAD: usize = 2;
/// How many decoded pages to keep around. Comfortably larger than the window a
/// single flip touches (current, a couple ahead, one behind) so local
/// back-and-forth navigation stays in cache.
const CACHE_CAPACITY: usize = 9;
/// How long the top and bottom bars stay on screen after a tap on the middle
/// of the page, before sliding away again.
const CHROME_VISIBLE_FOR: Duration = Duration::from_secs(5);
/// How long the bars take to slide in or out.
const CHROME_SLIDE: Duration = Duration::from_millis(250);
/// Size of the adjacent entry's cover in the end-of-entry popup (2:3, like a
/// comic cover).
const POPUP_COVER_WIDTH: f32 = 150.0;
const POPUP_COVER_HEIGHT: f32 = 225.0;
const APP_ICON: &[u8] = include_bytes!("../assets/komasabi-icon.png");
const CHEVRON_LEFT: &[u8] = include_bytes!("../assets/chevron-left.svg");
const CHEVRON_RIGHT: &[u8] = include_bytes!("../assets/chevron-right.svg");
const FULLSCREEN: &[u8] = include_bytes!("../assets/fullscreen.svg");
/// Size of a page's thumbnail in the bottom panel's strip, and of the current
/// page's, which stands out larger. Thumbnails keep their page's aspect ratio
/// within these bounds.
const THUMB_WIDTH: f32 = 84.0;
const THUMB_HEIGHT: f32 = 126.0;
const CURRENT_THUMB_WIDTH: f32 = 112.0;
const CURRENT_THUMB_HEIGHT: f32 = 168.0;
const STRIP_SPACING: f32 = 14.0;
/// How many pages the strip's arrows scroll it by.
const STRIP_SCROLL: usize = 4;
/// Height thumbnails are decoded at: twice the largest drawn, so they stay
/// sharp on high-density screens.
const THUMB_DECODE_HEIGHT: u32 = 2 * CURRENT_THUMB_HEIGHT as u32;
/// How many pages either side of the current one get a thumbnail while the
/// panel is up: more than a wide window's strip shows.
const THUMB_RADIUS: usize = 12;
/// How many thumbnails decode at once. Each decodes a whole page first, so
/// this bounds the memory a strip full of them takes to fill.
const THUMB_LOADS: usize = 2;
/// The scrollable a page that overflows the window (in [`Fit::Cover`] or
/// [`Fit::Original`]) is panned in.
const PAGE_SCROLL: Id = Id::new("page");
/// How far one notch of a mouse wheel pans an overflowing page.
const WHEEL_LINE: f32 = 60.0;
/// The margin left around a panel shown on its own, as a fraction of its
/// page's longer side: detected panels are tight around their ink.
const PANEL_PADDING: f32 = 0.015;

/// Runs the reader window until it's closed. `args` are the reader's own
/// arguments, without the program name (or the host's subcommand) in front.
pub fn run(args: impl IntoIterator<Item = String>) -> iced::Result {
    let config = Config::from_args(args);
    iced::application(
        move || Reader::new(config.clone()),
        Reader::update,
        Reader::view,
    )
    .subscription(Reader::subscription)
    .title("Komasabi Reader")
    .window(iced::window::Settings {
        icon: iced::window::icon::from_file_data(APP_ICON, None).ok(),
        ..Default::default()
    })
    .run()
}

/// How a page is scaled into the viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    /// Whole page visible, letterboxed (default).
    Contain,
    /// Fill the viewport, cropping overflow.
    Cover,
    /// Native pixel size.
    Original,
    /// One panel at a time, scaled whole into the viewport. Page turns step
    /// through the page's panels before turning the page.
    Panels,
}

impl Fit {
    /// The modes the top bar's select offers. [`Fit::Original`] is only
    /// reached with the `F` key.
    const CHOICES: [Fit; 3] = [Fit::Contain, Fit::Cover, Fit::Panels];

    /// Whether the page can be larger than the window in this mode, and is
    /// then panned rather than centred.
    fn overflows(self) -> bool {
        matches!(self, Fit::Cover | Fit::Original)
    }

    fn next(self) -> Fit {
        match self {
            Fit::Contain => Fit::Cover,
            Fit::Cover => Fit::Panels,
            Fit::Panels => Fit::Original,
            Fit::Original => Fit::Contain,
        }
    }
}

/// Which of the current page's panels [`Fit::Panels`] shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelAt {
    Index(usize),
    /// The last one, however many the page turns out to have: where reading
    /// lands when it goes back onto a page, maybe before its panels are known.
    Last,
}

impl std::fmt::Display for Fit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Fit::Contain => "Fit",
            Fit::Cover => "Fill",
            Fit::Original => "Original",
            Fit::Panels => "Panels",
        })
    }
}

struct Reader {
    /// Folder the page files live in; page `i` is `dir/{i:05}.img`.
    dir: PathBuf,
    /// Reading-order page paths. Sized by enumerating `dir` (standalone) or from
    /// `OpenSession`'s page count (hosted).
    pages: Vec<PathBuf>,
    /// Pages known to be on disk and therefore worth loading. All of them in
    /// standalone mode; grown by `PageReady` in hosted mode.
    ready: HashSet<usize>,
    current: usize,
    /// Page to open on once the session is known (from `--page`).
    start_page: usize,
    /// Decoded pages kept around so the current page and recently visited ones
    /// render without re-reading or re-decoding. Filled by background loads, not
    /// on the UI thread.
    cache: PageCache,
    /// Pages whose background load is in flight, so concurrent flips and
    /// prefetches don't queue the same page twice.
    inflight: HashSet<usize>,
    /// Session title parts, shown in the header once known (hosted mode).
    series: Option<String>,
    entry: Option<String>,
    /// Whether the session's entry is a volume or a chapter, when the host
    /// says, to word the end-of-entry popup.
    kind: Option<EntryKind>,
    /// Hosted mode, before `OpenSession` has arrived — there's nothing to show
    /// yet, but it isn't an empty folder either.
    awaiting_session: bool,
    zoom: f32,
    rotation_quarters: u8,
    fit: Fit,
    /// Whether the top bar's fit select has its menu open, which keeps the
    /// bars up until it closes.
    fit_menu_open: bool,
    /// The panels found on each page decoded this session, in reading order
    /// (none for a blank page). Found as the page is decoded.
    panels: HashMap<usize, Vec<Panel>>,
    /// The panel shown in [`Fit::Panels`]. Back to the first on a page turn.
    panel: PanelAt,
    /// Emits events to the host; disabled until the socket connects (`Connected`)
    /// and in standalone mode.
    events: EventHandle,
    /// The host socket name in hosted mode; drives the command subscription.
    /// `None` in standalone mode.
    events_socket: Option<String>,
    /// Set when startup failed (bad args, unreadable/empty folder); shown
    /// instead of a page.
    error: Option<String>,
    /// Counts the sessions this window has shown (one per `OpenSession`), so a
    /// page load that finishes after the user moved on to the next entry is
    /// recognised as stale and dropped.
    session: u64,
    /// What the host said comes after this session's entry (hosted mode).
    next: Adjacent,
    /// What the host said comes before this session's entry (hosted mode).
    previous: Adjacent,
    /// The popup shown when the user tried to turn past the last page
    /// (`Next`) or the first (`Previous`), offering the entry that way.
    popup: Option<Direction>,
    /// Set once the user asked to open the entry that way, until the host
    /// opens its session (or offers it again, when it couldn't).
    opening: Option<Direction>,
    /// Whether the top and bottom bars ("chrome") are shown, animated so they
    /// slide in and out. Hidden until the user taps the middle of the page.
    chrome: Animation<bool>,
    /// Counts the times the chrome was shown, so the timer that hides it again
    /// is ignored once a later tap has restarted (or cancelled) it.
    chrome_shown: u64,
    /// The time the view is drawn at, advanced every frame while the chrome
    /// slides, and every second while it's up (for the reading clock).
    now: Instant,
    /// When the entry being read was opened, for the "Time reading" clock.
    reading_since: Instant,
    /// Small versions of the pages, for the bottom panel's strip; `None` for a
    /// page that couldn't be decoded. Loaded only while the panel is up.
    thumbnails: HashMap<usize, Option<image::Handle>>,
    /// Pages whose thumbnail is being decoded.
    thumbnails_inflight: HashSet<usize>,
    /// Where the user scrolled the strip with its arrows: the first page it
    /// shows, and how many it showed then. `None` while it follows the
    /// current page, as it does again once the page turns.
    strip_scroll: Option<(usize, usize)>,
}

/// The entry on one side of the one being read, as far as the reader knows.
/// The host looks it up when the user reaches that end of the entry.
#[derive(Debug, Clone, PartialEq)]
enum Adjacent {
    /// Not known (yet): the host hasn't answered, or there's no host at all.
    Unknown,
    /// The host has this entry ready to open.
    Available(Offer),
    /// The host found nothing on that side.
    None,
}

/// An adjacent entry the reader can offer, with its cover ready to draw.
#[derive(Debug, Clone, PartialEq)]
struct Offer {
    label: String,
    kind: EntryKind,
    cover: Option<image::Handle>,
}

impl From<AdjacentEntry> for Offer {
    fn from(entry: AdjacentEntry) -> Self {
        Self {
            label: entry.label,
            kind: entry.kind,
            // Read as bytes, so the format is told from the content: opened by
            // path, it would be guessed from the file's extension, and cached
            // covers have none.
            cover: entry
                .cover
                .and_then(|path| std::fs::read(path).ok())
                .map(image::Handle::from_bytes),
        }
    }
}

#[derive(Debug, Clone)]
enum Message {
    Next,
    Prev,
    First,
    Last,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Rotate,
    CycleFit,
    /// A fit mode was picked in the top bar's select.
    SetFit(Fit),
    /// The fit select's menu opened (`true`) or closed.
    FitMenu(bool),
    /// The wheel was turned over a page that overflows the window, to pan it.
    Pan(ScrollDelta),
    /// A background load for page `index` of session number `session`
    /// finished; `None` if it couldn't be read or decoded.
    PageLoaded {
        session: u64,
        index: usize,
        handle: Option<image::Handle>,
        thumbnail: Option<image::Handle>,
        /// The page's panels, in reading order.
        panels: Vec<Panel>,
    },
    /// A page's thumbnail in the bottom panel was clicked.
    GoTo(usize),
    /// The strip was scrolled `by` pages (positive towards the end of the
    /// entry) with an arrow or a gesture, while `shown` pages fit on it.
    ScrollStrip {
        by: isize,
        shown: usize,
    },
    /// A background thumbnail decode for page `index` of session `session`
    /// finished; `None` if the page couldn't be read or decoded.
    ThumbnailLoaded {
        session: u64,
        index: usize,
        handle: Option<image::Handle>,
    },
    /// The bottom panel's fullscreen button was clicked.
    ToggleFullscreen,
    /// A second passed while the panel is up, to move its reading clock.
    Tick(Instant),
    /// The user accepted the popup's offer, to read the entry it shows.
    OpenAdjacent,
    /// The user closed the popup, staying on the entry being read.
    DismissPopup,
    /// The middle of the page was clicked or tapped: show the bars, or hide
    /// them if they're showing.
    ToggleChrome,
    /// The timer started when the bars were shown for the `n`th time ran out.
    HideChrome(u64),
    /// A frame is being drawn while the bars slide.
    Frame(Instant),
    /// The command subscription connected; carries the handle for emitting
    /// events back to the host.
    Connected(EventHandle),
    /// A command arrived from the host over the socket.
    Command(ReaderCommand),
}

/// A cheap, cloneable handle around an [`EventSender`] so it can ride in a
/// [`Message`] (which must be `Clone` + `Debug`). The underlying sender is a
/// channel to a background writer thread; cloning just shares it.
#[derive(Clone)]
struct EventHandle(Arc<EventSender>);

impl EventHandle {
    fn new(events: EventSender) -> Self {
        Self(Arc::new(events))
    }

    fn disabled() -> Self {
        Self::new(EventSender::disabled())
    }

    fn send(&self, event: ReaderEvent) {
        self.0.send(event);
    }
}

impl std::fmt::Debug for EventHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EventHandle")
    }
}

impl Reader {
    fn new(config: Result<Config, String>) -> (Self, Task<Message>) {
        match config {
            Ok(config) if config.events.is_some() => (Self::hosted(config), Task::none()),
            Ok(config) => {
                let mut reader = Self::standalone(config);
                let task = reader.ensure_loaded();
                (reader, task)
            }
            Err(error) => (Self::failed(error), Task::none()),
        }
    }

    /// Base reader with no pages and nothing in flight; the constructors fill in
    /// the mode-specific fields.
    fn blank(dir: PathBuf, start_page: usize, events_socket: Option<String>) -> Self {
        Self {
            dir,
            pages: Vec::new(),
            ready: HashSet::new(),
            current: 0,
            start_page,
            cache: PageCache::new(CACHE_CAPACITY),
            inflight: HashSet::new(),
            series: None,
            entry: None,
            kind: None,
            awaiting_session: false,
            zoom: 1.0,
            rotation_quarters: 0,
            fit: Fit::Contain,
            fit_menu_open: false,
            panels: HashMap::new(),
            panel: PanelAt::Index(0),
            events: EventHandle::disabled(),
            events_socket,
            error: None,
            session: 0,
            next: Adjacent::Unknown,
            previous: Adjacent::Unknown,
            popup: None,
            opening: None,
            chrome: Animation::new(false)
                .duration(CHROME_SLIDE)
                .easing(Easing::EaseOutCubic),
            chrome_shown: 0,
            now: Instant::now(),
            reading_since: Instant::now(),
            thumbnails: HashMap::new(),
            thumbnails_inflight: HashSet::new(),
            strip_scroll: None,
        }
    }

    /// A reader that only shows `error` — used when startup never got as far as
    /// a page folder.
    fn failed(error: String) -> Self {
        let mut reader = Self::blank(PathBuf::new(), 0, None);
        reader.error = Some(error);
        reader
    }

    /// A hosted reader: no pages until the host sends `OpenSession`, and a socket
    /// name for the command subscription to connect to.
    fn hosted(config: Config) -> Self {
        let mut reader = Self::blank(config.dir, config.start_page, config.events);
        reader.awaiting_session = true;
        reader
    }

    /// A standalone reader: enumerates `dir` up front, so every page is ready
    /// immediately and there's no host to talk to.
    fn standalone(config: Config) -> Self {
        let mut reader = Self::blank(config.dir, config.start_page, None);

        match list_pages(&reader.dir) {
            Ok(pages) if pages.is_empty() => {
                reader.error = Some(format!("no images found in {}", reader.dir.display()));
            }
            Ok(pages) => {
                reader.ready = (0..pages.len()).collect();
                reader.current = reader.start_page.min(pages.len() - 1);
                reader.pages = pages;
            }
            Err(error) => reader.error = Some(error),
        }

        reader
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Next => self.turn(Direction::Next),
            Message::Prev => self.turn(Direction::Previous),
            Message::First => {
                self.popup = None;
                self.go_to(0)
            }
            Message::Last => {
                self.popup = None;
                self.go_to(self.pages.len().saturating_sub(1))
            }
            Message::ZoomIn => {
                self.zoom = (self.zoom * ZOOM_STEP).min(MAX_ZOOM);
                Task::none()
            }
            Message::ZoomOut => {
                self.zoom = (self.zoom / ZOOM_STEP).max(MIN_ZOOM);
                Task::none()
            }
            Message::ZoomReset => {
                self.zoom = 1.0;
                Task::none()
            }
            Message::Rotate => {
                self.rotation_quarters = (self.rotation_quarters + 1) % 4;
                Task::none()
            }
            Message::CycleFit => self.set_fit(self.fit.next()),
            Message::SetFit(fit) => {
                // Picking an option closes the menu without a `FitMenu(false)`.
                self.fit_menu_open = false;
                Task::batch([self.set_fit(fit), self.keep_chrome()])
            }
            Message::FitMenu(open) => {
                self.fit_menu_open = open;
                if open {
                    Task::none()
                } else {
                    // The bars stay up a while after the menu closes.
                    self.keep_chrome()
                }
            }
            Message::Pan(delta) => {
                if !self.fit.overflows() {
                    return Task::none();
                }
                let (x, y) = match delta {
                    ScrollDelta::Lines { x, y } => (x * WHEEL_LINE, y * WHEEL_LINE),
                    ScrollDelta::Pixels { x, y } => (x, y),
                };
                // Turning the wheel down (negative) moves on down the page.
                operation::scroll_by(PAGE_SCROLL, AbsoluteOffset { x: -x, y: -y })
            }
            Message::PageLoaded {
                session,
                index,
                handle,
                thumbnail,
                panels,
            } => {
                if session != self.session {
                    // A page of the entry the user has since moved on from.
                    return Task::none();
                }
                self.inflight.remove(&index);
                if let Some(handle) = handle {
                    self.cache.insert(index, handle);
                    self.panels.insert(index, panels);
                }
                // Decoding the page made its thumbnail too, so the strip
                // doesn't decode it again.
                self.thumbnails.insert(index, thumbnail);
                Task::none()
            }
            Message::GoTo(index) => {
                self.popup = None;
                // The page clicked is on the strip, so the strip stays put.
                let scroll = self.strip_scroll;
                let task = self.go_to(index);
                self.strip_scroll = scroll;
                task
            }
            Message::ScrollStrip { by, shown } => {
                // Kept within the entry, however far an arrow or a swipe
                // asks to go.
                let (start, _) = self.strip_range(shown);
                let last_start = self.pages.len().saturating_sub(shown);
                let start = start.saturating_add_signed(by).min(last_start);
                self.strip_scroll = Some((start, shown));
                Task::batch([self.keep_chrome(), self.load_thumbnails()])
            }
            Message::ThumbnailLoaded {
                session,
                index,
                handle,
            } => {
                if session != self.session {
                    return Task::none();
                }
                self.thumbnails_inflight.remove(&index);
                self.thumbnails.insert(index, handle);
                self.load_thumbnails()
            }
            Message::ToggleFullscreen => {
                let toggle = window::oldest().and_then(|id| {
                    window::mode(id).then(move |mode| {
                        window::set_mode(
                            id,
                            if mode == window::Mode::Fullscreen {
                                window::Mode::Windowed
                            } else {
                                window::Mode::Fullscreen
                            },
                        )
                    })
                });
                Task::batch([toggle, self.keep_chrome()])
            }
            Message::Tick(now) => {
                self.now = now;
                Task::none()
            }
            Message::ToggleChrome => {
                self.now = Instant::now();
                if self.chrome.value() {
                    self.chrome.go_mut(false, self.now);
                    // Cancels the pending hide timer.
                    self.chrome_shown += 1;
                    Task::none()
                } else {
                    self.chrome.go_mut(true, self.now);
                    self.strip_scroll = None;
                    Task::batch([self.keep_chrome(), self.load_thumbnails()])
                }
            }
            Message::HideChrome(shown) => {
                if shown == self.chrome_shown && self.chrome.value() && !self.fit_menu_open {
                    self.now = Instant::now();
                    self.chrome.go_mut(false, self.now);
                }
                Task::none()
            }
            Message::Frame(now) => {
                self.now = now;
                Task::none()
            }
            Message::Connected(events) => {
                self.events = events;
                Task::none()
            }
            Message::Command(command) => self.handle_command(command),
            Message::OpenAdjacent => {
                if let Some(direction) = self.popup {
                    self.open_adjacent(direction);
                }
                Task::none()
            }
            Message::DismissPopup => {
                if self.opening.is_none() {
                    self.popup = None;
                }
                Task::none()
            }
        }
    }

    /// Applies a host command: `OpenSession` installs the session and starts
    /// loading the opening page; `PageReady` marks a page available and loads it
    /// if it's one we currently want.
    fn handle_command(&mut self, command: ReaderCommand) -> Task<Message> {
        match command {
            ReaderCommand::OpenSession {
                series,
                entry,
                pages,
                kind,
                dir,
                start_page,
            } => {
                if let Some(dir) = dir {
                    // An adjacent entry: a new folder, read from the page the
                    // host asks for, with nothing of the previous entry's
                    // carried over.
                    self.dir = dir;
                    self.start_page = start_page;
                    self.ready.clear();
                    self.cache = PageCache::new(CACHE_CAPACITY);
                    self.inflight.clear();
                    self.thumbnails.clear();
                    self.panels.clear();
                }
                // Thumbnails still decoding belong to the session ending here,
                // and will be dropped when they land.
                self.thumbnails_inflight.clear();
                self.strip_scroll = None;
                self.session += 1;
                // The previous entry opens on its last page, and so on that
                // page's last panel.
                self.panel = if self.opening == Some(Direction::Previous) {
                    PanelAt::Last
                } else {
                    PanelAt::Index(0)
                };
                self.reading_since = Instant::now();
                self.now = self.reading_since;
                self.next = Adjacent::Unknown;
                self.previous = Adjacent::Unknown;
                self.popup = None;
                self.opening = None;
                self.series = Some(series);
                self.entry = Some(entry);
                self.kind = kind;
                self.pages = (0..pages).map(|i| self.page_path(i)).collect();
                self.current = self.start_page.min(pages.saturating_sub(1));
                self.awaiting_session = false;
                self.error = None;
                if !self.pages.is_empty() {
                    self.events
                        .send(ReaderEvent::ShowingPage { page: self.current });
                }
                Task::batch([self.ensure_loaded(), self.page_to_start()])
            }
            ReaderCommand::PageReady { index } => {
                self.ready.insert(index);
                if self.wants(index) {
                    if let Some(task) = self.request(index) {
                        return task;
                    }
                }
                self.load_thumbnails()
            }
            ReaderCommand::Adjacent { direction, entry } => {
                *self.adjacent_mut(direction) = match entry {
                    Some(entry) => Adjacent::Available(entry.into()),
                    None => Adjacent::None,
                };
                // An answer while opening means the host couldn't open it and
                // is offering it again.
                if self.opening == Some(direction) {
                    self.opening = None;
                }
                Task::none()
            }
        }
    }

    fn adjacent(&self, direction: Direction) -> &Adjacent {
        match direction {
            Direction::Next => &self.next,
            Direction::Previous => &self.previous,
        }
    }

    fn adjacent_mut(&mut self, direction: Direction) -> &mut Adjacent {
        match direction {
            Direction::Next => &mut self.next,
            Direction::Previous => &mut self.previous,
        }
    }

    /// Whether the reader is on the page at the `direction` end of the session:
    /// its last page going forward, its first going back.
    fn at_end(&self, direction: Direction) -> bool {
        !self.pages.is_empty()
            && match direction {
                Direction::Next => self.current + 1 == self.pages.len(),
                Direction::Previous => self.current == 0,
            }
    }

    /// A page turn in `direction`. Within the entry it just turns the page. At
    /// that end of a hosted session it pops up what lies beyond instead, and a
    /// second turn the same way opens it. A turn the other way while the popup
    /// is up only closes it. In [`Fit::Panels`] it moves to the next (or
    /// previous) panel first, and only turns the page from its last (or
    /// first) one, going back onto the previous page's last panel.
    fn turn(&mut self, direction: Direction) -> Task<Message> {
        if self.opening.is_some() {
            return Task::none();
        }
        match self.popup {
            Some(shown) if shown == direction => {
                self.open_adjacent(direction);
                return Task::none();
            }
            Some(_) => {
                self.popup = None;
                return Task::none();
            }
            None => {}
        }

        if let Some((index, count)) = self.panel_position() {
            let step = match direction {
                Direction::Next => (index + 1 < count).then_some(index + 1),
                Direction::Previous => index.checked_sub(1),
            };
            if let Some(index) = step {
                self.panel = PanelAt::Index(index);
                return Task::none();
            }
        }

        if self.events_socket.is_some() && self.at_end(direction) {
            self.popup = Some(direction);
            return Task::none();
        }

        match direction {
            Direction::Next => self.go_to(self.current + 1),
            Direction::Previous => {
                let from = self.current;
                let task = self.go_to(from.saturating_sub(1));
                if self.current != from {
                    self.panel = PanelAt::Last;
                }
                task
            }
        }
    }

    /// In [`Fit::Panels`], the panel shown and how many the current page has.
    /// `None` in the other modes, and while the page's panels aren't known or
    /// it has none, when the whole page shows instead.
    fn panel_position(&self) -> Option<(usize, usize)> {
        if self.fit != Fit::Panels {
            return None;
        }
        let count = self.panels.get(&self.current)?.len();
        let last = count.checked_sub(1)?;
        let index = match self.panel {
            PanelAt::Index(index) => index.min(last),
            PanelAt::Last => last,
        };
        Some((index, count))
    }

    /// Asks the host to open the entry on the `direction` side, if it offered
    /// one.
    fn open_adjacent(&mut self, direction: Direction) {
        if self.opening.is_none() && matches!(self.adjacent(direction), Adjacent::Available(_)) {
            self.opening = Some(direction);
            self.events.send(ReaderEvent::OpenAdjacent { direction });
        }
    }

    /// The on-disk path for page `index`, under the session folder.
    fn page_path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("{index:05}.img"))
    }

    /// Moves to `page` (clamped to the valid range). On an actual change it emits
    /// a `ShowingPage` event and kicks off the background loads for the new page
    /// and its neighbours; the handle itself arrives later via `PageLoaded`.
    fn go_to(&mut self, page: usize) -> Task<Message> {
        // While an adjacent entry is opening, a page turn would be reported to
        // the host as a page of the entry it's about to start.
        if self.pages.is_empty() || self.opening.is_some() {
            return Task::none();
        }

        let target = page.min(self.pages.len() - 1);
        if target == self.current {
            return Task::none();
        }

        self.current = target;
        self.panel = PanelAt::Index(0);
        self.strip_scroll = None;
        self.cache.touch(target);
        self.events.send(ReaderEvent::ShowingPage { page: target });
        let load = Task::batch([self.ensure_loaded(), self.page_to_start()]);
        if self.chrome.value() {
            // Turning pages with the panel up keeps it up, its strip following
            // along.
            Task::batch([load, self.keep_chrome(), self.load_thumbnails()])
        } else {
            load
        }
    }

    /// Switches to the `fit` mode, back at the zoom that mode starts from and
    /// with the page at its start: centred whole for [`Fit::Contain`], its top
    /// left corner in the window's for the modes it can overflow in.
    fn set_fit(&mut self, fit: Fit) -> Task<Message> {
        self.fit = fit;
        self.zoom = 1.0;
        self.panel = PanelAt::Index(0);
        self.page_to_start()
    }

    /// Pans an overflowing page back to its top left corner, where reading
    /// it starts. Nothing to do in [`Fit::Contain`], where it's all in view.
    fn page_to_start(&self) -> Task<Message> {
        if self.fit.overflows() {
            operation::snap_to(PAGE_SCROLL, RelativeOffset::START)
        } else {
            Task::none()
        }
    }

    /// (Re)starts the timer that hides the bars, so they stay up for the full
    /// [`CHROME_VISIBLE_FOR`] from now. Any earlier timer is ignored when it
    /// runs out.
    fn keep_chrome(&mut self) -> Task<Message> {
        self.chrome_shown += 1;
        hide_chrome_after(CHROME_VISIBLE_FOR, self.chrome_shown)
    }

    /// Starts decoding the thumbnails the strip around the current page still
    /// lacks, nearest first, keeping at most [`THUMB_LOADS`] in flight. Does
    /// nothing while the panel is hidden. Pages being loaded in full are
    /// skipped: their thumbnail comes with them.
    fn load_thumbnails(&mut self) -> Task<Message> {
        if !self.chrome.value() {
            return Task::none();
        }
        let mut tasks = Vec::new();
        for index in self.thumbnail_targets() {
            if self.thumbnails_inflight.len() >= THUMB_LOADS {
                break;
            }
            if self.thumbnails.contains_key(&index)
                || self.thumbnails_inflight.contains(&index)
                || self.inflight.contains(&index)
                || !self.ready.contains(&index)
            {
                continue;
            }
            self.thumbnails_inflight.insert(index);
            tasks.push(load_thumbnail_task(
                self.session,
                index,
                self.pages[index].clone(),
            ));
        }
        Task::batch(tasks)
    }

    /// The pages within [`THUMB_RADIUS`] of the middle of the strip (the
    /// current page, unless the strip was scrolled), nearest first.
    fn thumbnail_targets(&self) -> Vec<usize> {
        let Some(last) = self.pages.len().checked_sub(1) else {
            return Vec::new();
        };
        // A strip scrolled near the end is drawn slid back in, so its middle
        // may lie past the last page.
        let centre = match self.strip_scroll {
            Some((start, shown)) => start + shown / 2,
            None => self.current,
        }
        .min(last);
        let mut targets = vec![centre];
        for distance in 1..=THUMB_RADIUS {
            if let Some(before) = centre.checked_sub(distance) {
                targets.push(before);
            }
            if centre + distance < self.pages.len() {
                targets.push(centre + distance);
            }
        }
        targets
    }

    /// The pages `start..end` a strip with room for `capacity` thumbnails
    /// shows: where the user scrolled it, or else around the current page.
    /// Either way it stays within the entry, and full when it can be.
    fn strip_range(&self, capacity: usize) -> (usize, usize) {
        let len = self.pages.len();
        match self.strip_scroll {
            Some((start, _)) => {
                let start = start.min(len.saturating_sub(capacity));
                (start, (start + capacity).min(len))
            }
            None => strip_window(self.current, len, capacity),
        }
    }

    /// Requests the current page plus a few neighbours, so the current one is
    /// being decoded and the likely next/previous flips are already warm.
    fn ensure_loaded(&mut self) -> Task<Message> {
        let tasks: Vec<_> = self
            .prefetch_targets()
            .into_iter()
            .filter_map(|index| self.request(index))
            .collect();
        Task::batch(tasks)
    }

    /// Pages worth decoding around `current`: the page itself (first, so it's
    /// dispatched ahead of the prefetches), a couple ahead, and one behind.
    fn prefetch_targets(&self) -> Vec<usize> {
        let mut targets = vec![self.current];
        for ahead in 1..=PREFETCH_AHEAD {
            targets.push(self.current + ahead);
        }
        if self.current > 0 {
            targets.push(self.current - 1);
        }
        targets
    }

    /// Whether `index` is one of the pages we'd want decoded around the current
    /// position — used to decide if a freshly-ready page is worth loading now.
    fn wants(&self, index: usize) -> bool {
        self.prefetch_targets().contains(&index)
    }

    /// Starts a background load for `index` unless it's out of range, not yet on
    /// disk, already cached, or already in flight. Marks it in flight on dispatch.
    fn request(&mut self, index: usize) -> Option<Task<Message>> {
        if index >= self.pages.len()
            || !self.ready.contains(&index)
            || self.cache.contains(index)
            || self.inflight.contains(&index)
        {
            return None;
        }

        self.inflight.insert(index);
        Some(load_page_task(
            self.session,
            index,
            self.pages[index].clone(),
        ))
    }

    fn view(&self) -> Element<'_, Message> {
        let page: Element<'_, Message> = if let Some(error) = &self.error {
            message_screen(error)
        } else if let Some(handle) = self.cache.peek(self.current) {
            self.page(handle)
        } else if self.pages.is_empty() {
            // Nothing to show: either still waiting on the host's session, or a
            // genuinely empty standalone folder.
            message_screen(if self.awaiting_session {
                "loading…"
            } else {
                "no page"
            })
        } else if self.inflight.contains(&self.current) || !self.ready.contains(&self.current) {
            // In flight, or not downloaded by the host yet — both read as loading.
            message_screen("loading…")
        } else {
            message_screen("could not load this page")
        };

        let mut layers = stack![page, touch_zones(self.fit.overflows())]
            .width(Fill)
            .height(Fill);
        if let Some(chrome) = self.chrome() {
            layers = layers.push(chrome);
        }
        if let Some(popup) = self.popup() {
            layers = layers.push(popup);
        }
        layers.into()
    }

    /// The current page, decoded into `handle`. In [`Fit::Contain`] it's
    /// scaled whole into the window and centred, and zoomed about its centre.
    /// [`Fit::Panels`] does the same with the panel being read, cropped out
    /// with a little margin, but doesn't turn it.
    /// Otherwise it's laid out at its full size, which may overflow the
    /// window, in a scrollable the wheel pans (see [`Message::Pan`]) that
    /// starts at its top left corner. It's centred along any side it doesn't
    /// fill.
    fn page<'a>(&'a self, handle: &'a image::Handle) -> Element<'a, Message> {
        let rotation = Rotation::Solid(Radians(
            self.rotation_quarters as f32 * std::f32::consts::FRAC_PI_2,
        ));
        let picture = move || image(handle.clone()).rotation(rotation);

        let pixels = match handle {
            image::Handle::Rgba { width, height, .. } if *width > 0 && *height > 0 => {
                Some(Size::new(*width as f32, *height as f32))
            }
            _ => None,
        };

        if let (Some((index, _)), image::Handle::Rgba { width, height, .. }) =
            (self.panel_position(), handle)
        {
            let panel = self.panels[&self.current][index];
            return container(
                image(handle.clone())
                    .crop(panel_region(panel, *width, *height))
                    .width(Fill)
                    .height(Fill)
                    .content_fit(ContentFit::Contain)
                    .scale(self.zoom),
            )
            .center(Fill)
            .clip(true)
            .into();
        }

        let (true, Some(pixels)) = (self.fit.overflows(), pixels) else {
            return container(
                picture()
                    .width(Fill)
                    .height(Fill)
                    .content_fit(ContentFit::Contain)
                    .scale(self.zoom),
            )
            .center(Fill)
            .clip(true)
            .into();
        };

        let (fit, zoom, quarters) = (self.fit, self.zoom, self.rotation_quarters);
        responsive(move |viewport| {
            let size = page_size(fit, zoom, quarters, pixels, viewport);
            let canvas = container(
                picture()
                    .width(size.width)
                    .height(size.height)
                    .content_fit(ContentFit::Contain),
            )
            .center_x(size.width.max(viewport.width))
            .center_y(size.height.max(viewport.height));

            scrollable(canvas)
                .id(PAGE_SCROLL)
                .direction(ScrollDirection::Both {
                    vertical: Scrollbar::hidden(),
                    horizontal: Scrollbar::hidden(),
                })
                .width(Fill)
                .height(Fill)
                .into()
        })
        .into()
    }

    /// Whether the bars are on screen, fully or partly (mid-slide).
    fn chrome_visible(&self) -> bool {
        self.chrome.value() || self.chrome.is_animating(self.now)
    }

    /// The top bar (title) and bottom panel (pages strip and status) laid
    /// over the page, each slid off its edge of the window by how far the
    /// chrome is from fully shown. `None` while they're fully hidden, so
    /// nothing covers the page.
    fn chrome(&self) -> Option<Element<'_, Message>> {
        if !self.chrome_visible() {
            return None;
        }

        // 0 = fully hidden, 1 = fully shown.
        let shown: f32 = self.chrome.interpolate(0.0, 1.0, self.now);
        let hidden = 1.0 - shown;

        let mut top = row![].width(Fill).align_y(iced::Center);
        if let Some(header) = self.header() {
            top = top.push(header);
        }
        let top = top
            .push(space().width(Fill))
            .push(container(self.fit_select()).padding([6, 8]));

        // `opaque` keeps a tap on a bar from reaching the page-turn zones
        // underneath it.
        let top = float(opaque(chrome_bar(top)))
            .translate(move |bounds, _| Vector::new(0.0, -bounds.height * hidden));
        let bottom = float(opaque(self.status_panel()))
            .translate(move |bounds, _| Vector::new(0.0, bounds.height * hidden));

        Some(
            column![top, space().height(Fill), bottom]
                .width(Fill)
                .height(Fill)
                .into(),
        )
    }

    /// The popup shown when the user tried to turn past an end of the entry:
    /// over a dimmed backdrop, a centred note that the entry ended (or starts
    /// here, going back) and the entry beyond it, as a cover to click; or that
    /// there is none. A click on the backdrop closes it. `None` while closed.
    fn popup(&self) -> Option<Element<'_, Message>> {
        let direction = self.popup?;
        let noun = self.kind.map_or("entry", EntryKind::noun);

        let mut card = column![].spacing(14).align_x(iced::Center);
        match self.adjacent(direction) {
            Adjacent::Unknown => {
                card = card
                    .push(text(end_message(direction, noun)).size(20))
                    .push(text("Looking for what's next…").size(14));
            }
            Adjacent::None => {
                let missing = match direction {
                    Direction::Next => format!("This {noun} ended, there is no next {noun}."),
                    Direction::Previous => {
                        format!("This is the first {noun}, there is no previous {noun}.")
                    }
                };
                card = card.push(text(missing).size(20));
            }
            Adjacent::Available(offer) => {
                let heading = match direction {
                    Direction::Next => format!("This {noun} ended, next one:"),
                    Direction::Previous => format!("This {noun} starts here, previous one:"),
                };
                let opening = self.opening == Some(direction);
                let cover = button(offer_cover(offer))
                    .padding(0)
                    .style(|_, _| button::Style::default())
                    .on_press_maybe((!opening).then_some(Message::OpenAdjacent));
                let caption = if opening {
                    format!("Opening {}…", offer.label)
                } else {
                    offer.label.clone()
                };
                card = card
                    .push(text(heading).size(20))
                    .push(cover)
                    .push(text(caption).size(16));
            }
        }

        let card = container(card)
            .padding(24)
            .max_width(480)
            .style(|_| container::Style {
                background: Some(Color::from_rgba(0.08, 0.08, 0.08, 0.9).into()),
                text_color: Some(Color::WHITE),
                border: Border::default().rounded(12),
                ..container::Style::default()
            });

        // `opaque` keeps a click on the card from reaching the backdrop (and
        // closing the popup), and one on the backdrop from turning the page.
        let backdrop =
            container(opaque(card))
                .center(Fill)
                .padding(16)
                .style(|_| container::Style {
                    background: Some(Color::from_rgba(0.0, 0.0, 0.0, 0.6).into()),
                    ..container::Style::default()
                });
        Some(opaque(mouse_area(backdrop).on_press(Message::DismissPopup)))
    }

    /// The title line: `series — entry` once the host has told us what we're
    /// reading, or the folder's name in standalone mode.
    fn header(&self) -> Option<Element<'_, Message>> {
        let title = match (&self.series, &self.entry) {
            (Some(series), Some(entry)) => format!("{series}  —  {entry}"),
            (Some(part), None) | (None, Some(part)) => part.clone(),
            (None, None) => self.dir.file_name()?.to_string_lossy().into_owned(),
        };
        Some(container(text(title).size(14)).padding(8).into())
    }

    /// The select picking how the page is scaled into the window: "Fit"
    /// ([`Fit::Contain`]) or "Fill" ([`Fit::Cover`]). It shows "Original"
    /// while the `F` key has picked [`Fit::Original`], which it doesn't offer.
    fn fit_select(&self) -> Element<'_, Message> {
        let selected = Fit::CHOICES.contains(&self.fit).then_some(self.fit);
        pick_list(Fit::CHOICES, selected, Message::SetFit)
            .placeholder(Fit::Original.to_string())
            .on_open(Message::FitMenu(true))
            .on_close(Message::FitMenu(false))
            .text_size(13)
            .padding([4, 10])
            .style(|_, status| {
                let alpha = if matches!(
                    status,
                    pick_list::Status::Hovered | pick_list::Status::Opened { .. }
                ) {
                    0.25
                } else {
                    0.12
                };
                pick_list::Style {
                    text_color: Color::WHITE,
                    placeholder_color: Color::WHITE,
                    handle_color: Color::WHITE,
                    background: Color::from_rgba(1.0, 1.0, 1.0, alpha).into(),
                    border: Border::default().rounded(6),
                }
            })
            .menu_style(|_| iced::overlay::menu::Style {
                background: Color::from_rgb(0.1, 0.1, 0.1).into(),
                border: Border::default().rounded(6),
                text_color: Color::WHITE,
                selected_text_color: Color::WHITE,
                selected_background: Color::from_rgb(0.25, 0.25, 0.25).into(),
                shadow: iced::Shadow::default(),
            })
            .into()
    }

    /// The panel along the bottom: a fullscreen button in its corner, a strip
    /// of page thumbnails around the current page (click one to go there,
    /// or the arrows at its ends to turn a page), a progress bar, and how long
    /// this entry has been read and which page is showing.
    fn status_panel(&self) -> Element<'_, Message> {
        let corner = row![
            space().width(Fill),
            icon_button(
                FULLSCREEN,
                32.0,
                Some(Message::ToggleFullscreen),
                square_button
            )
        ];

        let progress = if self.pages.is_empty() {
            0.0
        } else {
            (self.current + 1) as f32 / self.pages.len() as f32
        };
        let progress = progress_bar(0.0..=1.0, progress)
            .girth(4)
            .style(|_| progress_bar::Style {
                background: Color::from_rgba(1.0, 1.0, 1.0, 0.25).into(),
                bar: Color::WHITE.into(),
                border: Border::default().rounded(2),
            });

        let position = if self.pages.is_empty() {
            "Page: 0 of 0".to_string()
        } else {
            format!("Page: {} of {}", self.current + 1, self.pages.len())
        };
        let reading = self.now.saturating_duration_since(self.reading_since);
        let mut info = row![
            text(format!("Time reading: {}", clock(reading))).size(13),
            space().width(Fill),
        ]
        .spacing(16);
        if let Some((index, count)) = self.panel_position() {
            info = info.push(text(format!("Panel: {} of {count}", index + 1)).size(13));
        }
        let info = info.push(text(position).size(13));

        container(column![corner, self.thumbnail_strip(), progress, info].spacing(12))
            .width(Fill)
            .padding([12, 16])
            .style(|_| container::Style {
                background: Some(Color::from_rgba(0.0, 0.0, 0.0, 0.65).into()),
                text_color: Some(Color::WHITE),
                ..container::Style::default()
            })
            .into()
    }

    /// The pages around the current one as thumbnails, as many as fit the
    /// window, with round arrows over its ends to turn a page.
    fn thumbnail_strip(&self) -> Element<'_, Message> {
        responsive(move |size| {
            let capacity = strip_capacity(size.width);
            let (start, end) = self.strip_range(capacity);
            let len = self.pages.len();

            // Centred, as narrow pages leave the strip some room to spare.
            let strip = container(
                Row::with_children((start..end).map(|index| self.thumbnail(index)))
                    .spacing(STRIP_SPACING)
                    .align_y(iced::Center),
            )
            .center_x(size.width)
            .clip(true);

            // Each arrow scrolls by STRIP_SCROLL pages, short of the entry's
            // ends, and is disabled once its end is on the strip.
            let scroll = move |by| Message::ScrollStrip {
                by,
                shown: capacity,
            };

            // Each arrow scrolls by STRIP_SCROLL pages (short of the entry's
            // ends, see `ScrollStrip`), and is disabled once its end is on the
            // strip.
            let back = (start > 0).then(|| scroll(-(STRIP_SCROLL as isize)));
            let forward = (end < len).then(|| scroll(STRIP_SCROLL as isize));
            // The whole entry fits: nothing to scroll, so no arrows, and no
            // swiping either.
            if back.is_none() && forward.is_none() {
                return strip.into();
            }

            // `opaque`, so a click on a disabled arrow doesn't reach the
            // thumbnail under it.
            let arrows = row![
                opaque(icon_button(CHEVRON_LEFT, 40.0, back, round_button)),
                space().width(Fill),
                opaque(icon_button(CHEVRON_RIGHT, 40.0, forward, round_button)),
            ]
            .align_y(iced::Center);

            // A swipe moves the strip a page per thumbnail it crosses.
            swipe(
                stack![strip, container(arrows).center_y(Fill).width(Fill)]
                    .width(Fill)
                    .height(Fill),
                THUMB_WIDTH + STRIP_SPACING,
                scroll,
            )
            .into()
        })
        // The current page's thumbnail and its number.
        .height(CURRENT_THUMB_HEIGHT + 24.0)
        .into()
    }

    /// Page `index` in the strip: its thumbnail framed in black (a blank frame
    /// until it's decoded) above its number. The current page's is larger.
    fn thumbnail(&self, index: usize) -> Element<'_, Message> {
        let current = index == self.current;
        let (max_width, height) = if current {
            (CURRENT_THUMB_WIDTH, CURRENT_THUMB_HEIGHT)
        } else {
            (THUMB_WIDTH, THUMB_HEIGHT)
        };

        let picture: Element<'_, Message> = match self.thumbnails.get(&index) {
            Some(Some(handle)) => {
                // The page scaled into the slot, so the frame hugs it.
                let (width, height) = match handle {
                    image::Handle::Rgba {
                        width: w,
                        height: h,
                        ..
                    } if *w > 0 && *h > 0 => {
                        let scale = (max_width / *w as f32).min(height / *h as f32);
                        (*w as f32 * scale, *h as f32 * scale)
                    }
                    _ => (max_width, height),
                };
                image(handle.clone())
                    .width(width)
                    .height(height)
                    .content_fit(ContentFit::Contain)
                    .into()
            }
            _ => space().width(max_width).height(height).into(),
        };
        let frame = container(picture)
            .padding(if current { 3 } else { 2 })
            .clip(true)
            .style(|_| container::Style {
                background: Some(Color::BLACK.into()),
                border: Border::default().rounded(4),
                ..container::Style::default()
            });

        let number = text((index + 1).to_string()).size(11).color(if current {
            Color::WHITE
        } else {
            Color::from_rgb(0.6, 0.6, 0.6)
        });

        button(column![frame, number].spacing(4).align_x(iced::Center))
            .padding(0)
            .style(|_, _| button::Style::default())
            .on_press(Message::GoTo(index))
            .into()
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut keyboard = keyboard::listen().filter_map(key_message);
        // Redraw every frame only while the bars are sliding.
        if self.chrome.is_animating(self.now) {
            keyboard = Subscription::batch([keyboard, window::frames().map(Message::Frame)]);
        }
        // Move the panel's reading clock while it's up.
        if self.chrome.value() {
            keyboard = Subscription::batch([keyboard, Subscription::run(clock_ticks)]);
        }

        match &self.events_socket {
            // Hosted: also run the duplex command channel, keyed by the socket
            // name so it's created once and kept alive.
            Some(name) => Subscription::batch([
                keyboard,
                Subscription::run_with(name.clone(), command_stream),
            ]),
            None => keyboard,
        }
    }
}

/// The hosted command channel as a [`Stream`] of [`Message`]s: connects to the
/// host socket, hands the event sender back via [`Message::Connected`], then
/// forwards each incoming [`ReaderCommand`] as [`Message::Command`]. The blocking
/// socket read (inside [`ReaderLink`]) is bridged onto the async executor through
/// a forwarding thread so it never blocks the UI.
fn command_stream(socket_name: &String) -> impl Stream<Item = Message> + use<> {
    let socket_name = socket_name.clone();
    iced::stream::channel::<Message>(
        64,
        move |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
            let ReaderLink { events, commands } = ReaderLink::connect(&socket_name);
            let _ = output
                .send(Message::Connected(EventHandle::new(events)))
                .await;

            let (mut bridge_tx, mut bridge_rx) =
                iced::futures::channel::mpsc::channel::<ReaderCommand>(64);
            std::thread::spawn(move || {
                while let Ok(command) = commands.recv() {
                    if bridge_tx.try_send(command).is_err() {
                        break;
                    }
                }
            });

            while let Some(command) = bridge_rx.next().await {
                if output.send(Message::Command(command)).await.is_err() {
                    break;
                }
            }
        },
    )
}

/// Click/tap zones laid over the page: the left third turns back a page, the
/// right third forward, and the middle third shows (or hides) the bars. With
/// `pan`, the wheel over any of them pans the page (the scrollable under them
/// wouldn't hear it under the outer thirds).
fn touch_zones<'a>(pan: bool) -> Element<'a, Message> {
    let area = move |message| {
        let area = mouse_area(space().width(Fill).height(Fill)).on_press(message);
        if pan {
            area.on_scroll(Message::Pan)
        } else {
            area
        }
    };
    let zone = |message| area(message).interaction(iced::mouse::Interaction::Pointer);

    row![
        zone(Message::Prev),
        area(Message::ToggleChrome),
        zone(Message::Next)
    ]
    .width(Fill)
    .height(Fill)
    .into()
}

/// The look shared by the top and bottom bars: a translucent dark band across
/// the window with light text, so the page still shows through faintly.
fn chrome_bar<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(content)
        .width(Fill)
        .style(|_| container::Style {
            background: Some(Color::from_rgba(0.0, 0.0, 0.0, 0.8).into()),
            text_color: Some(Color::WHITE),
            ..container::Style::default()
        })
        .into()
}

/// How many thumbnails fit a strip `width` wide: the current page's, plus as
/// many others as the rest of the width holds. Always at least one.
fn strip_capacity(width: f32) -> usize {
    let others = ((width - CURRENT_THUMB_WIDTH) / (THUMB_WIDTH + STRIP_SPACING)).floor();
    1 + others.max(0.0) as usize
}

/// The pages `start..end` a strip holding `capacity` thumbnails shows out of
/// `len`: centred on `current`, but slid in from either end of the entry so it
/// stays full.
fn strip_window(current: usize, len: usize, capacity: usize) -> (usize, usize) {
    let start = current
        .saturating_sub(capacity / 2)
        .min(len.saturating_sub(capacity));
    (start, (start + capacity).min(len))
}

/// The size a page of `pixels` (unrotated) is laid out at in a `viewport` in
/// the `fit` mode, turned by `quarters` quarter turns and scaled by `zoom`:
/// covering the viewport, cropped along one side, in [`Fit::Cover`]; its own
/// size in [`Fit::Original`]; all of it inside in [`Fit::Contain`].
fn page_size(fit: Fit, zoom: f32, quarters: u8, pixels: Size, viewport: Size) -> Size {
    let turned = if quarters % 2 == 1 {
        Size::new(pixels.height, pixels.width)
    } else {
        pixels
    };
    let (across, down) = (
        viewport.width / turned.width,
        viewport.height / turned.height,
    );
    let scale = match fit {
        // A page `Panels` shows whole (its panels aren't known) fits inside.
        Fit::Contain | Fit::Panels => across.min(down),
        Fit::Cover => across.max(down),
        Fit::Original => 1.0,
    };
    turned * (scale * zoom)
}

/// A reading time as `mm:ss`, or `h:mm:ss` from an hour on.
fn clock(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// A button showing the white SVG `icon` in a `size` square, styled by
/// `style` (see [`round_button`] and [`square_button`]). Without a `message`
/// it's disabled, its icon faded.
fn icon_button<'a>(
    icon: &'static [u8],
    size: f32,
    message: Option<Message>,
    style: fn(&iced::Theme, button::Status) -> button::Style,
) -> Element<'a, Message> {
    let opacity: f32 = if message.is_some() { 1.0 } else { 0.35 };
    button(
        svg(svg::Handle::from_memory(icon))
            .width(size * 0.5)
            .height(size * 0.5)
            .opacity(opacity),
    )
    .width(size)
    .height(size)
    .padding(size * 0.25)
    .style(style)
    .on_press_maybe(message)
    .into()
}

/// A translucent light circle, brighter under the pointer: the strip's arrows.
fn round_button(_theme: &iced::Theme, status: button::Status) -> button::Style {
    let alpha = match status {
        button::Status::Hovered | button::Status::Pressed => 0.45,
        button::Status::Active => 0.3,
        button::Status::Disabled => 0.12,
    };
    button::Style {
        background: Some(Color::from_rgba(1.0, 1.0, 1.0, alpha).into()),
        border: Border::default().rounded(f32::MAX),
        ..button::Style::default()
    }
}

/// A dark rounded square, lighter under the pointer: the fullscreen button.
fn square_button(_theme: &iced::Theme, status: button::Status) -> button::Style {
    let alpha = if matches!(status, button::Status::Hovered | button::Status::Pressed) {
        0.25
    } else {
        0.12
    };
    button::Style {
        background: Some(Color::from_rgba(1.0, 1.0, 1.0, alpha).into()),
        border: Border::default().rounded(6),
        ..button::Style::default()
    }
}

/// The popup's note while what lies beyond the `direction` end of the entry
/// isn't known yet.
fn end_message(direction: Direction, noun: &str) -> String {
    match direction {
        Direction::Next => format!("This {noun} ended"),
        Direction::Previous => format!("This {noun} starts here"),
    }
}

/// An offered entry's cover at thumbnail size, or a plain box with its kind
/// when the host had no cover for it.
fn offer_cover(offer: &Offer) -> Element<'_, Message> {
    fn frame<'a>(content: Element<'a, Message>) -> container::Container<'a, Message> {
        container(content)
            .width(POPUP_COVER_WIDTH)
            .height(POPUP_COVER_HEIGHT)
            .center_x(POPUP_COVER_WIDTH)
            .center_y(POPUP_COVER_HEIGHT)
            .clip(true)
    }
    match &offer.cover {
        Some(cover) => frame(
            image(cover.clone())
                .width(Fill)
                .height(Fill)
                .content_fit(ContentFit::Cover)
                .into(),
        )
        .into(),
        None => frame(text(offer.kind.noun()).size(14).into())
            .style(|_| container::Style {
                background: Some(Color::from_rgba(1.0, 1.0, 1.0, 0.1).into()),
                border: Border::default().rounded(6),
                ..container::Style::default()
            })
            .into(),
    }
}

/// A task that reports [`Message::HideChrome`] for the `shown`th showing of the
/// bars once `after` has passed. Sleeps on its own thread, so it needs no async
/// timer from the executor.
fn hide_chrome_after(after: Duration, shown: u64) -> Task<Message> {
    Task::perform(sleep(after), move |()| Message::HideChrome(shown))
}

/// A [`Message::Tick`] every second, for as long as the subscription runs.
fn clock_ticks() -> impl Stream<Item = Message> {
    iced::futures::stream::unfold((), |()| async {
        sleep(Duration::from_secs(1)).await;
        Some((Message::Tick(Instant::now()), ()))
    })
}

/// Waits for `duration` on a thread of its own, so it needs no async timer
/// from the executor.
async fn sleep(duration: Duration) {
    let (tx, rx) = iced::futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        std::thread::sleep(duration);
        let _ = tx.send(());
    });
    let _ = rx.await;
}

/// Maps an ignored keyboard event to a reader message, if it's a key we handle.
fn key_message(event: keyboard::Event) -> Option<Message> {
    let keyboard::Event::KeyPressed { key, .. } = event else {
        return None;
    };

    match key {
        Key::Named(Named::ArrowRight | Named::Space | Named::PageDown) => Some(Message::Next),
        Key::Named(Named::ArrowLeft | Named::Backspace | Named::PageUp) => Some(Message::Prev),
        Key::Named(Named::Home) => Some(Message::First),
        Key::Named(Named::End) => Some(Message::Last),
        Key::Named(Named::Enter) => Some(Message::OpenAdjacent),
        Key::Named(Named::Escape) => Some(Message::DismissPopup),
        Key::Character(c) => match c.as_str() {
            "+" | "=" => Some(Message::ZoomIn),
            "-" | "_" => Some(Message::ZoomOut),
            "0" => Some(Message::ZoomReset),
            "r" | "R" => Some(Message::Rotate),
            "f" | "F" => Some(Message::CycleFit),
            "m" | "M" => Some(Message::ToggleChrome),
            _ => None,
        },
        _ => None,
    }
}

/// Parsed command-line configuration.
#[derive(Clone)]
struct Config {
    dir: PathBuf,
    start_page: usize,
    events: Option<String>,
}

impl Config {
    fn from_args(args: impl IntoIterator<Item = String>) -> Result<Config, String> {
        let mut dir: Option<PathBuf> = None;
        let mut start_page = 0;
        let mut events = None;

        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--page" => {
                    let value = args.next().ok_or("--page needs a value")?;
                    start_page = value
                        .parse()
                        .map_err(|_| format!("invalid --page {value:?}"))?;
                }
                "--events" => {
                    events = Some(args.next().ok_or("--events needs a value")?);
                }
                _ if dir.is_none() => dir = Some(PathBuf::from(arg)),
                _ => return Err(format!("unexpected argument {arg:?}")),
            }
        }

        Ok(Config {
            dir: dir.ok_or("usage: komasabi-reader <dir> [--page N] [--events <name>]")?,
            start_page,
            events,
        })
    }
}

/// A full-viewport centered status line (error, empty, loading, …) shown when
/// there is no page image to display.
fn message_screen(message: &str) -> Element<'_, Message> {
    container(text(message).size(16))
        .center_x(Fill)
        .center_y(Fill)
        .into()
}

/// Builds a task that reads and decodes page `index` on a dedicated thread,
/// reporting the result as [`Message::PageLoaded`]. The read and decode run only
/// when the task is polled, and never on the UI thread, so a page flip doesn't
/// block on disk I/O or image decoding.
fn load_page_task(session: u64, index: usize, path: PathBuf) -> Task<Message> {
    Task::perform(on_thread(move || decode_page(&path)), move |decoded| {
        let (handle, thumbnail, panels) = match decoded {
            Some((handle, thumbnail, panels)) => (Some(handle), Some(thumbnail), panels),
            None => (None, None, Vec::new()),
        };
        Message::PageLoaded {
            session,
            index,
            handle,
            thumbnail,
            panels,
        }
    })
}

/// Like [`load_page_task`], but for the thumbnail alone, reported as
/// [`Message::ThumbnailLoaded`].
fn load_thumbnail_task(session: u64, index: usize, path: PathBuf) -> Task<Message> {
    Task::perform(
        on_thread(move || decode(&path).map(|page| rgba_handle(thumbnail_of(&page)))),
        move |handle| Message::ThumbnailLoaded {
            session,
            index,
            handle,
        },
    )
}

/// Runs `work` on a thread of its own, resolving to its result (`None` if
/// the thread died).
async fn on_thread<T: Send + 'static>(
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let (tx, rx) = iced::futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx.await.ok().flatten()
}

/// Reads and decodes a page file to RGBA, with its thumbnail for the strip
/// and its panels, for [`Fit::Panels`]. Hands the renderer finished pixels, so
/// no decoding happens while drawing a frame. `None` (logged) if the file
/// can't be read or decoded; the caller shows a placeholder.
fn decode_page(path: &Path) -> Option<(image::Handle, image::Handle, Vec<Panel>)> {
    let page = decode(path)?;
    let thumbnail = rgba_handle(thumbnail_of(&page));
    // The reader isn't told whether it's reading manga.
    let panels = detect_panels(&page, ReadingDirection::LeftToRight);
    Some((rgba_handle(page), thumbnail, panels))
}

/// The part of a `width` by `height` page [`Fit::Panels`] shows for `panel`:
/// the panel with [`PANEL_PADDING`] around it, within the page.
fn panel_region(panel: Panel, width: u32, height: u32) -> Rectangle<u32> {
    let pad = (PANEL_PADDING * width.max(height) as f32).round() as u32;
    let x = panel.x.saturating_sub(pad);
    let y = panel.y.saturating_sub(pad);
    let right = (panel.x + panel.width + pad).min(width);
    let bottom = (panel.y + panel.height + pad).min(height);
    Rectangle {
        x,
        y,
        width: right.saturating_sub(x),
        height: bottom.saturating_sub(y),
    }
}

/// A page shrunk to [`THUMB_DECODE_HEIGHT`], keeping its aspect ratio.
fn thumbnail_of(page: &::image::DynamicImage) -> ::image::DynamicImage {
    page.thumbnail(u32::MAX, THUMB_DECODE_HEIGHT)
}

fn rgba_handle(picture: ::image::DynamicImage) -> image::Handle {
    let rgba = picture.into_rgba8();
    let (width, height) = rgba.dimensions();
    image::Handle::from_rgba(width, height, rgba.into_raw())
}

/// Reads and decodes a page file. Decodes from the file's *bytes* (format
/// detected from content, not from whatever extension the host gave the
/// file). `None` (logged) if the file can't be read or decoded.
fn decode(path: &Path) -> Option<::image::DynamicImage> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("reader: could not read {}: {error}", path.display());
            return None;
        }
    };

    match ::image::load_from_memory(&bytes) {
        Ok(decoded) => Some(decoded),
        Err(error) => {
            eprintln!("reader: could not decode {}: {error}", path.display());
            None
        }
    }
}

/// A bounded most-recently-used cache of decoded page handles, keyed by page
/// index. Cloning a handle is cheap (it shares the underlying pixels and the
/// renderer's texture), so entries are handed out by clone. `front` is the
/// least-recently-used end, `back` the most recent.
struct PageCache {
    entries: VecDeque<(usize, image::Handle)>,
    capacity: usize,
}

impl PageCache {
    fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity,
        }
    }

    /// Borrows the handle for `index` without affecting recency — safe to call
    /// from `view`, which runs every frame.
    fn peek(&self, index: usize) -> Option<&image::Handle> {
        self.entries
            .iter()
            .find(|(i, _)| *i == index)
            .map(|(_, h)| h)
    }

    fn contains(&self, index: usize) -> bool {
        self.entries.iter().any(|(i, _)| *i == index)
    }

    /// Marks `index` most-recently used so a prefetch of other pages won't evict
    /// it. No-op if it isn't cached yet.
    fn touch(&mut self, index: usize) {
        if let Some(pos) = self.entries.iter().position(|(i, _)| *i == index) {
            let entry = self.entries.remove(pos).expect("position was just found");
            self.entries.push_back(entry);
        }
    }

    /// Inserts (or refreshes) the handle for `index` as most-recent, evicting
    /// least-recently-used pages past capacity.
    fn insert(&mut self, index: usize, handle: image::Handle) {
        if let Some(pos) = self.entries.iter().position(|(i, _)| *i == index) {
            self.entries.remove(pos);
        }
        self.entries.push_back((index, handle));
        while self.entries.len() > self.capacity {
            self.entries.pop_front();
        }
    }
}

/// Lists the image files in `dir` in filename order. The host writes pages as
/// zero-padded names so lexicographic order is reading order. JSON files are
/// left out: a downloaded entry's folder keeps its manifest beside its pages.
fn list_pages(dir: &PathBuf) -> Result<Vec<PathBuf>, String> {
    let entries = std::fs::read_dir(dir)
        .map_err(|error| format!("cannot read {}: {error}", dir.display()))?;

    let mut pages: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| path.extension().is_none_or(|extension| extension != "json"))
        .collect();

    pages.sort();
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A standalone reader over `pages` pages, all already on disk.
    fn reader_with(pages: usize) -> Reader {
        let mut reader = Reader::blank(PathBuf::from("."), 0, None);
        reader.pages = (0..pages)
            .map(|i| PathBuf::from(format!("{i:05}.img")))
            .collect();
        reader.ready = (0..pages).collect();
        reader
    }

    /// A hosted reader awaiting its session (no pages until `OpenSession`).
    fn hosted_reader() -> Reader {
        Reader::hosted(Config {
            dir: PathBuf::from("."),
            start_page: 0,
            events: Some("test-socket".to_string()),
        })
    }

    fn fake_handle() -> image::Handle {
        image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255])
    }

    #[test]
    fn next_and_prev_advance_and_clamp_at_the_ends() {
        let mut reader = reader_with(3);

        let _ = reader.update(Message::Next);
        assert_eq!(reader.current, 1);
        let _ = reader.update(Message::Next);
        let _ = reader.update(Message::Next); // past the end, clamps
        assert_eq!(reader.current, 2);

        let _ = reader.update(Message::Prev);
        assert_eq!(reader.current, 1);
        let _ = reader.update(Message::First);
        assert_eq!(reader.current, 0);
        let _ = reader.update(Message::Prev); // before the start, clamps
        assert_eq!(reader.current, 0);

        let _ = reader.update(Message::Last);
        assert_eq!(reader.current, 2);
    }

    /// Clicks the reader's view at `x` (window 900x600) and returns the
    /// messages it emitted.
    fn click_at(reader: &Reader, x: f32) -> Vec<String> {
        let mut ui = iced_test::Simulator::with_size(
            iced::Settings::default(),
            iced::Size::new(900.0, 600.0),
            reader.view(),
        );
        ui.point_at(iced::Point::new(x, 300.0));
        let _ = ui.simulate(iced_test::simulator::click());
        ui.into_messages()
            .map(|message| format!("{message:?}"))
            .collect()
    }

    #[test]
    fn clicking_the_outer_thirds_turns_the_page() {
        let mut reader = reader_with(3);
        reader.current = 1;

        assert_eq!(click_at(&reader, 100.0), ["Prev"]);
        assert_eq!(click_at(&reader, 800.0), ["Next"]);
        assert_eq!(click_at(&reader, 450.0), ["ToggleChrome"]);
    }

    /// Taps the middle of the page and lets the bars finish sliding in.
    fn show_chrome(reader: &mut Reader) {
        let _ = reader.update(Message::ToggleChrome);
        let _ = reader.update(Message::Frame(Instant::now() + CHROME_SLIDE * 2));
    }

    #[test]
    fn the_bars_stay_hidden_until_the_middle_is_tapped() {
        let mut reader = hosted_on_last_page(3);
        assert!(!shows(&reader, "One Piece  —  Volume 5"));
        assert!(!shows(&reader, "Page: 3 of 3"));

        show_chrome(&mut reader);

        assert!(shows(&reader, "One Piece  —  Volume 5"));
        assert!(shows(&reader, "Page: 3 of 3"));
        assert!(shows(&reader, "Time reading: 00:00"));
    }

    #[test]
    fn the_bars_slide_in_from_their_edges() {
        let mut reader = hosted_on_last_page(3);
        let _ = reader.update(Message::ToggleChrome);

        assert!(reader.chrome_visible(), "on screen while sliding in");
        assert!(reader.chrome.is_animating(reader.now));
        let shown: f32 = reader.chrome.interpolate(0.0, 1.0, reader.now);
        assert_eq!(shown, 0.0, "starts fully off screen");
    }

    #[test]
    fn the_bars_hide_again_when_their_timer_runs_out() {
        let mut reader = hosted_on_last_page(3);
        show_chrome(&mut reader);
        let shown = reader.chrome_shown;

        let _ = reader.update(Message::HideChrome(shown));
        let _ = reader.update(Message::Frame(Instant::now() + CHROME_SLIDE * 2));

        assert!(!reader.chrome_visible());
        assert!(!shows(&reader, "One Piece  —  Volume 5"));
    }

    #[test]
    fn tapping_the_middle_again_hides_the_bars_and_cancels_the_timer() {
        let mut reader = reader_with(3);
        show_chrome(&mut reader);
        let first = reader.chrome_shown;

        let _ = reader.update(Message::ToggleChrome);
        assert!(!reader.chrome.value());

        // Shown again; the first showing's timer must not cut this one short.
        show_chrome(&mut reader);
        let _ = reader.update(Message::HideChrome(first));
        assert!(reader.chrome.value());
    }

    #[test]
    fn a_tap_on_a_bar_does_not_turn_the_page() {
        let mut reader = reader_with(3);
        reader.current = 1;
        show_chrome(&mut reader);

        let mut ui = iced_test::Simulator::with_size(
            iced::Settings::default(),
            iced::Size::new(900.0, 600.0),
            reader.view(),
        );
        // The status bar along the bottom edge, over the "next page" zone.
        ui.point_at(iced::Point::new(800.0, 595.0));
        let _ = ui.simulate(iced_test::simulator::click());
        assert_eq!(ui.into_messages().count(), 0);
    }

    #[test]
    fn the_strip_centres_on_the_current_page_but_stays_full_at_the_ends() {
        assert_eq!(strip_window(10, 26, 5), (8, 13));
        assert_eq!(strip_window(2, 26, 14), (0, 14), "the image's case");
        assert_eq!(strip_window(25, 26, 5), (21, 26));
        assert_eq!(strip_window(1, 3, 14), (0, 3), "fewer pages than room");
        assert_eq!(strip_window(0, 0, 5), (0, 0));
    }

    #[test]
    fn the_strip_holds_the_current_thumbnail_even_when_narrow() {
        assert_eq!(strip_capacity(10.0), 1);
        assert_eq!(strip_capacity(CURRENT_THUMB_WIDTH), 1);
        assert_eq!(
            strip_capacity(CURRENT_THUMB_WIDTH + 2.0 * (THUMB_WIDTH + STRIP_SPACING)),
            3
        );
    }

    #[test]
    fn the_reading_clock_shows_hours_only_once_there_are_any() {
        assert_eq!(clock(Duration::from_secs(645)), "10:45");
        assert_eq!(clock(Duration::from_secs(3 * 3600 + 7)), "3:00:07");
    }

    /// Renders `reader` in a `width`-wide window and clicks the strip's
    /// left or right arrow, returning what it emitted.
    fn click_arrow(reader: &Reader, width: f32, right: bool) -> Vec<String> {
        let mut ui = iced_test::Simulator::with_size(
            iced::Settings::default(),
            iced::Size::new(width, 600.0),
            reader.view(),
        );
        // The panel's padding plus half an arrow in from the edge, at the
        // height of the strip's middle (above its progress bar and info line).
        let x = if right { width - 36.0 } else { 36.0 };
        let y = 600.0 - 12.0 - 17.0 - 12.0 - 4.0 - 12.0 - (CURRENT_THUMB_HEIGHT + 24.0) / 2.0;
        ui.point_at(iced::Point::new(x, y));
        let _ = ui.simulate(iced_test::simulator::click());
        ui.into_messages()
            .map(|message| format!("{message:?}"))
            .collect()
    }

    /// A window just wide enough for ten thumbnails.
    const TEN_WIDE: f32 = 32.0 + CURRENT_THUMB_WIDTH + 9.0 * (THUMB_WIDTH + STRIP_SPACING);

    #[test]
    fn the_arrows_scroll_the_strip_four_pages_within_the_entry() {
        assert_eq!(strip_capacity(TEN_WIDE - 32.0), 10);
        let mut reader = reader_with(16);
        show_chrome(&mut reader);
        assert_eq!(reader.strip_range(10), (0, 10));

        // Pages 1-10 show: the left arrow is disabled, the right one
        // scrolls on to pages 5-14.
        assert_eq!(click_arrow(&reader, TEN_WIDE, false), Vec::<String>::new());
        assert_eq!(
            click_arrow(&reader, TEN_WIDE, true),
            ["ScrollStrip { by: 4, shown: 10 }"]
        );
        let _ = reader.update(Message::ScrollStrip { by: 4, shown: 10 });
        assert_eq!(reader.strip_range(10), (4, 14));
        assert_eq!(reader.current, 0, "scrolling doesn't turn the page");

        // Only two pages are left past the strip: it stops at the last one.
        assert_eq!(
            click_arrow(&reader, TEN_WIDE, true),
            ["ScrollStrip { by: 4, shown: 10 }"]
        );
        let _ = reader.update(Message::ScrollStrip { by: 4, shown: 10 });
        assert_eq!(reader.strip_range(10), (6, 16));
        assert!(
            click_arrow(&reader, TEN_WIDE, true).is_empty(),
            "at the end"
        );

        // And back, stopping at the first.
        assert_eq!(
            click_arrow(&reader, TEN_WIDE, false),
            ["ScrollStrip { by: -4, shown: 10 }"]
        );
        let _ = reader.update(Message::ScrollStrip { by: -4, shown: 10 });
        assert_eq!(
            click_arrow(&reader, TEN_WIDE, false),
            ["ScrollStrip { by: -4, shown: 10 }"]
        );
    }

    /// The middle of the strip in a `width`-wide window.
    fn strip_middle(width: f32) -> iced::Point {
        let y = 600.0 - 12.0 - 17.0 - 12.0 - 4.0 - 12.0 - (CURRENT_THUMB_HEIGHT + 24.0) / 2.0;
        iced::Point::new(width / 2.0, y)
    }

    /// Renders `reader` in a `width`-wide window, plays `events` with the
    /// cursor on the middle of the strip, and returns what was emitted.
    /// `pause` runs between all the events but the last and the last.
    fn gesture(
        reader: &Reader,
        width: f32,
        events: Vec<iced::Event>,
        pause: Duration,
    ) -> Vec<String> {
        let mut ui = iced_test::Simulator::with_size(
            iced::Settings::default(),
            iced::Size::new(width, 600.0),
            reader.view(),
        );
        ui.point_at(strip_middle(width));
        let mut events = events;
        let last = events.pop().expect("a gesture");
        let _ = ui.simulate(events);
        std::thread::sleep(pause);
        let _ = ui.simulate([last]);
        ui.into_messages()
            .map(|message| format!("{message:?}"))
            .collect()
    }

    /// A drag along the strip by `dx`, in steps of 10 pixels, with a mouse
    /// or a finger.
    fn drag(width: f32, dx: f32, finger: bool) -> Vec<iced::Event> {
        use iced::{mouse, touch};
        let from = strip_middle(width);
        let at = |x: f32| iced::Point::new(x, from.y);
        let id = touch::Finger(7);
        let steps = (dx.abs() / 10.0) as usize;
        let mut events = vec![if finger {
            iced::Event::Touch(touch::Event::FingerPressed { id, position: from })
        } else {
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
        }];
        for step in 1..=steps {
            let position = at(from.x + dx.signum() * 10.0 * step as f32);
            events.push(if finger {
                iced::Event::Touch(touch::Event::FingerMoved { id, position })
            } else {
                iced::Event::Mouse(mouse::Event::CursorMoved { position })
            });
        }
        let end = at(from.x + dx.signum() * 10.0 * steps as f32);
        events.push(if finger {
            iced::Event::Touch(touch::Event::FingerLifted { id, position: end })
        } else {
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
        });
        events
    }

    /// How long a drag rests before it's released, so it isn't a flick.
    const REST: Duration = Duration::from_millis(150);

    #[test]
    fn dragging_the_strip_left_scrolls_it_a_page_per_thumbnail_without_clicking() {
        let mut reader = reader_with(30);
        show_chrome(&mut reader);
        let slot = THUMB_WIDTH + STRIP_SPACING;

        for finger in [false, true] {
            let messages = gesture(&reader, TEN_WIDE, drag(TEN_WIDE, -2.5 * slot, finger), REST);
            assert_eq!(
                messages,
                [
                    "ScrollStrip { by: 1, shown: 10 }",
                    "ScrollStrip { by: 1, shown: 10 }"
                ],
                "finger: {finger}"
            );
        }

        // And right, back towards the start.
        let messages = gesture(&reader, TEN_WIDE, drag(TEN_WIDE, 1.5 * slot, true), REST);
        assert_eq!(messages, ["ScrollStrip { by: -1, shown: 10 }"]);
    }

    #[test]
    fn a_flick_throws_the_strip_further() {
        let mut reader = reader_with(30);
        show_chrome(&mut reader);
        let slot = THUMB_WIDTH + STRIP_SPACING;

        // Released at once, still moving fast.
        let messages = gesture(
            &reader,
            TEN_WIDE,
            drag(TEN_WIDE, -1.5 * slot, true),
            Duration::ZERO,
        );
        assert_eq!(
            messages,
            [
                "ScrollStrip { by: 1, shown: 10 }",
                format!("ScrollStrip {{ by: {}, shown: 10 }}", swipe::FLICK_PAGES).as_str()
            ]
        );
    }

    #[test]
    fn a_tap_or_a_wobble_on_the_strip_still_clicks_its_thumbnail() {
        let mut reader = reader_with(30);
        show_chrome(&mut reader);

        let messages = gesture(&reader, TEN_WIDE, drag(TEN_WIDE, 0.0, true), REST);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].starts_with("GoTo("), "{messages:?}");

        // Under the drag threshold.
        let messages = gesture(&reader, TEN_WIDE, drag(TEN_WIDE, -5.0, false), REST);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].starts_with("GoTo("), "{messages:?}");
    }

    #[test]
    fn the_wheel_or_a_touchpad_scrolls_the_strip() {
        use iced::mouse::{Event::WheelScrolled, ScrollDelta};
        let mut reader = reader_with(30);
        show_chrome(&mut reader);
        let wheel = |delta| vec![iced::Event::Mouse(WheelScrolled { delta })];

        // A notch down, or a touchpad swiped left: towards the end.
        let down = wheel(ScrollDelta::Lines { x: 0.0, y: -1.0 });
        assert_eq!(
            gesture(&reader, TEN_WIDE, down, Duration::ZERO),
            ["ScrollStrip { by: 1, shown: 10 }"]
        );
        let left = wheel(ScrollDelta::Pixels { x: -90.0, y: 0.0 });
        assert_eq!(
            gesture(&reader, TEN_WIDE, left, Duration::ZERO),
            ["ScrollStrip { by: 2, shown: 10 }"]
        );
        let up = wheel(ScrollDelta::Lines { x: 0.0, y: 1.0 });
        assert_eq!(
            gesture(&reader, TEN_WIDE, up, Duration::ZERO),
            ["ScrollStrip { by: -1, shown: 10 }"]
        );
    }

    #[test]
    fn a_swipe_past_either_end_stops_there() {
        let mut reader = reader_with(16);
        show_chrome(&mut reader);

        let _ = reader.update(Message::ScrollStrip { by: -3, shown: 10 });
        assert_eq!(reader.strip_range(10), (0, 10));
        let _ = reader.update(Message::ScrollStrip { by: 100, shown: 10 });
        assert_eq!(reader.strip_range(10), (6, 16));
        let _ = reader.update(Message::ScrollStrip { by: 1, shown: 10 });
        assert_eq!(reader.strip_range(10), (6, 16));
    }

    #[test]
    fn an_entry_that_fits_the_strip_shows_no_arrows() {
        // Ten pages, exactly filling the strip: the first and last
        // thumbnails lie where the arrows would be, and get the clicks.
        let mut reader = reader_with(10);
        show_chrome(&mut reader);

        assert_eq!(click_arrow(&reader, TEN_WIDE, false), ["GoTo(0)"]);
        assert_eq!(click_arrow(&reader, TEN_WIDE, true), ["GoTo(9)"]);

        // One more page and they're back, the left one disabled.
        let mut reader = reader_with(11);
        show_chrome(&mut reader);
        assert_eq!(click_arrow(&reader, TEN_WIDE, false), Vec::<String>::new());
    }

    #[test]
    fn a_scrolled_strip_stays_put_for_a_thumbnail_click_but_not_a_page_turn() {
        let mut reader = reader_with(30);
        show_chrome(&mut reader);
        let _ = reader.update(Message::ScrollStrip { by: 12, shown: 10 });

        let _ = reader.update(Message::GoTo(15));
        assert_eq!(reader.strip_range(10), (12, 22));

        let _ = reader.update(Message::Next);
        assert_eq!(reader.strip_range(10), (11, 21), "centred on page 17");
    }

    #[test]
    fn a_strip_scrolled_past_the_end_of_a_short_entry_stays_in_it() {
        let mut reader = reader_with(3);
        let _ = reader.update(Message::ScrollStrip { by: 40, shown: 10 });
        assert_eq!(reader.strip_range(10), (0, 3));
        assert_eq!(reader.strip_range(2), (0, 2), "clamped as it arrived");

        let mut empty = reader_with(0);
        let _ = empty.update(Message::ScrollStrip { by: 4, shown: 10 });
        assert_eq!(empty.strip_range(10), (0, 0));
        assert!(empty.thumbnail_targets().is_empty());
    }

    #[test]
    fn clicking_a_thumbnail_goes_to_its_page() {
        let mut reader = reader_with(5);
        show_chrome(&mut reader);

        let mut ui = iced_test::Simulator::with_size(
            iced::Settings::default(),
            iced::Size::new(900.0, 600.0),
            reader.view(),
        );
        let _ = ui.click("4");
        let messages: Vec<_> = ui
            .into_messages()
            .map(|message| format!("{message:?}"))
            .collect();
        assert_eq!(messages, ["GoTo(3)"]);

        let _ = reader.update(Message::GoTo(3));
        assert_eq!(reader.current, 3);
        assert!(shows(&reader, "Page: 4 of 5"));
    }

    #[test]
    fn thumbnails_load_only_with_the_panel_up_a_few_at_a_time() {
        let mut reader = reader_with(30);
        reader.current = 15;
        assert!(
            reader.load_thumbnails().units() == 0,
            "hidden panel, no loads"
        );

        show_chrome(&mut reader);
        assert_eq!(reader.thumbnails_inflight.len(), THUMB_LOADS);
        assert!(
            reader.thumbnails_inflight.contains(&15),
            "current page first"
        );

        // Each one landing starts the next, nearest the current page first.
        let _ = reader.update(Message::ThumbnailLoaded {
            session: reader.session,
            index: 15,
            handle: Some(fake_handle()),
        });
        assert_eq!(reader.thumbnails_inflight.len(), THUMB_LOADS);
        assert!(reader.thumbnails_inflight.contains(&16));
    }

    #[test]
    fn navigation_on_an_empty_folder_stays_put() {
        let mut reader = reader_with(0);

        let _ = reader.update(Message::Next);
        let _ = reader.update(Message::Last);

        assert_eq!(reader.current, 0);
    }

    #[test]
    fn zoom_clamps_and_resets() {
        let mut reader = reader_with(1);

        for _ in 0..100 {
            let _ = reader.update(Message::ZoomIn);
        }
        assert!(reader.zoom <= MAX_ZOOM);

        let _ = reader.update(Message::ZoomReset);
        assert_eq!(reader.zoom, 1.0);

        for _ in 0..100 {
            let _ = reader.update(Message::ZoomOut);
        }
        assert!(reader.zoom >= MIN_ZOOM);
    }

    #[test]
    fn fill_covers_the_window_and_fit_shows_the_whole_page() {
        let page = Size::new(1000.0, 1500.0);
        let window = Size::new(900.0, 600.0);

        assert_eq!(
            page_size(Fit::Cover, 1.0, 0, page, window),
            Size::new(900.0, 1350.0),
            "as wide as the window, taller than it"
        );
        assert_eq!(
            page_size(Fit::Contain, 1.0, 0, page, window),
            Size::new(400.0, 600.0)
        );
        assert_eq!(page_size(Fit::Original, 2.0, 0, page, window), page * 2.0);
        assert_eq!(
            page_size(Fit::Cover, 1.0, 1, Size::new(600.0, 1200.0), window),
            Size::new(1200.0, 600.0),
            "turned on its side, as tall as the window, wider than it"
        );
    }

    #[test]
    fn picking_a_fit_mode_resets_the_zoom() {
        let mut reader = reader_with(1);
        let _ = reader.update(Message::ZoomIn);

        let _ = reader.update(Message::SetFit(Fit::Cover));
        assert_eq!(reader.fit, Fit::Cover);
        assert_eq!(reader.zoom, 1.0);

        let _ = reader.update(Message::ZoomOut);
        let _ = reader.update(Message::SetFit(Fit::Contain));
        assert_eq!(reader.fit, Fit::Contain);
        assert_eq!(reader.zoom, 1.0);
    }

    #[test]
    fn the_top_bar_selects_fit_or_fill() {
        let mut reader = reader_with(3);
        show_chrome(&mut reader);

        let mut ui = iced_test::Simulator::with_size(
            iced::Settings::default(),
            iced::Size::new(900.0, 600.0),
            reader.view(),
        );
        // The select sits at the right end of the top bar, its menu opening
        // under it: "Fit", then "Fill". (It draws its own text, so the
        // simulator can't find it by label.)
        ui.point_at(iced::Point::new(870.0, 18.0));
        let _ = ui.simulate(iced_test::simulator::click());
        // The menu picks the option the pointer last moved over.
        let fill = iced::Point::new(870.0, 70.0);
        ui.point_at(fill);
        let _ = ui.simulate([iced::Event::Mouse(iced::mouse::Event::CursorMoved {
            position: fill,
        })]);
        let _ = ui.simulate(iced_test::simulator::click());
        let messages: Vec<_> = ui
            .into_messages()
            .map(|message| format!("{message:?}"))
            .collect();
        assert_eq!(messages, ["FitMenu(true)", "SetFit(Cover)"]);

        assert_eq!(
            Fit::CHOICES.map(|fit| fit.to_string()),
            ["Fit", "Fill", "Panels"]
        );
        assert_eq!(Fit::Original.to_string(), "Original");
    }

    #[test]
    fn the_bars_stay_up_while_the_fit_menu_is_open() {
        let mut reader = reader_with(3);
        show_chrome(&mut reader);
        let _ = reader.update(Message::FitMenu(true));

        let _ = reader.update(Message::HideChrome(reader.chrome_shown));
        assert!(reader.chrome.value());

        // Closing it restarts the timer.
        let _ = reader.update(Message::FitMenu(false));
        let _ = reader.update(Message::HideChrome(reader.chrome_shown));
        assert!(!reader.chrome.value());

        // Picking an option closes it too, though the select doesn't say so.
        show_chrome(&mut reader);
        let _ = reader.update(Message::FitMenu(true));
        let _ = reader.update(Message::SetFit(Fit::Cover));
        let _ = reader.update(Message::HideChrome(reader.chrome_shown));
        assert!(!reader.chrome.value());
    }

    #[test]
    fn the_wheel_pans_the_page_only_when_it_can_overflow() {
        use iced::mouse::Event::WheelScrolled;
        let wheel_at = |reader: &Reader, x: f32| {
            let mut ui = iced_test::Simulator::with_size(
                iced::Settings::default(),
                iced::Size::new(900.0, 600.0),
                reader.view(),
            );
            ui.point_at(iced::Point::new(x, 300.0));
            let _ = ui.simulate([iced::Event::Mouse(WheelScrolled {
                delta: ScrollDelta::Lines { x: 0.0, y: -1.0 },
            })]);
            ui.into_messages()
                .map(|message| format!("{message:?}"))
                .collect::<Vec<_>>()
        };

        let mut reader = reader_with(3);
        assert!(wheel_at(&reader, 100.0).is_empty());

        let _ = reader.update(Message::SetFit(Fit::Cover));
        for x in [100.0, 450.0, 800.0] {
            assert_eq!(
                wheel_at(&reader, x),
                ["Pan(Lines { x: 0.0, y: -1.0 })"],
                "at {x}"
            );
        }
    }

    /// A panel at (`x`, `y`), 100 px square.
    fn square(x: u32, y: u32) -> Panel {
        Panel {
            x,
            y,
            width: 100,
            height: 100,
        }
    }

    /// Lands page `index`'s decode, with `panels` found on it.
    fn land(reader: &mut Reader, index: usize, panels: Vec<Panel>) {
        let _ = reader.update(Message::PageLoaded {
            session: reader.session,
            index,
            handle: Some(fake_handle()),
            thumbnail: Some(fake_handle()),
            panels,
        });
    }

    #[test]
    fn panels_mode_steps_through_a_pages_panels_before_turning_it() {
        let mut reader = reader_with(3);
        land(&mut reader, 0, vec![square(0, 0), square(200, 0)]);
        land(
            &mut reader,
            1,
            vec![square(0, 0), square(0, 200), square(200, 200)],
        );
        let _ = reader.update(Message::SetFit(Fit::Panels));
        assert_eq!(reader.panel_position(), Some((0, 2)));

        let _ = reader.update(Message::Next);
        assert_eq!((reader.current, reader.panel_position()), (0, Some((1, 2))));
        let _ = reader.update(Message::Next);
        assert_eq!(
            (reader.current, reader.panel_position()),
            (1, Some((0, 3))),
            "on to the next page's first panel"
        );

        let _ = reader.update(Message::Prev);
        assert_eq!(
            (reader.current, reader.panel_position()),
            (0, Some((1, 2))),
            "back onto the previous page's last panel"
        );
        let _ = reader.update(Message::Prev);
        let _ = reader.update(Message::Prev);
        assert_eq!(
            (reader.current, reader.panel_position()),
            (0, Some((0, 2))),
            "the first panel of the first page stays put"
        );
    }

    #[test]
    fn going_back_onto_a_page_not_decoded_yet_lands_on_its_last_panel() {
        let mut reader = reader_with(3);
        reader.current = 1;
        let _ = reader.update(Message::SetFit(Fit::Panels));
        land(&mut reader, 1, vec![square(0, 0)]);

        let _ = reader.update(Message::Prev);
        assert_eq!(reader.current, 0);
        assert_eq!(reader.panel_position(), None, "the whole page meanwhile");
        land(
            &mut reader,
            0,
            vec![square(0, 0), square(200, 0), square(0, 200)],
        );
        assert_eq!(reader.panel_position(), Some((2, 3)));
    }

    #[test]
    fn the_previous_entry_opens_on_its_last_panel() {
        let mut reader = hosted_on_last_page(3);
        let _ = reader.update(Message::SetFit(Fit::Panels));
        let _ = reader.update(Message::First);
        let _ = reader.update(offer(Direction::Previous, "Volume 4"));
        let _ = reader.update(Message::Prev);
        let _ = reader.update(Message::Prev);
        assert_eq!(reader.opening, Some(Direction::Previous));

        let _ = reader.update(Message::Command(ReaderCommand::OpenSession {
            series: "One Piece".to_string(),
            entry: "Volume 4".to_string(),
            pages: 6,
            kind: Some(EntryKind::Volume),
            dir: Some(PathBuf::from("previous-volume")),
            start_page: 5,
        }));
        land(&mut reader, 5, vec![square(0, 0), square(200, 0)]);
        assert_eq!(reader.panel_position(), Some((1, 2)));
    }

    #[test]
    fn a_page_without_panels_turns_like_a_whole_page() {
        let mut reader = reader_with(3);
        let _ = reader.update(Message::SetFit(Fit::Panels));
        land(&mut reader, 0, Vec::new());

        assert_eq!(reader.panel_position(), None);
        let _ = reader.update(Message::Next);
        assert_eq!(reader.current, 1);
    }

    #[test]
    fn panels_are_only_stepped_through_in_panels_mode() {
        let mut reader = reader_with(2);
        land(&mut reader, 0, vec![square(0, 0), square(200, 0)]);

        assert_eq!(reader.panel_position(), None);
        let _ = reader.update(Message::Next);
        assert_eq!(reader.current, 1);
    }

    #[test]
    fn a_thumbnail_click_opens_its_page_on_the_first_panel() {
        let mut reader = reader_with(3);
        let _ = reader.update(Message::SetFit(Fit::Panels));
        land(&mut reader, 0, vec![square(0, 0), square(200, 0)]);
        land(&mut reader, 2, vec![square(0, 0), square(200, 0)]);
        let _ = reader.update(Message::Next);

        let _ = reader.update(Message::GoTo(2));
        assert_eq!(reader.panel_position(), Some((0, 2)));
    }

    #[test]
    fn the_status_line_counts_panels_in_panels_mode() {
        let mut reader = reader_with(3);
        land(&mut reader, 0, vec![square(0, 0), square(200, 0)]);
        show_chrome(&mut reader);
        assert!(!shows(&reader, "Panel: 1 of 2"));

        let _ = reader.update(Message::SetFit(Fit::Panels));
        let _ = reader.update(Message::Next);
        assert!(shows(&reader, "Panel: 2 of 2"));
        assert!(shows(&reader, "Page: 1 of 3"));
    }

    #[test]
    fn a_panel_is_shown_with_a_margin_within_its_page() {
        // 1.5% of 2000 px: 30 px either side.
        assert_eq!(
            panel_region(square(500, 500), 1000, 2000),
            Rectangle {
                x: 470,
                y: 470,
                width: 160,
                height: 160
            }
        );
        assert_eq!(
            panel_region(square(10, 1900), 1000, 2000),
            Rectangle {
                x: 0,
                y: 1870,
                width: 140,
                height: 130
            },
            "cut off at the page's edges"
        );
    }

    #[test]
    fn rotation_wraps_every_four_quarters() {
        let mut reader = reader_with(1);

        for _ in 0..4 {
            let _ = reader.update(Message::Rotate);
        }

        assert_eq!(reader.rotation_quarters, 0);
    }

    #[test]
    fn list_pages_returns_files_in_filename_order() {
        let dir = std::env::temp_dir().join(format!("komasabi-reader-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Write out of order; the host names pages zero-padded, so lexicographic
        // order is reading order.
        for name in ["00002.img", "00000.img", "00001.img"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }

        let pages = list_pages(&dir).unwrap();
        let names: Vec<_> = pages
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();

        assert_eq!(names, vec!["00000.img", "00001.img", "00002.img"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_evicts_least_recently_used_past_capacity() {
        let mut cache = PageCache::new(2);
        cache.insert(0, fake_handle());
        cache.insert(1, fake_handle());
        cache.insert(2, fake_handle());

        assert!(!cache.contains(0), "oldest page should have been evicted");
        assert!(cache.contains(1));
        assert!(cache.contains(2));
    }

    #[test]
    fn touch_protects_a_page_from_eviction() {
        let mut cache = PageCache::new(2);
        cache.insert(0, fake_handle());
        cache.insert(1, fake_handle());
        cache.touch(0); // 0 is now most-recent, 1 is oldest
        cache.insert(2, fake_handle());

        assert!(cache.contains(0), "touched page should survive");
        assert!(!cache.contains(1), "untouched older page should be evicted");
        assert!(cache.contains(2));
    }

    #[test]
    fn request_skips_out_of_range_cached_and_inflight_pages() {
        let mut reader = reader_with(3);

        assert!(reader.request(5).is_none(), "out of range");

        assert!(reader.request(0).is_some(), "first request dispatches");
        assert!(reader.inflight.contains(&0));
        assert!(reader.request(0).is_none(), "already in flight");

        reader.inflight.remove(&0);
        reader.cache.insert(0, fake_handle());
        assert!(reader.request(0).is_none(), "already cached");
    }

    #[test]
    fn page_loaded_caches_the_handle_and_clears_inflight() {
        let mut reader = reader_with(3);
        reader.inflight.insert(1);

        let _ = reader.update(Message::PageLoaded {
            session: reader.session,
            index: 1,
            handle: Some(fake_handle()),
            thumbnail: Some(fake_handle()),
            panels: Vec::new(),
        });

        assert!(reader.cache.contains(1));
        assert!(!reader.inflight.contains(&1));
        assert!(matches!(reader.thumbnails.get(&1), Some(Some(_))));
    }

    #[test]
    fn page_loaded_failure_clears_inflight_without_caching() {
        let mut reader = reader_with(3);
        reader.inflight.insert(1);

        let _ = reader.update(Message::PageLoaded {
            session: reader.session,
            index: 1,
            handle: None,
            thumbnail: None,
            panels: Vec::new(),
        });

        assert!(!reader.cache.contains(1));
        assert!(!reader.inflight.contains(&1));
    }

    #[test]
    fn request_skips_pages_not_yet_on_disk() {
        let mut reader = reader_with(3);
        reader.ready.remove(&1); // host hasn't downloaded page 1 yet

        assert!(reader.request(1).is_none(), "not on disk yet");
        assert!(!reader.inflight.contains(&1));
        assert!(reader.request(2).is_some(), "a ready page still dispatches");
    }

    #[test]
    fn open_session_sizes_the_session_and_sets_metadata() {
        let mut reader = hosted_reader();
        reader.start_page = 2;
        assert!(reader.awaiting_session);

        let _ = reader.update(Message::Command(ReaderCommand::OpenSession {
            series: "One Piece".to_string(),
            entry: "Volume 5".to_string(),
            pages: 5,
            kind: None,
            dir: None,
            start_page: 0,
        }));

        assert_eq!(reader.pages.len(), 5);
        assert_eq!(reader.series.as_deref(), Some("One Piece"));
        assert_eq!(reader.entry.as_deref(), Some("Volume 5"));
        assert_eq!(reader.current, 2, "opens on the clamped start page");
        assert!(!reader.awaiting_session);
    }

    /// A hosted reader with an open `pages`-page session of a volume, sitting
    /// on its last page.
    fn hosted_on_last_page(pages: usize) -> Reader {
        let mut reader = hosted_reader();
        let _ = reader.update(Message::Command(ReaderCommand::OpenSession {
            series: "One Piece".to_string(),
            entry: "Volume 5".to_string(),
            pages,
            kind: Some(EntryKind::Volume),
            dir: None,
            start_page: 0,
        }));
        let _ = reader.update(Message::Last);
        reader
    }

    /// Renders `reader` and reports whether `label` is on screen.
    fn shows(reader: &Reader, label: &str) -> bool {
        let mut ui = iced_test::Simulator::with_size(
            iced::Settings::default(),
            iced::Size::new(900.0, 600.0),
            reader.view(),
        );
        ui.find(label).is_ok()
    }

    fn offer(direction: Direction, label: &str) -> Message {
        Message::Command(ReaderCommand::Adjacent {
            direction,
            entry: Some(AdjacentEntry {
                label: label.to_string(),
                kind: EntryKind::Volume,
                cover: None,
            }),
        })
    }

    #[test]
    fn turning_past_the_last_page_pops_up_the_next_entry() {
        let mut reader = hosted_on_last_page(3);
        assert!(reader.popup().is_none(), "no popup just for being there");

        let _ = reader.update(Message::Next);
        assert_eq!(reader.current, 2);
        assert!(shows(&reader, "This volume ended"));
        assert!(shows(&reader, "Looking for what's next…"));

        let _ = reader.update(offer(Direction::Next, "Volume 6"));
        assert!(shows(&reader, "This volume ended, next one:"));
        assert!(shows(&reader, "Volume 6"));
    }

    #[test]
    fn the_popup_says_when_there_is_no_next_entry() {
        let mut reader = hosted_on_last_page(3);
        let _ = reader.update(Message::Command(ReaderCommand::Adjacent {
            direction: Direction::Next,
            entry: None,
        }));
        let _ = reader.update(Message::Next);

        assert!(shows(
            &reader,
            "This volume ended, there is no next volume."
        ));
    }

    #[test]
    fn turning_back_past_the_first_page_pops_up_the_previous_entry() {
        let mut reader = hosted_on_last_page(3);
        let _ = reader.update(Message::First);
        let _ = reader.update(offer(Direction::Previous, "Volume 4"));

        let _ = reader.update(Message::Prev);
        assert_eq!(reader.popup, Some(Direction::Previous));
        assert!(shows(&reader, "This volume starts here, previous one:"));
        assert!(shows(&reader, "Volume 4"));

        let _ = reader.update(Message::Command(ReaderCommand::Adjacent {
            direction: Direction::Previous,
            entry: None,
        }));
        assert!(shows(
            &reader,
            "This is the first volume, there is no previous volume."
        ));
    }

    #[test]
    fn a_turn_the_other_way_or_escape_closes_the_popup() {
        let mut reader = hosted_on_last_page(3);
        let _ = reader.update(Message::Next);
        let _ = reader.update(Message::Prev);
        assert_eq!(reader.popup, None);
        assert_eq!(reader.current, 2, "closing the popup doesn't turn the page");

        let _ = reader.update(Message::Next);
        let _ = reader.update(Message::DismissPopup);
        assert_eq!(reader.popup, None);
    }

    #[test]
    fn a_click_on_the_backdrop_closes_the_popup_but_one_on_the_cover_opens_it() {
        let mut reader = hosted_on_last_page(3);
        let _ = reader.update(offer(Direction::Next, "Volume 6"));
        let _ = reader.update(Message::Next);

        let mut ui = iced_test::Simulator::with_size(
            iced::Settings::default(),
            iced::Size::new(900.0, 600.0),
            reader.view(),
        );
        // The backdrop, over the "next page" zone.
        ui.point_at(iced::Point::new(880.0, 300.0));
        let _ = ui.simulate(iced_test::simulator::click());
        let _ = ui.click("Volume 6");
        let messages: Vec<_> = ui
            .into_messages()
            .map(|message| format!("{message:?}"))
            .collect();
        assert_eq!(messages, ["DismissPopup"], "the label isn't the button");

        // The middle of the window is the cover.
        let mut ui = iced_test::Simulator::with_size(
            iced::Settings::default(),
            iced::Size::new(900.0, 600.0),
            reader.view(),
        );
        ui.point_at(iced::Point::new(450.0, 300.0));
        let _ = ui.simulate(iced_test::simulator::click());
        let messages: Vec<_> = ui
            .into_messages()
            .map(|message| format!("{message:?}"))
            .collect();
        assert_eq!(messages, ["OpenAdjacent"]);
    }

    #[test]
    fn standalone_reader_has_no_popup_at_either_end() {
        let mut reader = reader_with(2);
        let _ = reader.update(Message::Prev);
        assert_eq!(reader.popup, None);
        let _ = reader.update(Message::Last);
        let _ = reader.update(Message::Next);
        assert_eq!(reader.popup, None);
    }

    #[test]
    fn a_second_turn_opens_only_an_offered_entry() {
        let mut reader = hosted_on_last_page(3);
        let _ = reader.update(Message::Next);
        let _ = reader.update(Message::Next);
        assert_eq!(reader.opening, None, "nothing offered yet");

        let _ = reader.update(offer(Direction::Next, "Volume 6"));
        let _ = reader.update(Message::Next);
        assert_eq!(reader.opening, Some(Direction::Next));

        let _ = reader.update(Message::Prev);
        assert_eq!(reader.current, 2, "no page turns while the next one opens");
        assert_eq!(reader.popup, Some(Direction::Next), "and the popup stays");
        assert!(shows(&reader, "Opening Volume 6…"));

        // The host couldn't open it, and offers it again.
        let _ = reader.update(offer(Direction::Next, "Volume 6"));
        assert_eq!(reader.opening, None);
    }

    #[test]
    fn a_previous_entry_opens_on_its_last_page() {
        let mut reader = hosted_on_last_page(3);
        let _ = reader.update(Message::Command(ReaderCommand::OpenSession {
            series: "One Piece".to_string(),
            entry: "Volume 4".to_string(),
            pages: 6,
            kind: Some(EntryKind::Volume),
            dir: Some(PathBuf::from("previous-volume")),
            start_page: 5,
        }));
        assert_eq!(reader.current, 5);
        assert_eq!(reader.popup, None);
    }

    #[test]
    fn a_new_session_switches_folder_and_starts_over() {
        let mut reader = hosted_on_last_page(3);
        reader.ready.insert(2);
        reader.cache.insert(2, fake_handle());
        let old_session = reader.session;

        let _ = reader.update(Message::Command(ReaderCommand::OpenSession {
            series: "One Piece".to_string(),
            entry: "Volume 6".to_string(),
            pages: 4,
            kind: Some(EntryKind::Volume),
            dir: Some(PathBuf::from("next-volume")),
            start_page: 0,
        }));

        assert_eq!(reader.dir, PathBuf::from("next-volume"));
        assert_eq!(reader.pages[0], PathBuf::from("next-volume/00000.img"));
        assert_eq!(reader.current, 0);
        assert_eq!(reader.entry.as_deref(), Some("Volume 6"));
        assert!(reader.ready.is_empty());
        assert!(!reader.cache.contains(2));
        assert_eq!(reader.next, Adjacent::Unknown);
        assert_eq!(reader.previous, Adjacent::Unknown);

        // A load of the previous entry's page that lands now is dropped.
        let _ = reader.update(Message::PageLoaded {
            session: old_session,
            index: 1,
            handle: Some(fake_handle()),
            thumbnail: Some(fake_handle()),
            panels: Vec::new(),
        });
        assert!(!reader.cache.contains(1));
        assert!(!reader.thumbnails.contains_key(&1));
    }

    #[test]
    fn page_ready_marks_the_page_and_makes_it_loadable() {
        let mut reader = hosted_reader();
        let _ = reader.update(Message::Command(ReaderCommand::OpenSession {
            series: "S".to_string(),
            entry: "E".to_string(),
            pages: 5,
            kind: None,
            dir: None,
            start_page: 0,
        }));
        // Nothing is on disk yet, so the opening page can't load.
        assert!(reader.ready.is_empty());
        assert!(!reader.inflight.contains(&0));

        let _ = reader.update(Message::Command(ReaderCommand::PageReady { index: 0 }));

        assert!(reader.ready.contains(&0));
        // Page 0 is the current page (wanted), so its load was dispatched.
        assert!(reader.inflight.contains(&0));
    }
}
