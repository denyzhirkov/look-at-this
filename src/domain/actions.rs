//! Acting on a window: accessibility first, real input as the fallback.

use crate::domain::keys;
use crate::domain::policy::AccessPolicy;
use crate::domain::redact::hides_anything;
use crate::domain::session::{Error, Session};
use crate::domain::snapshot::one_line;
use crate::domain::viewport::{clamp_to_window, intersect};
use crate::domain::visibility::Visibility;
use crate::ports::{
    Activity, Button, ElementHandle, Gesture, Input, Key, KeyCombo, Modifiers, Pace, Point, Rect, UiAction, WindowInfo,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    /// Accessibility where possible, otherwise real pointer and keyboard.
    Auto,
    /// Accessibility only: never touch the pointer or bring the app forward.
    Background,
}

/// Where in the window to act.
#[derive(Debug, PartialEq)]
pub enum At {
    /// An element ref of the latest observe.
    Element(String),
    /// A pixel of the latest window screenshot.
    Pixel { x: f64, y: f64 },
}

/// Where real input will land, as far as it can be known before the window
/// is brought forward.
pub(super) enum Aim<'a> {
    /// The middle of the window.
    Middle,
    /// Points from the window's top-left; `hidden` holds the visibility
    /// under which they lie in a part of the window the user hides.
    Offset { x: f64, y: f64, hidden: Option<Visibility> },
    Element(&'a String, ElementHandle),
}

impl Aim<'_> {
    /// The visibility under which acting here needs the user's leave to act
    /// on hidden parts, if it does.
    pub(super) fn hidden(&self) -> Option<Visibility> {
        match self {
            Self::Offset { hidden, .. } => *hidden,
            _ => None,
        }
    }
}

/// Characters typed between two checks of the emergency stop.
const TYPING_PORTION: usize = 40;
/// A portion of text typed at a human pace: about a second's worth, so the
/// emergency stop still takes effect at once.
const HUMAN_PORTION: usize = 8;
/// How much of a text is typed at a human pace, about 20 s of it (40 s when
/// slow); the rest goes as fast as without it.
const HUMAN_CHARS: usize = 200;

const SELECT_ALL: KeyCombo = KeyCombo {
    modifiers: Modifiers { cmd: true, ctrl: false, alt: false, shift: false },
    key: Key::Char('a'),
};

