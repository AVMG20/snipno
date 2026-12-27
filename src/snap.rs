//! Smart selection: what to highlight when hovering in Select mode.
//!
//! Two sources of snap targets:
//! - **Windows** from the window server (front to back), so hovering an app highlights it.
//! - **Cards and panes** found in the screenshot itself. Both are bounded by long, straight colour
//!   edges ([`Lines`]). A *card* has an edge on all four sides, square or rounded ([`Finder::cards`]).
//!   A *pane* is what you get by cutting a window along the edges that run all the way across it:
//!   sidebar, content, footer ([`Finder::panes`]).
//!
//! The targets are worked out once per screenshot, so it doesn't matter where in a card you point:
//! it's always the same rectangle. Under the cursor they are ordered smallest first, ending with
//! the window and the screen. Small things (words, buttons, text fields, table rows) are left
//! out on purpose: you usually want the block around them.
//! Everything here except [`windows_on_monitor`] is pure and unit tested.

use eframe::egui::{Pos2, Rect, pos2};
use xcap::image::RgbaImage;

/// Colour step (0–255, in any channel) that always counts as an edge.
const STRONG_EDGE: i16 = 9;
/// A smaller step counts too when it stays the same along the line: a flat card on an almost
/// equal background (#ffffff on #f9fafb). Noise and photos vary, gradients step by 1.
const FAINT_EDGE: i16 = 3;
/// Anti-aliasing can break a line for a pixel or two; bridge gaps up to this many pixels.
const GAP: u32 = 2;

// Everything below is in points.

/// Shorter lines are ignored, so words, icons and most buttons never bound anything.
const MIN_LINE: f32 = 28.0;
/// Smaller targets aren't worth snapping to: think cards, not buttons.
const MIN_SIZE: (f32, f32) = (80.0, 48.0);
/// Lines this close together are the same edge, e.g. both sides of a border.
const SAME_LINE: f32 = 3.0;
/// Largest corner radius a card can have.
const MAX_RADIUS: f32 = 28.0;
/// The side of a card may be interrupted this much, less than the space between two cards.
const MAX_BREAK: f32 = 4.0;
/// A line cuts a window into panes when it covers this fraction of it…
const PANE_COVERAGE: f32 = 0.9;
/// …and reaches both ends, but for a scroll bar at one of them.
const SCROLL_BAR: f32 = 17.0;
/// Three or more strips narrower than this in a row are a list or a table, not panes: rows under
/// this height, columns under this width.
const LIST_ROW: f32 = 120.0;
const TABLE_COLUMN: f32 = 200.0;
/// Pointing this close to a corner means the thing that corner belongs to.
const CORNER_REACH: f32 = 20.0;
/// Candidates within this many points of each other on every side count as the same target,
/// so each scroll step visibly grows the selection.
const SAME_TARGET: f32 = 8.0;

/// Pixel-space box: [left, right) × [top, bottom).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PxRect {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl PxRect {
    fn width(&self) -> u32 {
        self.right.saturating_sub(self.left)
    }
    fn height(&self) -> u32 {
        self.bottom.saturating_sub(self.top)
    }
    /// Mirrored in the diagonal: rows become columns.
    fn transposed(self) -> PxRect {
        PxRect { left: self.top, top: self.left, right: self.bottom, bottom: self.right }
    }
    /// Do all sides lie within `t` pixels of the other's?
    fn close_to(&self, o: &PxRect, t: u32) -> bool {
        self.left.abs_diff(o.left) <= t
            && self.top.abs_diff(o.top) <= t
            && self.right.abs_diff(o.right) <= t
            && self.bottom.abs_diff(o.bottom) <= t
    }
    fn union(&self, o: &PxRect) -> PxRect {
        PxRect {
            left: self.left.min(o.left),
            top: self.top.min(o.top),
            right: self.right.max(o.right),
            bottom: self.bottom.max(o.bottom),
        }
    }
}

/// The straight edges on each pixel boundary: `[y]` holds the horizontal runs `(x0, x1)`, both
/// ends included, between pixel rows y-1 and y. The same for columns.
type Runs = Vec<Vec<(u32, u32)>>;

/// A run being followed: where it started, its last pixel and the colour step there.
#[derive(Clone, Copy)]
struct Open {
    start: u32,
    last: u32,
    step: [i16; 3],
}

