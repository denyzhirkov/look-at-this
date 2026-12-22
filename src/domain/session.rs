//! Use cases: what an agent can ask for, checked against the access policy.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::domain::controls::number;
use crate::domain::policy::{Access, AccessPolicy, normalize};
use crate::domain::redact::{HIDDEN_TITLE, Hidden, NoImage, hides_anything, inset_region, redact};
use crate::domain::snapshot::{Filter, RefError, Shown, Snapshot, one_line};
use crate::domain::viewport::{Viewport, clamp_to_window, intersect, is_thumbnail};
use crate::domain::visibility::{Level, Visibility};
use crate::ports::{
    Activity, DragUndo, ElementHandle, HiddenActionConsent, Input, Overlay, Pause, Rect, ScreenCapture, UiActions, UiTree,
    WindowInfo, WindowSource,
};

/// Upper bound on accessibility elements read per observe.
const MAX_TREE_NODES: usize = 1500;
/// A zoomed screenshot may use the display's full Retina resolution.
const ZOOM_MAX_SCALE: f64 = 2.0;

#[derive(Debug, PartialEq)]
pub enum Shot {
    None,
    Window,
    /// Only the element named by `reference`, magnified.
    Region,
}

pub struct ObserveRequest {
    pub window_id: u32,
    pub screenshot: Shot,
    pub tree: bool,
    pub reference: Option<String>,
    pub max_edge: u32,
    /// Which elements of the tree are printed; all of them can still be referred to.
    pub filter: Filter,
}

pub struct WaitRequest {
    pub window_id: u32,
    /// What to wait for: it must name something (find or role).
    pub filter: Filter,
    /// Wait until nothing matches instead of until something does.
    pub gone: bool,
    /// Image size for coordinates when this window has not been observed yet.
    pub max_edge: u32,
}

pub struct Observation {
    pub text: String,
    pub png: Option<Vec<u8>>,
}

pub struct ListedWindow {
    pub window: WindowInfo,
    /// The window's app is the frontmost app.
    pub frontmost: bool,
    /// Only a Stage Manager thumbnail of the window is on screen.
    pub thumbnail: bool,
}

