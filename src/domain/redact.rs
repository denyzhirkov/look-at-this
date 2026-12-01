//! Cutting what the user hides of a window out of its tree and its image,
//! before anything of them reaches the agent.

use crate::domain::snapshot::INTERACTIVE_ROLES;
use crate::domain::viewport::intersect;
use crate::domain::visibility::{Insets, Level, Visibility};
use crate::ports::{Rect, UiNode};

/// Shown to the agent instead of a window title the user hides.
pub const HIDDEN_TITLE: &str = "(title hidden)";

const WEB_AREA: &str = "AXWebArea";
/// Parts of a window drawn over or beside the page that show no text. The
/// adapter reports a scroll bar's position as a value such as "0.35", and a
/// web view's scroll bars overlay the page's edges.
const NOT_CHROME: [&str; 3] = ["AXScrollBar", "AXValueIndicator", "AXSplitter"];
/// Rounding slack when snapping to whole points, so that 0.12 * 2000 is 240.
const SLACK: f64 = 1e-6;

#[derive(Debug)]
pub struct Redacted {
    /// The tree with every hidden node turned into a plain container, which
    /// the snapshot drops while still taking in its children.
    pub root: UiNode,
    /// The part of the window the agent may see, in whole points relative to
    /// the window's top-left; tree coordinates are given in it.
    pub region: Rect,
    /// Why no pixels of the window may be shown, if they may not: `region`
    /// may then still hold some of what is hidden.
    pub no_image: Option<NoImage>,
}

/// Why the tree of a window may be shown but no image of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NoImage {
    /// The title is hidden and the title bar could not be located.
    TitleBarUnknown,
    /// Only page content may be seen, and other parts of the window are drawn
    /// over the page where they cannot be cut away.
    PageCovered,
}

/// Why nothing of a window may be shown.
#[derive(Debug, PartialEq)]
pub enum Hidden {
    /// Only page content may be seen, and the window shows none.
    NoContent,
    /// The insets leave less than a point of the window.
    TooSmall,
}

/// Whether the user hides anything of windows with this visibility.
pub fn hides_anything(visibility: Visibility) -> bool {
    visibility.level != Level::Full || visibility.insets != Insets::default()
}

/// A `width` x `height` window less the strips `insets` hide, in whole
/// window-relative points; `None` if less than a point is left.
pub fn inset_region(width: f64, height: f64, insets: Insets) -> Option<Rect> {
    let x = insets.left * width;
    let y = insets.top * height;
    let rect = Rect { x, y, width: width - x - insets.right * width, height: height - y - insets.bottom * height };
    snapped(rect, width, height)
}

/// What the agent may see of a window at `window` (screen points) whose real
/// title is `title`: the tree with everything else hidden, and the visible
/// region. Hidden text is removed here, before the snapshot is built, so that
/// no filter can be used to probe for it.
pub fn redact(mut root: UiNode, window: Rect, title: &str, visibility: Visibility) -> Result<Redacted, Hidden> {
    let (width, height) = (window.width, window.height);
    let whole = Rect { x: 0.0, y: 0.0, width, height };
    let insets = visibility.insets;
    let inset = inset_region(width, height, insets).ok_or(Hidden::TooSmall)?;
    let relative = |frame: Rect| Rect { x: frame.x - window.x, y: frame.y - window.y, ..frame };
    let title = title.trim();
    // Elements are judged against `shown`; `region` is what pixels may show.
    let mut shown = inset;
    let mut region = inset;
    let mut strip_cut = false;
    let mut no_image = None;
    match visibility.level {
        Level::Full => {}
        Level::Title => {
            let title_frames = hide_titled(&mut root, title);
            // A top inset is the user's own say on where the title bar ends.
            if insets.top == 0.0 && !title.is_empty() {
                // Only nodes lying wholly in the top third: a web area named
                // after the page reaches far down, and is not the title bar.
                let bar_bottom = title_frames
                    .into_iter()
                    .map(relative)
                    .map(|frame| frame.y + frame.height)
                    .filter(|&bottom| bottom > 0.0 && bottom <= height / 3.0)
                    .reduce(f64::max);
                match bar_bottom {
                    Some(bottom) => {
                        let top = bottom.max(inset.y);
                        let below = Rect { y: top, height: inset.y + inset.height - top, ..inset };
                        region = snapped(below, width, height).ok_or(Hidden::TooSmall)?;
                        shown = region;
                        strip_cut = true;
                    }
                    None => no_image = Some(NoImage::TitleBarUnknown),
                }
            }
        }
        Level::Content => {
            let mut page = take_page(root, whole, &relative)?;
            // Browsers name the web area after the page.
            page.root.title.clear();
            page.root.description.clear();
            page.root.value.clear();
            for child in &mut page.root.children {
                hide_titled_below(child, title, &mut Vec::new());
            }
            region = intersect(page.frame, inset)
                .and_then(|r| snapped(r, width, height))
                .ok_or(Hidden::NoContent)?;
            match uncover(region, &page.chrome, width, height) {
                Some(uncovered) => region = uncovered,
                None => no_image = Some(NoImage::PageCovered),
            }
            root = UiNode { role: "AXGroup".to_string(), children: vec![page.root], ..UiNode::default() };
        }
    }
    if insets != Insets::default() || strip_cut {
        hide_outside(&mut root, shown, whole, &relative);
    }
    Ok(Redacted { root, region, no_image })
}