/// Follow a run one pixel further. Finished runs of at least `min_len` go to `done`.
fn follow(open: &mut Option<Open>, at: u32, a: [u8; 4], b: [u8; 4], min_len: u32, done: &mut Vec<(u32, u32)>) {
    if a == b {
        return;
    }
    let step = [0, 1, 2].map(|c| b[c] as i16 - a[c] as i16);
    let size = step.iter().map(|s| s.abs()).max().unwrap_or(0);
    if size < FAINT_EDGE {
        return;
    }
    let near = open.filter(|o| at - o.last <= GAP + 1);
    let steady = near.is_some_and(|o| o.step.iter().zip(step).all(|(p, s)| (p - s).abs() <= 1));
    match near {
        Some(o) if size >= STRONG_EDGE || steady => *open = Some(Open { last: at, step, ..o }),
        _ => {
            finish(*open, min_len, done);
            *open = Some(Open { start: at, last: at, step });
        }
    }
}

fn finish(open: Option<Open>, min_len: u32, done: &mut Vec<(u32, u32)>) {
    if let Some(o) = open
        && o.last - o.start + 1 >= min_len
    {
        done.push((o.start, o.last));
    }
}

struct Lines {
    rows: Runs,
    cols: Runs,
}

impl Lines {
    fn detect(img: &RgbaImage, min_len: u32) -> Lines {
        let (w, h) = (img.width() as usize, img.height() as usize);
        let (pixels, _) = img.as_raw().as_chunks::<4>();
        let mut rows = vec![Vec::new(); h];
        let mut cols = vec![Vec::new(); w];
        // Vertical runs: walk rows (cache friendly) and keep one open run per column.
        let mut open_cols: Vec<Option<Open>> = vec![None; w];
        for y in 0..h {
            let row = &pixels[y * w..(y + 1) * w];
            for x in 1..w {
                follow(&mut open_cols[x], y as u32, row[x - 1], row[x], min_len, &mut cols[x]);
            }
            if y > 0 {
                let above = &pixels[(y - 1) * w..y * w];
                let mut open = None;
                for x in 0..w {
                    follow(&mut open, x as u32, above[x], row[x], min_len, &mut rows[y]);
                }
                finish(open, min_len, &mut rows[y]);
            }
        }
        for (open, done) in open_cols.into_iter().zip(&mut cols) {
            finish(open, min_len, done);
        }
        Lines { rows, cols }
    }
}

/// Fraction of [a, b) covered by the runs.
fn coverage(runs: &[(u32, u32)], a: u32, b: u32) -> f32 {
    if b <= a {
        return 0.0;
    }
    let covered: u32 = runs.iter().map(|&(s, e)| (e + 1).min(b).saturating_sub(s.max(a))).sum();
    covered as f32 / (b - a) as f32
}

/// Is [a, b) covered by the runs end to end, apart from breaks of at most `max_break` in between?
fn unbroken(runs: &[(u32, u32)], a: u32, b: u32, max_break: u32) -> bool {
    let mut reached = a;
    for &(s, e) in runs {
        if e < reached {
            continue;
        }
        if s > if reached == a { a } else { reached + max_break } {
            break;
        }
        reached = e + 1;
    }
    reached >= b
}

/// One horizontal edge that may be the top or bottom of a card. `edge_of_view` is the window's
/// own edge, which cuts off cards that are scrolled partly out of view.
#[derive(Clone, Copy)]
struct Main {
    y: u32,
    from: u32,
    to: u32,
    edge_of_view: bool,
}

/// Finds cards and panes inside `view`, a window or the whole screen.
struct Finder<'a> {
    rows: &'a Runs,
    cols: &'a Runs,
    view: PxRect,
    scale: f32,
}

