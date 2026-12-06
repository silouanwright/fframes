//! Finds pops: parts of a picture that change in a single frame between frames in which they
//! stand still. An element that appears, vanishes or jumps in front of another element without
//! moving there is easy to miss in a contact sheet but obvious when the video plays.
//!
//! Frames are compared in square blocks. A block pops when it changes a lot from one frame to
//! the next while it, and the blocks around it, are still in the comparison before and after.
//! A single frame that differs from the frames on both sides (a flash) is reported too. Motion
//! changes the same area in consecutive frames and is therefore not reported; neither are cuts
//! that change most of the picture at once.
//!
//! The same comparisons find freezes: stretches in which the picture does not change at all
//! apart from text, such as a clip that ran out and holds its last frame while captions keep
//! animating. The caller marks where text is (see [`PopDetector::ignore`]).
use super::RgbaFrame;
use serde::Serialize;

/// Block edge in pixels of the compared frames.
const BLOCK: u32 = 8;
/// Mean difference per channel (0-255) of a block that counts as a sudden change.
const SUDDEN: f32 = 20.;
/// Mean difference per channel below which a block counts as standing still.
const STILL: f32 = 3.;
/// Share of the picture above which a change is a cut, not a pop.
const CUT: f32 = 0.3;
/// Mean difference per channel below which a block has not changed at all. Decoded footage
/// that stands still differs by a little noise; a held frame does not differ.
const FROZEN: f32 = 1.;
/// Share of the picture outside text that must stand still for the picture to count as
/// frozen. A talking head in a small part of a frame of static graphics still moves enough.
const FROZEN_SHARE: f32 = 0.99;

/// What changed abruptly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PopKind {
    /// Changed between two frames and then stayed: something appeared, vanished or swapped
    /// places with another element.
    Step,
    /// One frame differs from the frames before and after it.
    Flash,
}

/// A region that popped, in the pixels of the compared frames.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Pop {
    /// The first frame (index in the sequence fed to [`PopDetector::push`]) that shows the
    /// change.
    pub frame: usize,
    pub kind: PopKind,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Largest mean difference per channel (0-255) of a block in the region.
    pub strength: f32,
}

/// A stretch in which most of the picture did not change.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Freeze {
    /// The first frame (index in the sequence fed to [`PopDetector::push`]) of the stretch.
    pub frame: usize,
    /// Frames in the stretch, the first one included.
    pub frames: usize,
    /// Smallest share (0-1) of the picture outside text that stood still during the stretch.
    pub still_share: f32,
}

/// Mean absolute difference per block between two frames of the same size.
fn block_differences(a: &RgbaFrame, b: &RgbaFrame, columns: usize, rows: usize) -> Vec<f32> {
    let mut sums = vec![0f32; columns * rows];
    let mut counts = vec![0u32; columns * rows];
    let width = a.width as usize;
    for (i, (pa, pb)) in a
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.pixels.as_chunks::<4>().0)
        .enumerate()
    {
        let (x, y) = (i % width, i / width);
        let block =
            (y / BLOCK as usize).min(rows - 1) * columns + (x / BLOCK as usize).min(columns - 1);
        let difference: u32 = (0..3).map(|c| u32::from(pa[c].abs_diff(pb[c]))).sum();
        sums[block] += difference as f32 / 3.;
        counts[block] += 1;
    }
    sums.iter()
        .zip(counts)
        .map(|(sum, count)| sum / count.max(1) as f32)
        .collect()
}

/// Feeds consecutive frames one at a time and collects the pops between them. Keeps only the
/// last three frames and comparisons, so it scans long videos in constant memory.
pub struct PopDetector {
    columns: usize,
    rows: usize,
    size: (u32, u32),
    frames: Vec<RgbaFrame>,
    /// `differences[i]` compares `frames[i]` with `frames[i + 1]`.
    differences: Vec<Vec<f32>>,
    pushed: usize,
    pops: Vec<Pop>,
    /// Shortest freeze to report in frames, `None` to find no freezes.
    freeze_frames: Option<usize>,
    /// Per block, the first frame since which it has not changed.
    still_since: Vec<usize>,
    /// Per block, whether the next frame has text over it, which freezes leave out.
    ignored: Vec<bool>,
    /// The blocks the previous frame had text over: where text shrinks or moves, the picture
    /// changes where it was.
    ignored_before: Vec<bool>,
    /// The freeze being extended by the current frame, if any.
    open_freeze: Option<Freeze>,
    freezes: Vec<Freeze>,
}