/// Hides every node below the root that shows the window title, and returns
/// their frames; the root keeps its role but loses its title.
fn hide_titled(root: &mut UiNode, title: &str) -> Vec<Rect> {
    root.title.clear();
    let mut frames = Vec::new();
    if !title.is_empty() {
        for text in [&mut root.description, &mut root.value] {
            if text.contains(title) {
                text.clear();
            }
        }
    }
    for child in &mut root.children {
        hide_titled_below(child, title, &mut frames);
    }
    frames
}

/// Hides the node if it shows the window title, collecting its frame, and
/// judges its children the same way. A node keeping its role and ref with
/// only the text blanked would still give the title away through live reads
/// and where it is drawn.
fn hide_titled_below(node: &mut UiNode, title: &str, frames: &mut Vec<Rect>) {
    if !title.is_empty() && [&node.title, &node.description, &node.value].iter().any(|text| text.contains(title)) {
        frames.extend(node.frame);
        hide(node);
    }
    for child in &mut node.children {
        hide_titled_below(child, title, frames);
    }
}

/// The web area the agent may see, and what else the window draws.
struct Page {
    root: UiNode,
    /// Its frame cut to the window and to every enclosing frame, in
    /// window-relative points.
    frame: Rect,
    /// Frames, cut to the window, of discarded nodes that show something.
    chrome: Vec<Rect>,
}

/// Takes the largest top-level web area out of the tree. The others are
/// chrome: side panels such as history or developer tools are web areas too.
fn take_page(root: UiNode, whole: Rect, relative: &impl Fn(Rect) -> Rect) -> Result<Page, Hidden> {
    let mut found = Vec::new();
    find_web_areas(&root, whole, relative, &mut Vec::new(), &mut found);
    let area = |r: &Rect| r.width * r.height;
    let (path, frame) = found
        .into_iter()
        .reduce(|best, next| if area(&next.1) > area(&best.1) { next } else { best })
        .ok_or(Hidden::NoContent)?;
    let mut chrome = Vec::new();
    let root = split(root, &path, whole, relative, &mut chrome).ok_or(Hidden::NoContent)?;
    Ok(Page { root, frame, chrome })
}

/// The path to and visible frame of every top-level web area with a frame.
/// A web area is cut by its ancestors' frames: an enclosing scroll area is
/// the real viewport of a page reported at its full document size.
fn find_web_areas(
    node: &UiNode,
    clip: Rect,
    relative: &impl Fn(Rect) -> Rect,
    path: &mut Vec<usize>,
    found: &mut Vec<(Vec<usize>, Rect)>,
) {
    let clip = match node.frame {
        Some(frame) => match intersect(relative(frame), clip) {
            Some(cut) => cut,
            None => return,
        },
        None => clip,
    };
    if node.role == WEB_AREA {
        if node.frame.is_some() {
            found.push((path.clone(), clip));
        }
        return;
    }
    for (index, child) in node.children.iter().enumerate() {
        path.push(index);
        find_web_areas(child, clip, relative, path, found);
        path.pop();
    }
}

