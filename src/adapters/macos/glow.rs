//! The glow along a display's edges that tells the user an agent is at work.
//!
//! Like the cursor (`overlay.rs`) it lives on the main thread, in one
//! click-through window per display, made when the display is first lit.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ptr;
use std::rc::Rc;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSAnimatablePropertyContainer, NSWindow};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGDisplayBounds, CGError, CGGetActiveDisplayList, CGMutablePath};
use objc2_quartz_core::{CALayer, CAShapeLayer};

use super::overlay::{animate, click_through_window, main_display_height};
use crate::ports::{Activity, Rect};

/// Width of the band around the display whose shadow is the glow. All but
/// its inner `LINE` points lie outside the display, so that the glow starts
/// at half strength right at the edge instead of thinning out from a line.
const BAND: f64 = 26.0;
/// Width of the part of the band the display shows: a thin line on the edge.
const LINE: f64 = 2.0;
/// How far the glow reaches in from the line.
const BLUR: f64 = 20.0;
const APPEAR_SECS: f64 = 0.25;
const FADE_SECS: f64 = 0.6;
/// How long the glow stays after the agent's last call before it fades.
const IDLE: Duration = Duration::from_secs(2);
/// More displays than this are not lit.
const MAX_DISPLAYS: usize = 16;

/// The agent's colour (sRGB): the glow while it acts, and its cursor.
pub(super) const TEAL: (f64, f64, f64) = (0.0, 0.85, 0.78);

/// The colour (sRGB) and the opacity of the glow: a faint teal for looking,
/// a stronger one for acting.
fn style(activity: Activity) -> ((f64, f64, f64), f64) {
    match activity {
        Activity::Looking => ((0.45, 0.90, 0.85), 0.5),
        Activity::Acting => (TEAL, 1.0),
    }
}

/// Lights the display showing most of `at`, or every display. Only queues
/// the work on the main thread.
pub(super) fn show(activity: Activity, at: Option<Rect>) {
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let displays = displays();
        let lit = match at {
            Some(frame) => display_of(frame, &displays).into_iter().collect(),
            None => displays,
        };
        let main_height = main_display_height();
        for (id, bounds) in lit {
            let made = EDGES.with_borrow_mut(|edges| {
                if let Entry::Vacant(new) = edges.entry(id) {
                    new.insert(Rc::new(Edge::new(mtm)?));
                }
                edges.get(&id).cloned()
            });
            if let Some(edge) = made {
                edge.show(id, activity, appkit_frame(bounds, main_height));
            }
        }
    });
}

thread_local! {
    /// By display id. Lives on the main thread: only `show` and the fades it
    /// schedules there reach it.
    static EDGES: RefCell<HashMap<u32, Rc<Edge>>> = RefCell::new(HashMap::new());
}

/// Runs `act` on the glow of a display, if it has one. The map is not
/// borrowed meanwhile.
fn with_edge(id: u32, act: impl FnOnce(&Edge)) {
    if let Some(edge) = EDGES.with_borrow(|edges| edges.get(&id).cloned()) {
        act(&edge);
    }
}

struct Edge {
    window: Retained<NSWindow>,
    line: Retained<CAShapeLayer>,
    /// Counts `show` calls, so a fade scheduled by an earlier one can tell
    /// that the glow was asked for again since.
    shown: Cell<u64>,
}

impl Edge {
    fn new(mtm: MainThreadMarker) -> Option<Self> {
        let window = click_through_window(mtm, CGSize::new(1.0, 1.0));
        window.setHasShadow(false);
        window.setAlphaValue(0.0);

        // A band around the window, mostly outside it; its shadow is the glow.
        let line = CAShapeLayer::new();
        line.setFillColor(None);
        line.setLineWidth(BAND);
        line.setShadowOffset(CGSize::new(0.0, 0.0));
        line.setShadowRadius(BLUR);
        line.setShadowOpacity(1.0);
        let root = CALayer::new();
        root.addSublayer(&line);

        let view = window.contentView()?;
        // A layer-hosting view: it shows `root` and draws nothing itself.
        view.setLayer(Some(&root));
        view.setWantsLayer(true);
        Some(Self { window, line, shown: Cell::new(0) })
    }