impl Finder<'_> {
    fn px(&self, points: f32) -> u32 {
        (points * self.scale).round() as u32
    }

    fn cards(&self) -> Vec<PxRect> {
        // Once from tops and bottoms, once from left and right sides: a card may have one pair
        // broken by a badge or cut off by the window edge.
        let mut found = self.cards_by_rows();
        let turned = Finder { rows: self.cols, cols: self.rows, view: self.view.transposed(), scale: self.scale };
        found.extend(turned.cards_by_rows().into_iter().map(PxRect::transposed));

        let (min_w, min_h) = (self.px(MIN_SIZE.0), self.px(MIN_SIZE.1));
        found.retain(|r| r.width() >= min_w && r.height() >= min_h);
        // Both sides of a border give a card each: keep one, border included.
        let same = self.px(SAME_LINE);
        let mut cards: Vec<PxRect> = Vec::new();
        for r in found {
            match cards.iter_mut().find(|c| c.close_to(&r, same)) {
                Some(c) => *c = c.union(&r),
                None => cards.push(r),
            }
        }
        // "From the second row down" of a table is no card: same sides, same bottom.
        let all = cards.clone();
        cards.retain(|r| !all.iter().any(|big| is_rest_of(r, big, same)));
        cards
    }

    /// Pair up horizontal edges that start and end at the same place and have a side at both ends.
    fn cards_by_rows(&self) -> Vec<PxRect> {
        let v = self.view;
        let same = self.px(SAME_LINE);
        let mut mains = vec![Main { y: v.top, from: v.left, to: v.right, edge_of_view: true }];
        for y in v.top + 1..v.bottom.min(self.rows.len() as u32) {
            for &(a, b) in &self.rows[y as usize] {
                let (from, to) = (a.max(v.left), (b + 1).min(v.right));
                if to > from + self.px(MIN_LINE) {
                    mains.push(Main { y, from, to, edge_of_view: false });
                }
            }
        }
        mains.push(Main { y: v.bottom, from: v.left, to: v.right, edge_of_view: true });

        // Look partners up by where they start.
        let bucket = |x: u32| (x / same.max(1)) as usize;
        let mut by_start: Vec<Vec<usize>> = vec![Vec::new(); bucket(v.right) + 2];
        for (i, m) in mains.iter().enumerate().filter(|(_, m)| !m.edge_of_view) {
            by_start[bucket(m.from)].push(i);
        }
        let (first, last) = (0, mains.len() - 1);
        let mut out = Vec::new();
        for (i, top) in mains.iter().enumerate().take(last).skip(1) {
            // The furthest bottom that works: rows inside are part of the same card.
            let b = bucket(top.from);
            let mut partners: Vec<usize> = by_start[b.saturating_sub(1)..=(b + 1).min(by_start.len() - 1)]
                .iter()
                .flatten()
                .copied()
                .filter(|&j| {
                    j > i && mains[j].from.abs_diff(top.from) <= same && mains[j].to.abs_diff(top.to) <= same
                })
                .collect();
            partners.push(last);
            partners.sort_unstable();
            if let Some(card) = partners.iter().rev().find_map(|&j| self.card(top, &mains[j])) {
                out.push(card);
            }
            // Its top may be scrolled out of view.
            out.extend(self.card(&mains[first], top));
        }
        out
    }

    /// The card between two horizontal edges, if it has both sides.
    fn card(&self, top: &Main, bottom: &Main) -> Option<PxRect> {
        if bottom.y < top.y + self.px(MIN_LINE) {
            return None;
        }
        let (from, to) = match (top.edge_of_view, bottom.edge_of_view) {
            (true, _) => (bottom.from, bottom.to),
            (_, true) => (top.from, top.to),
            _ => (top.from.min(bottom.from), top.to.max(bottom.to)),
        };
        let left = self.side(from, -1, top, bottom)?;
        let right = self.side(to, 1, top, bottom)?;
        if left == self.view.left && right == self.view.right {
            return None; // from side to side: that's a pane, see `panes`
        }
        Some(PxRect { left, top: top.y, right, bottom: bottom.y })
    }

    /// The vertical edge joining the ends of `top` and `bottom` near `x`. With rounded corners it
    /// lies further out (`outward` is -1 to the left, 1 to the right) and is that much shorter.
    fn side(&self, x: u32, outward: i32, top: &Main, bottom: &Main) -> Option<u32> {
        let same = self.px(SAME_LINE);
        let edge = if outward < 0 { self.view.left } else { self.view.right };
        if x.abs_diff(edge) <= same {
            return Some(edge);
        }
        let max_break = self.px(MAX_BREAK);
        for d in -(same as i32)..=self.px(MAX_RADIUS) as i32 {
            let at = x as i32 + outward * d;
            if at < self.view.left as i32 || at > self.view.right as i32 {
                break;
            }
            let Some(runs) = self.cols.get(at as usize) else { break };
            let inset = d.max(0) as u32 + same;
            let (a, b) = (top.y + inset, bottom.y.saturating_sub(inset));
            if b <= a + 2 * max_break || !unbroken(runs, a, b, max_break) {
                continue;
            }
            // Next to a rounded corner the side stops short. A line that runs on belongs to
            // something else, like the pane the card is in.
            let runs_on = |y: u32| runs.iter().any(|&(s, e)| s < y && y < e);
            if d as f32 > same as f32 * 1.5
                && ((!top.edge_of_view && runs_on(top.y)) || (!bottom.edge_of_view && runs_on(bottom.y)))
            {
                continue;
            }
            return Some(at as u32);
        }
        None
    }

    /// Cut `area` along the edges that run all the way across, and the pieces again.
    fn panes(&self, area: PxRect, depth: u32, out: &mut Vec<PxRect>) {
        if depth == 0 {
            return;
        }
        let turned = area.transposed();
        let columns = join_lists(strips(turned, &self.cuts(self.cols, turned)), self.px(TABLE_COLUMN));
        let pieces: Vec<PxRect> = if columns.len() > 1 {
            columns.into_iter().map(PxRect::transposed).collect()
        } else {
            join_lists(strips(area, &self.cuts(self.rows, area)), self.px(LIST_ROW))
        };
        if pieces.len() < 2 {
            return;
        }
        for piece in pieces {
            if piece.width() >= self.px(MIN_SIZE.0) && piece.height() >= self.px(MIN_SIZE.1) {
                out.push(piece);
                self.panes(piece, depth - 1, out);
            }
        }
    }

    /// Where lines cross `area` from side to side; lines close together count once.
    fn cuts(&self, rows: &Runs, area: PxRect) -> Vec<u32> {
        let margin = self.px(SAME_LINE) + 1;
        let across = |runs: &[(u32, u32)]| {
            let (Some(first), Some(last)) = (
                runs.iter().find(|r| r.1 > area.left),
                runs.iter().rev().find(|r| r.0 < area.right),
            ) else {
                return false;
            };
            // Cards in a pane leave a margin on both sides; a real divider doesn't.
            let (left, right) = (first.0.saturating_sub(area.left), area.right.saturating_sub(last.1 + 1));
            left.min(right) <= margin
                && left.max(right) <= self.px(SCROLL_BAR)
                && coverage(runs, area.left, area.right) >= PANE_COVERAGE
        };
        let mut cuts: Vec<u32> = Vec::new();
        for y in area.top + margin..area.bottom.saturating_sub(margin).min(rows.len() as u32) {
            if across(&rows[y as usize])
                && cuts.last().is_none_or(|last| y - last > margin)
            {
                cuts.push(y);
            }
        }
        cuts
    }
}

