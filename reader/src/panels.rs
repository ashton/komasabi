//! Finding the panels on a comic page, so it can be read panel by panel.
//!
//! This is the classical, model-free approach. Panels are separated by gutters
//! of a background colour, so the page is cut recursively along every gutter
//! that runs all the way across it (a recursive XY-cut). The cut tree gives the
//! reading order for free: a horizontal cut reads top to bottom, a vertical one
//! left to right, or right to left for manga.
//!
//! The background is the colour most of the page's edge has. Panels set on a
//! different, uniform colour inside that (black gutters within a white margin)
//! are cut again against that colour. A gutter may have some art or a balloon
//! bleeding into it, as long as solid panel edges run along both its sides.
//!
//! It finds layouts made of straight, full-length cuts, which covers most
//! pages. Slanted gutters, or panels that overlap, leave the panels involved
//! merged into one. A page with no gutters at all (a splash) comes back as a
//! single panel.

use image::{DynamicImage, RgbImage, imageops};

/// The longer side pages are scaled down to before they're analysed. Gutters
/// stay several pixels wide at this size, and it keeps detection to a few
/// tens of milliseconds whatever the scan's resolution.
const WORK_SIZE: u32 = 1600;

/// How far any of a pixel's channels can be from the background's and still
/// count as background. Covers JPEG noise, while a light fill (pale yellow,
/// light green) still counts as ink against white.
const BACKGROUND_TOLERANCE: u8 = 32;

/// The thinnest gutter that's cut along, as a fraction of the page's longer
/// side (and never under 2 px at the working size). Thinner blank strips are
/// taken for gaps inside the art.
const MIN_GUTTER: f32 = 0.003;

/// The most ink a line can have, as a fraction of its length, and still be
/// part of a gutter that some art bleeds into.
const MAX_BLEED: f32 = 0.15;

/// How much of the lines along both sides of such a gutter has to be ink for
/// it to be cut along. Panel edges are solid; the blank inside of a bordered
/// panel, crossed only by its border, is edged by sparse art instead.
const MIN_EDGE: f32 = 0.7;

/// How much of a region's edge has to be one colour for the region to be
/// taken as framed by it.
const MIN_FRAME_SHARE: f32 = 0.6;

/// How far past a frame's outline the colour outside it is still cleared,
/// for the anti-aliased pixels between the two.
const OUTLINE: usize = 2;

/// Pieces smaller than this fraction of the page's area are dropped: page
/// numbers, captions or sound effects left alone between panels.
const MIN_PANEL_AREA: f32 = 0.01;

/// Pieces narrower or shorter than this fraction of the page's width or
/// height are dropped too: a footer's rule, a strip of art along an edge.
const MIN_PANEL_SIDE: f32 = 0.04;

/// The order a page's panels are read in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReadingDirection {
    /// Western comics: left to right, then top to bottom.
    #[default]
    LeftToRight,
    /// Manga: right to left, then top to bottom.
    RightToLeft,
}