#[derive(Debug, PartialEq)]
pub enum Error {
    WindowNotFound(u32),
    NotAllowed(String),
    /// The app has no bundle id, so it cannot be allowlisted at all.
    Unidentified(String),
    Forbidden(String),
    NothingRequested,
    RefRequired,
    StaleRef(String),
    BadRef(String),
    RefNotVisible(String),
    Obscured(String),
    Thumbnail,
    OffScreen(u32),
    NeedsRealInput,
    Covered,
    DoubleClickCovered,
    NoView,
    PointOutside,
    BadKeys(String),
    Paused,
    NothingToWaitFor,
    /// What was waited for, whether it was to disappear, and for how long.
    WaitTimedOut { filter: String, gone: bool, waited_ms: u128 },
    WaitCancelled,
    /// set_value does not work on this element; `why` says what to use instead.
    NotSettable { reference: String, role: String, why: &'static str },
    Disabled(String),
    /// The value does not fit the control; `accepted` says what does.
    BadValue { reference: String, accepted: &'static str },
    OutOfRange { reference: String, value: f64, min: Option<f64>, max: Option<f64> },
    /// The pop-up has no such option, or it is disabled; the menu was closed again.
    NoSuchOption { reference: String, value: String, options: Vec<String>, disabled: bool },
    /// A menu path with an empty title in it.
    BadMenuPath,
    /// The menu at `menu` (empty: the menu bar) has no item `title`;
    /// `available` lists the titles it has.
    NoMenuItem { menu: String, title: String, available: Vec<String> },
    AmbiguousMenuItem { menu: String, title: String },
    /// The Apple menu, or else the Services menu or an item of it, named by `title`.
    ForbiddenMenu { title: String, apple: bool },
    /// An empty submenu of the application menu, which may be the Services
    /// menu before the app fills it.
    UnloadedMenu(String),
    /// The item at this path has no submenu for the rest of the path.
    NoSubmenu(String),
    MenuItemDisabled(String),
    NotMainWindow(u32),
    /// An item at this path moved or was renamed after it was found.
    MenuChanged(String),
    /// A drag end given as neither a ref nor a pixel, or as a mix; names the end.
    BadDragEnd(&'static str),
    /// This end of a drag is outside the window.
    DragOutside(&'static str),
    DragSamePoint,
    /// Something covered the start point of a drag, so nothing was pressed.
    DragNotStarted,
    /// Part of the drag's path is on no display, so nothing was pressed.
    DragOffDisplay,
    /// The drag was cancelled instead of dropped: why, and where the button
    /// was released instead.
    DragCancelled { why: &'static str, undo: DragUndo },
    /// The user hides the window's title and its title bar could not be
    /// found, so no image of the window may be shown.
    TitleBarUnknown,
    /// The user lets the agent see only the page content of the app, and
    /// other parts of the window are drawn over the page, so no image of the
    /// window may be shown.
    PageCovered,
    /// The user lets the agent see only the page content of the app, and the
    /// window shows none.
    NoContent,
    /// The user's insets leave less than a point of the window.
    NothingVisible,
    /// The user hides the part of the window to act on, and did not allow
    /// agents to act on hidden parts of the app in this session.
    HiddenActionRefused,
    /// The request was cancelled before anything was done.
    Cancelled,
    System(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WindowNotFound(id) => {
                write!(f, "window {id} is not open; call list_windows for current ids")
            }
            Self::NotAllowed(app) => write!(
                f,
                "{app} is not on the allowlist. Ask the user to allow it by running \
                 `look-at-this allow {app}` themselves; do not run it for them"
            ),
            Self::Unidentified(app) => write!(
                f,
                "{app} has no bundle id, so it cannot be allowed, seen or controlled"
            ),
            Self::Forbidden(app) => write!(f, "{app} can never be seen or controlled"),
            Self::NothingRequested => write!(f, "nothing to return: enable `tree` or `screenshot`"),
            Self::RefRequired => write!(f, "screenshot \"region\" needs `ref`, an element like e12"),
            Self::StaleRef(r) => write!(
                f,
                "{r} is not from the latest observe of this window; call observe again"
            ),
            Self::BadRef(r) => write!(f, "{r} is not an element ref; refs look like e12"),
            Self::RefNotVisible(r) => write!(
                f,
                "{r} has no visible area inside the window; scroll it into view and observe again"
            ),
            Self::Thumbnail => write!(
                f,
                "this window is only a Stage Manager thumbnail because its app is in the \
                 background, so it cannot be observed. Call activate with this window_id to \
                 bring it to the front, then observe again"
            ),
            Self::OffScreen(id) => write!(
                f,
                "window {id} is not on screen: it is minimised, its app is hidden, or it is on \
                 another Space. Call activate with this window_id to bring it to the front, then \
                 try again"
            ),
            Self::NeedsRealInput => write!(
                f,
                "this cannot be done through accessibility alone. Retry with mode \"auto\" to \
                 allow real pointer and keyboard input; the app is then brought to the front"
            ),
            Self::Obscured(r) => write!(
                f,
                "{r} is not what is shown at its position right now: it is scrolled out of view \
                 or something in the window covers it. Scroll it into view and observe again, \
                 or use x,y from a fresh screenshot"
            ),
            Self::Covered => write!(
                f,
                "another window, a menu or a system overlay covers that point, so real input \
                 would hit the wrong target. If it is a menu or popover of this app, press_key \
                 escape closes it; otherwise ask the user to uncover the window"
            ),
            Self::DoubleClickCovered => write!(
                f,
                "the double click was stopped because something came to cover that point. Its \
                 first click may already have landed: observe before trying again"
            ),
            Self::NoView => write!(
                f,
                "x,y are pixels of the window screenshot, so they need a prior observe of this \
                 window; call observe first, or pass `ref`"
            ),
            Self::PointOutside => write!(f, "x,y are outside the window image"),
            Self::BadKeys(message) => write!(f, "{message}"),
            Self::Paused => write!(
                f,
                "the user has paused agent input with the emergency stop (ctrl+option+cmd+escape). \
                 Do not retry: tell the user, and continue only after they resume it"
            ),
            Self::NothingToWaitFor => write!(f, "wait_for needs `find` or `role` to know what to wait for"),
            Self::WaitTimedOut { filter, gone: true, waited_ms } => write!(
                f,
                "after {waited_ms} ms an element matching {filter} is still there. Refs from \
                 earlier observes no longer work: call observe to see the current state"
            ),
            Self::WaitTimedOut { filter, gone: false, waited_ms } => write!(
                f,
                "after {waited_ms} ms there is still no element matching {filter}. Refs from \
                 earlier observes no longer work: call observe to see the current state"
            ),
            Self::WaitCancelled => write!(f, "the wait was cancelled. Call observe to see the current state"),
            Self::NotSettable { reference, role, why } => {
                write!(f, "{reference} ({role}) cannot be set with set_value: {why}")
            }
            Self::Disabled(r) => write!(f, "{r} is disabled, so it cannot be changed now"),
            Self::BadValue { reference, accepted } => write!(f, "{reference} accepts {accepted}"),
            Self::OutOfRange { reference, value, min, max } => {
                write!(f, "{value} is outside the range of {reference}:")?;
                match (min, max) {
                    (Some(min), Some(max)) => write!(f, " {} to {}", number(*min), number(*max)),
                    (Some(min), None) => write!(f, " at least {}", number(*min)),
                    (None, Some(max)) => write!(f, " at most {}", number(*max)),
                    (None, None) => Ok(()),
                }
            }
            Self::NoSuchOption { reference, value, options, disabled } => {
                match disabled {
                    true => write!(f, "option \"{value}\" of {reference} is disabled")?,
                    false => write!(f, "{reference} has no option \"{value}\"")?,
                }
                let options: Vec<String> = options.iter().map(|o| format!("\"{o}\"")).collect();
                write!(f, "; its menu was closed again. Options: {}", options.join(", "))
            }
            Self::BadMenuPath => write!(
                f,
                "a menu path is titles joined by \">\", such as \"Format > Font > Bold\", with none empty"
            ),
            Self::NoMenuItem { menu, title, available } => {
                match menu.is_empty() {
                    true => write!(f, "the menu bar has no menu \"{title}\". Menus: ")?,
                    false => write!(f, "{menu} has no item \"{title}\". Items: ")?,
                }
                match available.is_empty() {
                    true => write!(
                        f,
                        "none; the app may fill this menu only when it is opened on screen, which \
                         this tool does not do"
                    ),
                    false => {
                        let available: Vec<String> = available.iter().map(|t| format!("\"{t}\"")).collect();
                        write!(f, "{}", available.join(", "))
                    }
                }
            }
            Self::AmbiguousMenuItem { menu, title } => {
                let menu = if menu.is_empty() { "the menu bar" } else { menu };
                write!(
                    f,
                    "\"{title}\" matches several items of {menu}; give the title exactly as listed \
                     (items titled exactly alike cannot be told apart)"
                )
            }
            Self::ForbiddenMenu { title, apple: true } => write!(
                f,
                "\"{title}\" is the Apple menu, which can never be listed or pressed: it reaches \
                 System Settings, other apps, logout and shutdown"
            ),
            Self::ForbiddenMenu { title, apple: false } => write!(
                f,
                "\"{title}\" is the Services menu or part of it, which can never be listed or \
                 pressed: it hands content to other apps and opens System Settings"
            ),
            Self::UnloadedMenu(path) => write!(
                f,
                "{path} is empty or not filled yet. An empty submenu of the application menu is \
                 never listed or walked through: it may be the Services menu before the app fills it"
            ),
            Self::NoSubmenu(path) => write!(f, "{path} has no submenu, so nothing can follow it in the path"),
            Self::MenuItemDisabled(path) => write!(f, "{path} is disabled, so it cannot be pressed now"),
            Self::NotMainWindow(id) => write!(
                f,
                "window {id} is not its app's main window, and the menu bar acts on the main window. \
                 Call activate with this window_id first, then try again"
            ),
            Self::MenuChanged(path) => write!(
                f,
                "the menu changed while it was being read: {path} is no longer where it was, so \
                 nothing was pressed. Call menu again to see it as it is now"
            ),
            Self::BadDragEnd(end) => write!(
                f,
                "give the drag's `{end}` point as `{end}_ref`, or as both `{end}_x` and `{end}_y`, not a mix"
            ),
            Self::DragOutside(end) => write!(
                f,
                "the drag's `{end}` point is outside the window, so nothing was pressed; both ends \
                 must lie inside it. Observe again for current positions"
            ),
            Self::DragSamePoint => write!(f, "the drag starts and ends at the same point; use click instead"),
            Self::DragNotStarted => write!(
                f,
                "another window, a menu or a system overlay covers the drag's start point, so \
                 nothing was pressed. If it is a menu or popover of this app, press_key escape \
                 closes it; otherwise ask the user to uncover the window"
            ),
            Self::DragOffDisplay => write!(
                f,
                "part of the drag's path is not on any display (the window reaches past the screen), \
                 so nothing was pressed. Use points on the visible part of the window"
            ),
            Self::DragCancelled { why, undo: DragUndo::AtStart } => write!(
                f,
                "the drag was cancelled because {why}: the pointer went back and released the button \
                 at the start point. That is not always a clean undo (a text selection becomes a \
                 caret at the start; a drawing app may keep the stroke), so observe before trying again"
            ),
            Self::DragCancelled { why, undo: DragUndo::OnPath } => write!(
                f,
                "the drag was cancelled because {why}, and the way back to its start was covered: the \
                 button was released on the way back, at the last point before the cover, where the \
                 window was still on top, so whatever was dragged was dropped there. Observe before \
                 trying again"
            ),
            Self::DragCancelled { why, undo: DragUndo::Escaped } => write!(
                f,
                "the drag was cancelled because {why}, and the pointer could not go back over the window \
                 to a safe point: Escape was sent to the app to cancel any drag-and-drop, then the \
                 button was released where the pointer was, possibly over what covers the window. \
                 The app may also have acted on that Escape (closed a sheet or popover, reverted an \
                 edit). Tell the user, who should check that nothing landed there, and observe \
                 before trying again"
            ),
            Self::TitleBarUnknown => write!(
                f,
                "the user hides this window's title, and its title bar could not be located, so no \
                 screenshot of this window can be taken. Observe with screenshot \"none\" for the \
                 element tree. The user can make screenshots possible by setting a `top` inset for \
                 this app in the config; do not try to work around this"
            ),
            Self::PageCovered => write!(
                f,
                "the user allows only the page content of this app to be seen, and other parts of \
                 this window are drawn over the page, so no screenshot of this window can be taken. \
                 Observe with screenshot \"none\" for the element tree; do not try to work around this"
            ),
            Self::NoContent => write!(
                f,
                "the user allows only the page content of this app to be seen, and none was found in \
                 this window (an empty tab, or the page is still loading), so nothing of it is shown. \
                 Observe again later; do not try to work around this"
            ),
            Self::NothingVisible => write!(
                f,
                "the user hides all of this window but a strip too thin to show, so nothing of it \
                 can be seen"
            ),
            Self::HiddenActionRefused => write!(
                f,
                "the user hides this part of the window and did not allow agents to act on hidden \
                 parts of this app in this session, so nothing was done; do not try to work around this"
            ),
            Self::Cancelled => write!(
                f,
                "the request was cancelled before anything was done; an answer the user gave about \
                 hidden parts meanwhile is kept for the next attempt"
            ),
            Self::System(message) => write!(f, "{message}"),
        }
    }
}

/// Everything the session needs from the operating system.
pub struct Ports {
    pub windows: Arc<dyn WindowSource>,
    pub capture: Arc<dyn ScreenCapture>,
    pub tree: Arc<dyn UiTree>,
    pub actions: Arc<dyn UiActions>,
    pub input: Arc<dyn Input>,
    pub overlay: Arc<dyn Overlay>,
    pub pause: Arc<dyn Pause>,
    pub consent: Arc<dyn HiddenActionConsent>,
}

pub struct Session {
    pub(super) ports: Ports,
    pub(super) state: Mutex<State>,
    /// The user's answers to whether agents may act on hidden parts of an
    /// app, by normalised bundle id, with the visibility each was given
    /// under, for as long as the server runs. Locked only briefly.
    hidden_actions: Mutex<HashMap<String, (Visibility, bool)>>,
    /// Held while a dialog asking for such an answer is open (up to two
    /// minutes): one dialog at a time, and a call for the same app that
    /// waited here finds the answer given meanwhile instead of asking again.
    asking: Mutex<()>,
}

pub(super) struct State {
    snapshot: Option<Snapshot>,
    next_element_id: u64,
    /// The window, scale and visibility of the latest whole-window observe:
    /// the pixel space in which the agent gives x,y.
    pub(super) view: Option<(u32, Viewport, Visibility)>,
    /// By window id: the process, the visibility and the visible region
    /// (window-relative) of the latest read of each window's tree. Only for
    /// the glow, which outlines it; unlike the snapshot it outlives later
    /// reads of this and other windows.
    read_regions: HashMap<u32, (i32, Visibility, Rect)>,
}

impl Session {
    /// `first_element_id` should differ between server runs, so that a ref an
    /// agent kept from a previous run is unlikely to name a new element.
    pub fn new(ports: Ports, first_element_id: u64) -> Self {
        let state = State { snapshot: None, next_element_id: first_element_id, view: None, read_regions: HashMap::new() };
        Self { ports, state: Mutex::new(state), hidden_actions: Mutex::new(HashMap::new()), asking: Mutex::new(()) }
    }

    /// Whether the user's emergency stop is on.
    pub fn input_paused(&self) -> bool {
        self.ports.pause.is_paused()
    }

    /// Windows of allowed apps only.
    pub fn list_windows(&self, policy: &AccessPolicy) -> Result<Vec<ListedWindow>, Error> {
        let windows = self.ports.windows.windows().map_err(Error::System)?;
        let front = self.ports.windows.frontmost_pid();
        // Apps that did not answer: each request waits for a timeout, so one
        // hung app is asked once, not once per window.
        let mut unanswered = Vec::new();
        let listed = windows
            .into_iter()
            // Filtered first: reading a window's real frame talks to its app,
            // and apps that are not allowed are never talked to. An app
            // without a bundle id cannot be allowlisted, so it never is.
            .filter_map(|mut window| {
                let visibility = window
                    .bundle_id
                    .as_deref()
                    .filter(|id| policy.check(id) == Access::Allowed)
                    .map(|id| policy.visibility(id))?;
                hide_title(&mut window, visibility);
                Some(window)
            })
            .map(|window| {
                // Unknown counts as not a thumbnail: listing must not fail
                // because one app does not answer accessibility requests.
                let mut thumbnail = false;
                if window.on_screen && !unanswered.contains(&window.pid) {
                    match self.ports.tree.window_frame(window.pid, window.id) {
                        Ok(actual) => thumbnail = actual.is_some_and(|actual| is_thumbnail(window.frame, actual)),
                        Err(_) => unanswered.push(window.pid),
                    }
                }
                ListedWindow { frontmost: front == Some(window.pid), window, thumbnail }
            })
            .collect();
        Ok(listed)
    }

    pub fn observe(&self, policy: &AccessPolicy, request: ObserveRequest) -> Result<Observation, Error> {
        let seen = self.allowed(policy, request.window_id)?;
        let lit = self.glow_seen(policy, &seen);
        if request.screenshot == Shot::Region {
            return self.zoom(&seen, &request);
        }
        if !request.tree && request.screenshot == Shot::None {
            return Err(Error::NothingRequested);
        }

        let window = &seen.window;
        let fit = |region| Viewport::fit(region, 1.0, request.max_edge);
        // Below the full level the visible region is known only from the
        // tree, so a screenshot alone still reads it, without keeping it.
        let (viewport, no_image, mut tree) = if request.tree || seen.visibility.level != Level::Full {
            let read = self.read_tree(&seen, &request.filter, fit, |_| request.tree)?;
            (read.viewport, read.no_image, read.text.unwrap_or_default())
        } else {
            let (width, height) = (window.frame.width, window.frame.height);
            let region = inset_region(width, height, seen.visibility.insets).ok_or(Error::NothingVisible)?;
            (fit(region), None, String::new())
        };
        self.glow_read(policy, &seen, lit, viewport.region);

        let png = match (request.screenshot, no_image) {
            // The tree is still worth having, and is already the snapshot.
            (Shot::Window, Some(why)) if request.tree => {
                tree.push_str(&format!("no screenshot: {}\n", no_image_reason(why)));
                None
            }
            (Shot::Window, Some(why)) => return Err(no_image_error(why)),
            (Shot::Window, None) => {
                let (width, height) = viewport.image_size();
                Some(
                    self.ports
                        .capture
                        .capture(window.id, window.pid, viewport.region, width, height)
                        .map_err(Error::System)?,
                )
            }
            _ => None,
        };
        // Only a successful observe defines the pixel space for x,y.
        self.state.lock().unwrap().view = Some((window.id, viewport, seen.visibility));
        Ok(Observation { text: header(window, &viewport, seen.visibility) + &tree, png })
    }

    /// Polls the window's tree every `poll` until something matches the
    /// filter (or, with `gone`, nothing does), and returns what a tree-only
    /// observe with that filter would. Gives up after `timeout`, and stops
    /// before the next poll once `cancelled` says so.
    pub fn wait_for(
        &self,
        policy: &AccessPolicy,
        request: WaitRequest,
        timeout: Duration,
        poll: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String, Error> {
        if !request.filter.names_something() {
            return Err(Error::NothingToWaitFor);
        }
        let deadline = Instant::now() + timeout;
        // Whether the latest poll found no page content: nothing can be
        // found, or confirmed gone, until there is some.
        let mut no_content;
        loop {
            if cancelled() {
                return Err(Error::WaitCancelled);
            }
            // Checked on every poll: the window can close or go off screen meanwhile.
            let seen = self.allowed(policy, request.window_id)?;
            let window = &seen.window;
            // On every poll, so the glow lasts as long as the wait.
            let lit = self.glow_seen(policy, &seen);
            // The scale of the agent's last screenshot of this window, so its
            // x,y keep pointing at the same places, over what is visible now.
            let view = self.state.lock().unwrap().view;
            let viewport = |region| match view {
                Some((id, before, _)) if id == window.id => Viewport { region, scale: before.scale },
                _ => Viewport::fit(region, 1.0, request.max_edge),
            };
            let done = |matches: usize| (matches > 0) != request.gone;
            let read = match self.read_tree(&seen, &request.filter, viewport, done) {
                // A page still loading; the read has dropped the snapshot.
                Err(Error::NoContent) => None,
                read => Some(read?),
            };
            no_content = read.is_none();
            if let Some(read) = &read {
                self.glow_read(policy, &seen, lit, read.viewport.region);
            }
            if let Some(TreeRead { viewport, text: Some(tree), .. }) = read {
                self.state.lock().unwrap().view = Some((window.id, viewport, seen.visibility));
                return Ok(header(window, &viewport, seen.visibility) + &tree);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() && no_content {
                return Err(Error::NoContent);
            }
            if left.is_zero() {
                return Err(Error::WaitTimedOut {
                    filter: request.filter.to_string(),
                    gone: request.gone,
                    waited_ms: timeout.as_millis(),
                });
            }
            thread::sleep(poll.min(left));
        }
    }

    /// Reads the window's element tree, less what the user hides, and fits
    /// `viewport` to the visible region. When `accept` approves the number of
    /// elements `filter` matches, the tree becomes the snapshot refs resolve
    /// against and is returned rendered through `filter`; otherwise no refs
    /// work until the next successful read.
    fn read_tree(
        &self,
        seen: &Seen,
        filter: &Filter,
        viewport: impl FnOnce(Rect) -> Viewport,
        accept: impl FnOnce(usize) -> bool,
    ) -> Result<TreeRead, Error> {
        let window = &seen.window;
        let tree = self
            .ports
            .tree
            .tree(window.pid, window.id, MAX_TREE_NODES)
            .map_err(Error::System)?;
        // Numbered and stored under one lock, so two reads never issue the same ids.
        let mut state = self.state.lock().unwrap();
        // Reading a tree retires the handles of the previous one, so its refs
        // must fail here rather than after an action has begun.
        state.snapshot = None;
        if tree.root.frame.is_some_and(|actual| is_thumbnail(window.frame, actual)) {
            return Err(Error::Thumbnail);
        }
        let redacted = redact(tree.root, window.frame, &seen.title, seen.visibility).map_err(|hidden| match hidden {
            Hidden::NoContent => Error::NoContent,
            Hidden::TooSmall => Error::NothingVisible,
        })?;
        state.read_regions.insert(window.id, (window.pid, seen.visibility, redacted.region));
        let viewport = viewport(redacted.region);
        let read = TreeRead { viewport, no_image: redacted.no_image, text: None };
        let origin = (window.frame.x, window.frame.y);
        let shown = Shown { visibility: seen.visibility, region: redacted.no_image.map_or(Ok(redacted.region), Err) };
        let snapshot = Snapshot::build(window.id, window.pid, origin, redacted.root, state.next_element_id, shown);
        if !accept(snapshot.elements.iter().filter(|e| filter.matches(e)).count()) {
            return Ok(read);
        }
        state.next_element_id += snapshot.elements.len() as u64;
        let mut text = snapshot.render(&viewport, filter);
        if tree.truncated {
            text.push_str("(tree incomplete: some elements were skipped because of the size or time limit, or could not be read)\n");
        }
        state.snapshot = Some(snapshot);
        Ok(TreeRead { text: Some(text), ..read })
    }

    /// A magnified screenshot of one element, cut to what the user lets the
    /// agent see. Leaves the snapshot untouched.
    fn zoom(&self, seen: &Seen, request: &ObserveRequest) -> Result<Observation, Error> {
        let window = &seen.window;
        let reference = request.reference.as_deref().ok_or(Error::RefRequired)?;
        // Where the element is now, not where it was when observed.
        let frame = self.live_frame(window, reference)?;
        let relative = Rect { x: frame.x - window.frame.x, y: frame.y - window.frame.y, ..frame };
        let (width, height) = (window.frame.width, window.frame.height);
        let mut visible = clamp_to_window(relative, width, height);
        if hides_anything(seen.visibility) {
            // The insets of the window as it is now: it may have grown since
            // it was read, widening the strips they hide.
            let inset = inset_region(width, height, seen.visibility.insets).ok_or(Error::NothingVisible)?;
            visible = visible.and_then(|r| intersect(r, inset));
            if seen.visibility.level != Level::Full {
                let read = self.read_region(seen, reference)?;
                visible = visible.and_then(|r| intersect(r, read));
            }
        }
        let region = visible.ok_or_else(|| Error::RefNotVisible(reference.to_string()))?;
        let viewport = Viewport::fit(region, ZOOM_MAX_SCALE, request.max_edge);
        let (width, height) = viewport.image_size();
        let png = self
            .ports
            .capture
            .capture(window.id, window.pid, region, width, height)
            .map_err(Error::System)?;
        Ok(Observation {
            text: format!(
                "zoomed view of {reference}, {width}x{height} px. \
                 Its pixels are not window coordinates.\n"
            ),
            png: Some(png),
        })
    }

    /// The live element behind a ref of the latest observe of this window.
    pub(super) fn element(&self, window: &WindowInfo, reference: &str) -> Result<ElementHandle, Error> {
        let state = self.state.lock().unwrap();
        let stale = || Error::StaleRef(reference.to_string());
        let snapshot = state.snapshot.as_ref().ok_or_else(stale)?;
        match snapshot.resolve(window.id, window.pid, reference) {
            Ok(element) => Ok(element.handle),
            Err(RefError::Malformed) => Err(Error::BadRef(reference.to_string())),
            Err(RefError::Stale) => Err(stale()),
        }
    }

    /// The element's current frame in screen points.
    pub(super) fn live_frame(&self, window: &WindowInfo, reference: &str) -> Result<Rect, Error> {
        let handle = self.element(window, reference)?;
        self.ports
            .actions
            .frame(handle)
            .map_err(Error::System)?
            .ok_or_else(|| Error::RefNotVisible(reference.to_string()))
    }

    /// The part of the window the read behind the latest snapshot found
    /// visible, in window-relative points, provided that read was redacted
    /// for what the user hides now.
    fn read_region(&self, seen: &Seen, reference: &str) -> Result<Rect, Error> {
        let window = &seen.window;
        let state = self.state.lock().unwrap();
        let snapshot = state
            .snapshot
            .as_ref()
            .filter(|s| (s.window_id, s.pid) == (window.id, window.pid) && s.shown.visibility == seen.visibility)
            .ok_or_else(|| Error::StaleRef(reference.to_string()))?;
        snapshot.shown.region.map_err(no_image_error)
    }

    /// Lets the user see that an agent is at work on a window, unless they
    /// turned that off: outlines the part of it the agent may see, or, where
    /// only a read of its tree would tell, the window less the strips the
    /// user hides. Called once the policy has allowed the window, so a
    /// refused call lights nothing.
    pub(super) fn glow(&self, policy: &AccessPolicy, activity: Activity, window: &WindowInfo) {
        let Some(bundle_id) = window.bundle_id.as_deref() else { return };
        let visibility = policy.visibility(bundle_id);
        let region = self
            .seen_region(window, visibility)
            .or_else(|| inset_region(window.frame.width, window.frame.height, visibility.insets));
        if let Some(region) = region {
            self.light(policy, activity, window, region);
        }
    }

    /// The glow of a look at a window, before its tree is read: lit only
    /// where what the agent may see is known already. Returns what was lit.
    fn glow_seen(&self, policy: &AccessPolicy, seen: &Seen) -> Option<Rect> {
        let region = self.seen_region(&seen.window, seen.visibility)?;
        self.light(policy, Activity::Looking, &seen.window, region);
        Some(region)
    }

    /// The glow of a look at a window whose read found `region` visible,
    /// unless [`Session::glow_seen`] lit just that.
    fn glow_read(&self, policy: &AccessPolicy, seen: &Seen, lit: Option<Rect>, region: Rect) {
        if lit != Some(region) {
            self.light(policy, Activity::Looking, &seen.window, region);
        }
    }

    /// The part of the window the agent may see, in window-relative points,
    /// as far as it is known without reading the tree: the window less the
    /// user's strips when nothing else is hidden, else what the latest read
    /// of its tree found under this visibility, within the strips of the
    /// window as it is now.
    fn seen_region(&self, window: &WindowInfo, visibility: Visibility) -> Option<Rect> {
        let inset = inset_region(window.frame.width, window.frame.height, visibility.insets)?;
        match visibility.level {
            Level::Full => Some(inset),
            Level::Title | Level::Content => {
                let read = self.state.lock().unwrap().read_regions.get(&window.id).copied();
                let (_, _, region) = read.filter(|&(pid, read_under, _)| (pid, read_under) == (window.pid, visibility))?;
                intersect(region, inset)
            }
        }
    }

    /// Outlines `region` of the window, given in window-relative points.
    fn light(&self, policy: &AccessPolicy, activity: Activity, window: &WindowInfo, region: Rect) {
        if policy.activity_glow() {
            let at = Rect { x: window.frame.x + region.x, y: window.frame.y + region.y, ..region };
            self.ports.overlay.glow(activity, at);
        }
    }

    /// A window the policy allows that is on screen, so it can be seen and acted on.
    pub(super) fn allowed_window(&self, policy: &AccessPolicy, window_id: u32) -> Result<WindowInfo, Error> {
        Ok(self.allowed(policy, window_id)?.window)
    }

    /// A window the policy allows, wherever it is.
    pub(super) fn permitted_window(&self, policy: &AccessPolicy, window_id: u32) -> Result<WindowInfo, Error> {
        Ok(self.permitted(policy, window_id)?.window)
    }

    fn allowed(&self, policy: &AccessPolicy, window_id: u32) -> Result<Seen, Error> {
        let seen = self.permitted(policy, window_id)?;
        match seen.window.on_screen {
            true => Ok(seen),
            false => Err(Error::OffScreen(window_id)),
        }
    }

    fn permitted(&self, policy: &AccessPolicy, window_id: u32) -> Result<Seen, Error> {
        let mut window = self
            .ports
            .windows
            .windows()
            .map_err(Error::System)?
            .into_iter()
            .find(|w| w.id == window_id)
            .ok_or(Error::WindowNotFound(window_id))?;
        let Some(bundle_id) = window.bundle_id.clone() else {
            return Err(Error::Unidentified(one_line(&window.app_name)));
        };
        match policy.check(&bundle_id) {
            Access::Allowed => {
                let visibility = policy.visibility(&bundle_id);
                // The config is read anew for every call. Refs of a tree
                // redacted for what the user hid before could reach what is
                // hidden now, and so could pixels of an image cut for it, so
                // both go stale here, before any of them is used.
                let mut state = self.state.lock().unwrap();
                if state.snapshot.as_ref().is_some_and(|s| {
                    (s.window_id, s.pid) == (window.id, window.pid) && s.shown.visibility != visibility
                }) {
                    state.snapshot = None;
                }
                if state.view.is_some_and(|(id, _, seen)| id == window.id && seen != visibility) {
                    state.view = None;
                }
                drop(state);
                let title = hide_title(&mut window, visibility);
                Ok(Seen { window, visibility, title })
            }
            Access::NotAllowed => Err(Error::NotAllowed(bundle_id)),
            Access::Forbidden => Err(Error::Forbidden(bundle_id)),
        }
    }

    /// A window the policy allows whose app's menus the agent may use. Menus
    /// list window titles (the Window menu) and page titles (History,
    /// Bookmarks), so when the user hides those, using them is acting on a
    /// hidden part.
    pub(super) fn menu_window(
        &self,
        policy: &AccessPolicy,
        window_id: u32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<WindowInfo, Error> {
        let seen = self.allowed(policy, window_id)?;
        if seen.visibility.level != Level::Full {
            self.hidden_action_allowed(&seen.window, seen.visibility, cancelled)?;
        }
        Ok(seen.window)
    }

    /// Whether the user allows agents to act on the parts of this window's
    /// app they hide under `visibility`. Asked once per app and visibility
    /// for as long as the server runs, and only once the action would
    /// otherwise go ahead: an answer given under another visibility does not
    /// count, since the user may have hidden more since. Being allowed
    /// reveals nothing: the agent acts there without seeing it.
    pub(super) fn hidden_action_allowed(
        &self,
        window: &WindowInfo,
        visibility: Visibility,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), Error> {
        let bundle_id = window.bundle_id.as_deref().ok_or_else(|| Error::Unidentified(one_line(&window.app_name)))?;
        let key = normalize(bundle_id);
        let answered = || self.answers().get(&key).filter(|(given, _)| *given == visibility).map(|&(_, allowed)| allowed);
        let allowed = match answered() {
            Some(allowed) => allowed,
            None => {
                // Recovered like the answers: it guards no data.
                let _asking = self.asking.lock().unwrap_or_else(PoisonError::into_inner);
                match answered() {
                    Some(allowed) => allowed,
                    None => {
                        // A paused server never puts a dialog in front of the user.
                        self.ensure_running()?;
                        if cancelled() {
                            return Err(Error::Cancelled);
                        }
                        let menus = visibility.level != Level::Full;
                        // An error is not an answer, so the next attempt asks again.
                        let allowed = self
                            .ports
                            .consent
                            .confirm_hidden_action(&one_line(&window.app_name), bundle_id, menus)
                            .map_err(Error::System)?;
                        self.answers().insert(key.clone(), (visibility, allowed));
                        allowed
                    }
                }
            }
        };
        // The request may have been cancelled while the dialog was open: then
        // nobody waits for the action, and a retry would do it a second time.
        if cancelled() {
            return Err(Error::Cancelled);
        }
        match allowed {
            true => Ok(()),
            false => Err(Error::HiddenActionRefused),
        }
    }

    /// The map holds only answers given in full, so one left by a panic
    /// elsewhere (in the consent port, say) is still sound to use.
    fn answers(&self) -> MutexGuard<'_, HashMap<String, (Visibility, bool)>> {
        self.hidden_actions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The visible region of the read behind the latest snapshot, when it is
    /// of this window, hides anything, and may be shown.
    pub(super) fn shown_region(&self, window: &WindowInfo) -> Option<Rect> {
        let state = self.state.lock().unwrap();
        let snapshot = state.snapshot.as_ref().filter(|s| (s.window_id, s.pid) == (window.id, window.pid))?;
        if !hides_anything(snapshot.shown.visibility) {
            return None;
        }
        snapshot.shown.region.ok()
    }
}

/// A window the policy allows, as everything shown to the agent may use it.
struct Seen {
    /// Its title is already replaced when the user hides it.
    window: WindowInfo,
    visibility: Visibility,
    /// The real title, only for finding it in the tree to hide it there.
    title: String,
}

/// What one read of a window's tree gave.
struct TreeRead {
    /// Fitted to the visible region.
    viewport: Viewport,
    /// Why no image of the window may be shown, if it may not.
    no_image: Option<NoImage>,
    /// The rendered tree, when it was accepted.
    text: Option<String>,
}

fn no_image_error(why: NoImage) -> Error {
    match why {
        NoImage::TitleBarUnknown => Error::TitleBarUnknown,
        NoImage::PageCovered => Error::PageCovered,
    }
}

/// Why a tree is served without its screenshot, in short: the full error
/// would tell the agent to observe the tree it has just been given.
fn no_image_reason(why: NoImage) -> &'static str {
    match why {
        NoImage::TitleBarUnknown => {
            "the user hides this window's title, and its title bar could not be located (the user \
             can allow screenshots by setting a `top` inset for this app); do not try to work \
             around this"
        }
        NoImage::PageCovered => {
            "the user allows only the page content of this app to be seen, and other parts of this \
             window are drawn over the page; do not try to work around this"
        }
    }
}

/// Replaces the window's title when the user hides it, so no message built
/// from the window can show it; returns the real one.
fn hide_title(window: &mut WindowInfo, visibility: Visibility) -> String {
    match visibility.level {
        Level::Full => window.title.clone(),
        Level::Title | Level::Content => std::mem::replace(&mut window.title, HIDDEN_TITLE.to_string()),
    }
}

/// `window 1 "title" (app), 1280x640 px`: the first line of a tree or
/// screenshot, with a note when the user hides parts of the window.
fn header(window: &WindowInfo, viewport: &Viewport, visibility: Visibility) -> String {
    let (width, height) = viewport.image_size();
    let note = if hides_anything(visibility) { "; the user hides parts of this window" } else { "" };
    format!(
        "window {} \"{}\" ({}), {width}x{height} px{note}\n",
        window.id,
        one_line(&window.title),
        one_line(&window.app_name)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::domain::actions::{At, Mode};
    use crate::domain::testing::{Fake, FakeMenu, policy, policy_with, session, session_with};
    use crate::domain::visibility::Insets;
    use crate::ports::{Button, MenuItem, MenuKind, PortResult, UiNode};

    fn request(window_id: u32, screenshot: Shot, reference: Option<&str>) -> ObserveRequest {
        ObserveRequest {
            window_id,
            screenshot,
            tree: true,
            reference: reference.map(str::to_string),
            max_edge: 1000,
            filter: Filter::default(),
        }
    }

    fn wait(window_id: u32, find: &str, gone: bool) -> WaitRequest {
        let filter = Filter::new(Some(find.to_string()), None, false, None);
        WaitRequest { window_id, filter, gone, max_edge: 1000 }
    }

    const POLL: Duration = Duration::from_millis(1);
    const LONG: Duration = Duration::from_secs(5);

    #[test]
    fn only_allowed_windows_are_listed() {
        let (session, _) = session();
        let ids: Vec<u32> = session.list_windows(&policy()).unwrap().iter().map(|w| w.window.id).collect();
        assert_eq!(ids, [1]);
    }

    #[test]
    fn off_screen_windows_are_listed_only_for_allowed_apps() {
        let (session, fake) = session_with(Fake { off_screen: vec![1, 2], ..Fake::default() });
        let listed = session.list_windows(&policy()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].window.id, 1);
        assert!(!listed[0].window.on_screen);
        assert!(!listed[0].thumbnail);
        assert!(fake.frame_reads.lock().unwrap().is_empty(), "an off-screen window has no thumbnail");
    }

    #[test]
    fn list_marks_thumbnails_asking_only_about_allowed_windows() {
        let (session, fake) = session_with(Fake { ax_window_size: Some((4000.0, 2000.0)), ..Fake::default() });
        let listed = session.list_windows(&policy()).unwrap();
        assert!(listed[0].thumbnail);
        assert_eq!(*fake.frame_reads.lock().unwrap(), [1]);

        let (session, _) = session_with(Fake { ax_window_size: Some((2000.0, 1000.0)), ..Fake::default() });
        assert!(!session.list_windows(&policy()).unwrap()[0].thumbnail);

        // An app that does not answer is listed without the flag, and asked
        // only once however many windows it has.
        let (session, fake) =
            session_with(Fake { frame_read_fails: true, second_window: true, ..Fake::default() });
        let listed = session.list_windows(&policy()).unwrap();
        assert_eq!(listed.iter().map(|l| l.window.id).collect::<Vec<_>>(), [1, 5]);
        assert!(listed.iter().all(|l| !l.thumbnail));
        assert_eq!(*fake.frame_reads.lock().unwrap(), [1]);
    }

    #[test]
    fn list_marks_windows_of_the_frontmost_app() {
        let (session, _) = session_with(Fake { frontmost: Some(1), second_window: true, ..Fake::default() });
        let listed = session.list_windows(&policy()).unwrap();
        assert!(listed.iter().all(|l| l.frontmost), "both TextEdit windows");

        let (session, _) = session_with(Fake { frontmost: Some(2), ..Fake::default() });
        assert!(!session.list_windows(&policy()).unwrap()[0].frontmost);
    }

    #[test]
    fn what_the_agent_may_see_glows_unless_the_user_turned_it_off() {
        let (session, fake) = session();
        let glows = || std::mem::take(&mut *fake.glows.lock().unwrap());
        let frame = session.list_windows(&policy()).unwrap()[0].window.frame;
        assert_eq!(glows(), [], "a list shows nothing of any window");
        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        let button = At::Element("e2".to_string());
        session.click(&policy(), 1, &button, Button::Left, false, Mode::Auto, &|| false).unwrap();
        assert_eq!(glows(), [(Activity::Looking, frame), (Activity::Acting, frame)]);

        // A window the agent may not see lights nothing.
        assert!(session.observe(&policy(), request(2, Shot::None, None)).is_err());
        assert!(session.activate(&policy(), 2).is_err());
        assert_eq!(glows(), []);

        let quiet = AccessPolicy::new(&Config {
            allowed_apps: vec!["com.apple.TextEdit".to_string()],
            activity_glow: false,
            ..Config::default()
        });
        session.list_windows(&quiet).unwrap();
        session.observe(&quiet, request(1, Shot::None, None)).unwrap();
        session.activate(&quiet, 1).unwrap();
        assert_eq!(glows(), []);
    }

    #[test]
    fn the_glow_outlines_only_what_the_user_lets_the_agent_see() {
        let (session, fake) = session_with(browser());
        let glows = || std::mem::take(&mut *fake.glows.lock().unwrap());
        let frame = session.list_windows(&policy()).unwrap()[0].window.frame;
        let part = |x: f64, y: f64, width: f64, height: f64| Rect { x: frame.x + x, y: frame.y + y, width, height };

        // Strips alone are known from the window's frame.
        let strips = insets(Level::Full, 0.0, 0.05, 0.0);
        session.activate(&strips, 1).unwrap();
        session.observe(&strips, request(1, Shot::None, None)).unwrap();
        let below_strip = part(0.0, 50.0, 2000.0, 950.0);
        assert_eq!(glows(), [(Activity::Acting, below_strip), (Activity::Looking, below_strip)]);

        // Where the title bar ends, only a read of the tree tells: until
        // then an action outlines the window, and a look waits for the read.
        let title = level(Level::Title);
        let below_bar = part(0.0, 22.0, 2000.0, 978.0);
        session.activate(&title, 1).unwrap();
        session.observe(&title, request(1, Shot::None, None)).unwrap();
        session.activate(&title, 1).unwrap();
        session.observe(&title, request(1, Shot::None, None)).unwrap();
        assert_eq!(
            glows(),
            [
                (Activity::Acting, frame),
                (Activity::Looking, below_bar),
                (Activity::Acting, below_bar),
                (Activity::Looking, below_bar),
            ]
        );

        // A screenshot alone keeps no snapshot; the page is outlined all the
        // same, and stays known to the actions after it.
        let content = level(Level::Content);
        let page = part(0.0, 150.0, 2000.0, 850.0);
        let mut screenshot_only = request(1, Shot::Window, None);
        screenshot_only.tree = false;
        session.observe(&content, screenshot_only).unwrap();
        session.activate(&content, 1).unwrap();
        assert_eq!(glows(), [(Activity::Looking, page), (Activity::Acting, page)]);

        // So it does after a wait whose reads were all turned down.
        let timed_out = session.wait_for(&content, wait(1, "Nowhere", false), Duration::ZERO, Duration::ZERO, &|| false);
        assert!(matches!(timed_out, Err(Error::WaitTimedOut { .. })));
        session.activate(&content, 1).unwrap();
        assert_eq!(glows(), [(Activity::Looking, page), (Activity::Acting, page)]);

        // What was read under another visibility says nothing about this one.
        session.activate(&title, 1).unwrap();
        assert_eq!(glows(), [(Activity::Acting, frame)]);
    }

    #[test]
    fn the_glow_follows_the_window_an_activation_brings_forward() {
        let (session, fake) = session_with(Fake { resized_on_activate: Some((1000.0, 500.0)), ..Fake::default() });
        let before = session.list_windows(&policy()).unwrap()[0].window.frame;
        session.activate(&policy(), 1).unwrap();
        let after = Rect { width: 1000.0, height: 500.0, ..before };
        assert_eq!(*fake.glows.lock().unwrap(), [(Activity::Acting, after)]);
    }

    #[test]
    fn off_screen_window_is_refused_without_capturing_or_reading() {
        let (session, fake) = session_with(Fake { off_screen: vec![1], ..Fake::default() });
        assert_eq!(session.observe(&policy(), request(1, Shot::Window, None)).err(), Some(Error::OffScreen(1)));
        assert_eq!(session.observe(&policy(), request(1, Shot::Region, Some("e2"))).err(), Some(Error::OffScreen(1)));
        assert!(fake.captures.lock().unwrap().is_empty());
        assert_eq!(*fake.tree_reads.lock().unwrap(), 0);
        assert!(fake.log().is_empty());
    }

    #[test]
    fn window_of_unlisted_app_is_refused_without_capturing() {
        let (session, fake) = session();
        let result = session.observe(&policy(), request(2, Shot::Window, None));
        assert_eq!(result.err(), Some(Error::NotAllowed("com.apple.Notes".to_string())));
        assert_eq!(
            session.observe(&policy(), request(3, Shot::Window, None)).err(),
            Some(Error::Forbidden("com.apple.Terminal".to_string()))
        );
        assert_eq!(
            session.observe(&policy(), request(4, Shot::Window, None)).err(),
            Some(Error::Unidentified("helper".to_string()))
        );
        assert_eq!(
            session.observe(&policy(), request(9, Shot::Window, None)).err(),
            Some(Error::WindowNotFound(9))
        );
        assert!(fake.captures.lock().unwrap().is_empty());
        assert_eq!(*fake.tree_reads.lock().unwrap(), 0);
    }

    #[test]
    fn stage_manager_thumbnail_is_refused_instead_of_misreported() {
        // Listed as 2000x1000, but accessibility says the real window is far larger.
        let (session, fake) = session_with(Fake { ax_window_size: Some((4000.0, 2000.0)), ..Fake::default() });
        let result = session.observe(&policy(), request(1, Shot::Window, None));
        assert_eq!(result.err(), Some(Error::Thumbnail));
        assert!(fake.captures.lock().unwrap().is_empty());

        let (session, _) = session_with(Fake { ax_window_size: Some((2000.0, 1000.0)), ..Fake::default() });
        assert!(session.observe(&policy(), request(1, Shot::Window, None)).is_ok());
    }

    #[test]
    fn empty_request_is_rejected() {
        let (session, _) = session();
        let mut nothing = request(1, Shot::None, None);
        nothing.tree = false;
        assert_eq!(session.observe(&policy(), nothing).err(), Some(Error::NothingRequested));
    }

    #[test]
    fn tree_coordinates_match_the_downscaled_screenshot() {
        let (session, fake) = session();
        let seen = session.observe(&policy(), request(1, Shot::Window, None)).unwrap();
        // 2000x1000 pt window at max_edge 1000 is halved; so is the button.
        assert!(seen.text.contains("1000x500 px"), "{}", seen.text);
        assert!(seen.text.contains("e2 button \"Save\" [100,50 50x20]"), "{}", seen.text);
        assert_eq!(seen.png, Some(vec![1, 2, 3]));
        let whole = Rect { x: 0.0, y: 0.0, width: 2000.0, height: 1000.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, whole, 1000, 500)]);
    }

    #[test]
    fn zoom_captures_the_element_and_needs_a_fresh_ref() {
        let (session, fake) = session();
        assert_eq!(
            session.observe(&policy(), request(1, Shot::Region, Some("e2"))).err(),
            Some(Error::StaleRef("e2".to_string())),
            "no observe yet"
        );

        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        session.observe(&policy(), request(1, Shot::Region, Some("e2"))).unwrap();
        let button = Rect { x: 200.0, y: 100.0, width: 100.0, height: 40.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, button, 200, 80)]);

        // A second observe issues new ids (e3, e4); the old ref must not resolve.
        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        assert_eq!(
            session.observe(&policy(), request(1, Shot::Region, Some("e2"))).err(),
            Some(Error::StaleRef("e2".to_string()))
        );
        assert!(session.observe(&policy(), request(1, Shot::Region, Some("e4"))).is_ok());
    }

    #[test]
    fn filter_hides_lines_but_not_refs_or_the_screenshot() {
        let (session, fake) = session();
        let mut windows_only = request(1, Shot::Window, None);
        windows_only.filter = Filter::new(None, Some("window".to_string()), false, None);
        let seen = session.observe(&policy(), windows_only).unwrap();
        assert_eq!(
            seen.text,
            "window 1 \"t\" (com.apple.TextEdit), 1000x500 px\n\
             e1 window\n\
             (1 of 2 elements shown; the filter hides the rest)\n"
        );
        assert!(seen.png.is_some());
        // The button, e2, was not printed but is part of the snapshot.
        session.observe(&policy(), request(1, Shot::Region, Some("e2"))).unwrap();
        assert_eq!(fake.captures.lock().unwrap().len(), 2);
    }

    #[test]
    fn wait_for_returns_the_element_once_it_appears() {
        let (session, fake) = session_with(Fake { renamed_after_reads: Some(2), ..Fake::default() });
        let found = session.wait_for(&policy(), wait(1, "DONE", false), LONG, POLL, &|| false).unwrap();
        assert_eq!(
            found,
            "window 1 \"t\" (com.apple.TextEdit), 1000x500 px\n\
             e2 button \"Done\" [100,50 50x20]\n\
             (1 of 2 elements shown; the filter hides the rest)\n"
        );
        assert_eq!(*fake.tree_reads.lock().unwrap(), 3);
        // Polls that matched nothing issued no ids, and the returned ref works at once.
        session.observe(&policy(), request(1, Shot::Region, Some("e2"))).unwrap();
    }

    #[test]
    fn wait_for_gone_returns_once_nothing_matches() {
        let (session, fake) = session_with(Fake { renamed_after_reads: Some(1), ..Fake::default() });
        let gone = session.wait_for(&policy(), wait(1, "save", true), LONG, POLL, &|| false).unwrap();
        assert_eq!(
            gone,
            "window 1 \"t\" (com.apple.TextEdit), 1000x500 px\n\
             (no element matches the filter; the tree has 2)\n"
        );
        assert_eq!(*fake.tree_reads.lock().unwrap(), 2);
    }

    #[test]
    fn wait_for_times_out_and_earlier_refs_fail_before_any_action() {
        let (session, fake) = session();
        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        let result = session.wait_for(&policy(), wait(1, "missing", false), Duration::from_millis(20), POLL, &|| false);
        assert_eq!(
            result.err(),
            Some(Error::WaitTimedOut { filter: "find \"missing\"".to_string(), gone: false, waited_ms: 20 })
        );
        // The polls retired the button's handle, so the ref must fail before
        // the app is brought forward for a scroll that could not work.
        let stale = Some(Error::StaleRef("e2".to_string()));
        assert_eq!(session.observe(&policy(), request(1, Shot::Region, Some("e2"))).err(), stale);
        assert_eq!(session.scroll(&policy(), 1, Some(&At::Element("e2".to_string())), 0, 3, &|| false).err(), stale);
        assert!(fake.log().is_empty());

        let still_there = session.wait_for(&policy(), wait(1, "save", true), Duration::ZERO, POLL, &|| false);
        assert!(matches!(still_there, Err(Error::WaitTimedOut { gone: true, .. })));
    }

    #[test]
    fn wait_for_matches_a_role() {
        let (session, _) = session();
        let buttons = WaitRequest { filter: Filter::new(None, Some("BUTTON".to_string()), false, None), ..wait(1, "", false) };
        let found = session.wait_for(&policy(), buttons, LONG, POLL, &|| false).unwrap();
        assert!(found.contains("\ne2 button \"Save\" [100,50 50x20]\n"), "{found}");
        session.observe(&policy(), request(1, Shot::Region, Some("e2"))).unwrap();
    }

    #[test]
    fn a_thumbnail_ends_the_wait_and_drops_the_refs() {
        let (session, fake) = session_with(Fake { thumbnail_after_reads: Some(1), ..Fake::default() });
        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        let result = session.wait_for(&policy(), wait(1, "missing", false), LONG, POLL, &|| false);
        assert_eq!(result.err(), Some(Error::Thumbnail));
        assert_eq!(*fake.tree_reads.lock().unwrap(), 2);
        assert_eq!(
            session.observe(&policy(), request(1, Shot::Region, Some("e2"))).err(),
            Some(Error::StaleRef("e2".to_string()))
        );

        // The same for observe: its tree read has retired the previous handles.
        let (session, _) = session_with(Fake { thumbnail_after_reads: Some(1), ..Fake::default() });
        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        assert_eq!(session.observe(&policy(), request(1, Shot::None, None)).err(), Some(Error::Thumbnail));
        assert_eq!(
            session.observe(&policy(), request(1, Shot::Region, Some("e2"))).err(),
            Some(Error::StaleRef("e2".to_string()))
        );
    }

    #[test]
    fn a_cancelled_wait_stops_before_the_next_poll() {
        let (session, fake) = session();
        let checks = std::cell::Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() > 1
        };
        let result = session.wait_for(&policy(), wait(1, "missing", false), LONG, POLL, &cancelled);
        assert_eq!(result.err(), Some(Error::WaitCancelled));
        assert_eq!(*fake.tree_reads.lock().unwrap(), 1);
    }

    #[test]
    fn wait_for_checks_the_window_and_the_request_before_reading() {
        let (session, fake) = session_with(Fake { off_screen: vec![1], ..Fake::default() });
        assert_eq!(session.wait_for(&policy(), wait(1, "save", false), LONG, POLL, &|| false).err(), Some(Error::OffScreen(1)));
        assert_eq!(
            session.wait_for(&policy(), wait(2, "save", false), LONG, POLL, &|| false).err(),
            Some(Error::NotAllowed("com.apple.Notes".to_string()))
        );
        let nothing = WaitRequest { filter: Filter::new(Some(String::new()), None, true, Some(3)), ..wait(1, "", false) };
        assert_eq!(session.wait_for(&policy(), nothing, LONG, POLL, &|| false).err(), Some(Error::NothingToWaitFor));
        assert_eq!(*fake.tree_reads.lock().unwrap(), 0);
    }

    #[test]
    fn wait_for_keeps_the_scale_of_the_previous_observe() {
        let (session, _) = session();
        let mut small = request(1, Shot::None, None);
        small.max_edge = 500;
        session.observe(&policy(), small).unwrap();
        let found = session.wait_for(&policy(), wait(1, "save", false), LONG, POLL, &|| false).unwrap();
        assert!(found.starts_with("window 1 \"t\" (com.apple.TextEdit), 500x250 px\n"), "{found}");
        assert!(found.contains("button \"Save\" [50,25 25x10]"), "{found}");
    }

    const SECRET: &str = "Secret plans.txt";
    const TAB: &str = "Secret tab";
    const ADDRESS: &str = "https://secret.example/inbox";
    const NOTE: &str = "; the user hides parts of this window\n";

    fn level(level: Level) -> AccessPolicy {
        policy_with(Visibility { level, ..Visibility::default() })
    }

    fn insets(level: Level, left: f64, top: f64, right: f64) -> AccessPolicy {
        policy_with(Visibility { level, insets: Insets { left, top, right, bottom: 0.0 } })
    }

    /// A node at a frame relative to window 1, which is at screen (100,50).
    fn node(role: &str, title: &str, value: &str, frame: (f64, f64, f64, f64), children: Vec<UiNode>) -> UiNode {
        let (x, y, width, height) = frame;
        UiNode {
            role: role.to_string(),
            title: title.to_string(),
            value: value.to_string(),
            frame: Some(Rect { x: 100.0 + x, y: 50.0 + y, width, height }),
            enabled: true,
            children,
            ..UiNode::default()
        }
    }

    /// Window 1 titled SECRET, which is also the text of its 22 pt title
    /// bar; then a toolbar with a tab and an address field, the Save button
    /// at y 100 to 140, and from y 150 a web area named after the page,
    /// holding a "Welcome" heading.
    fn browser() -> Fake {
        let toolbar = node("AXToolbar", "", "", (0.0, 22.0, 2000.0, 78.0), vec![
            node("AXRadioButton", TAB, "", (0.0, 30.0, 200.0, 30.0), vec![]),
            node("AXTextField", "", ADDRESS, (300.0, 60.0, 1000.0, 30.0), vec![]),
        ]);
        let heading = node("AXHeading", "Welcome", "", (100.0, 200.0, 400.0, 50.0), vec![]);
        let web = UiNode {
            description: "Secret page".to_string(),
            ..node("AXWebArea", SECRET, "", (0.0, 150.0, 2000.0, 850.0), vec![heading])
        };
        let title_text = node("AXStaticText", "", SECRET, (900.0, 6.0, 200.0, 16.0), vec![]);
        Fake { title: Some(SECRET.to_string()), nodes: vec![title_text, toolbar, web], ..Fake::default() }
    }

    fn assert_hidden(text: &str, secrets: &[&str]) {
        for secret in secrets {
            assert!(!text.to_lowercase().contains(&secret.to_lowercase()), "{secret} leaked: {text}");
        }
    }

    fn finding(window_id: u32, find: &str) -> ObserveRequest {
        let mut request = request(window_id, Shot::None, None);
        request.filter = Filter::new(Some(find.to_string()), None, false, None);
        request
    }

    #[test]
    fn hidden_titles_are_listed_as_a_placeholder() {
        let (session, _) = session_with(browser());
        for hiding in [Level::Title, Level::Content] {
            let listed = session.list_windows(&level(hiding)).unwrap();
            assert_eq!(listed[0].window.title, HIDDEN_TITLE);
            assert_hidden(&format!("{:?}", listed[0].window), &[SECRET]);
            assert_eq!(listed.len(), 1, "still listed");
        }
        assert_eq!(session.list_windows(&level(Level::Full)).unwrap()[0].window.title, SECRET);
    }

    #[test]
    fn activate_names_the_window_by_its_placeholder() {
        let (session, _) = session_with(browser());
        let done = session.activate(&level(Level::Title), 1).unwrap();
        assert!(done.contains(HIDDEN_TITLE), "{done}");
        assert_hidden(&done, &[SECRET]);
    }

    #[test]
    fn title_level_keeps_the_title_out_of_the_header_and_tree() {
        let (session, _) = session_with(browser());
        let seen = session.observe(&level(Level::Title), request(1, Shot::None, None)).unwrap();
        assert!(
            seen.text.starts_with(&format!("window 1 \"{HIDDEN_TITLE}\" (com.apple.TextEdit), 1000x489 px{NOTE}")),
            "{}",
            seen.text
        );
        assert_hidden(&seen.text, &[SECRET]);
        // Below the 22 pt title bar, at half scale.
        assert!(seen.text.contains("button \"Save\" [100,39 50x20]"), "{}", seen.text);
        assert!(seen.text.contains(TAB), "only the title is hidden: {}", seen.text);
        assert!(!seen.text.contains("statictext"), "the title bar text is cut off: {}", seen.text);
    }

    #[test]
    fn title_level_screenshot_starts_below_the_title_bar() {
        let (session, fake) = session_with(browser());
        session.observe(&level(Level::Title), request(1, Shot::Window, None)).unwrap();
        let below = Rect { x: 0.0, y: 22.0, width: 2000.0, height: 978.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, below, 1000, 489)]);