/// Strips lower than `low` that belong to a list or table stay together.
fn join_lists(strips: Vec<PxRect>, low: u32) -> Vec<PxRect> {
    let mut out = Vec::new();
    for group in strips.chunk_by(|a, b| a.height() < low && b.height() < low) {
        if group.len() >= 3 {
            out.push(group[0].union(&group[group.len() - 1]));
        } else {
            out.extend_from_slice(group);
        }
    }
    out
}

/// `area` cut into horizontal strips at `cuts`.
fn strips(area: PxRect, cuts: &[u32]) -> Vec<PxRect> {
    let mut top = area.top;
    let mut out = Vec::new();
    for &y in cuts.iter().chain([&area.bottom]) {
        out.push(PxRect { top, bottom: y, ..area });
        top = y;
    }
    out
}

/// Is there nothing in `r` but one colour? Looks at every other pixel, away from the border.
fn is_blank(img: &RgbaImage, r: PxRect) -> bool {
    const BORDER: u32 = 8;
    let xs = || (r.left + BORDER..r.right.saturating_sub(BORDER)).step_by(2);
    let mut ys = (r.top + BORDER..r.bottom.saturating_sub(BORDER)).step_by(2);
    let first = *img.get_pixel((r.left + BORDER).min(img.width() - 1), (r.top + BORDER).min(img.height() - 1));
    ys.all(|y| xs().all(|x| *img.get_pixel(x, y) == first))
}

/// Is `r` just `big` with a piece taken off one end?
fn is_rest_of(r: &PxRect, big: &PxRect, same: u32) -> bool {
    let sides = [
        r.left.abs_diff(big.left) <= same,
        r.top.abs_diff(big.top) <= same,
        r.right.abs_diff(big.right) <= same,
        r.bottom.abs_diff(big.bottom) <= same,
    ];
    let inside = r.left + same >= big.left && r.top + same >= big.top && r.right <= big.right + same && r.bottom <= big.bottom + same;
    inside && sides.iter().filter(|s| **s).count() == 3
}