/// A panel's bounding box, in the page image's pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Panel {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Finds the panels on `page`, in reading order.
///
/// A page without gutters is one panel covering its art, and a blank page has
/// none. The boxes are tight around each panel's ink, so a caller zooming in
/// on one will want to pad it a little.
pub fn detect_panels(page: &DynamicImage, direction: ReadingDirection) -> Vec<Panel> {
    let (width, height) = (page.width(), page.height());
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let rgb = page.to_rgb8();
    let rgb = if width.max(height) > WORK_SIZE {
        let scale = WORK_SIZE as f32 / width.max(height) as f32;
        let w = ((width as f32 * scale).round() as u32).max(1);
        let h = ((height as f32 * scale).round() as u32).max(1);
        imageops::thumbnail(&rgb, w, h)
    } else {
        rgb
    };
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);

    let full = Region {
        x0: 0,
        y0: 0,
        x1: w,
        y1: h,
    };
    let (background, _) = dominant_colour(&rgb, full, (w.min(h) / 100).max(1), None);
    let detector = Detector {
        page: &rgb,
        min_gutter: ((w.max(h) as f32 * MIN_GUTTER).round() as usize).max(2),
        direction,
    };
    let mut regions = Vec::new();
    detector.cut(
        full,
        &InkMask::new(&rgb, full, background, None),
        false,
        &mut regions,
    );

    let big_enough = |r: &Region| {
        r.area() as f32 >= (w * h) as f32 * MIN_PANEL_AREA
            && r.width() as f32 >= w as f32 * MIN_PANEL_SIDE
            && r.height() as f32 >= h as f32 * MIN_PANEL_SIDE
    };
    let largest = regions.iter().copied().max_by_key(Region::area);
    let mut panels: Vec<Region> = regions.into_iter().filter(big_enough).collect();
    // A page whose only ink is small (a lone caption) still has that as its
    // one panel, rather than reading as blank.
    if panels.is_empty() {
        panels.extend(largest);
    }

    let (sx, sy) = (width as f32 / w as f32, height as f32 / h as f32);
    panels
        .into_iter()
        .map(|r| {
            let x0 = ((r.x0 as f32 * sx).floor() as u32).min(width);
            let y0 = ((r.y0 as f32 * sy).floor() as u32).min(height);
            let x1 = ((r.x1 as f32 * sx).ceil() as u32).min(width);
            let y1 = ((r.y1 as f32 * sy).ceil() as u32).min(height);
            Panel {
                x: x0,
                y: y0,
                width: x1 - x0,
                height: y1 - y0,
            }
        })
        .collect()
}

/// A rectangle at the working size, `x1`/`y1` exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Region {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl Region {
    fn width(&self) -> usize {
        self.x1 - self.x0
    }

    fn height(&self) -> usize {
        self.y1 - self.y0
    }

    fn area(&self) -> usize {
        self.width() * self.height()
    }
}

struct Detector<'a> {
    /// The page at the working size.
    page: &'a RgbImage,
    /// The thinnest gutter cut along, in pixels.
    min_gutter: usize,
    direction: ReadingDirection,
}

impl Detector<'_> {
    /// Cuts `region` along its gutters, recursively, pushing the pieces that
    /// can't be cut any further onto `out` in reading order. `framed` is set
    /// once the background has been switched to a frame's colour, which
    /// happens at most once on the way down.
    fn cut(&self, region: Region, mask: &InkMask, framed: bool, out: &mut Vec<Region>) {
        let Some(r) = mask.trim(region) else { return };

        // Rows first: a page reads row by row, each row across.
        let rows: Vec<Line> = (r.y0..r.y1)
            .map(|y| Line::new((r.x0..r.x1).map(|x| mask.is_ink(x, y)), self.min_gutter))
            .collect();
        let bands = split_at_gutters(&rows, r.width(), self.min_gutter);
        if bands.len() > 1 {
            for (a, b) in bands {
                self.cut(
                    Region {
                        y0: r.y0 + a,
                        y1: r.y0 + b,
                        ..r
                    },
                    mask,
                    framed,
                    out,
                );
            }
            return;
        }

        let columns: Vec<Line> = (r.x0..r.x1)
            .map(|x| Line::new((r.y0..r.y1).map(|y| mask.is_ink(x, y)), self.min_gutter))
            .collect();
        let mut bands = split_at_gutters(&columns, r.height(), self.min_gutter);
        if bands.len() > 1 {
            if self.direction == ReadingDirection::RightToLeft {
                bands.reverse();
            }
            for (a, b) in bands {
                self.cut(
                    Region {
                        x0: r.x0 + a,
                        x1: r.x0 + b,
                        ..r
                    },
                    mask,
                    framed,
                    out,
                );
            }
            return;
        }

        // No gutters of this background. The panels may be set on a colour of
        // their own inside the margins (black gutters within a white border):
        // cut against that colour, if it does cut.
        if !framed {
            // Deeper than a panel border, so a border alone can't pass for a
            // frame. The band's background pixels are left out: a frame's
            // outline needn't be straight, and its bounding box isn't.
            let depth = 2 * self.min_gutter;
            let (frame, share) = dominant_colour(self.page, r, depth, Some(mask.background));
            if share >= MIN_FRAME_SHARE {
                let mut pieces = Vec::new();
                let mask = InkMask::new(self.page, r, frame, Some(mask.background));
                self.cut(r, &mask, true, &mut pieces);
                if pieces.len() > 1 {
                    out.append(&mut pieces);
                    return;
                }
            }
        }

        out.push(r);
    }
}

