//! The glow around what the agent may see of a window, which tells the user
//! an agent is at work there.
//!
//! Like the cursor (`overlay.rs`) it lives on the main thread, in one
//! click-through window made on first use, laid exactly over what is outlined.

use std::cell::{Cell, OnceCell};
use std::ptr;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSAnimatablePropertyContainer, NSWindow};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGMutablePath};
use objc2_quartz_core::{CALayer, CAShapeLayer};

use super::overlay::{animate, click_through_window, main_display_height};
use crate::ports::{Activity, Rect};

/// Width of the band around the outlined part whose shadow is the glow. All
/// but its inner `LINE` points lie outside the part, where the window cuts
/// them off, so that the glow starts at half strength right at the edge
/// instead of thinning out from a line.
const BAND: f64 = 26.0;
/// Width of the part of the band that shows: a thin line on the edge.
const LINE: f64 = 2.0;
/// How far the glow reaches in from the line.
const BLUR: f64 = 20.0;
const APPEAR_SECS: f64 = 0.25;
const FADE_SECS: f64 = 0.6;
/// How long the glow stays after the agent's last call before it fades.
const IDLE: Duration = Duration::from_secs(2);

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

/// Outlines `at`, given in the ports' space. Only queues the work on the
/// main thread.
pub(super) fn show(activity: Activity, at: Rect) {
    DispatchQueue::main().exec_async(move || {
        let frame = appkit_frame(at, main_display_height());
        with_edge(|edge| edge.show(activity, frame));
    });
}

thread_local! {
    /// Lives on the main thread: `with_edge` reaches it only there.
    static EDGE: OnceCell<Option<Edge>> = const { OnceCell::new() };
}

/// Runs `act` on the glow, creating it on first use. Does nothing off the
/// main thread or if AppKit could not make the window.
fn with_edge(act: impl FnOnce(&Edge)) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    EDGE.with(|edge| {
        if let Some(edge) = edge.get_or_init(|| Edge::new(mtm)) {
            act(edge);
        }
    });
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

    /// Outlines the part of the screen whose AppKit frame is `frame`.
    fn show(&self, activity: Activity, frame: CGRect) {
        let shown = self.shown.get() + 1;
        self.shown.set(shown);
        let window = &self.window;
        // Every time: the window may have been resized or moved since.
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
            let _ = DispatchQueue::main().after(when, move || with_edge(|edge| edge.fade(shown)));
        }
    }

    /// Fades the glow out, unless it was asked for again after call `shown`.
    fn fade(&self, shown: u64) {
        if self.shown.get() != shown {
            return;
        }
        let window = &self.window;
        let done = RcBlock::new(move || {
            with_edge(|edge| {
                if edge.shown.get() == shown {
                    edge.window.orderOut(None);
                }
            })
        });
        animate(FADE_SECS, || window.animator().setAlphaValue(0.0), Some(&done));
    }
}

/// A rectangle of the ports' space in AppKit's: the same x axis, y up from
/// the bottom of the main display (see `overlay.rs`).
fn appkit_frame(bounds: Rect, main_height: f64) -> CGRect {
    CGRect::new(
        CGPoint::new(bounds.x, main_height - bounds.y - bounds.height),
        CGSize::new(bounds.width, bounds.height),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rectangles_are_flipped_at_the_main_display() {
        let frame = |x, y, width, height| appkit_frame(Rect { x, y, width, height }, 900.0);
        // A window 100 points below the top of the main display.
        assert_eq!(frame(200.0, 100.0, 800.0, 600.0), CGRect::new(CGPoint::new(200.0, 200.0), CGSize::new(800.0, 600.0)));
        // On a display to the right whose top is 100 points higher.
        assert_eq!(frame(1500.0, -100.0, 1920.0, 1080.0), CGRect::new(CGPoint::new(1500.0, -80.0), CGSize::new(1920.0, 1080.0)));
    }
}