    /// Lights the display whose AppKit frame is `frame`.
    fn show(&self, id: u32, activity: Activity, frame: CGRect) {
        let shown = self.shown.get() + 1;
        self.shown.set(shown);
        let window = &self.window;
        // Every time: the display may have been resized or moved since.
        window.setFrame_display(frame, false);
        // The layer reaches past the window by the hidden part of the band,
        // whose middle runs half a band inside the layer's edges.
        let outside = BAND - LINE;
        let (width, height) = (frame.size.width + 2.0 * outside, frame.size.height + 2.0 * outside);
        self.line.setFrame(CGRect::new(CGPoint::new(-outside, -outside), CGSize::new(width, height)));
        let (near, right, top) = (BAND / 2.0, width - BAND / 2.0, height - BAND / 2.0);
        let corners =
            [CGPoint::new(near, near), CGPoint::new(right, near), CGPoint::new(right, top), CGPoint::new(near, top)];
        let path = CGMutablePath::new();
        // SAFETY: no transform; `corners` is valid for `corners.len()` points.
        unsafe { CGMutablePath::add_lines(Some(&path), ptr::null(), corners.as_ptr(), corners.len()) };
        CGMutablePath::close_subpath(Some(&path));
        self.line.setPath(Some(&path));

        let ((red, green, blue), opacity) = style(activity);
        let colour = CGColor::new_srgb(red, green, blue, 1.0);
        self.line.setStrokeColor(Some(&colour));
        self.line.setShadowColor(Some(&colour));
        // Does not activate this process, unlike orderFront.
        window.orderFrontRegardless();
        // Also cancels a fade in progress.
        animate(APPEAR_SECS, || window.animator().setAlphaValue(opacity), None);
        if let Ok(when) = DispatchTime::try_from(Duration::from_secs_f64(APPEAR_SECS) + IDLE) {
            let _ = DispatchQueue::main().after(when, move || with_edge(id, |edge| edge.fade(id, shown)));
        }
    }

    /// Fades the glow out, unless it was asked for again after call `shown`.
    fn fade(&self, id: u32, shown: u64) {
        if self.shown.get() != shown {
            return;
        }
        let window = &self.window;
        let done = RcBlock::new(move || {
            with_edge(id, |edge| {
                if edge.shown.get() == shown {
                    edge.window.orderOut(None);
                }
            })
        });
        animate(FADE_SECS, || window.animator().setAlphaValue(0.0), Some(&done));
    }
}

/// The active displays with their bounds in the ports' space, main display first.
fn displays() -> Vec<(u32, Rect)> {
    let mut ids = [0u32; MAX_DISPLAYS];
    let mut count = 0u32;
    // SAFETY: `ids` has room for `MAX_DISPLAYS` ids and `count` is a valid pointer.
    let error = unsafe { CGGetActiveDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count) };
    if error != CGError::Success {
        return Vec::new();
    }
    ids.iter()
        .take(count as usize)
        .map(|&id| {
            let CGRect { origin, size } = CGDisplayBounds(id);
            (id, Rect { x: origin.x, y: origin.y, width: size.width, height: size.height })
        })
        .collect()
}

/// The display showing most of `frame`; the first one if none shows any of
/// it, as for a minimised window.
fn display_of(frame: Rect, displays: &[(u32, Rect)]) -> Option<(u32, Rect)> {
    let shared = |bounds: Rect| {
        let width = (frame.x + frame.width).min(bounds.x + bounds.width) - frame.x.max(bounds.x);
        let height = (frame.y + frame.height).min(bounds.y + bounds.height) - frame.y.max(bounds.y);
        width.max(0.0) * height.max(0.0)
    };
    let mut best = *displays.first()?;
    for &display in &displays[1..] {
        if shared(display.1) > shared(best.1) {
            best = display;
        }
    }
    Some(best)
}

/// A display's bounds in AppKit's space: the same x axis, y up from the
/// bottom of the main display (see `overlay.rs`).
fn appkit_frame(bounds: Rect, main_height: f64) -> CGRect {
    CGRect::new(
        CGPoint::new(bounds.x, main_height - bounds.y - bounds.height),
        CGSize::new(bounds.width, bounds.height),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: (u32, Rect) = (1, Rect { x: 0.0, y: 0.0, width: 1500.0, height: 900.0 });
    /// To the right of the main display, its top 100 points higher.
    const SIDE: (u32, Rect) = (2, Rect { x: 1500.0, y: -100.0, width: 1920.0, height: 1080.0 });

    #[test]
    fn the_display_showing_most_of_the_window_is_lit() {
        let displays = [MAIN, SIDE];
        let window = |x| Rect { x, y: 100.0, width: 800.0, height: 600.0 };
        assert_eq!(display_of(window(100.0), &displays), Some(MAIN));
        assert_eq!(display_of(window(1600.0), &displays), Some(SIDE));
        // Across both: 300 points on the main display, 500 on the other.
        assert_eq!(display_of(window(1200.0), &displays), Some(SIDE));
        // On neither, like a minimised window.
        assert_eq!(display_of(window(-5000.0), &displays), Some(MAIN));
        assert_eq!(display_of(window(100.0), &[]), None);
    }

    #[test]
    fn display_bounds_are_flipped_at_the_main_display() {
        let frame = |(_, bounds): (u32, Rect)| appkit_frame(bounds, 900.0);
        assert_eq!(frame(MAIN), CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1500.0, 900.0)));
        assert_eq!(frame(SIDE), CGRect::new(CGPoint::new(1500.0, -80.0), CGSize::new(1920.0, 1080.0)));
    }
}