/// Which pixels of a region of the page are ink, i.e. not its background.
struct InkMask {
    region: Region,
    background: [u8; 3],
    ink: Vec<bool>,
}

impl InkMask {
    /// `outside` is the colour around a frame, when `background` is the
    /// frame's: the outside colour reaching in from the region's edge is
    /// background too, since a frame's outline rarely matches its bounding
    /// box exactly.
    fn new(page: &RgbImage, region: Region, background: [u8; 3], outside: Option<[u8; 3]>) -> Self {
        let (width, height) = (region.width(), region.height());
        let colour = |x: usize, y: usize| {
            page.get_pixel((region.x0 + x) as u32, (region.y0 + y) as u32)
                .0
        };
        let mut raw: Vec<bool> = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| distance(colour(x, y), background) > BACKGROUND_TOLERANCE)
            .collect();
        if let Some(outside) = outside {
            let is_outside =
                |x: usize, y: usize| distance(colour(x, y), outside) <= BACKGROUND_TOLERANCE;
            let mut stack: Vec<(usize, usize)> = (0..width)
                .flat_map(|x| [(x, 0), (x, height - 1)])
                .chain((0..height).flat_map(|y| [(0, y), (width - 1, y)]))
                .collect();
            let mut reached = vec![false; width * height];
            while let Some((x, y)) = stack.pop() {
                if reached[y * width + x] || !raw[y * width + x] || !is_outside(x, y) {
                    continue;
                }
                reached[y * width + x] = true;
                if x > 0 {
                    stack.push((x - 1, y));
                }
                if x + 1 < width {
                    stack.push((x + 1, y));
                }
                if y > 0 {
                    stack.push((x, y - 1));
                }
                if y + 1 < height {
                    stack.push((x, y + 1));
                }
            }
            // The anti-aliased edge between outside and frame is neither.
            for y in 0..height {
                for x in 0..width {
                    if reached[y * width + x] {
                        for ny in y.saturating_sub(OUTLINE)..(y + OUTLINE + 1).min(height) {
                            for nx in x.saturating_sub(OUTLINE)..(x + OUTLINE + 1).min(width) {
                                raw[ny * width + nx] = false;
                            }
                        }
                    }
                }
            }
        }
        // Drop isolated specks (dust, JPEG noise) so they don't block a gutter.
        let ink = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| raw[y * width + x] && has_ink_neighbour(&raw, width, height, x, y))
            .collect();
        Self {
            region,
            background,
            ink,
        }
    }

    fn is_ink(&self, x: usize, y: usize) -> bool {
        self.ink[(y - self.region.y0) * self.region.width() + (x - self.region.x0)]
    }

    /// Shrinks `region` to the bounding box of its ink, or `None` if it has none.
    fn trim(&self, r: Region) -> Option<Region> {
        let blank_row = |y: usize| !(r.x0..r.x1).any(|x| self.is_ink(x, y));
        let y0 = (r.y0..r.y1).find(|&y| !blank_row(y))?;
        let y1 = (r.y0..r.y1).rfind(|&y| !blank_row(y))? + 1;
        let blank_column = |x: usize| !(y0..y1).any(|y| self.is_ink(x, y));
        let x0 = (r.x0..r.x1).find(|&x| !blank_column(x))?;
        let x1 = (r.x0..r.x1).rfind(|&x| !blank_column(x))? + 1;
        Some(Region { x0, y0, x1, y1 })
    }
}