        let (session, fake) = session_with(browser());
        session.observe(&insets(Level::Title, 0.0, 0.05, 0.0), request(1, Shot::Window, None)).unwrap();
        let inset = Rect { x: 0.0, y: 50.0, width: 2000.0, height: 950.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, inset, 1000, 475)], "the user's top inset instead");
    }

    #[test]
    fn a_title_bar_that_cannot_be_found_refuses_screenshots_only() {
        // The title is on the window element alone, which is no title bar.
        let (session, fake) = session_with(Fake { title: Some(SECRET.to_string()), ..Fake::default() });
        let title = level(Level::Title);
        let mut screenshot_only = request(1, Shot::Window, None);
        screenshot_only.tree = false;
        assert_eq!(session.observe(&title, screenshot_only).err(), Some(Error::TitleBarUnknown));
        // Asked for both, the agent gets the tree and why there is no image.
        let seen = session.observe(&title, request(1, Shot::Window, None)).unwrap();
        assert_eq!(seen.png, None);
        assert!(
            seen.text.ends_with(
                "no screenshot: the user hides this window's title, and its title bar could not be \
                 located (the user can allow screenshots by setting a `top` inset for this app); do \
                 not try to work around this\n"
            ),
            "{}",
            seen.text
        );
        assert!(!seen.text.contains("Observe with screenshot"), "it has the tree already: {}", seen.text);
        assert_hidden(&seen.text, &[SECRET]);
        assert!(seen.text.contains("e2 button \"Save\""), "{}", seen.text);
        assert_eq!(session.observe(&title, request(1, Shot::Region, Some("e2"))).err(), Some(Error::TitleBarUnknown));
        assert!(fake.captures.lock().unwrap().is_empty());
        assert_hidden(&Error::TitleBarUnknown.to_string(), &[SECRET]);
    }

    #[test]
    fn an_empty_title_cuts_nothing() {
        let (session, fake) = session_with(Fake { title: Some(String::new()), ..Fake::default() });
        session.observe(&level(Level::Title), request(1, Shot::Window, None)).unwrap();
        let whole = Rect { x: 0.0, y: 0.0, width: 2000.0, height: 1000.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, whole, 1000, 500)]);
    }

    #[test]
    fn content_level_shows_only_the_page() {
        let (session, fake) = session_with(browser());
        let seen = session.observe(&level(Level::Content), request(1, Shot::Window, None)).unwrap();
        assert_eq!(
            seen.text,
            format!(
                "window 1 \"{HIDDEN_TITLE}\" (com.apple.TextEdit), 1000x425 px{NOTE}\
                 e1 webarea [0,0 1000x425]\n  \
                 e2 heading \"Welcome\" [50,25 200x25]\n"
            )
        );
        let page = Rect { x: 0.0, y: 150.0, width: 2000.0, height: 850.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, page, 1000, 425)]);

        let (session, fake) = session_with(browser());
        session.observe(&insets(Level::Content, 0.0, 0.0, 0.5), request(1, Shot::Window, None)).unwrap();
        let left_half = Rect { x: 0.0, y: 150.0, width: 1000.0, height: 850.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, left_half, 1000, 850)]);
    }

    #[test]
    fn content_level_without_a_page_shows_nothing_and_drops_the_refs() {
        let (session, fake) = session();
        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        let content = level(Level::Content);
        assert_eq!(session.observe(&content, request(1, Shot::Window, None)).err(), Some(Error::NoContent));
        let mut screenshot_only = request(1, Shot::Window, None);
        screenshot_only.tree = false;
        assert_eq!(session.observe(&content, screenshot_only).err(), Some(Error::NoContent));
        assert!(fake.captures.lock().unwrap().is_empty());
        assert_eq!(
            session.observe(&policy(), request(1, Shot::Region, Some("e2"))).err(),
            Some(Error::StaleRef("e2".to_string()))
        );
    }

    #[test]
    fn a_screenshot_alone_below_full_reads_the_tree_without_keeping_it() {
        let (session, fake) = session_with(browser());
        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        let mut screenshot_only = request(1, Shot::Window, None);
        screenshot_only.tree = false;
        let seen = session.observe(&level(Level::Content), screenshot_only).unwrap();
        assert_eq!(seen.text, format!("window 1 \"{HIDDEN_TITLE}\" (com.apple.TextEdit), 1000x425 px{NOTE}"));
        assert_eq!(*fake.tree_reads.lock().unwrap(), 2);
        assert_eq!(
            session.observe(&policy(), request(1, Shot::Region, Some("e2"))).err(),
            Some(Error::StaleRef("e2".to_string()))
        );
    }

    #[test]
    fn insets_hide_elements_in_the_strip_and_crop_the_image() {
        let right = node("AXButton", "Right", "", (1000.0, 480.0, 100.0, 40.0), vec![]);
        let (session, fake) = session_with(Fake { nodes: vec![right], ..Fake::default() });
        let left_fifth = insets(Level::Full, 0.2, 0.0, 0.0);
        let seen = session.observe(&left_fifth, request(1, Shot::Window, None)).unwrap();
        assert!(seen.text.starts_with(&format!("window 1 \"t\" (com.apple.TextEdit), 1000x625 px{NOTE}")), "{}", seen.text);
        // Save's centre is at x 250, inside the hidden 400 pt.
        assert!(!seen.text.contains("Save"), "{}", seen.text);
        assert!(seen.text.contains("button \"Right\" [375,300 63x25]"), "{}", seen.text);
        let cropped = Rect { x: 400.0, y: 0.0, width: 1600.0, height: 1000.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, cropped, 1000, 625)]);

        let mut screenshot_only = request(1, Shot::Window, None);
        screenshot_only.tree = false;
        session.observe(&left_fifth, screenshot_only).unwrap();
        assert_eq!(*fake.tree_reads.lock().unwrap(), 1, "insets alone need no tree for a screenshot");
        assert_eq!(fake.captures.lock().unwrap()[1], (1, cropped, 1000, 625));
    }

    #[test]
    fn hidden_text_cannot_be_found_or_waited_for() {
        let short = Duration::from_millis(20);
        let (session, _) = session_with(browser());
        let title = level(Level::Title);
        let seen = session.observe(&title, finding(1, "plans.txt")).unwrap();
        assert!(seen.text.contains("(no element matches the filter"), "{}", seen.text);
        let waited = session.wait_for(&title, wait(1, "plans.txt", false), short, POLL, &|| false);
        assert!(matches!(waited, Err(Error::WaitTimedOut { gone: false, .. })), "{waited:?}");

        let content = level(Level::Content);
        for secret in [SECRET, TAB, "secret.example", "Secret page", "Save"] {
            let seen = session.observe(&content, finding(1, secret)).unwrap();
            assert!(seen.text.contains("(no element matches the filter"), "{secret}: {}", seen.text);
            let waited = session.wait_for(&content, wait(1, secret, false), short, POLL, &|| false);
            assert!(matches!(waited, Err(Error::WaitTimedOut { gone: false, .. })), "{secret}: {waited:?}");
        }
        let found = session.wait_for(&content, wait(1, "welcome", false), LONG, POLL, &|| false).unwrap();
        assert!(found.starts_with(&format!("window 1 \"{HIDDEN_TITLE}\" (com.apple.TextEdit), 1000x425 px{NOTE}")), "{found}");
        assert!(found.contains(" heading \"Welcome\" [50,25 200x25]\n"), "{found}");

        let found = session.wait_for(&title, wait(1, "save", false), LONG, POLL, &|| false).unwrap();
        assert!(found.contains(" button \"Save\" "), "{found}");
        assert_hidden(&found, &[SECRET]);
    }

    #[test]
    fn pixels_of_a_cropped_image_map_back_through_its_origin() {
        let (session, fake) = session();
        let left_fifth = insets(Level::Full, 0.2, 0.0, 0.0);
        session.observe(&left_fifth, request(1, Shot::Window, None)).unwrap();
        // Scale 0.625 from x 400: pixel (100,100) is window point (560,160).
        let at = At::Pixel { x: 100.0, y: 100.0 };
        session.click(&left_fifth, 1, &at, Button::Left, false, Mode::Auto, &|| false).unwrap();
        assert_eq!(fake.log()[1], "click 660,210 Left x1");

        let outside = At::Pixel { x: 1000.0, y: 100.0 };
        assert_eq!(session.click(&left_fifth, 1, &outside, Button::Left, false, Mode::Auto, &|| false), Err(Error::PointOutside));
    }

    #[test]
    fn zoom_is_cut_to_the_visible_region() {
        // A window element with a frame, so that it stays e1 under the insets.
        let framed = || Fake { ax_window_size: Some((2000.0, 1000.0)), ..Fake::default() };
        let (session, fake) = session_with(framed());
        // Hides x < 240: Save, at 200 to 300, keeps its centre and loses its left part.
        let cut = insets(Level::Full, 0.12, 0.0, 0.0);
        session.observe(&cut, request(1, Shot::None, None)).unwrap();
        session.observe(&cut, request(1, Shot::Region, Some("e2"))).unwrap();
        let visible_part = Rect { x: 240.0, y: 100.0, width: 60.0, height: 40.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, visible_part, 120, 80)]);

        // Wholly in the hidden strip by the time of the zoom.
        let moved = Some(Rect { x: 100.0, y: 150.0, width: 100.0, height: 40.0 });
        let (session, _) = session_with(Fake { button_moved_to: moved, ..framed() });
        session.observe(&cut, request(1, Shot::None, None)).unwrap();
        assert_eq!(
            session.observe(&cut, request(1, Shot::Region, Some("e2"))).err(),
            Some(Error::RefNotVisible("e2".to_string()))
        );
    }
    #[test]
    fn chrome_over_the_page_refuses_screenshots_only() {
        let mut fake = browser();
        // A side panel row spanning the page's whole height.
        fake.nodes.push(node("AXButton", "Secret history", "", (0.0, 150.0, 200.0, 850.0), vec![]));
        let (session, fake) = session_with(fake);
        let content = level(Level::Content);
        let mut screenshot_only = request(1, Shot::Window, None);
        screenshot_only.tree = false;
        assert_eq!(session.observe(&content, screenshot_only).err(), Some(Error::PageCovered));
        let seen = session.observe(&content, request(1, Shot::Window, None)).unwrap();
        assert_eq!(seen.png, None);
        assert!(
            seen.text.ends_with(
                "no screenshot: the user allows only the page content of this app to be seen, and \
                 other parts of this window are drawn over the page; do not try to work around this\n"
            ),
            "{}",
            seen.text
        );
        assert!(!seen.text.contains("Observe with screenshot"), "it has the tree already: {}", seen.text);
        assert!(seen.text.contains("heading \"Welcome\""), "{}", seen.text);
        assert_hidden(&seen.text, &[SECRET, TAB, ADDRESS, "history"]);
        assert!(fake.captures.lock().unwrap().is_empty());
    }

    #[test]
    fn refs_read_under_a_looser_visibility_go_stale() {
        let (session, fake) = session_with(browser());
        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        // The user has since let the agent see only the page: the toolbar's
        // Save button, e2, must be out of reach.
        let content = level(Level::Content);
        let stale = Some(Error::StaleRef("e2".to_string()));
        assert_eq!(session.observe(&content, request(1, Shot::Region, Some("e2"))).err(), stale);
        assert!(fake.captures.lock().unwrap().is_empty());

        let (session, fake) = session_with(Fake { accessible: true, ..browser() });
        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        let save = At::Element("e2".to_string());
        assert_eq!(session.click(&content, 1, &save, Button::Left, false, Mode::Auto, &|| false).err(), stale);
        assert!(fake.log().is_empty());
    }

    #[test]
    fn a_control_showing_the_title_has_no_ref() {
        let mut fake = browser();
        fake.nodes.push(node("AXPopUpButton", "", SECRET, (500.0, 500.0, 200.0, 20.0), vec![]));
        let (session, _) = session_with(fake);
        let seen = session.observe(&level(Level::Title), request(1, Shot::None, None)).unwrap();
        assert!(!seen.text.contains("popupbutton"), "{}", seen.text);
    }

    #[test]
    fn text_reaching_into_a_hidden_strip_is_not_shown_or_found() {
        let notes = node("AXTextArea", "Notes", "Secret memo", (300.0, 400.0, 400.0, 100.0), vec![]);
        let (session, _) = session_with(Fake { nodes: vec![notes], ..Fake::default() });
        let left_fifth = insets(Level::Full, 0.2, 0.0, 0.0);
        let seen = session.observe(&left_fifth, request(1, Shot::None, None)).unwrap();
        assert!(seen.text.contains("textarea \"Notes\""), "{}", seen.text);
        assert_hidden(&seen.text, &["memo"]);
        let found = session.observe(&left_fifth, finding(1, "memo")).unwrap();
        assert!(found.text.contains("(no element matches the filter"), "{}", found.text);
    }

    #[test]
    fn wait_for_keeps_polling_while_there_is_no_page() {
        let content = level(Level::Content);
        let short = Duration::from_millis(20);
        let (session, fake) = session();
        for gone in [false, true] {
            let waited = session.wait_for(&content, wait(1, "welcome", gone), short, POLL, &|| false);
            assert_eq!(waited.err(), Some(Error::NoContent), "gone {gone}");
        }
        assert!(*fake.tree_reads.lock().unwrap() > 2, "it polled");

        let (session, fake) = session_with(Fake { nodes_after_reads: Some(2), ..browser() });
        let found = session.wait_for(&content, wait(1, "welcome", false), LONG, POLL, &|| false).unwrap();
        assert!(found.contains(" heading \"Welcome\" "), "{found}");
        assert_eq!(*fake.tree_reads.lock().unwrap(), 3);
    }

    #[test]
    fn a_fractional_inset_edge_is_snapped_inside_the_hidden_strip() {
        let (session, fake) = session();
        // 0.1234 of 2000 is 246.8: the image starts at 247, wholly visible.
        let mut screenshot_only = request(1, Shot::Window, None);
        screenshot_only.tree = false;
        session.observe(&insets(Level::Full, 0.1234, 0.0, 0.0), screenshot_only).unwrap();
        let snapped = Rect { x: 247.0, y: 0.0, width: 1753.0, height: 1000.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, snapped, 1000, 570)]);
    }

    #[test]
    fn refusals_say_what_the_user_hides() {
        assert_eq!(
            Error::NoContent.to_string(),
            "the user allows only the page content of this app to be seen, and none was found in this \
             window (an empty tab, or the page is still loading), so nothing of it is shown. Observe \
             again later; do not try to work around this"
        );
        assert_eq!(
            Error::NothingVisible.to_string(),
            "the user hides all of this window but a strip too thin to show, so nothing of it can be seen"
        );
    }

    const ASK: &str = "ask hidden com.apple.TextEdit";
    const ASK_MENUS: &str = "ask hidden com.apple.TextEdit with menus";
    /// In the strip `left_fifth` hides: window point (240,160), screen (340,210).
    const HIDDEN: At = At::Pixel { x: -100.0, y: 100.0 };
    /// In the image of `left_fifth`: window point (560,160), screen (660,210).
    const SHOWN: At = At::Pixel { x: 100.0, y: 100.0 };

    /// Hides the left 400 pt of window 1, so its image is 1000x625 px at
    /// scale 0.625 from window x 400.
    fn left_fifth() -> AccessPolicy {
        insets(Level::Full, 0.2, 0.0, 0.0)
    }

    fn answering(answer: PortResult<bool>) -> Fake {
        Fake { hidden_action: Some(answer), ..Fake::default() }
    }

    type Act = fn(&Session, &AccessPolicy) -> Result<String, Error>;

    /// Each way to act at a pixel in the hidden strip, with what it delivers.
    fn hidden_acts() -> [(Act, &'static str); 4] {
        [
            (|s, p| s.click(p, 1, &HIDDEN, Button::Left, false, Mode::Auto, &|| false), "click 340,210 Left x1"),
            (|s, p| s.scroll(p, 1, Some(&HIDDEN), 0, 3, &|| false), "scroll 340,210 by 0,3"),
            (|s, p| s.drag(p, 1, &HIDDEN, &SHOWN, &|| false), "drag 340,210 -> 660,210"),
            (|s, p| s.drag(p, 1, &SHOWN, &HIDDEN, &|| false), "drag 660,210 -> 340,210"),
        ]
    }

    fn menu_item(title: &str, items: Vec<FakeMenu>) -> FakeMenu {
        let item = MenuItem {
            title: title.to_string(),
            enabled: true,
            checked: false,
            has_submenu: !items.is_empty(),
            shortcut: None,
            kind: MenuKind::App,
            frame: None,
        };
        FakeMenu { item, items }
    }

    #[test]
    fn acting_on_a_hidden_part_asks_once_and_then_acts_there_blind() {
        for (act, delivered) in hidden_acts() {
            let (session, fake) = session_with(answering(Ok(true)));
            session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
            act(&session, &left_fifth()).unwrap();
            act(&session, &left_fifth()).unwrap();
            let once = ["activate pid 1 window 1", delivered];
            assert_eq!(fake.log(), [&[ASK][..], &once, &once].concat(), "{delivered}");
        }
    }

    #[test]
    fn a_declined_hidden_action_is_refused_for_the_rest_of_the_session() {
        for (act, delivered) in hidden_acts() {
            let (session, fake) = session_with(answering(Ok(false)));
            session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
            for _ in 0..2 {
                assert_eq!(act(&session, &left_fifth()), Err(Error::HiddenActionRefused), "{delivered}");
            }
            assert_eq!(fake.log(), [ASK], "asked once, and nothing touched the app: {delivered}");
            assert!(fake.pointed.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn above_the_title_bar_cut_is_hidden_too() {
        let (session, fake) = session_with(Fake { hidden_action: Some(Ok(true)), ..browser() });
        let title = level(Level::Title);
        session.observe(&title, request(1, Shot::None, None)).unwrap();
        // Half scale from window y 22: pixel (100,-10) is window point (200,2).
        let bar = At::Pixel { x: 100.0, y: -10.0 };
        session.click(&title, 1, &bar, Button::Left, false, Mode::Auto, &|| false).unwrap();
        assert_eq!(fake.log(), [ASK_MENUS, "activate pid 1 window 1", "click 300,52 Left x1"]);
    }

    #[test]
    fn each_app_is_asked_on_its_own() {
        let strip = Visibility { level: Level::Full, insets: Insets { left: 0.2, ..Insets::default() } };
        let both = AccessPolicy::new(&Config {
            allowed_apps: vec!["com.apple.TextEdit".to_string(), "com.apple.Notes".to_string()],
            visibility: [("com.apple.TextEdit".to_string(), strip), ("com.apple.Notes".to_string(), strip)].into(),
            ..Config::default()
        });
        let (session, fake) = session_with(answering(Ok(false)));
        let refused = Err(Error::HiddenActionRefused);
        for window_id in [1, 2, 1, 2] {
            session.observe(&both, request(window_id, Shot::None, None)).unwrap();
            assert_eq!(session.click(&both, window_id, &HIDDEN, Button::Left, false, Mode::Auto, &|| false), refused);
        }
        assert_eq!(fake.log(), [ASK, "ask hidden com.apple.Notes"]);
    }

    #[test]
    fn pixels_in_the_image_or_outside_the_window_never_ask() {
        // The default Fake fails the test if the user is asked.
        let (session, fake) = session();
        session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
        session.click(&left_fifth(), 1, &SHOWN, Button::Left, false, Mode::Auto, &|| false).unwrap();
        assert_eq!(fake.log(), ["activate pid 1 window 1", "click 660,210 Left x1"]);
        // Past the right edge, above the top, and left of the window.
        for outside in [At::Pixel { x: 1000.0, y: 100.0 }, At::Pixel { x: 100.0, y: -1.0 }, At::Pixel { x: -300.0, y: 100.0 }] {
            let click = session.click(&left_fifth(), 1, &outside, Button::Left, false, Mode::Auto, &|| false);
            assert_eq!(click, Err(Error::PointOutside), "{outside:?}");
            assert_eq!(session.drag(&left_fifth(), 1, &outside, &SHOWN, &|| false), Err(Error::DragOutside("from")));
        }
        assert_eq!(fake.log().len(), 2);

        // Nothing hidden: the image is the whole window, and past it is outside.
        let (session, fake) = session_with(Fake::default());
        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        for outside in [At::Pixel { x: 1000.0, y: 60.0 }, At::Pixel { x: -1.0, y: 60.0 }, At::Pixel { x: 10.0, y: 500.0 }] {
            let click = session.click(&policy(), 1, &outside, Button::Left, false, Mode::Auto, &|| false);
            assert_eq!(click, Err(Error::PointOutside), "{outside:?}");
            assert_eq!(session.scroll(&policy(), 1, Some(&outside), 0, 3, &|| false), Err(Error::PointOutside));
        }
        session.menu(&policy(), 1, None, &|| false).unwrap();
        assert_eq!(fake.log(), ["menu read menu bar"]);
    }

    #[test]
    fn insets_alone_do_not_hide_the_menus() {
        let (session, fake) = session();
        session.menu(&left_fifth(), 1, None, &|| false).unwrap();
        assert_eq!(fake.log(), ["menu read menu bar"]);
    }

    #[test]
    fn menus_below_the_full_level_ask_before_anything_is_read() {
        let window_menu = || vec![menu_item("Window", vec![menu_item(SECRET, vec![])])];
        for hiding in [Level::Title, Level::Content] {
            let p = level(hiding);
            let (session, fake) = session_with(Fake { menu_bar: window_menu(), ..answering(Ok(true)) });
            let listed = session.menu(&p, 1, Some("Window"), &|| false).unwrap();
            assert!(listed.contains(SECRET), "the menus are not redacted once allowed: {listed}");
            session.menu(&p, 1, None, &|| false).unwrap();
            assert_eq!(fake.log(), [ASK_MENUS, "menu read menu bar", "menu read Window", "menu read menu bar"], "{hiding:?}");

            let (session, fake) = session_with(Fake { menu_bar: window_menu(), ..answering(Ok(false)) });
            let refused = Err(Error::HiddenActionRefused);
            assert_eq!(session.menu(&p, 1, None, &|| false), refused);
            assert_eq!(session.menu(&p, 1, Some("Window > Minimize"), &|| false), refused);
            assert_eq!(fake.log(), [ASK_MENUS], "nothing was read: {hiding:?}");
        }
    }

    #[test]
    fn a_paused_server_never_asks() {
        let (session, fake) = session_with(answering(Ok(true)));
        session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
        *fake.paused.lock().unwrap() = true;
        for (act, delivered) in hidden_acts() {
            assert_eq!(act(&session, &left_fifth()), Err(Error::Paused), "{delivered}");
        }
        assert_eq!(session.menu(&level(Level::Title), 1, None, &|| false), Err(Error::Paused));
        assert!(fake.log().is_empty(), "{:?}", fake.log());
    }

    #[test]
    fn requests_that_fail_validation_never_ask() {
        // The default Fake fails the test if the user is asked.
        let (session, fake) = session();
        let p = left_fifth();
        let click = |window_id, at: &At, mode| session.click(&p, window_id, at, Button::Left, false, mode, &|| false);
        assert_eq!(click(1, &HIDDEN, Mode::Auto), Err(Error::NoView), "no observe yet");
        session.observe(&p, request(1, Shot::None, None)).unwrap();
        assert_eq!(click(2, &HIDDEN, Mode::Auto), Err(Error::NotAllowed("com.apple.Notes".to_string())));
        assert_eq!(click(1, &HIDDEN, Mode::Background), Err(Error::NeedsRealInput));
        let stale = At::Element("e1000".to_string());
        assert_eq!(session.drag(&p, 1, &HIDDEN, &stale, &|| false), Err(Error::StaleRef("e1000".to_string())));
        assert_eq!(session.drag(&p, 1, &HIDDEN, &HIDDEN, &|| false), Err(Error::DragSamePoint));
        let title = level(Level::Title);
        assert_eq!(session.menu(&title, 1, Some("File >"), &|| false), Err(Error::BadMenuPath));
        assert_eq!(session.menu(&title, 2, None, &|| false), Err(Error::NotAllowed("com.apple.Notes".to_string())));
        assert!(fake.log().is_empty(), "{:?}", fake.log());

        let (session, fake) = session_with(Fake { off_screen: vec![1], ..Fake::default() });
        assert_eq!(session.click(&p, 1, &HIDDEN, Button::Left, false, Mode::Auto, &|| false), Err(Error::OffScreen(1)));
        assert_eq!(session.menu(&title, 1, None, &|| false), Err(Error::OffScreen(1)));
        assert!(fake.log().is_empty(), "{:?}", fake.log());
    }

    #[test]
    fn a_dialog_that_cannot_be_shown_is_reported_and_not_remembered() {
        let (session, fake) = session_with(answering(Err("no desktop session".to_string())));
        session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
        for _ in 0..2 {
            let click = session.click(&left_fifth(), 1, &HIDDEN, Button::Left, false, Mode::Auto, &|| false);
            assert_eq!(click, Err(Error::System("no desktop session".to_string())));
        }
        assert_eq!(fake.log(), [ASK, ASK]);
    }

    #[test]
    fn being_allowed_to_act_reveals_nothing() {
        let (session, fake) = session_with(Fake { hidden_action: Some(Ok(true)), ..browser() });
        let content = level(Level::Content);
        session.menu(&content, 1, None, &|| false).unwrap();
        let seen = session.observe(&content, request(1, Shot::Window, None)).unwrap();
        assert_hidden(&seen.text, &[SECRET, TAB, ADDRESS, "Save"]);
        let page = Rect { x: 0.0, y: 150.0, width: 2000.0, height: 850.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, page, 1000, 425)]);

        let (session, fake) = session_with(answering(Ok(true)));
        session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
        session.click(&left_fifth(), 1, &HIDDEN, Button::Left, false, Mode::Auto, &|| false).unwrap();
        let seen = session.observe(&left_fifth(), request(1, Shot::Window, None)).unwrap();
        assert!(!seen.text.contains("Save"), "the button in the strip stays hidden: {}", seen.text);
        let cropped = Rect { x: 400.0, y: 0.0, width: 1600.0, height: 1000.0 };
        assert_eq!(*fake.captures.lock().unwrap(), [(1, cropped, 1000, 625)]);
    }

    #[test]
    fn pixels_of_an_image_cut_for_a_looser_visibility_need_a_new_observe() {
        let (session, fake) = session_with(browser());
        session.observe(&policy(), request(1, Shot::Window, None)).unwrap();
        let at = At::Pixel { x: 125.0, y: 60.0 };
        let content = level(Level::Content);
        assert_eq!(session.click(&content, 1, &at, Button::Left, false, Mode::Auto, &|| false), Err(Error::NoView));
        assert_eq!(session.scroll(&content, 1, Some(&at), 0, 3, &|| false), Err(Error::NoView));
        assert!(fake.log().is_empty(), "{:?}", fake.log());
    }

    #[test]
    fn a_request_cancelled_while_the_user_is_asked_does_nothing_but_keeps_the_answer() {
        let (session, fake) = session_with(Fake { cancel_once_asked: true, ..answering(Ok(true)) });
        session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
        let cancelled = || *fake.cancelled.lock().unwrap();
        let click = session.click(&left_fifth(), 1, &HIDDEN, Button::Left, false, Mode::Auto, &cancelled);
        assert_eq!(click, Err(Error::Cancelled));
        assert_eq!(fake.log(), [ASK], "nothing was brought forward or clicked");
        session.click(&left_fifth(), 1, &HIDDEN, Button::Left, false, Mode::Auto, &|| false).unwrap();
        assert_eq!(fake.log(), [ASK, "activate pid 1 window 1", "click 340,210 Left x1"]);

        let (session, fake) = session_with(Fake { cancel_once_asked: true, ..answering(Ok(true)) });
        let cancelled = || *fake.cancelled.lock().unwrap();
        assert_eq!(session.menu(&level(Level::Title), 1, None, &cancelled), Err(Error::Cancelled));
        assert_eq!(fake.log(), [ASK_MENUS], "no menu was read");
    }

    #[test]
    fn an_answer_given_under_another_visibility_is_asked_again() {
        let (session, fake) = session_with(answering(Ok(true)));
        session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
        session.click(&left_fifth(), 1, &HIDDEN, Button::Left, false, Mode::Auto, &|| false).unwrap();
        session.menu(&left_fifth(), 1, None, &|| false).unwrap();
        // The user has since let the agent see only the page: the yes given
        // for the strip does not open the menus.
        let content = level(Level::Content);
        session.menu(&content, 1, None, &|| false).unwrap();
        session.menu(&content, 1, None, &|| false).unwrap();
        // And the new answer replaced the one given for the strip.
        session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
        session.click(&left_fifth(), 1, &HIDDEN, Button::Left, false, Mode::Auto, &|| false).unwrap();
        let clicked = ["activate pid 1 window 1", "click 340,210 Left x1"];
        let read = "menu read menu bar";
        assert_eq!(fake.log(), [&[ASK][..], &clicked, &[read, ASK_MENUS, read, read, ASK], &clicked].concat());
    }

    #[test]
    fn an_answered_app_does_not_wait_behind_an_open_dialog() {
        let (session, _) = session_with(answering(Ok(true)));
        session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
        session.click(&left_fifth(), 1, &HIDDEN, Button::Left, false, Mode::Auto, &|| false).unwrap();
        let session = &session;
        // As if a dialog for another app were open.
        let dialog = session.asking.lock().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                let click = session.click(&left_fifth(), 1, &HIDDEN, Button::Left, false, Mode::Auto, &|| false);
                sent.send(click).unwrap();
            });
            let served = received.recv_timeout(LONG);
            drop(dialog);
            assert!(matches!(served, Ok(Ok(_))), "{served:?}");
        });
    }

    #[test]
    fn a_panic_while_asking_does_not_lock_hidden_actions_for_good() {
        let (session, fake) = session_with(answering(Ok(true)));
        thread::scope(|scope| {
            let poisoned = scope.spawn(|| {
                let _answers = session.hidden_actions.lock().unwrap();
                let _asking = session.asking.lock().unwrap();
                panic!("the consent port panicked");
            });
            assert!(poisoned.join().is_err());
        });
        session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
        session.click(&left_fifth(), 1, &HIDDEN, Button::Left, false, Mode::Auto, &|| false).unwrap();
        assert_eq!(fake.log(), [ASK, "activate pid 1 window 1", "click 340,210 Left x1"]);
    }

    #[test]
    fn a_remembered_yes_does_not_get_past_the_emergency_stop() {
        let (session, fake) = session_with(answering(Ok(true)));
        session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
        session.click(&left_fifth(), 1, &HIDDEN, Button::Left, false, Mode::Auto, &|| false).unwrap();
        *fake.paused.lock().unwrap() = true;
        for (act, delivered) in hidden_acts() {
            assert_eq!(act(&session, &left_fifth()), Err(Error::Paused), "{delivered}");
        }
        assert_eq!(fake.log(), [ASK, "activate pid 1 window 1", "click 340,210 Left x1"]);
    }

    #[test]
    fn two_hidden_pixels_on_the_same_point_are_refused_before_asking() {
        // The default Fake fails the test if the user is asked.
        let (session, fake) = session();
        session.observe(&left_fifth(), request(1, Shot::None, None)).unwrap();
        let next_to_it = At::Pixel { x: -100.4, y: 100.0 };
        assert_eq!(session.drag(&left_fifth(), 1, &HIDDEN, &next_to_it, &|| false), Err(Error::DragSamePoint));
        assert!(fake.log().is_empty(), "{:?}", fake.log());
    }

    #[test]
    fn a_real_click_by_ref_aims_inside_the_visible_part() {
        // A window element with a frame, so that it stays e1 under the insets.
        let framed = || Fake { ax_window_size: Some((2000.0, 1000.0)), ..Fake::default() };
        // Hides x < 240: Save, at 200 to 300, keeps its centre and loses its left part.
        let cut = insets(Level::Full, 0.12, 0.0, 0.0);
        let save = At::Element("e2".to_string());
        let (session, fake) = session_with(framed());
        session.observe(&cut, request(1, Shot::None, None)).unwrap();
        session.click(&cut, 1, &save, Button::Left, false, Mode::Auto, &|| false).unwrap();
        // The middle of 240 to 300, at window x 100.
        assert_eq!(fake.log(), ["activate pid 1 window 1", "click 370,170 Left x1"]);

        // Wholly in the hidden strip by the time of the click.
        let moved = Some(Rect { x: 100.0, y: 150.0, width: 100.0, height: 40.0 });
        let (session, fake) = session_with(Fake { button_moved_to: moved, ..framed() });
        session.observe(&cut, request(1, Shot::None, None)).unwrap();
        let click = session.click(&cut, 1, &save, Button::Left, false, Mode::Auto, &|| false);
        assert_eq!(click, Err(Error::RefNotVisible("e2".to_string())));
        assert_eq!(fake.log(), ["activate pid 1 window 1"], "nothing was clicked");

        // Nothing hidden: the same element is clicked at its middle in the window.
        let (session, fake) = session_with(Fake { button_moved_to: moved, ..framed() });
        session.observe(&policy(), request(1, Shot::None, None)).unwrap();
        session.click(&policy(), 1, &save, Button::Left, false, Mode::Auto, &|| false).unwrap();
        assert_eq!(fake.log(), ["activate pid 1 window 1", "click 150,170 Left x1"]);
    }

    #[test]
    fn a_refused_hidden_action_says_why() {
        assert_eq!(
            Error::HiddenActionRefused.to_string(),
            "the user hides this part of the window and did not allow agents to act on hidden parts \
             of this app in this session, so nothing was done; do not try to work around this"
        );
    }
}