/// The node `path` leads to; everything off the path, but not the nodes on
/// it, goes into `chrome`.
fn split(
    mut node: UiNode,
    path: &[usize],
    whole: Rect,
    relative: &impl Fn(Rect) -> Rect,
    chrome: &mut Vec<Rect>,
) -> Option<UiNode> {
    let Some((&next, rest)) = path.split_first() else { return Some(node) };
    let mut kept = None;
    for (index, child) in std::mem::take(&mut node.children).into_iter().enumerate() {
        if index == next {
            kept = split(child, rest, whole, relative, chrome);
        } else {
            collect_chrome(&child, whole, relative, chrome);
        }
    }
    kept
}

/// Frames of the nodes of this subtree that have text, can be acted on or
/// are another web area: what must not show in an image of the page. Scroll
/// bars and splitters, with all they hold, are left out.
fn collect_chrome(node: &UiNode, whole: Rect, relative: &impl Fn(Rect) -> Rect, chrome: &mut Vec<Rect>) {
    if NOT_CHROME.contains(&node.role.as_str()) {
        return;
    }
    let rendered = node.role.strip_prefix("AX").unwrap_or(&node.role).to_lowercase();
    let shows = node.role == WEB_AREA
        || INTERACTIVE_ROLES.contains(&rendered.as_str())
        || [&node.title, &node.description, &node.value].iter().any(|text| !text.is_empty());
    if shows && let Some(cut) = node.frame.and_then(|frame| intersect(relative(frame), whole)) {
        chrome.push(cut);
    }
    for child in &node.children {
        collect_chrome(child, whole, relative, chrome);
    }
}

/// `region` cut free of the chrome drawn over it: chrome in its upper half
/// moves its top down, other chrome its bottom up. `None` if some is left
/// over it, or too little of it is.
fn uncover(region: Rect, chrome: &[Rect], width: f64, height: f64) -> Option<Rect> {
    let mut top = region.y;
    let mut bottom = region.y + region.height;
    for c in chrome {
        let now = Rect { y: top, height: bottom - top, ..region };
        if intersect(*c, now).is_none() {
            continue;
        }
        if c.y + c.height / 2.0 < top + (bottom - top) / 2.0 {
            top = c.y + c.height;
        } else {
            bottom = c.y;
        }
        if bottom - top < 1.0 {
            return None;
        }
    }
    let uncovered = snapped(Rect { y: top, height: bottom - top, ..region }, width, height)?;
    // With the slack of the snapping: chrome ending a rounding error past a
    // whole point does not cover the region snapped to that point.
    let covers = |c: &Rect| intersect(*c, uncovered).is_some_and(|o| o.width > SLACK && o.height > SLACK);
    (!chrome.iter().any(covers)).then_some(uncovered)
}

/// Hides every node whose frame, cut to the window, does not have its centre
/// inside `shown`, and every node without a frame. The centre of the cut
/// frame rather than the whole frame: apps report scrolled content with
/// frames far larger than the window. A node kept while reaching into what
/// is hidden loses its value, which may hold text drawn there.
fn hide_outside(node: &mut UiNode, shown: Rect, whole: Rect, relative: &impl Fn(Rect) -> Rect) {
    let right = shown.x + shown.width;
    let bottom = shown.y + shown.height;
    match node.frame.and_then(|frame| intersect(relative(frame), whole)) {
        Some(cut)
            if (shown.x..right).contains(&(cut.x + cut.width / 2.0))
                && (shown.y..bottom).contains(&(cut.y + cut.height / 2.0)) =>
        {
            let inside = cut.x >= shown.x && cut.y >= shown.y && cut.x + cut.width <= right && cut.y + cut.height <= bottom;
            if !inside {
                node.value.clear();
            }
        }
        _ => hide(node),
    }
    for child in &mut node.children {
        hide_outside(child, shown, whole, relative);
    }
}

/// Makes a node a plain container: the snapshot drops it and keeps its children.
fn hide(node: &mut UiNode) {
    node.role = "AXGroup".to_string();
    node.title.clear();
    node.description.clear();
    node.value.clear();
    node.frame = None;
}