/// The colour most of the band `depth` pixels deep around `region`'s edge
/// has, and the share of the band that's that colour, leaving out the pixels
/// close to `except`.
fn dominant_colour(
    page: &RgbImage,
    region: Region,
    depth: usize,
    except: Option<[u8; 3]>,
) -> ([u8; 3], f32) {
    let depth = depth
        .min(region.width() / 2)
        .min(region.height() / 2)
        .max(1);
    let mut band = Vec::new();
    for y in region.y0..region.y1 {
        let whole_row = y < region.y0 + depth || y + depth >= region.y1;
        for x in region.x0..region.x1 {
            if whole_row || x < region.x0 + depth || x + depth >= region.x1 {
                let c = page.get_pixel(x as u32, y as u32).0;
                if except.is_none_or(|e| distance(c, e) > BACKGROUND_TOLERANCE) {
                    band.push(c);
                }
            }
        }
    }

    // The most common colour, at 16 levels a channel, averaged.
    let bucket =
        |c: [u8; 3]| (c[0] as usize >> 4) << 8 | (c[1] as usize >> 4) << 4 | c[2] as usize >> 4;
    let mut counts = vec![0u32; 1 << 12];
    for &c in &band {
        counts[bucket(c)] += 1;
    }
    let mode = (0..counts.len()).max_by_key(|&b| counts[b]).unwrap_or(0);
    let mut sum = [0u64; 3];
    for c in band.iter().filter(|&&c| bucket(c) == mode) {
        for (s, v) in sum.iter_mut().zip(c) {
            *s += *v as u64;
        }
    }
    let n = counts[mode].max(1) as u64;
    let colour = sum.map(|s| (s / n) as u8);

    let close = band
        .iter()
        .filter(|&&c| distance(c, colour) <= BACKGROUND_TOLERANCE)
        .count();
    (colour, close as f32 / band.len().max(1) as f32)
}

/// The largest difference between two colours' channels.
fn distance(a: [u8; 3], b: [u8; 3]) -> u8 {
    a.iter()
        .zip(b)
        .map(|(x, y)| x.abs_diff(y))
        .max()
        .unwrap_or(0)
}

fn has_ink_neighbour(raw: &[bool], width: usize, height: usize, x: usize, y: usize) -> bool {
    let (x0, x1) = (x.saturating_sub(1), (x + 1).min(width - 1));
    let (y0, y1) = (y.saturating_sub(1), (y + 1).min(height - 1));
    (y0..=y1).any(|ny| (x0..=x1).any(|nx| (nx, ny) != (x, y) && raw[ny * width + nx]))
}

/// What cutting along a row or column of a region needs to know about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Line {
    /// How many of its pixels are ink.
    ink: usize,
    /// Whether it's blank for a gutter's width at one of its ends at least.
    /// A line through a bordered panel has the border at both ends, while art
    /// bleeding into a gutter leaves an end of it open.
    open: bool,
}

impl Line {
    fn new(pixels: impl ExactSizeIterator<Item = bool>, end: usize) -> Self {
        let pixels: Vec<bool> = pixels.collect();
        let end = end.min(pixels.len());
        Line {
            ink: pixels.iter().filter(|&&p| p).count(),
            open: !pixels[..end].contains(&true) || !pixels[pixels.len() - end..].contains(&true),
        }
    }
}