impl Session {
    /// Returns a sentence saying how the click was delivered. `cancelled`
    /// says whether the request was cancelled while the user was asked
    /// about hidden parts.
    #[expect(clippy::too_many_arguments, reason = "each is one tool parameter, plus the cancellation")]
    pub fn click(
        &self,
        policy: &AccessPolicy,
        window_id: u32,
        at: &At,
        button: Button,
        double: bool,
        mode: Mode,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String, Error> {
        self.ensure_running()?;
        let window = self.allowed_window(policy, window_id)?;
        self.glow(policy, Activity::Acting, &window);
        if let At::Element(reference) = at
            && !double
        {
            let handle = self.element(&window, reference)?;
            let (action, done) = match button {
                Button::Left => (UiAction::Press, "pressed"),
                Button::Right => (UiAction::ShowMenu, "opened the context menu of"),
            };
            let cursor = self.cursor_point(&window, handle);
            if self.ports.actions.perform(handle, action).map_err(Error::System)? {
                self.show_cursor(cursor, Gesture::Click { button, double });
                return Ok(format!("{done} {reference} through accessibility; the pointer was not used"));
            }
        }
        let point = self.real_target(&window, Some(at), mode, cancelled)?;
        self.real_click(&window, point, button, if double { 2 } else { 1 }, policy.pace())?;
        Ok(format!(
            "clicked with the real pointer; {} was brought to the front",
            window.app_name
        ))
    }

    /// Types into `reference`, or into whatever has focus when it is `None`.
    pub fn type_text(
        &self,
        policy: &AccessPolicy,
        window_id: u32,
        reference: Option<&str>,
        text: &str,
        replace: bool,
        mode: Mode,
    ) -> Result<String, Error> {
        self.ensure_running()?;
        let window = self.allowed_window(policy, window_id)?;
        self.glow(policy, Activity::Acting, &window);
        match reference {
            Some(reference) => {
                let handle = self.element(&window, reference)?;
                let cursor = self.cursor_point(&window, handle);
                let inserted = self
                    .ports
                    .actions
                    .insert_text(handle, text, replace)
                    .map_err(Error::System)?;
                if inserted {
                    self.show_cursor(cursor, Gesture::Type);
                    return Ok(format!(
                        "put the text into {reference} through accessibility; the keyboard was not used"
                    ));
                }
                // Real keys go to the focused element, so focus it with a click.
                // A ref never aims at a hidden part, so nothing is asked.
                let at = At::Element(reference.to_string());
                let point = self.real_target(&window, Some(&at), mode, &|| false)?;
                self.real_click(&window, point, Button::Left, 1, policy.pace())?;
            }
            None => {
                if mode == Mode::Background {
                    return Err(Error::NeedsRealInput);
                }
                self.input()?.activate(window.pid, window.id).map_err(Error::System)?;
            }
        }
        if replace {
            self.input()?.press_key(window.pid, SELECT_ALL).map_err(Error::System)?;
        }
        // In portions, so the emergency stop can cut a long text short. Only
        // the start of a long text goes at a human pace, in smaller portions:
        // a call must not take minutes.
        let chars: Vec<char> = text.chars().collect();
        let pace = policy.pace();
        let human = if pace == Pace::Off { 0 } else { chars.len().min(HUMAN_CHARS) };
        let (start, rest) = chars.split_at(human);
        for (chars, size, pace) in [(start, HUMAN_PORTION, pace), (rest, TYPING_PORTION, Pace::Off)] {
            for portion in chars.chunks(size) {
                let portion: String = portion.iter().collect();
                self.input()?.type_text(window.pid, &portion, pace).map_err(Error::System)?;
            }
        }
        Ok(format!(
            "typed with real key events at the cursor; {} was brought to the front",
            window.app_name
        ))
    }

    /// Presses a combination such as `cmd+s` in the window's app.
    pub fn press_key(&self, policy: &AccessPolicy, window_id: u32, keys: &str) -> Result<String, Error> {
        let combo = keys::parse(keys).map_err(Error::BadKeys)?;
        self.ensure_running()?;
        let window = self.allowed_window(policy, window_id)?;
        self.glow(policy, Activity::Acting, &window);
        self.input()?.activate(window.pid, window.id).map_err(Error::System)?;
        self.input()?.press_key(window.pid, combo).map_err(Error::System)?;
        Ok(format!("pressed {keys}; {} was brought to the front", window.app_name))
    }

    /// Scrolls by lines at `at`, or at the middle of the window; `cancelled`
    /// as for [`Session::click`].
    pub fn scroll(
        &self,
        policy: &AccessPolicy,
        window_id: u32,
        at: Option<&At>,
        dx: i32,
        dy: i32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String, Error> {
        self.ensure_running()?;
        let window = self.allowed_window(policy, window_id)?;
        self.glow(policy, Activity::Acting, &window);
        let point = self.real_target(&window, at, Mode::Auto, cancelled)?;
        if !self.input()?.scroll(window.id, point, dx, dy, policy.pace()).map_err(Error::System)? {
            return Err(Error::Covered);
        }
        self.ports.overlay.point_at(point, Gesture::Scroll);
        Ok(format!("scrolled; {} was brought to the front", window.app_name))
    }

    /// Brings a window to the front, including one that is off screen or only
    /// a Stage Manager thumbnail, so it can be observed and acted on.
    pub fn activate(&self, policy: &AccessPolicy, window_id: u32) -> Result<String, Error> {
        self.ensure_running()?;
        let window = self.permitted_window(policy, window_id)?;
        self.input()?.activate(window.pid, window.id).map_err(Error::System)?;
        // Where the window is now: one that was minimised, or a Stage
        // Manager thumbnail, was listed somewhere else at another size.
        let now = self.permitted_window(policy, window_id);
        self.glow(policy, Activity::Acting, now.as_ref().unwrap_or(&window));
        Ok(format!(
            "{} is in front with window {} \"{}\"; observe it to see its current state",
            one_line(&window.app_name),
            window.id,
            one_line(&window.title)
        ))
    }

    /// The real-input port, unless the user has hit the emergency stop. Asked
    /// for anew before every single delivery: bringing a window forward can
    /// take seconds, and that is exactly when a user reaches for the stop.
    pub(super) fn input(&self) -> Result<&dyn Input, Error> {
        self.ensure_running()?;
        Ok(self.ports.input.as_ref())
    }

    /// Refuses once the user has hit the emergency stop.
    pub(super) fn ensure_running(&self) -> Result<(), Error> {
        match self.ports.pause.is_paused() {
            true => Err(Error::Paused),
            false => Ok(()),
        }
    }

    /// Where to show the agent's cursor for an accessibility action on an
    /// element: its centre, if that is where the window is on screen. A window
    /// reduced to a Stage Manager thumbnail still reports its elements at
    /// full-size positions, which would put the cursor over some other app.
    ///
    /// Read before the action: afterwards the app may be busy with what the
    /// action started, and the reply must not wait for it.
    pub(super) fn cursor_point(&self, window: &WindowInfo, handle: ElementHandle) -> Option<Point> {
        let frame = self.ports.actions.frame(handle).ok()??;
        let centre = Point { x: frame.x + frame.width / 2.0, y: frame.y + frame.height / 2.0 };
        let on_screen = window.frame;
        let inside = (on_screen.x..on_screen.x + on_screen.width).contains(&centre.x)
            && (on_screen.y..on_screen.y + on_screen.height).contains(&centre.y);
        inside.then_some(centre)
    }

    /// The cursor marks delivered actions only, so it is shown afterwards.
    pub(super) fn show_cursor(&self, point: Option<Point>, gesture: Gesture) {
        if let Some(point) = point {
            self.ports.overlay.point_at(point, gesture);
        }
    }

    fn real_click(&self, window: &WindowInfo, point: Point, button: Button, count: u8, pace: Pace) -> Result<(), Error> {
        match self.input()?.click(window.id, point, button, count, pace).map_err(Error::System)? {
            true => {
                self.ports.overlay.point_at(point, Gesture::Click { button, double: count > 1 });
                Ok(())
            }
            // The port re-checks before each press, so a refused double click
            // may have delivered its first click.
            false if count > 1 => Err(Error::DoubleClickCovered),
            false => Err(Error::Covered),
        }
    }

    /// Brings the window forward and returns the screen point for real input.
    /// Whether the window is on top there is the input port's check.
    fn real_target(
        &self,
        window: &WindowInfo,
        at: Option<&At>,
        mode: Mode,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Point, Error> {
        if mode == Mode::Background {
            return Err(Error::NeedsRealInput);
        }
        let aim = self.aim(window, at)?;
        if let Some(visibility) = aim.hidden() {
            self.hidden_action_allowed(window, visibility, cancelled)?;
        }
        self.input()?.activate(window.pid, window.id).map_err(Error::System)?;
        let frame = self.current_frame(window)?;
        self.aim_point(window, frame, aim)
    }

    /// The part of finding a point that can be refused without disturbing
    /// the user, so it comes before the window is brought forward.
    pub(super) fn aim<'a>(&self, window: &WindowInfo, at: Option<&'a At>) -> Result<Aim<'a>, Error> {
        match at {
            Some(At::Pixel { x, y }) => {
                let view = self.state.lock().unwrap().view;
                let (_, viewport, visibility) = view.filter(|(id, ..)| *id == window.id).ok_or(Error::NoView)?;
                if let Some((dx, dy)) = viewport.window_point(*x, *y) {
                    return Ok(Aim::Offset { x: dx, y: dy, hidden: None });
                }
                // Past the image but inside the window is a part the user
                // hides, which the agent may act on blind once they allow it.
                let (dx, dy) = viewport.to_window(*x, *y);
                let region = viewport.region;
                let in_window = (0.0..window.frame.width).contains(&dx) && (0.0..window.frame.height).contains(&dy);
                let in_region =
                    (region.x..region.x + region.width).contains(&dx) && (region.y..region.y + region.height).contains(&dy);
                match hides_anything(visibility) && in_window && !in_region {
                    true => Ok(Aim::Offset { x: dx, y: dy, hidden: Some(visibility) }),
                    false => Err(Error::PointOutside),
                }
            }
            Some(At::Element(reference)) => Ok(Aim::Element(reference, self.element(window, reference)?)),
            None => Ok(Aim::Middle),
        }
    }

    /// The screen point of `aim` in the window's current `frame`. Read only
    /// once the window is in front: bringing an app forward can move its
    /// windows (Stage Manager), and content may have scrolled since observe.
    pub(super) fn aim_point(&self, window: &WindowInfo, frame: Rect, aim: Aim) -> Result<Point, Error> {
        let (reference, handle) = match aim {
            Aim::Middle => return Ok(Point { x: frame.x + frame.width / 2.0, y: frame.y + frame.height / 2.0 }),
            Aim::Offset { x, y, .. } => return Ok(Point { x: frame.x + x, y: frame.y + y }),
            Aim::Element(reference, handle) => (reference, handle),
        };
        // The middle of the part inside the window: a document view can be
        // far taller than the window, with its own middle off-screen. When
        // the user hides parts of it, the middle of the part they let the
        // agent see: since observe the element may have scrolled into one.
        let live = self.live_frame(window, reference)?;
        let relative = Rect { x: live.x - frame.x, y: live.y - frame.y, ..live };
        let visible = clamp_to_window(relative, frame.width, frame.height)
            .and_then(|inside| match self.shown_region(window) {
                Some(region) => intersect(inside, region),
                None => Some(inside),
            })
            .ok_or_else(|| Error::RefNotVisible(reference.clone()))?;
        let point = Point {
            x: frame.x + visible.x + visible.width / 2.0,
            y: frame.y + visible.y + visible.height / 2.0,
        };
        // Inside the window the element can still be clipped by a scroll view
        // or lie under a popover; then the click would land on something else.
        match self.ports.actions.is_at(handle, point).map_err(Error::System)? {
            true => Ok(point),
            false => Err(Error::Obscured(reference.clone())),
        }
    }

    /// The window's frame now, provided it still belongs to the same process.
    pub(super) fn current_frame(&self, window: &WindowInfo) -> Result<Rect, Error> {
        self.ports
            .windows
            .windows()
            .map_err(Error::System)?
            .into_iter()
            .find(|w| w.id == window.id && w.pid == window.pid)
            .map(|w| w.frame)
            .ok_or(Error::WindowNotFound(window.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::domain::testing::{Fake, observed, policy, session_with};

    const SAVE: &str = "e2";

    fn save() -> At {
        At::Element(SAVE.to_string())
    }

    #[test]
    fn click_prefers_accessibility_and_leaves_the_pointer_alone() {
        let (session, fake) = observed(Fake { accessible: true, ..Fake::default() });
        session.click(&policy(), 1, &save(), Button::Left, false, Mode::Background, &|| false).unwrap();
        session.click(&policy(), 1, &save(), Button::Right, false, Mode::Auto, &|| false).unwrap();
        assert_eq!(fake.log(), ["ax Press 107", "ax ShowMenu 107"]);
    }

    #[test]
    fn the_agent_cursor_is_shown_wherever_an_action_lands() {
        let centre = Point { x: 350.0, y: 170.0 };
        let (session, fake) = observed(Fake { accessible: true, ..Fake::default() });
        session.click(&policy(), 1, &save(), Button::Left, false, Mode::Auto, &|| false).unwrap();
        session.type_text(&policy(), 1, Some(SAVE), "hi", false, Mode::Auto).unwrap();
        assert_eq!(*fake.pointed.lock().unwrap(), [centre, centre]);

        let (session, fake) = observed(Fake::default());
        session.click(&policy(), 1, &save(), Button::Left, false, Mode::Auto, &|| false).unwrap();
        session.scroll(&policy(), 1, None, 0, 3, &|| false).unwrap();
        assert_eq!(*fake.pointed.lock().unwrap(), [centre, Point { x: 1100.0, y: 550.0 }]);

        // An element reported outside the window's on-screen frame (the
        // window is a thumbnail elsewhere) is acted on but not pointed at.
        let far = Rect { x: 5000.0, y: 150.0, width: 100.0, height: 40.0 };
        let (session, fake) =
            observed(Fake { accessible: true, button_moved_to: Some(far), ..Fake::default() });
        session.click(&policy(), 1, &save(), Button::Left, false, Mode::Auto, &|| false).unwrap();
        assert_eq!(fake.log(), ["ax Press 107"]);
        assert!(fake.pointed.lock().unwrap().is_empty());

        // Refused actions show nothing.
        let (session, fake) = observed(Fake::default());
        let _ = session.click(&policy(), 1, &save(), Button::Left, false, Mode::Background, &|| false);
        let _ = session.click(&policy(), 2, &save(), Button::Left, false, Mode::Auto, &|| false);
        assert!(fake.pointed.lock().unwrap().is_empty());
    }

    #[test]
    fn the_hint_names_what_was_done() {
        let left = Gesture::Click { button: Button::Left, double: false };
        let right = Gesture::Click { button: Button::Right, double: false };
        for accessible in [true, false] {
            let (session, fake) = observed(Fake { accessible, ..Fake::default() });
            session.click(&policy(), 1, &save(), Button::Left, false, Mode::Auto, &|| false).unwrap();
            session.click(&policy(), 1, &save(), Button::Right, false, Mode::Auto, &|| false).unwrap();
            session.click(&policy(), 1, &save(), Button::Left, true, Mode::Auto, &|| false).unwrap();
            session.scroll(&policy(), 1, None, 0, 3, &|| false).unwrap();
            let double = Gesture::Click { button: Button::Left, double: true };
            assert_eq!(*fake.gestures.lock().unwrap(), [left, right, double, Gesture::Scroll]);
        }
    }

    #[test]
    fn click_falls_back_to_the_real_pointer_at_the_element_centre() {
        let (session, fake) = observed(Fake::default());
        session.click(&policy(), 1, &save(), Button::Left, false, Mode::Auto, &|| false).unwrap();
        // A double click has no accessibility equivalent, even on an accessible element.
        session.click(&policy(), 1, &save(), Button::Left, true, Mode::Auto, &|| false).unwrap();
        assert_eq!(
            fake.log(),
            [
                "activate pid 1 window 1",
                "click 350,170 Left x1",
                "activate pid 1 window 1",
                "click 350,170 Left x2",
            ]
        );
    }

    #[test]
    fn real_click_follows_an_element_that_moved_since_observe() {
        let moved = Rect { x: 300.0, y: 550.0, width: 100.0, height: 40.0 };
        let (session, fake) = observed(Fake { button_moved_to: Some(moved), ..Fake::default() });
        session.click(&policy(), 1, &save(), Button::Left, false, Mode::Auto, &|| false).unwrap();
        assert_eq!(fake.log()[1], "click 350,570 Left x1");
    }

    #[test]
    fn real_click_aims_at_the_visible_part_of_an_oversized_element() {
        // 5000 pt tall, starting 100 pt below the top of the 1000 pt window at y=50.
        let tall = Rect { x: 300.0, y: 150.0, width: 100.0, height: 5000.0 };
        let (session, fake) = observed(Fake { button_moved_to: Some(tall), ..Fake::default() });
        session.click(&policy(), 1, &save(), Button::Left, false, Mode::Auto, &|| false).unwrap();
        // Visible part spans screen y 150..1050, so its middle is 600.
        assert_eq!(fake.log()[1], "click 350,600 Left x1");

        let below = Rect { x: 300.0, y: 2000.0, width: 100.0, height: 40.0 };
        let (session, _) = observed(Fake { button_moved_to: Some(below), ..Fake::default() });
        assert_eq!(
            session.click(&policy(), 1, &save(), Button::Left, false, Mode::Auto, &|| false),
            Err(Error::RefNotVisible(SAVE.to_string()))
        );
    }

    #[test]
    fn background_mode_never_uses_real_input() {
        let (session, fake) = observed(Fake::default());
        let p = policy();
        assert_eq!(
            session.click(&p, 1, &save(), Button::Left, false, Mode::Background, &|| false),
            Err(Error::NeedsRealInput)
        );
        assert_eq!(
            session.type_text(&p, 1, Some(SAVE), "hi", false, Mode::Background),
            Err(Error::NeedsRealInput)
        );
        assert_eq!(session.type_text(&p, 1, None, "hi", false, Mode::Background), Err(Error::NeedsRealInput));
        assert!(fake.log().is_empty());
    }

    #[test]
    fn pixel_click_maps_screenshot_pixels_to_the_screen() {
        let (session, fake) = observed(Fake::default());
        // Half scale: pixel (125,60) is window point (250,120), window at (100,50).
        let at = At::Pixel { x: 125.0, y: 60.0 };
        session.click(&policy(), 1, &at, Button::Left, false, Mode::Auto, &|| false).unwrap();
        assert_eq!(fake.log()[1], "click 350,170 Left x1");

        let outside = At::Pixel { x: 1000.0, y: 60.0 };
        assert_eq!(
            session.click(&policy(), 1, &outside, Button::Left, false, Mode::Auto, &|| false),
            Err(Error::PointOutside)
        );
    }

    #[test]
    fn pixel_click_needs_a_prior_observe_of_that_window() {
        let (session, _) = session_with(Fake::default());
        let at = At::Pixel { x: 10.0, y: 10.0 };
        assert_eq!(session.click(&policy(), 1, &at, Button::Left, false, Mode::Auto, &|| false), Err(Error::NoView));
    }

    #[test]
    fn real_input_is_refused_when_another_window_is_on_top() {
        let (session, fake) = observed(Fake { covered: true, ..Fake::default() });
        assert_eq!(
            session.click(&policy(), 1, &save(), Button::Left, false, Mode::Auto, &|| false),
            Err(Error::Covered)
        );
        assert_eq!(
            session.click(&policy(), 1, &save(), Button::Left, true, Mode::Auto, &|| false),
            Err(Error::DoubleClickCovered)
        );
        assert_eq!(session.scroll(&policy(), 1, None, 0, 3, &|| false), Err(Error::Covered));
        assert!(fake.log().iter().all(|entry| entry.starts_with("activate")), "{:?}", fake.log());
        assert!(fake.pointed.lock().unwrap().is_empty(), "nothing was delivered, so no cursor");
    }

    #[test]
    fn real_click_is_refused_when_the_element_is_not_what_is_shown_there() {
        let (session, fake) = observed(Fake { obscured: true, ..Fake::default() });
        assert_eq!(
            session.click(&policy(), 1, &save(), Button::Left, false, Mode::Auto, &|| false),
            Err(Error::Obscured(SAVE.to_string()))
        );
        assert_eq!(fake.log(), ["activate pid 1 window 1"]);
    }

    #[test]
    fn requests_that_cannot_work_do_not_bring_the_app_forward() {
        let (session, fake) = observed(Fake::default());
        let outside = At::Pixel { x: 1000.0, y: 60.0 };
        let stale = At::Element("e1000".to_string());
        assert!(session.click(&policy(), 1, &outside, Button::Left, false, Mode::Auto, &|| false).is_err());
        assert!(session.scroll(&policy(), 1, Some(&stale), 0, 1, &|| false).is_err());
        assert!(session.press_key(&policy(), 1, "cmd+nope").is_err());
        assert!(fake.log().is_empty(), "{:?}", fake.log());
    }

    #[test]
    fn actions_on_apps_that_are_not_allowed_touch_nothing() {
        let (session, fake) = observed(Fake { accessible: true, ..Fake::default() });
        let p = policy();
        let pixel = At::Pixel { x: 10.0, y: 10.0 };
        assert_eq!(
            session.click(&p, 2, &pixel, Button::Left, false, Mode::Auto, &|| false),
            Err(Error::NotAllowed("com.apple.Notes".to_string()))
        );
        assert_eq!(
            session.type_text(&p, 3, None, "rm -rf", false, Mode::Auto),
            Err(Error::Forbidden("com.apple.Terminal".to_string()))
        );
        assert!(matches!(session.press_key(&p, 2, "cmd+a"), Err(Error::NotAllowed(_))));
        assert!(matches!(session.scroll(&p, 4, None, 0, 1, &|| false), Err(Error::Unidentified(_))));
        // A ref of window 1 must not act when another window is named.
        assert!(matches!(
            session.click(&p, 2, &save(), Button::Left, false, Mode::Auto, &|| false),
            Err(Error::NotAllowed(_))
        ));
        assert!(fake.log().is_empty(), "{:?}", fake.log());
    }

    #[test]
    fn text_goes_through_accessibility_or_is_typed_after_focusing() {
        let (session, fake) = observed(Fake { accessible: true, ..Fake::default() });
        session.type_text(&policy(), 1, Some(SAVE), "hi", true, Mode::Auto).unwrap();
        assert_eq!(fake.log(), ["ax insert 107 \"hi\" replace=true"]);

        let (session, fake) = observed(Fake::default());
        session.type_text(&policy(), 1, Some(SAVE), "hi", true, Mode::Auto).unwrap();
        session.type_text(&policy(), 1, None, "yo", false, Mode::Auto).unwrap();
        assert_eq!(
            fake.log(),
            [
                "activate pid 1 window 1",
                "click 350,170 Left x1",
                "key pid 1 cmd+Char('a')",
                "type pid 1 \"hi\"",
                "activate pid 1 window 1",
                "type pid 1 \"yo\"",
            ]
        );
    }

    #[test]
    fn real_input_goes_at_the_pace_the_user_asks_for() {
        let human = AccessPolicy::new(&Config {
            allowed_apps: vec!["com.apple.TextEdit".to_string()],
            humanize: Pace::Natural,
            ..Config::default()
        });
        let (session, fake) = observed(Fake::default());
        let text = "x".repeat(HUMAN_CHARS + 50);
        session.type_text(&human, 1, Some(SAVE), &text, false, Mode::Auto).unwrap();
        session.scroll(&human, 1, None, 0, 3, &|| false).unwrap();
        let log = fake.log();
        assert_eq!(log[..2], ["activate pid 1 window 1", "click 350,170 Left x1 at a natural pace"]);
        // The start in small portions at the user's pace, the rest as without it.
        let typed: Vec<&str> = log.iter().filter(|line| line.starts_with("type")).map(|line| line.as_str()).collect();
        let portion = |chars| format!("type pid 1 {:?}", "x".repeat(chars));
        assert_eq!(typed.len(), HUMAN_CHARS / HUMAN_PORTION + 2);
        assert!(typed[..25].iter().all(|line| *line == portion(HUMAN_PORTION) + " at a natural pace"));
        assert_eq!(typed[25..], [portion(40), portion(10)]);
        assert_eq!(log.last().unwrap(), "scroll 1100,550 by 0,3 at a natural pace");

        // Accessibility uses neither the keyboard nor the pointer, so it has no pace.
        let (session, fake) = observed(Fake { accessible: true, ..Fake::default() });
        session.type_text(&human, 1, Some(SAVE), "hi", true, Mode::Auto).unwrap();
        assert_eq!(fake.log(), ["ax insert 107 \"hi\" replace=true"]);
    }

    #[test]
    fn keys_and_scroll_use_real_input_in_the_target_app() {
        let (session, fake) = observed(Fake::default());
        session.press_key(&policy(), 1, "cmd+shift+s").unwrap();
        session.scroll(&policy(), 1, None, 0, 3, &|| false).unwrap();
        assert_eq!(
            fake.log(),
            [
                "activate pid 1 window 1",
                "key pid 1 cmd+shift+Char('s')",
                "activate pid 1 window 1",
                // The middle of the 2000x1000 window at (100,50).
                "scroll 1100,550 by 0,3",
            ]
        );
        assert!(matches!(session.press_key(&policy(), 1, "cmd+nope"), Err(Error::BadKeys(_))));
    }

    #[test]
    fn emergency_stop_refuses_every_action_and_cuts_typing_short() {
        let (session, fake) = observed(Fake { accessible: true, ..Fake::default() });
        *fake.paused.lock().unwrap() = true;
        let p = policy();
        assert_eq!(session.click(&p, 1, &save(), Button::Left, false, Mode::Auto, &|| false), Err(Error::Paused));
        assert_eq!(session.type_text(&p, 1, Some(SAVE), "hi", false, Mode::Auto), Err(Error::Paused));
        assert_eq!(session.press_key(&p, 1, "enter"), Err(Error::Paused));
        assert_eq!(session.scroll(&p, 1, None, 0, 1, &|| false), Err(Error::Paused));
        assert!(fake.log().is_empty(), "{:?}", fake.log());

        // The user stops the agent while it is bringing the app forward:
        // nothing after that may be delivered.
        let stopped_while_activating = || observed(Fake { pause_once_activated: true, ..Fake::default() });
        let (session, fake) = stopped_while_activating();
        assert_eq!(session.click(&p, 1, &save(), Button::Left, false, Mode::Auto, &|| false), Err(Error::Paused));
        assert_eq!(fake.log(), ["activate pid 1 window 1"]);
        let (session, fake) = stopped_while_activating();
        assert_eq!(session.press_key(&p, 1, "enter"), Err(Error::Paused));
        assert_eq!(session.scroll(&p, 1, None, 0, 1, &|| false), Err(Error::Paused));
        assert_eq!(session.type_text(&p, 1, None, "hi", true, Mode::Auto), Err(Error::Paused));
        assert_eq!(fake.log(), ["activate pid 1 window 1"], "later actions are refused at once");

        // The user stops the agent while it is typing a long text.
        let (session, fake) = observed(Fake { pause_once_typing: true, ..Fake::default() });
        let long = "x".repeat(100);
        assert_eq!(session.type_text(&p, 1, None, &long, false, Mode::Auto), Err(Error::Paused));
        assert_eq!(fake.log(), ["activate pid 1 window 1".to_string(), format!("type pid 1 {:?}", "x".repeat(40))]);
    }

    #[test]
    fn actions_on_an_off_screen_window_touch_nothing() {
        let (session, fake) = session_with(Fake { accessible: true, off_screen: vec![1], ..Fake::default() });
        let p = policy();
        let pixel = At::Pixel { x: 10.0, y: 10.0 };
        assert_eq!(session.click(&p, 1, &pixel, Button::Left, false, Mode::Auto, &|| false), Err(Error::OffScreen(1)));
        assert_eq!(session.type_text(&p, 1, None, "hi", false, Mode::Auto), Err(Error::OffScreen(1)));
        assert_eq!(session.press_key(&p, 1, "enter"), Err(Error::OffScreen(1)));
        assert_eq!(session.scroll(&p, 1, None, 0, 1, &|| false), Err(Error::OffScreen(1)));
        assert!(fake.log().is_empty(), "{:?}", fake.log());
        assert!(fake.pointed.lock().unwrap().is_empty());
    }

    #[test]
    fn activate_brings_allowed_windows_forward_wherever_they_are() {
        let (session, fake) = session_with(Fake::default());
        let done = session.activate(&policy(), 1).unwrap();
        assert!(done.contains("com.apple.TextEdit") && done.contains("window 1"), "{done}");

        let (session, fake_off) = session_with(Fake { off_screen: vec![1], ..Fake::default() });
        session.activate(&policy(), 1).unwrap();
        assert_eq!(fake.log(), ["activate pid 1 window 1"]);
        assert_eq!(fake_off.log(), ["activate pid 1 window 1"]);
    }

    #[test]
    fn activate_is_refused_for_apps_that_are_not_allowed_and_when_paused() {
        let (session, fake) = session_with(Fake { off_screen: vec![2], ..Fake::default() });
        let p = policy();
        assert_eq!(session.activate(&p, 2), Err(Error::NotAllowed("com.apple.Notes".to_string())));
        assert_eq!(session.activate(&p, 3), Err(Error::Forbidden("com.apple.Terminal".to_string())));
        assert!(matches!(session.activate(&p, 4), Err(Error::Unidentified(_))));
        assert_eq!(session.activate(&p, 9), Err(Error::WindowNotFound(9)));
        *fake.paused.lock().unwrap() = true;
        assert_eq!(session.activate(&p, 1), Err(Error::Paused));
        assert!(fake.log().is_empty(), "{:?}", fake.log());
    }

    #[test]
    fn stale_ref_is_refused_before_anything_happens() {
        let (session, fake) = observed(Fake { accessible: true, ..Fake::default() });
        assert_eq!(
            session.click(&policy(), 1, &At::Element("e1000".to_string()), Button::Left, false, Mode::Auto, &|| false),
            Err(Error::StaleRef("e1000".to_string()))
        );
        assert!(fake.log().is_empty());
    }
}