/// `rect` shrunk to whole points, so that scaling never blends part of a
/// hidden pixel row into the image; edges on the window's own edges stay.
/// `None` if less than a point is left.
fn snapped(rect: Rect, width: f64, height: f64) -> Option<Rect> {
    let inward = |edge: f64, limit: f64| if edge >= limit { limit } else { (edge + SLACK).floor() };
    let left = (rect.x - SLACK).ceil();
    let top = (rect.y - SLACK).ceil();
    let right = inward(rect.x + rect.width, width);
    let bottom = inward(rect.y + rect.height, height);
    (right - left >= 1.0 && bottom - top >= 1.0).then_some(Rect { x: left, y: top, width: right - left, height: bottom - top })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "Secret plans.txt";
    /// A 1000x600 window at screen (100,50).
    const WINDOW: Rect = Rect { x: 100.0, y: 50.0, width: 1000.0, height: 600.0 };

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect { x, y, width, height }
    }

    /// A node at a window-relative frame.
    fn node(role: &str, title: &str, frame: Option<Rect>, children: Vec<UiNode>) -> UiNode {
        UiNode {
            role: role.to_string(),
            title: title.to_string(),
            frame: frame.map(|f| Rect { x: f.x + WINDOW.x, y: f.y + WINDOW.y, ..f }),
            enabled: true,
            children,
            ..UiNode::default()
        }
    }

    fn visibility(level: Level, insets: Insets) -> Visibility {
        Visibility { level, insets }
    }

    fn insets(left: f64, top: f64, right: f64, bottom: f64) -> Insets {
        Insets { left, top, right, bottom }
    }

    fn content() -> Visibility {
        visibility(Level::Content, Insets::default())
    }

    /// Roles and titles of the nodes that stay visible, depth first.
    fn visible(node: &UiNode) -> Vec<String> {
        let mut out = Vec::new();
        let plain = node.role == "AXGroup" && node.title.is_empty() && node.description.is_empty() && node.value.is_empty();
        if !plain {
            out.push(format!("{} {}", node.role, node.title).trim().to_string());
        }
        for child in &node.children {
            out.extend(visible(child));
        }
        out
    }

    fn texts(node: &UiNode) -> String {
        let mut out = format!("{} {} {}\n", node.title, node.description, node.value);
        for child in &node.children {
            out.push_str(&texts(child));
        }
        out
    }

    /// A browser-like window: title text in a 24 pt title bar, tabs and an
    /// address field in a toolbar, then a web area from y 100 holding a link.
    fn browser() -> UiNode {
        let mut title_text = node("AXStaticText", "", Some(rect(400.0, 6.0, 200.0, 18.0)), vec![]);
        title_text.value = SECRET.to_string();
        let mut address = node("AXTextField", "", Some(rect(100.0, 60.0, 800.0, 30.0)), vec![]);
        address.value = "https://secret.example/inbox".to_string();
        let toolbar = node(
            "AXToolbar",
            "",
            Some(rect(0.0, 30.0, 1000.0, 70.0)),
            vec![node("AXRadioButton", "Secret tab", Some(rect(0.0, 30.0, 200.0, 30.0)), vec![]), address],
        );
        let mut web = node(
            "AXWebArea",
            SECRET,
            Some(rect(0.0, 100.0, 1000.0, 500.0)),
            vec![node("AXLink", "Read more", Some(rect(50.0, 150.0, 100.0, 20.0)), vec![])],
        );
        web.description = "Secret page".to_string();
        node("AXWindow", SECRET, Some(rect(0.0, 0.0, 1000.0, 600.0)), vec![title_text, toolbar, web])
    }

    /// A window holding these nodes, without chrome.
    fn window(children: Vec<UiNode>) -> UiNode {
        node("AXWindow", "", None, children)
    }

    #[test]
    fn full_visibility_changes_nothing() {
        let r = redact(browser(), WINDOW, SECRET, Visibility::default()).unwrap();
        assert_eq!(r.region, rect(0.0, 0.0, 1000.0, 600.0));
        assert_eq!(r.no_image, None);
        assert_eq!(texts(&r.root), texts(&browser()));
    }

    #[test]
    fn insets_cut_the_region_from_each_edge() {
        let r = redact(browser(), WINDOW, SECRET, visibility(Level::Full, insets(0.1, 0.2, 0.3, 0.4))).unwrap();
        assert_eq!(r.region, rect(100.0, 120.0, 600.0, 240.0));
    }

    #[test]
    fn a_fractional_edge_is_snapped_inward_to_a_whole_point() {
        // 0.1234 of 1000 is 123.4 from the left, 0.0566 of 600 is 33.96 from the bottom.
        assert_eq!(inset_region(1000.0, 600.0, insets(0.1234, 0.0, 0.0, 0.0566)), Some(rect(124.0, 0.0, 876.0, 566.0)));
        // The window's own edges stay where they are.
        assert_eq!(inset_region(1000.5, 600.5, Insets::default()), Some(rect(0.0, 0.0, 1000.5, 600.5)));
    }

    #[test]
    fn insets_hide_nodes_whose_clipped_centre_is_outside() {
        let left = node("AXButton", "Left", Some(rect(0.0, 300.0, 300.0, 20.0)), vec![]);
        // Its centre is at x 350, past the left fifth.
        let straddling = node("AXButton", "Straddling", Some(rect(150.0, 300.0, 400.0, 20.0)), vec![]);
        // A document far wider than the window: cut to it, its centre is at x 500.
        let document = node(
            "AXTextArea",
            "Document",
            Some(rect(-5000.0, 0.0, 11000.0, 600.0)),
            vec![node("AXStaticText", "Margin", Some(rect(10.0, 10.0, 50.0, 10.0)), vec![])],
        );
        let frameless = node("AXButton", "Frameless", None, vec![]);
        let root = node("AXWindow", "", Some(rect(0.0, 0.0, 1000.0, 600.0)), vec![left, straddling, document, frameless]);
        let r = redact(root, WINDOW, "", visibility(Level::Full, insets(0.2, 0.0, 0.0, 0.0))).unwrap();
        assert_eq!(visible(&r.root), ["AXWindow", "AXButton Straddling", "AXTextArea Document"]);
        assert_eq!(r.region, rect(200.0, 0.0, 800.0, 600.0));
    }

    #[test]
    fn a_node_reaching_into_a_hidden_strip_loses_its_value() {
        let mut straddling = node("AXTextArea", "Notes", Some(rect(150.0, 300.0, 400.0, 100.0)), vec![]);
        straddling.value = "secret line in the margin".to_string();
        let mut inside = node("AXTextField", "", Some(rect(600.0, 300.0, 100.0, 20.0)), vec![]);
        inside.value = "kept".to_string();
        let r = redact(window(vec![straddling, inside]), WINDOW, "", visibility(Level::Full, insets(0.2, 0.0, 0.0, 0.0))).unwrap();
        assert_eq!(visible(&r.root), ["AXTextArea Notes", "AXTextField"]);
        assert!(!texts(&r.root).contains("secret"), "{}", texts(&r.root));
        assert!(texts(&r.root).contains("kept"));
    }

    #[test]
    fn title_level_hides_whatever_shows_the_title_and_cuts_the_title_bar() {
        let mut root = browser();
        let mut popup = node("AXPopUpButton", "", Some(rect(10.0, 300.0, 200.0, 20.0)), vec![]);
        popup.value = format!("{SECRET} — Edited");
        root.children.push(popup);
        let r = redact(root, WINDOW, &format!("  {SECRET} "), visibility(Level::Title, Insets::default())).unwrap();
        assert!(!texts(&r.root).contains(SECRET), "{}", texts(&r.root));
        assert_eq!(r.root.role, "AXWindow");
        assert!(texts(&r.root).contains("Secret tab"), "only the title is hidden");
        // The web area named after the page and the pop-up holding the title
        // are gone, not just blanked; the link inside the web area stays.
        assert_eq!(
            visible(&r.root),
            ["AXWindow", "AXToolbar", "AXRadioButton Secret tab", "AXTextField", "AXLink Read more"]
        );
        // Below the title text; the web area, also named after the page,
        // reaches down too far to be the title bar.
        assert_eq!(r.region, rect(0.0, 24.0, 1000.0, 576.0));
        assert_eq!(r.no_image, None);
    }

    #[test]
    fn text_only_part_of_the_title_does_not_count_as_the_title() {
        let root = window(vec![node("AXButton", "Secret", Some(rect(10.0, 300.0, 50.0, 20.0)), vec![])]);
        let r = redact(root, WINDOW, SECRET, visibility(Level::Title, insets(0.0, 0.1, 0.0, 0.0))).unwrap();
        assert_eq!(visible(&r.root), ["AXButton Secret"]);
    }

    #[test]
    fn a_top_inset_stands_for_the_title_bar() {
        let r = redact(browser(), WINDOW, SECRET, visibility(Level::Title, insets(0.0, 0.1, 0.0, 0.0))).unwrap();
        assert_eq!(r.region, rect(0.0, 60.0, 1000.0, 540.0));
        assert!(!texts(&r.root).contains(SECRET));
    }

    #[test]
    fn a_title_bar_that_cannot_be_found_forbids_pixels_but_not_the_tree() {
        let root = node("AXWindow", SECRET, Some(rect(0.0, 0.0, 1000.0, 600.0)), vec![
            node("AXButton", "Save", Some(rect(10.0, 300.0, 50.0, 20.0)), vec![]),
            // Has the title, but nowhere near the top.
            node("AXStaticText", SECRET, Some(rect(10.0, 500.0, 50.0, 20.0)), vec![]),
        ]);
        let r = redact(root, WINDOW, SECRET, visibility(Level::Title, Insets::default())).unwrap();
        assert_eq!(r.no_image, Some(NoImage::TitleBarUnknown));
        assert!(!texts(&r.root).contains(SECRET));
        assert!(visible(&r.root).contains(&"AXButton Save".to_string()));
    }

    #[test]
    fn an_empty_title_has_nothing_to_hide_or_cut() {
        let r = redact(browser(), WINDOW, " ", visibility(Level::Title, Insets::default())).unwrap();
        assert_eq!(r.region, rect(0.0, 0.0, 1000.0, 600.0));
        assert_eq!(r.no_image, None);
        assert_eq!(r.root.title, "", "the root loses its title anyway");
    }

    #[test]
    fn content_level_keeps_only_the_web_area() {
        let r = redact(browser(), WINDOW, SECRET, content()).unwrap();
        assert_eq!(visible(&r.root), ["AXWebArea", "AXLink Read more"]);
        assert!(!texts(&r.root).contains("Secret"), "{}", texts(&r.root));
        assert_eq!(r.region, rect(0.0, 100.0, 1000.0, 500.0));
        assert_eq!(r.no_image, None);
    }

    #[test]
    fn content_region_is_cut_by_the_insets_and_the_window() {
        let mut root = browser();
        // The web area reaches past the window's bottom.
        root.children[2].frame = Some(rect(WINDOW.x, WINDOW.y + 100.0, 1000.0, 900.0));
        let r = redact(root, WINDOW, SECRET, visibility(Level::Content, insets(0.0, 0.0, 0.5, 0.0))).unwrap();
        assert_eq!(r.region, rect(0.0, 100.0, 500.0, 500.0));
        // The web area's centre, cut to the window, is on the hidden half's
        // edge; the link's is well inside the left half.
        assert_eq!(visible(&r.root), ["AXLink Read more"]);
    }

    #[test]
    fn a_scrolled_page_is_cut_to_its_scroll_area() {
        // Reported at document size and shifted up: on its own it would start
        // above the window and take in the title bar and toolbar.
        let page = node("AXWebArea", "", Some(rect(0.0, -2000.0, 1000.0, 5000.0)), vec![]);
        let scroll = node("AXScrollArea", "", Some(rect(0.0, 100.0, 1000.0, 500.0)), vec![page]);
        let tab = node("AXRadioButton", "Secret tab", Some(rect(0.0, 30.0, 200.0, 30.0)), vec![]);
        let r = redact(window(vec![tab, scroll]), WINDOW, "", content()).unwrap();
        assert_eq!(r.region, rect(0.0, 100.0, 1000.0, 500.0));
        assert_eq!(r.no_image, None);
    }

    #[test]
    fn chrome_over_the_page_is_cut_away() {
        let page = node("AXWebArea", "", Some(rect(0.0, 60.0, 1000.0, 540.0)), vec![]);
        // A translucent toolbar's address field drawn over the page's top, and
        // a find bar over its bottom.
        let mut address = node("AXTextField", "", Some(rect(100.0, 70.0, 800.0, 30.0)), vec![]);
        address.value = "https://secret.example".to_string();
        let toolbar = node("AXToolbar", "", Some(rect(0.0, 0.0, 1000.0, 110.0)), vec![address]);
        let find_bar = node("AXTextField", "Find", Some(rect(0.0, 560.0, 300.0, 30.0)), vec![]);
        let r = redact(window(vec![toolbar, page, find_bar]), WINDOW, "", content()).unwrap();
        assert_eq!(r.region, rect(0.0, 100.0, 1000.0, 460.0));
        assert_eq!(r.no_image, None);
        assert_eq!(visible(&r.root), ["AXWebArea"], "the tree holds the page alone");
    }

    #[test]
    fn scroll_bars_over_the_page_are_not_chrome() {
        let page = node("AXWebArea", "", Some(rect(0.0, 100.0, 1000.0, 500.0)), vec![]);
        // Siblings of the web area overlaying its right edge and its bottom,
        // their positions reported as text values, one holding its knob.
        let mut knob = node("AXValueIndicator", "", Some(rect(985.0, 200.0, 15.0, 80.0)), vec![]);
        knob.value = "0.35".to_string();
        let mut vertical = node("AXScrollBar", "", Some(rect(985.0, 100.0, 15.0, 500.0)), vec![knob]);
        vertical.value = "0.35".to_string();
        let mut horizontal = node("AXScrollBar", "", Some(rect(0.0, 585.0, 1000.0, 15.0)), vec![]);
        horizontal.value = "0".to_string();
        let splitter = node("AXSplitter", "", Some(rect(500.0, 100.0, 1.0, 500.0)), vec![]);
        let r = redact(window(vec![page, vertical, horizontal, splitter]), WINDOW, "", content()).unwrap();
        assert_eq!(r.no_image, None);
        assert_eq!(r.region, rect(0.0, 100.0, 1000.0, 500.0));
    }

    #[test]
    fn chrome_a_rounding_error_past_the_snapped_edge_does_not_cover_the_page() {
        let page = node("AXWebArea", "", Some(rect(0.0, 100.0, 1000.0, 500.0)), vec![]);
        let mut address = node("AXTextField", "", Some(rect(0.0, 60.0, 1000.0, 40.000_000_000_01)), vec![]);
        address.value = "https://secret.example".to_string();
        let r = redact(window(vec![address, page]), WINDOW, "", content()).unwrap();
        assert_eq!(r.no_image, None);
        assert_eq!(r.region, rect(0.0, 100.0, 1000.0, 500.0));
    }

    #[test]
    fn chrome_that_cannot_be_cut_away_forbids_pixels_but_not_the_tree() {
        let page = node("AXWebArea", "", Some(rect(0.0, 100.0, 1000.0, 500.0)), vec![
            node("AXLink", "Read more", Some(rect(500.0, 150.0, 100.0, 20.0)), vec![]),
        ]);
        // A side panel row spanning the page's whole height.
        let row = node("AXButton", "Secret history", Some(rect(0.0, 100.0, 200.0, 500.0)), vec![]);
        let r = redact(window(vec![page, row]), WINDOW, "", content()).unwrap();
        assert_eq!(r.no_image, Some(NoImage::PageCovered));
        assert_eq!(visible(&r.root), ["AXWebArea", "AXLink Read more"]);
        assert!(!texts(&r.root).contains("history"));
    }

    #[test]
    fn only_the_largest_web_area_is_the_page() {
        let small = node("AXWebArea", "", Some(rect(0.0, 100.0, 300.0, 200.0)), vec![
            node("AXLink", "Secret history entry", Some(rect(10.0, 110.0, 100.0, 20.0)), vec![]),
        ]);
        let large = node("AXWebArea", "", Some(rect(400.0, 100.0, 600.0, 500.0)), vec![]);
        let frameless = node("AXWebArea", "", None, vec![]);
        let r = redact(window(vec![small, large, frameless]), WINDOW, "", content()).unwrap();
        assert_eq!(r.region, rect(400.0, 100.0, 600.0, 500.0), "not the box around both");
        assert!(!texts(&r.root).contains("history"));
        assert_eq!(r.no_image, None);

        // A side panel overlapping the page is chrome over it.
        let panel = node("AXWebArea", "", Some(rect(0.0, 100.0, 300.0, 500.0)), vec![]);
        let page = node("AXWebArea", "", Some(rect(200.0, 100.0, 800.0, 500.0)), vec![]);
        let r = redact(window(vec![panel, page]), WINDOW, "", content()).unwrap();
        assert_eq!(r.no_image, Some(NoImage::PageCovered));
    }

    #[test]
    fn a_web_area_inside_another_belongs_to_it() {
        let inner = node("AXWebArea", "Frame", Some(rect(100.0, 200.0, 200.0, 100.0)), vec![]);
        let outer = node("AXWebArea", "Page", Some(rect(0.0, 100.0, 1000.0, 500.0)), vec![inner]);
        let r = redact(window(vec![node("AXGroup", "", None, vec![outer])]), WINDOW, "", content()).unwrap();
        assert_eq!(r.root.children.len(), 1);
        assert_eq!(visible(&r.root), ["AXWebArea", "AXWebArea Frame"], "only the outer one loses its name");
        assert_eq!(r.region, rect(0.0, 100.0, 1000.0, 500.0));
    }

    #[test]
    fn content_inside_the_page_with_the_title_is_hidden() {
        let page = node("AXWebArea", "", Some(rect(0.0, 100.0, 1000.0, 500.0)), vec![
            node("AXHeading", SECRET, Some(rect(10.0, 110.0, 300.0, 30.0)), vec![]),
        ]);
        let r = redact(window(vec![page]), WINDOW, SECRET, content()).unwrap();
        assert_eq!(visible(&r.root), ["AXWebArea"]);
    }

    #[test]
    fn content_without_a_web_area_shows_nothing() {
        let no_web = window(vec![node("AXButton", "Tab", Some(rect(0.0, 0.0, 10.0, 10.0)), vec![])]);
        assert_eq!(redact(no_web, WINDOW, "", content()).unwrap_err(), Hidden::NoContent);

        let frameless = window(vec![node("AXWebArea", "", None, vec![])]);
        assert_eq!(redact(frameless, WINDOW, "", content()).unwrap_err(), Hidden::NoContent);

        // The only web area lies in the strip the insets hide.
        let hidden = window(vec![node("AXWebArea", "", Some(rect(0.0, 0.0, 100.0, 600.0)), vec![])]);
        let left = visibility(Level::Content, insets(0.2, 0.0, 0.0, 0.0));
        assert_eq!(redact(hidden, WINDOW, "", left).unwrap_err(), Hidden::NoContent);

        // A web area thinner than a point.
        let sliver = window(vec![node("AXWebArea", "", Some(rect(0.0, 100.0, 0.5, 500.0)), vec![])]);
        assert_eq!(redact(sliver, WINDOW, "", content()).unwrap_err(), Hidden::NoContent);

        // Scrolled wholly out of its scroll area.
        let gone = node("AXWebArea", "", Some(rect(0.0, -900.0, 1000.0, 500.0)), vec![]);
        let scroll = window(vec![node("AXScrollArea", "", Some(rect(0.0, 100.0, 1000.0, 500.0)), vec![gone])]);
        assert_eq!(redact(scroll, WINDOW, "", content()).unwrap_err(), Hidden::NoContent);
    }

    #[test]
    fn insets_leaving_less_than_a_point_show_nothing() {
        let tiny = rect(0.0, 0.0, 4.0, 600.0);
        let half = visibility(Level::Full, insets(0.4, 0.0, 0.4, 0.0));
        assert_eq!(redact(window(vec![]), tiny, "", half).unwrap_err(), Hidden::TooSmall);
        assert_eq!(inset_region(4.0, 600.0, half.insets), None);
        assert_eq!(inset_region(5.0, 600.0, half.insets), Some(rect(2.0, 0.0, 1.0, 600.0)));
    }

    #[test]
    fn only_a_non_full_level_or_an_inset_hides_anything() {
        assert!(!hides_anything(Visibility::default()));
        assert!(hides_anything(visibility(Level::Title, Insets::default())));
        assert!(hides_anything(visibility(Level::Full, insets(0.0, 0.0, 0.0, 0.1))));
    }
}