/// Splits a run of lines (rows or columns, each `length` pixels long) at their
/// gutters and returns the `[start, end)` spans between them. The lines are
/// trimmed, so the first and last have ink.
///
/// A gutter is at least `min_gutter` lines that are either all blank, or all
/// nearly blank and open-ended with solid lines along both sides (art
/// bleeding into it).
fn split_at_gutters(lines: &[Line], length: usize, min_gutter: usize) -> Vec<(usize, usize)> {
    let bleed = (length as f32 * MAX_BLEED) as usize;
    let edge = (length as f32 * MIN_EDGE) as usize;
    let solid = |lines: &[Line]| lines.iter().any(|l| l.ink >= edge);
    let ink: Vec<usize> = lines.iter().map(|l| l.ink).collect();
    let ink = &ink[..];

    let mut spans = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < ink.len() {
        let sparse = |l: &Line| l.ink <= bleed && (l.ink == 0 || l.open);
        if !sparse(&lines[i]) {
            i += 1;
            continue;
        }
        let run_start = i;
        while i < ink.len() && sparse(&lines[i]) {
            i += 1;
        }
        let run = (run_start, i);

        // A fully blank stretch is a gutter on its own; cut there rather than
        // at the whole run, so a panel's sparse edge stays with it.
        let blank = longest_blank(ink, run);
        let gutter = if blank.1 - blank.0 >= min_gutter {
            Some(blank)
        } else {
            let (a, b) = run;
            let bled = b - a >= min_gutter
                && a > 0
                && b < ink.len()
                && solid(&lines[a.saturating_sub(2)..a])
                && solid(&lines[b..(b + 2).min(ink.len())]);
            bled.then_some(run)
        };
        if let Some((a, b)) = gutter
            && a > start
        {
            spans.push((start, a));
            start = b;
        }
    }
    if start < ink.len() {
        spans.push((start, ink.len()));
    }
    spans
}