/// Everything the overlay needs to answer "what's under the cursor?".
pub struct Snap {
    /// Windows in overlay points, front to back, each with the targets inside it. The last one is
    /// the whole screen, for the desktop between windows.
    views: Vec<(Rect, Vec<Rect>)>,
    screen: Rect,
}

/// The snap targets under the cursor.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Targets {
    /// Smallest first, ending with the whole screen.
    pub rects: Vec<Rect>,
    /// The one you most likely mean.
    pub best: usize,
}

impl Snap {
    pub fn new(img: &RgbaImage, scale: f32, screen: Rect, windows: Vec<Rect>) -> Snap {
        let lines = Lines::detect(img, (MIN_LINE * scale) as u32);
        let to_px = |v: f32, max: u32| ((v * scale).round().max(0.0) as u32).min(max);
        let to_pt = |r: PxRect| {
            Rect::from_min_max(
                pos2(r.left as f32 / scale, r.top as f32 / scale),
                pos2(r.right as f32 / scale, r.bottom as f32 / scale),
            )
        };
        let views = windows
            .into_iter()
            .map(|w| w.intersect(screen))
            .chain([screen])
            .map(|rect| {
                let view = PxRect {
                    left: to_px(rect.min.x, img.width()),
                    top: to_px(rect.min.y, img.height()),
                    right: to_px(rect.max.x, img.width()),
                    bottom: to_px(rect.max.y, img.height()),
                };
                let finder = Finder { rows: &lines.rows, cols: &lines.cols, view, scale };
                let mut targets = finder.cards();
                let mut panes = Vec::new();
                finder.panes(view, 6, &mut panes);
                // A card that fills most of the window is where the panes are.
                for card in &targets {
                    if card.width() * 10 >= view.width() * 6 && card.height() * 10 >= view.height() * 6 {
                        finder.panes(*card, 6, &mut panes);
                    }
                }
                // The empty margin next to a centred page is no pane.
                panes.retain(|pane| !is_blank(img, *pane));
                targets.extend(panes);
                (rect, targets.into_iter().map(to_pt).collect())
            })
            .collect();
        Snap { views, screen }
    }

    /// Snap targets under `p` (points).
    pub fn targets(&self, p: Pos2) -> Targets {
        let Some((view, inside)) = self.views.iter().find(|(view, _)| view.contains(p)).or(self.views.last()) else {
            return Targets::default();
        };
        let mut under: Vec<Rect> = inside.iter().filter(|r| r.contains(p)).copied().collect();
        under.sort_by(|a, b| a.area().total_cmp(&b.area()));
        let mut rects: Vec<Rect> = Vec::new();
        for r in under {
            // Each step goes outward; skip what only overlaps.
            if rects.last().is_none_or(|last| r.expand(SAME_TARGET).contains_rect(*last)) {
                push_distinct(&mut rects, r);
            }
        }
        push_distinct(&mut rects, *view);
        let window = rects.len() - 1;
        push_distinct(&mut rects, self.screen);
        let best = best(&rects[..=window.min(rects.len() - 1)], p);
        Targets { rects, best }
    }
}

/// Usually the smallest target. But at the corner of a pane you mean the pane, not the toolbar
/// that happens to start there: take the largest target with a corner right here, unless a
/// smaller one's corner is clearly closer.
fn best(rects: &[Rect], p: Pos2) -> usize {
    let (mut best, mut closest) = (0, f32::INFINITY);
    for (i, r) in rects.iter().enumerate() {
        let dx = (p.x - r.min.x).abs().min((p.x - r.max.x).abs());
        let dy = (p.y - r.min.y).abs().min((p.y - r.max.y).abs());
        let away = dx.max(dy);
        if away <= CORNER_REACH && away <= closest + SAME_LINE {
            best = i;
        }
        closest = closest.min(away);
    }
    best
}

/// Merge near-duplicates so scrolling always visibly changes size. A larger target replaces a
/// near-identical smaller one, so hovering a window whose content is inset by a border picks
/// the window itself.
fn push_distinct(out: &mut Vec<Rect>, r: Rect) {
    let t = SAME_TARGET;
    let same = |a: &Rect| {
        (a.min.x - r.min.x).abs() <= t
            && (a.min.y - r.min.y).abs() <= t
            && (a.max.x - r.max.x).abs() <= t
            && (a.max.y - r.max.y).abs() <= t
    };
    match out.iter_mut().find(|a| same(a)) {
        Some(a) => *a = a.union(r),
        None => out.push(r),
    }
}