impl PopDetector {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            columns: width.div_ceil(BLOCK).max(1) as usize,
            rows: height.div_ceil(BLOCK).max(1) as usize,
            size: (width, height),
            frames: Vec::new(),
            differences: Vec::new(),
            pushed: 0,
            pops: Vec::new(),
            freeze_frames: None,
            still_since: Vec::new(),
            ignored: Vec::new(),
            ignored_before: Vec::new(),
            open_freeze: None,
            freezes: Vec::new(),
        }
    }

    /// Also finds freezes of at least `frames` frames, see [`Self::freezes`].
    pub fn with_freezes(mut self, frames: usize) -> Self {
        self.freeze_frames = Some(frames.max(2));
        self.still_since = vec![0; self.columns * self.rows];
        self
    }

    /// Leaves the rectangles `(x, y, width, height)` of the next pushed frame, in its pixels,
    /// out of the freeze check: text such as captions, which keeps changing over a frozen
    /// picture.
    pub fn ignore(&mut self, rectangles: &[[f32; 4]]) {
        self.ignored = vec![false; self.columns * self.rows];
        for &[x, y, width, height] in rectangles {
            let block = |v: f32, count: usize| ((v.max(0.) as u32 / BLOCK) as usize).min(count);
            let (left, right) = (block(x, self.columns), block(x + width + BLOCK as f32 - 1., self.columns));
            let (top, bottom) = (block(y, self.rows), block(y + height + BLOCK as f32 - 1., self.rows));
            for row in top..bottom {
                for column in left..right {
                    self.ignored[row * self.columns + column] = true;
                }
            }
        }
    }

    /// Adds the next frame of the sequence. Frames must all have the size given to `new`.
    pub fn push(&mut self, frame: RgbaFrame) {
        debug_assert_eq!((frame.width, frame.height), self.size);
        if let Some(previous) = self.frames.last() {
            let difference = block_differences(previous, &frame, self.columns, self.rows);
            self.track_freeze(&difference, self.pushed);
            self.differences.push(difference);
        }
        self.frames.push(frame);
        self.pushed += 1;
        // `frames` holds the last four frames; `differences` the three comparisons between them.
        if self.frames.len() > 4 {
            self.frames.remove(0);
            self.differences.remove(0);
        }
        self.detect();
    }

    /// All pops found, in the order of their frames.
    pub fn finish(self) -> Vec<Pop> {
        self.finish_all().0
    }

    /// All pops and freezes found, each in the order of their frames.
    pub fn finish_all(mut self) -> (Vec<Pop>, Vec<Freeze>) {
        self.freezes.extend(self.open_freeze.take());
        (self.pops, self.freezes)
    }

    /// `difference` compares frame `frame - 1` with `frame`. A freeze is reported once enough
    /// of the picture has stood still for the shortest freeze; it starts where that part of
    /// the picture last changed and lasts while it stays still.
    fn track_freeze(&mut self, difference: &[f32], frame: usize) {
        let Some(shortest) = self.freeze_frames else {
            return;
        };
        let ignored = std::mem::take(&mut self.ignored);
        let before = std::mem::replace(&mut self.ignored_before, ignored.clone());
        let ignored = |block: usize| {
            ignored.get(block).copied().unwrap_or(false) || before.get(block).copied().unwrap_or(false)
        };
        for (block, (since, &d)) in self.still_since.iter_mut().zip(difference).enumerate() {
            if d >= FROZEN && !ignored(block) {
                *since = frame;
            }
        }
        let held = |since: usize| frame + 1 - since >= shortest;
        let share = self.still_since.iter().filter(|&&since| held(since)).count() as f32
            / self.still_since.len() as f32;
        if share >= FROZEN_SHARE {
            match &mut self.open_freeze {
                Some(freeze) => {
                    freeze.frames = frame + 1 - freeze.frame;
                    freeze.still_share = freeze.still_share.min(share);
                }
                None => {
                    // The block at the FROZEN_SHARE quantile tells when that much of the
                    // picture last changed.
                    let mut starts: Vec<usize> = self
                        .still_since
                        .iter()
                        .copied()
                        .filter(|&since| held(since))
                        .collect();
                    starts.sort_unstable();
                    let quantile = (FROZEN_SHARE * self.still_since.len() as f32).ceil() as usize;
                    let start = starts[quantile.saturating_sub(1).min(starts.len() - 1)];
                    self.open_freeze = Some(Freeze {
                        frame: start,
                        frames: frame + 1 - start,
                        still_share: share,
                    });
                }
            }
        } else if let Some(freeze) = self.open_freeze.take() {
            self.freezes.push(freeze);
        }
    }

    /// Largest value in the block's neighbourhood (itself and the eight blocks around it).
    fn around(&self, values: &[f32], block: usize) -> f32 {
        let (column, row) = (
            (block % self.columns) as isize,
            (block / self.columns) as isize,
        );
        let mut largest = 0f32;
        for dy in -1..=1 {
            for dx in -1..=1 {
                let (c, r) = (column + dx, row + dy);
                if c >= 0 && r >= 0 && (c as usize) < self.columns && (r as usize) < self.rows {
                    largest = largest.max(values[r as usize * self.columns + c as usize]);
                }
            }
        }
        largest
    }

    fn detect(&mut self) {
        let blocks = self.columns * self.rows;
        let n = self.differences.len();
        // A step between frames k and k + 1 is decided once the comparison after it is known:
        // differences [before, change, after].
        if n >= 3 {
            let (before, change, after) = (
                &self.differences[n - 3],
                &self.differences[n - 2],
                &self.differences[n - 1],
            );
            let flagged: Vec<(usize, f32)> = (0..blocks)
                .filter(|&b| {
                    change[b] >= SUDDEN
                        && self.around(before, b) < STILL
                        && self.around(after, b) < STILL
                })
                .map(|b| (b, change[b]))
                .collect();
            self.report(&flagged, PopKind::Step, self.pushed - 2);
        }
        // A flash: frames [k, k + 1, k + 2, k + 3] with k + 1 different from k and k + 2 while
        // k and k + 2 are alike, and everything around still before and after.
        if n >= 3 && self.frames.len() >= 4 {
            let (before, into, out_of) = (
                &self.differences[n - 3],
                &self.differences[n - 2],
                &self.differences[n - 1],
            );
            let returned = block_differences(
                &self.frames[self.frames.len() - 3],
                &self.frames[self.frames.len() - 1],
                self.columns,
                self.rows,
            );
            let flagged: Vec<(usize, f32)> = (0..blocks)
                .filter(|&b| {
                    into[b] >= SUDDEN
                        && out_of[b] >= SUDDEN
                        && returned[b] < STILL
                        && self.around(before, b) < STILL
                })
                .map(|b| (b, into[b]))
                .collect();
            self.report(&flagged, PopKind::Flash, self.pushed - 2);
        }
    }

    /// Groups flagged `(block, strength)` pairs into connected regions; a change of most of the
    /// picture is a cut.
    fn report(&mut self, flagged: &[(usize, f32)], kind: PopKind, frame: usize) {
        if flagged.is_empty() || flagged.len() as f32 > CUT * (self.columns * self.rows) as f32 {
            return;
        }
        let columns_count = self.columns;
        let mut unvisited: Vec<(usize, f32)> = flagged.to_vec();
        while let Some(start) = unvisited.pop() {
            let mut region = vec![start];
            let mut i = 0;
            while i < region.len() {
                let block = region[i].0;
                let (column, row) = (block % columns_count, block / columns_count);
                unvisited.retain(|&(other, strength)| {
                    let (c, r) = (other % columns_count, other / columns_count);
                    let touches = c.abs_diff(column) <= 1 && r.abs_diff(row) <= 1;
                    if touches {
                        region.push((other, strength));
                    }
                    !touches
                });
                i += 1;
            }
            let columns = region.iter().map(|(b, _)| b % columns_count);
            let rows = region.iter().map(|(b, _)| b / columns_count);
            let (left, right) = (
                columns.clone().min().unwrap_or(0),
                columns.max().unwrap_or(0),
            );
            let (top, bottom) = (rows.clone().min().unwrap_or(0), rows.max().unwrap_or(0));
            let x = left as u32 * BLOCK;
            let y = top as u32 * BLOCK;
            self.pops.push(Pop {
                frame,
                kind,
                x,
                y,
                width: ((right + 1) as u32 * BLOCK).min(self.size.0) - x,
                height: ((bottom + 1) as u32 * BLOCK).min(self.size.1) - y,
                strength: region
                    .iter()
                    .map(|&(_, strength)| strength)
                    .fold(0., f32::max),
            });
        }
        self.pops.sort_by_key(|pop| (pop.frame, pop.y, pop.x));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u32 = 64;
    const H: u32 = 48;

    /// A grey frame with a white square at `square` (x, y, size), if any.
    fn frame(square: Option<(u32, u32, u32)>) -> RgbaFrame {
        let mut pixels = vec![80u8; (W * H * 4) as usize];
        if let Some((sx, sy, size)) = square {
            for y in sy..(sy + size).min(H) {
                for x in sx..(sx + size).min(W) {
                    let i = ((y * W + x) * 4) as usize;
                    pixels[i..i + 3].copy_from_slice(&[255, 255, 255]);
                }
            }
        }
        RgbaFrame {
            width: W,
            height: H,
            pixels,
        }
    }

    fn scan(frames: Vec<RgbaFrame>) -> Vec<Pop> {
        let mut detector = PopDetector::new(W, H);
        for frame in frames {
            detector.push(frame);
        }
        detector.finish()
    }

    #[test]
    fn element_appearing_between_still_frames_is_a_step() {
        let pops = scan(vec![
            frame(None),
            frame(None),
            frame(Some((16, 16, 8))),
            frame(Some((16, 16, 8))),
            frame(Some((16, 16, 8))),
        ]);
        assert_eq!(pops.len(), 1, "{pops:?}");
        let pop = &pops[0];
        assert_eq!(pop.kind, PopKind::Step);
        assert_eq!(pop.frame, 2);
        assert_eq!((pop.x, pop.y, pop.width, pop.height), (16, 16, 8, 8));
    }

    #[test]
    fn single_frame_glitch_is_a_flash() {
        let pops = scan(vec![
            frame(None),
            frame(None),
            frame(Some((40, 8, 8))),
            frame(None),
            frame(None),
        ]);
        assert!(
            pops.iter()
                .any(|p| p.kind == PopKind::Flash && p.frame == 2 && p.x == 40),
            "{pops:?}"
        );
    }

    #[test]
    fn continuous_motion_is_not_a_pop() {
        let pops = scan((0..8).map(|i| frame(Some((4 + i * 6, 16, 8)))).collect());
        assert!(pops.is_empty(), "{pops:?}");
    }

    #[test]
    fn cut_of_the_whole_picture_is_not_a_pop() {
        let full = Some((0, 0, W.max(H)));
        let pops = scan(vec![
            frame(None),
            frame(None),
            frame(full),
            frame(full),
            frame(full),
        ]);
        assert!(pops.is_empty(), "{pops:?}");
    }

    #[test]
    fn still_video_has_no_pops() {
        assert_eq!(scan(vec![frame(None); 6]), Vec::new());
    }

    fn freezes(frames: Vec<RgbaFrame>, shortest: usize) -> Vec<Freeze> {
        let mut detector = PopDetector::new(W, H).with_freezes(shortest);
        for frame in frames {
            detector.push(frame);
        }
        detector.finish_all().1
    }

    /// A frame of moving noise-like content: every block differs from the frame before.
    fn moving(i: u32) -> RgbaFrame {
        let mut pixels = vec![0u8; (W * H * 4) as usize];
        for (p, px) in pixels.chunks_mut(4).enumerate() {
            let v = ((p as u32 * 7 + i * 40) % 256) as u8;
            px.copy_from_slice(&[v, v, v, 255]);
        }
        RgbaFrame {
            width: W,
            height: H,
            pixels,
        }
    }

    #[test]
    fn held_frame_between_moving_frames_is_a_freeze() {
        let mut frames: Vec<RgbaFrame> = (0..5).map(moving).collect();
        frames.extend(std::iter::repeat_n(moving(5), 10));
        frames.extend((6..10).map(moving));
        let found = freezes(frames, 8);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].frame, found[0].frames), (5, 10));
        assert_eq!(found[0].still_share, 1.);
    }

    #[test]
    fn freeze_with_text_changing_over_it_is_still_a_freeze() {
        let mut detector = PopDetector::new(W, H).with_freezes(6);
        let mut frames: Vec<RgbaFrame> = (0..3).map(moving).collect();
        for i in 0..10 {
            let mut held = moving(3);
            // An 8x8 square in a corner keeps changing, like a caption over a held clip.
            // It is 1/48 of the picture: too much to ignore unless it is marked as text.
            for y in 0..8 {
                for x in 0..8 {
                    let p = ((y * W + x) * 4) as usize;
                    held.pixels[p..p + 3].copy_from_slice(&[(i * 25) as u8; 3]);
                }
            }
            frames.push(held);
        }
        frames.push(moving(20));
        for frame in frames.clone() {
            detector.push(frame);
        }
        assert_eq!(detector.finish_all().1, Vec::new(), "the square is more than 1%");

        let mut detector = PopDetector::new(W, H).with_freezes(6);
        for frame in frames {
            detector.ignore(&[[0., 0., 8., 8.]]);
            detector.push(frame);
        }
        let found = detector.finish_all().1;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].frame, found[0].frames), (3, 10));
    }

    #[test]
    fn freeze_with_text_shrinking_over_it_is_still_a_freeze() {
        let mut detector = PopDetector::new(W, H).with_freezes(6);
        let mut frames: Vec<(RgbaFrame, f32)> = (0..3).map(|i| (moving(i), 16.)).collect();
        for i in 0..10u32 {
            // Pages alternate between a 16x8 and an 8x8 box; where the long one shrinks, the
            // picture changes outside the short one.
            let width = if i % 2 == 0 { 16 } else { 8 };
            let mut held = moving(3);
            for y in 0..8 {
                for x in 0..width {
                    let p = ((y * W + x) * 4) as usize;
                    held.pixels[p..p + 3].copy_from_slice(&[(i * 25) as u8; 3]);
                }
            }
            frames.push((held, width as f32));
        }
        frames.push((moving(20), 16.));
        for (frame, width) in frames {
            detector.ignore(&[[0., 0., width, 8.]]);
            detector.push(frame);
        }
        let found = detector.finish_all().1;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].frame, found[0].frames), (3, 10));
    }

    #[test]
    fn short_hold_and_motion_are_not_freezes() {
        let mut frames: Vec<RgbaFrame> = (0..5).map(moving).collect();
        frames.extend(std::iter::repeat_n(moving(5), 4));
        frames.extend((6..12).map(moving));
        assert_eq!(freezes(frames, 8), Vec::new());
    }

    #[test]
    fn freeze_until_the_end_is_reported() {
        let mut frames: Vec<RgbaFrame> = (0..3).map(moving).collect();
        frames.extend(std::iter::repeat_n(moving(3), 9));
        let found = freezes(frames, 8);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].frame, found[0].frames), (3, 9));
    }
}