/// The longest stretch of lines with no ink at all within `[a, b)`.
fn longest_blank(ink: &[usize], (a, b): (usize, usize)) -> (usize, usize) {
    let mut best = (a, a);
    let mut i = a;
    while i < b {
        if ink[i] != 0 {
            i += 1;
            continue;
        }
        let s = i;
        while i < b && ink[i] == 0 {
            i += 1;
        }
        if i - s > best.1 - best.0 {
            best = (s, i);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    const WHITE: Rgb<u8> = Rgb([255, 255, 255]);
    const BLACK: Rgb<u8> = Rgb([0, 0, 0]);

    fn page(width: u32, height: u32, background: Rgb<u8>) -> RgbImage {
        RgbImage::from_pixel(width, height, background)
    }

    fn fill(img: &mut RgbImage, p: Panel, colour: Rgb<u8>) {
        for y in p.y..p.y + p.height {
            for x in p.x..p.x + p.width {
                img.put_pixel(x, y, colour);
            }
        }
    }

    /// A panel as most pages draw one: a black border, blank inside.
    fn bordered(img: &mut RgbImage, p: Panel) {
        let border = 4;
        fill(img, p, BLACK);
        let inner = Panel {
            x: p.x + border,
            y: p.y + border,
            width: p.width - 2 * border,
            height: p.height - 2 * border,
        };
        fill(img, inner, WHITE);
    }

    fn panel(x: u32, y: u32, width: u32, height: u32) -> Panel {
        Panel {
            x,
            y,
            width,
            height,
        }
    }

    fn detect(img: RgbImage, direction: ReadingDirection) -> Vec<Panel> {
        detect_panels(&DynamicImage::ImageRgb8(img), direction)
    }

    /// Detected boxes match the drawn ones up to the rounding that scaling to
    /// the working size causes.
    fn assert_panels(found: &[Panel], expected: &[Panel]) {
        assert_eq!(
            found.len(),
            expected.len(),
            "found {found:?}, expected {expected:?}"
        );
        for (f, e) in found.iter().zip(expected) {
            let close = |a: u32, b: u32| a.abs_diff(b) <= 3;
            assert!(
                close(f.x, e.x)
                    && close(f.y, e.y)
                    && close(f.width, e.width)
                    && close(f.height, e.height),
                "found {f:?}, expected {e:?} (all: {found:?})"
            );
        }
    }

    /// A 2×2 grid on a page larger than the working size.
    fn grid() -> (RgbImage, [Panel; 4]) {
        let mut img = page(2000, 3000, WHITE);
        let panels = [
            panel(100, 100, 850, 1350),
            panel(1050, 100, 850, 1350),
            panel(100, 1550, 850, 1350),
            panel(1050, 1550, 850, 1350),
        ];
        for p in panels {
            bordered(&mut img, p);
        }
        (img, panels)
    }

    /// Two full-width panels, one above the other, filled with `colour`.
    fn stacked(background: Rgb<u8>, colour: Rgb<u8>) -> (RgbImage, [Panel; 2]) {
        let mut img = page(1000, 1400, background);
        let panels = [panel(50, 50, 900, 600), panel(50, 700, 900, 600)];
        for p in panels {
            fill(&mut img, p, colour);
        }
        (img, panels)
    }

    #[test]
    fn grid_reads_left_to_right_then_down() {
        let (img, [tl, tr, bl, br]) = grid();
        assert_panels(
            &detect(img, ReadingDirection::LeftToRight),
            &[tl, tr, bl, br],
        );
    }

    #[test]
    fn grid_reads_right_to_left_for_manga() {
        let (img, [tl, tr, bl, br]) = grid();
        assert_panels(
            &detect(img, ReadingDirection::RightToLeft),
            &[tr, tl, br, bl],
        );
    }

    #[test]
    fn tall_panel_beside_a_stack_reads_before_it() {
        let mut img = page(1000, 1400, WHITE);
        let left = panel(50, 50, 400, 1300);
        let top = panel(500, 50, 450, 620);
        let bottom = panel(500, 730, 450, 620);
        for p in [left, top, bottom] {
            bordered(&mut img, p);
        }
        assert_panels(
            &detect(img.clone(), ReadingDirection::LeftToRight),
            &[left, top, bottom],
        );
        assert_panels(
            &detect(img, ReadingDirection::RightToLeft),
            &[top, bottom, left],
        );
    }

    #[test]
    fn rows_of_different_widths_split_independently() {
        let mut img = page(1000, 1000, WHITE);
        let wide = panel(50, 50, 900, 400);
        let a = panel(50, 520, 280, 430);
        let b = panel(360, 520, 280, 430);
        let c = panel(670, 520, 280, 430);
        for p in [wide, a, b, c] {
            bordered(&mut img, p);
        }
        assert_panels(
            &detect(img, ReadingDirection::LeftToRight),
            &[wide, a, b, c],
        );
    }

    #[test]
    fn blank_inside_of_a_bordered_panel_is_not_a_gutter() {
        let mut img = page(1000, 1400, WHITE);
        let p = panel(50, 50, 900, 1300);
        bordered(&mut img, p);
        // A little art near the top, leaving most of the panel blank.
        fill(&mut img, panel(400, 100, 200, 100), BLACK);
        assert_panels(&detect(img, ReadingDirection::LeftToRight), &[p]);
    }

    #[test]
    fn page_number_in_the_margin_is_dropped() {
        let (mut img, [top, bottom]) = stacked(WHITE, BLACK);
        fill(&mut img, panel(490, 1340, 20, 30), BLACK);
        assert_panels(&detect(img, ReadingDirection::LeftToRight), &[top, bottom]);
    }

    #[test]
    fn a_footer_rule_is_dropped() {
        let (mut img, [top, bottom]) = stacked(WHITE, BLACK);
        fill(&mut img, panel(50, 1340, 900, 3), BLACK);
        fill(&mut img, panel(490, 1350, 20, 30), BLACK);
        assert_panels(&detect(img, ReadingDirection::LeftToRight), &[top, bottom]);
    }

    #[test]
    fn a_speck_of_dust_does_not_block_a_gutter() {
        let (mut img, [top, bottom]) = stacked(WHITE, BLACK);
        img.put_pixel(500, 675, BLACK);
        assert_panels(&detect(img, ReadingDirection::LeftToRight), &[top, bottom]);
    }

    #[test]
    fn art_bleeding_into_a_gutter_does_not_block_it() {
        let (mut img, [top, bottom]) = stacked(WHITE, BLACK);
        // A balloon straddling the gutter, overlapping both panels.
        fill(&mut img, panel(700, 600, 100, 150), Rgb([128, 128, 128]));
        let found = detect(img, ReadingDirection::LeftToRight);
        assert_panels(&found, &[top, bottom]);
    }

    #[test]
    fn dark_gutters_work_too() {
        let (img, panels) = stacked(BLACK, WHITE);
        assert_panels(&detect(img, ReadingDirection::LeftToRight), &panels);
    }

    #[test]
    fn panels_framed_in_black_inside_a_white_margin() {
        let mut img = page(1000, 1400, WHITE);
        fill(&mut img, panel(60, 60, 880, 1280), BLACK);
        let panels = [
            panel(100, 100, 800, 380),
            panel(100, 510, 800, 380),
            panel(100, 920, 800, 380),
        ];
        for p in panels {
            fill(&mut img, p, WHITE);
            // Some art, so the panels aren't blank.
            fill(
                &mut img,
                panel(p.x + 300, p.y + 100, 200, 150),
                Rgb([200, 60, 60]),
            );
        }
        assert_panels(&detect(img, ReadingDirection::LeftToRight), &panels);
    }

    #[test]
    fn a_light_fill_is_not_background() {
        let (img, panels) = stacked(WHITE, Rgb([250, 245, 200]));
        assert_panels(&detect(img, ReadingDirection::LeftToRight), &panels);
    }

    #[test]
    fn full_bleed_splash_is_one_panel() {
        // Art running off every edge: diagonal stripes, so no row or column
        // is ever blank.
        let img = RgbImage::from_fn(1000, 1400, |x, y| {
            if (x + y) / 20 % 2 == 0 { BLACK } else { WHITE }
        });
        assert_panels(
            &detect(img, ReadingDirection::LeftToRight),
            &[panel(0, 0, 1000, 1400)],
        );
    }

    #[test]
    fn blank_page_has_no_panels() {
        assert!(detect(page(800, 1200, WHITE), ReadingDirection::LeftToRight).is_empty());
    }

    #[test]
    fn page_with_only_a_small_caption_keeps_it() {
        let mut img = page(1000, 1400, WHITE);
        let caption = panel(400, 650, 200, 60);
        fill(&mut img, caption, BLACK);
        assert_panels(&detect(img, ReadingDirection::LeftToRight), &[caption]);
    }

    #[test]
    fn gutters_in_lines() {
        // Lines 10 px long, given by their ink, open-ended unless marked `!`.
        let lines = |spec: &str| -> Vec<Line> {
            spec.split(' ')
                .map(|n| Line {
                    ink: n.trim_end_matches('!').parse().unwrap(),
                    open: !n.ends_with('!'),
                })
                .collect()
        };
        let split = |spec| split_at_gutters(&lines(spec), 10, 3);
        // A blank gutter, and one too thin to cut.
        assert_eq!(split("9 9 0 0 0 9 9"), vec![(0, 2), (5, 7)]);
        assert_eq!(split("9 9 0 0 9 9"), vec![(0, 6)]);
        // Art bleeding into a gutter between solid edges.
        assert_eq!(split("9 1 1 1 9"), vec![(0, 1), (4, 5)]);
        // A sparse stretch edged by sparse lines, or crossed by borders at
        // both ends: inside a panel, no cut.
        assert_eq!(split("9 5 5 1 1 1 5 5 9"), vec![(0, 9)]);
        assert_eq!(split("9 1! 1! 1! 9"), vec![(0, 5)]);
        // A sparse panel edge next to a blank gutter stays with the panel.
        assert_eq!(split("9 1 0 0 0 1 9"), vec![(0, 2), (5, 7)]);
    }
}