/// Owners of system chrome that shouldn't be snap targets.
const SKIP_OWNERS: [&str; 9] = [
    "Window Server",
    "Dock",
    "Control Center",
    "SystemUIServer",
    "Notification Center",
    "NotificationCenter",
    "Spotlight",
    "WindowManager",
    "TextInputMenuAgent",
];

/// Visible windows on the monitor at `origin`/`screen` (global points), converted to overlay
/// points, front to back. Excludes our own windows and system chrome.
pub fn windows_on_monitor(origin: Pos2, screen: Rect) -> Vec<Rect> {
    let own_pid = std::process::id();
    let Ok(windows) = xcap::Window::all() else { return Vec::new() };
    windows
        .iter()
        .filter(|w| w.pid().is_ok_and(|pid| pid != own_pid))
        .filter(|w| !w.is_minimized().unwrap_or(false))
        .filter(|w| w.app_name().is_ok_and(|name| !SKIP_OWNERS.contains(&name.as_str())))
        .filter_map(|w| {
            let (x, y) = (w.x().ok()? as f32, w.y().ok()? as f32);
            let (width, height) = (w.width().ok()? as f32, w.height().ok()? as f32);
            (width >= 60.0 && height >= 40.0).then(|| {
                Rect::from_min_size(pos2(x - origin.x, y - origin.y), eframe::egui::vec2(width, height))
            })
        })
        .filter(|r| r.intersects(screen))
        .collect()
}

/// `snipno snap <image> [--scale <px per pt>]`: what hovering would highlight in a screenshot
/// file. Reads cursor positions (`x y`, in points) from stdin and prints a line for each: the
/// index of the highlight, then every target as `left,top,right,bottom`.
pub fn run_cli(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let path = args.first().ok_or("usage: snipno snap <image> [--scale <px per pt>]")?;
    let scale: f32 = args.iter().position(|a| a == "--scale").and_then(|i| args.get(i + 1)?.parse().ok()).unwrap_or(2.0);
    let image = xcap::image::open(path)?.to_rgba8();
    let screen = Rect::from_min_max(Pos2::ZERO, pos2(image.width() as f32 / scale, image.height() as f32 / scale));
    let start = std::time::Instant::now();
    let snap = Snap::new(&image, scale, screen, Vec::new());
    eprintln!("snipno: analysed in {:.0} ms", start.elapsed().as_secs_f64() * 1000.0);
    for line in std::io::stdin().lines() {
        let line = line?;
        let Some((x, y)) = line.trim().split_once(' ') else { continue };
        let targets = snap.targets(pos2(x.parse()?, y.trim().parse()?));
        let list: Vec<String> =
            targets.rects.iter().map(|r| format!("{:.1},{:.1},{:.1},{:.1}", r.min.x, r.min.y, r.max.x, r.max.y)).collect();
        println!("{} {}", targets.best, list.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use xcap::image::Rgba;

    const BG: Rgba<u8> = Rgba([250, 250, 250, 255]);
    const BORDER: Rgba<u8> = Rgba([200, 200, 205, 255]);

    fn fill(img: &mut RgbaImage, l: u32, t: u32, r: u32, b: u32, c: Rgba<u8>) {
        for y in t..b {
            for x in l..r {
                img.put_pixel(x, y, c);
            }
        }
    }

    /// 1px bordered box with interior [l+1, r-1) × [t+1, b-1).
    fn bordered(img: &mut RgbaImage, l: u32, t: u32, r: u32, b: u32) {
        fill(img, l, t, r, b, BORDER);
        fill(img, l + 1, t + 1, r - 1, b - 1, BG);
    }

    fn screen(w: f32, h: f32) -> Rect {
        Rect::from_min_max(Pos2::ZERO, pos2(w, h))
    }
    fn rect(l: f32, t: f32, r: f32, b: f32) -> Rect {
        Rect::from_min_max(pos2(l, t), pos2(r, b))
    }
    /// The highlight at each point, for an image at 1 pixel per point without windows.
    fn hover(img: &RgbaImage, points: &[(f32, f32)]) -> Vec<Rect> {
        let snap = Snap::new(img, 1.0, screen(img.width() as f32, img.height() as f32), vec![]);
        points
            .iter()
            .map(|&(x, y)| {
                let t = snap.targets(pos2(x, y));
                t.rects[t.best]
            })
            .collect()
    }
    /// A filled box with corners of radius `rad`, no border.
    fn rounded(img: &mut RgbaImage, l: u32, t: u32, r: u32, b: u32, rad: u32, c: Rgba<u8>) {
        let rad = rad as f32;
        for y in t..b {
            for x in l..r {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let cx = px.clamp(l as f32 + rad, r as f32 - rad);
                let cy = py.clamp(t as f32 + rad, b as f32 - rad);
                if (px - cx).hypot(py - cy) <= rad {
                    img.put_pixel(x, y, c);
                }
            }
        }
    }

    #[test]
    fn anywhere_in_a_card_gives_the_whole_card() {
        let mut img = RgbaImage::from_pixel(400, 300, BG);
        bordered(&mut img, 50, 40, 250, 200);
        fill(&mut img, 51, 70, 249, 71, BORDER); // its header line
        fill(&mut img, 100, 90, 130, 91, BORDER); // a short underline
        for i in 0..10 {
            fill(&mut img, 70 + i * 8, 120, 74 + i * 8, 128, Rgba([30, 30, 30, 255])); // "text"
        }
        let card = rect(50.0, 40.0, 250.0, 200.0);
        assert_eq!(hover(&img, &[(60.0, 50.0), (110.0, 95.0), (110.0, 124.0), (240.0, 190.0)]), vec![card; 4]);
        assert_eq!(hover(&img, &[(300.0, 250.0)]), [screen(400.0, 300.0)]);
    }

    #[test]
    fn faint_rounded_cards_are_found_one_by_one() {
        // White on #f9fafb, 16 apart, like most web dashboards.
        let mut img = RgbaImage::from_pixel(500, 300, Rgba([249, 250, 251, 255]));
        let white = Rgba([255, 255, 255, 255]);
        rounded(&mut img, 40, 40, 240, 140, 12, white);
        rounded(&mut img, 256, 40, 456, 140, 12, white);
        rounded(&mut img, 40, 156, 240, 256, 12, white);
        assert_eq!(
            hover(&img, &[(140.0, 90.0), (300.0, 60.0), (60.0, 240.0)]),
            [rect(40.0, 40.0, 240.0, 140.0), rect(256.0, 40.0, 456.0, 140.0), rect(40.0, 156.0, 240.0, 256.0)]
        );
    }

    #[test]
    fn a_card_scrolled_partly_out_of_view_ends_at_the_edge() {
        let mut img = RgbaImage::from_pixel(400, 300, BG);
        bordered(&mut img, 50, 200, 250, 299);
        fill(&mut img, 50, 298, 250, 300, BG);
        fill(&mut img, 50, 298, 51, 300, BORDER);
        fill(&mut img, 249, 298, 250, 300, BORDER);
        assert_eq!(hover(&img, &[(150.0, 250.0)]), [rect(50.0, 200.0, 250.0, 300.0)]);
    }

    #[test]
    fn a_gradient_has_no_cards() {
        let img = RgbaImage::from_fn(400, 300, |x, y| Rgba([(x / 3) as u8, (y / 2) as u8, 120, 255]));
        assert_eq!(hover(&img, &[(100.0, 100.0), (300.0, 200.0)]), vec![screen(400.0, 300.0); 2]);
    }

    /// 800×600: a 40pt toolbar, a 200pt sidebar with a card in it, content on the right.
    fn app() -> RgbaImage {
        let mut img = RgbaImage::from_pixel(800, 600, BG);
        fill(&mut img, 0, 40, 800, 41, BORDER);
        fill(&mut img, 200, 41, 201, 600, BORDER);
        fill(&mut img, 201, 100, 800, 101, BORDER);
        bordered(&mut img, 20, 200, 180, 300);
        for (x, y) in [(300, 60), (300, 300), (60, 500)] {
            fill(&mut img, x, y, x + 9, y + 9, Rgba([30, 30, 30, 255]));
        }
        img
    }

    #[test]
    fn windows_are_cut_into_panes() {
        let img = app();
        let [sidebar, card, content] = hover(&img, &[(100.0, 450.0), (100.0, 250.0), (500.0, 400.0)])[..] else { panic!() };
        assert_eq!(card, rect(20.0, 200.0, 180.0, 300.0));
        assert_eq!((sidebar.min, sidebar.max.y), (pos2(0.0, 40.0), 600.0));
        assert!((sidebar.max.x - 200.0).abs() <= 1.0);
        assert!(content.min.x >= 200.0 && content.min.y >= 100.0 && content.max == pos2(800.0, 600.0), "{content:?}");
    }

    #[test]
    fn the_corner_of_a_pane_gives_the_pane_not_its_header() {
        let img = app();
        // The content's header strip and the content as a whole both start at (200, 40).
        let [middle, corner] = hover(&img, &[(500.0, 70.0), (206.0, 46.0)])[..] else { panic!() };
        assert!(middle.height() < 70.0, "{middle:?}");
        assert!(corner.min.x >= 200.0 && corner.min.y == 40.0 && corner.max == pos2(800.0, 600.0), "{corner:?}");
        // Inside a card's own corner it's still the card.
        assert_eq!(hover(&img, &[(24.0, 204.0)]), [rect(20.0, 200.0, 180.0, 300.0)]);
    }

    #[test]
    fn table_rows_and_columns_stay_together() {
        let mut img = RgbaImage::from_pixel(800, 600, BG);
        for i in 1..10 {
            fill(&mut img, 0, i * 60, 800, i * 60 + 1, BORDER);
            fill(&mut img, i * 80, 0, i * 80 + 1, 600, BORDER);
        }
        assert_eq!(hover(&img, &[(100.0, 200.0), (400.0, 330.0)]), vec![screen(800.0, 600.0); 2]);
    }

    #[test]
    fn scrolling_goes_from_card_to_pane_to_window_to_screen() {
        // The app as a window at (100, 50) on a bigger 2x screen.
        let small = app();
        let mut img = RgbaImage::from_pixel(2000, 1400, Rgba([60, 90, 120, 255]));
        for (x, y, p) in small.enumerate_pixels() {
            fill(&mut img, 200 + x * 2, 100 + y * 2, 202 + x * 2, 102 + y * 2, *p);
        }
        let window = Rect::from_min_size(pos2(100.0, 50.0), eframe::egui::vec2(800.0, 600.0));
        let snap = Snap::new(&img, 2.0, screen(1000.0, 700.0), vec![window]);
        let t = snap.targets(pos2(200.0, 300.0));
        assert_eq!(t.best, 0);
        assert_eq!(t.rects[0], rect(120.0, 250.0, 280.0, 350.0));
        assert!(t.rects.windows(2).all(|w| w[1].contains_rect(w[0])), "{t:?}");
        assert!(t.rects.len() >= 4 && t.rects[t.rects.len() - 2..] == [window, screen(1000.0, 700.0)], "{t:?}");
    }

    #[test]
    fn hovering_a_window_without_structure_snaps_to_the_window() {
        let img = RgbaImage::from_pixel(400, 300, BG);
        let window = rect(20.0, 20.0, 200.0, 150.0);
        let snap = Snap::new(&img, 1.0, screen(400.0, 300.0), vec![window]);
        assert_eq!(snap.targets(pos2(100.0, 100.0)).rects, vec![window, screen(400.0, 300.0)]);
        assert_eq!(snap.targets(pos2(300.0, 250.0)).rects, vec![screen(400.0, 300.0)]);
    }

    #[test]
    fn small_controls_snap_to_the_card_around_them() {
        let mut img = RgbaImage::from_pixel(400, 300, BG);
        bordered(&mut img, 50, 40, 350, 260); // card
        bordered(&mut img, 100, 100, 160, 128); // 60x28 button inside it
        assert_eq!(hover(&img, &[(120.0, 110.0)]), [rect(50.0, 40.0, 350.0, 260.0)]);
    }

    #[test]
    fn near_identical_targets_merge_into_the_larger_one() {
        let mut out = Vec::new();
        let inner = Rect::from_min_max(pos2(14.0, 30.0), pos2(194.0, 146.0));
        let window = Rect::from_min_max(pos2(10.0, 24.0), pos2(200.0, 150.0));
        push_distinct(&mut out, inner);
        push_distinct(&mut out, window);
        assert_eq!(out, vec![window]);
    }

    #[test]
    fn coverage_counts_overlap_only() {
        assert_eq!(coverage(&[(0, 49)], 0, 100), 0.5);
        assert_eq!(coverage(&[(0, 9), (50, 99)], 0, 100), 0.6);
        assert_eq!(coverage(&[], 0, 100), 0.0);
    }

    #[test]
    fn only_short_breaks_are_bridged() {
        assert!(unbroken(&[(0, 49), (53, 99)], 0, 100, 4));
        assert!(!unbroken(&[(0, 49), (58, 99)], 0, 100, 4));
        assert!(!unbroken(&[(3, 99)], 0, 100, 4), "breaks at the ends don't count as short");
    }
}
