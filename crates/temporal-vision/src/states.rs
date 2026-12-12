//! Finding the frames a uniform sample skips.
//!
//! A recording at sixty frames a second holds a 100 ms flash in six frames and an overshoot in
//! about as many. Eight evenly spaced tiles over a second and a half step past both. This module
//! looks at every frame it is given, cheaply, and names the few that show something the first
//! and last frames do not:
//!
//! - a **transient state**: part of the picture differs from both the first and the last frame,
//!   so it appeared and went away again (a flash, a toast, a half-rendered layout);
//! - a **motion extreme**: during such a stretch, the in-between area reaches beyond where the
//!   thing that moved came to rest, so it overshot and came back.
//!
//! Parts of the picture that change in most frame-to-frame steps (a spinner, a video, a clock, a
//! WebGL canvas) are left out of both tests. They are always different from everything, and
//! counting them would make every frame a "state" and hide the rare change.
//!
//! The analysis works on a coarse grid of cell means, so it costs one pass over each frame and
//! a few kilobytes per frame, and it is deterministic.

use crate::{PixelDimensions, PixelRect};

/// Side of one grid cell in source pixels.
const CELL: u32 = 16;
/// A cell is "always moving" when it changes in more than this share of frame-to-frame steps.
const BUSY_NUMERATOR: usize = 1;
const BUSY_DENOMINATOR: usize = 2;
/// Summed channel difference of two cell means (each channel 0-255) above which the cells show
/// different content. High enough that compression noise never counts.
const STATE_DIFFERENCE: u16 = 30;
/// Summed channel difference above which a cell moved at all between two neighbouring frames.
/// As low as it goes on purpose: a slow drift (a gradient, a fade, a video) must read as always
/// moving, or its accumulated drift would look like a state of its own. A still cell does not
/// move at all: every frame encodes the same pixels the same way.
const STEP_DIFFERENCE: u16 = 1;
/// How many cells past its resting place a mover must reach to count as having overshot.
const MOTION_EXTREME_CELLS: u32 = 2;

/// Why a frame stands out from the first and last frames of its range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StandoutKind {
    /// The picture shows something neither the first nor the last frame shows.
    TransientState,
    /// Something reaches furthest here, beyond where it came to rest.
    MotionExtreme,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Standout {
    pub frame_index: usize,
    pub kind: StandoutKind,
    /// Cells that differ from both the first and the last frame: how much there is to see.
    pub strength: u32,
}

/// One frame reduced to per-cell mean colour on a 0-255 scale.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Signature {
    cells: Box<[[u8; 3]]>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Grid {
    columns: u32,
    rows: u32,
}

impl Grid {
    /// Whole cells only: a remainder narrower than a cell joins the last cell of its row or
    /// column. A sliver cell would average a handful of pixels and read noise as change.
    pub(crate) fn for_area(width: u32, height: u32) -> Self {
        Self {
            columns: (width / CELL).max(1),
            rows: (height / CELL).max(1),
        }
    }

    fn cell_count(self) -> usize {
        self.columns as usize * self.rows as usize
    }

    fn cell_of(self, column: u32, row: u32) -> usize {
        let cell_column = (column / CELL).min(self.columns - 1);
        let cell_row = (row / CELL).min(self.rows - 1);
        (cell_row * self.columns + cell_column) as usize
    }
}

/// Reduce straight-alpha RGBA8 pixels inside `area` to a signature.
pub(crate) fn signature_from_rgba8(
    pixels: &[u8],
    dimensions: PixelDimensions,
    area: PixelRect,
) -> Signature {
    let width = dimensions.width() as usize;
    accumulate(area, |x, y| {
        let offset = (y as usize * width + x as usize) * 4;
        pixels
            .get(offset..offset + 3)
            .map(|rgb| [u32::from(rgb[0]), u32::from(rgb[1]), u32::from(rgb[2])])
    })
}

/// Reduce normalized linear RGB16 pixels (three samples a pixel, covering the whole frame) to a
/// signature. The scale is linear light, which is fine here: only differences are compared.
pub(crate) fn signature_from_linear_rgb16(
    samples: &[u16],
    dimensions: PixelDimensions,
) -> Signature {
    let width = dimensions.width() as usize;
    let area = PixelRect::new(0, 0, dimensions.width(), dimensions.height())
        .expect("frame dimensions are a valid rectangle");
    accumulate(area, |x, y| {
        let offset = (y as usize * width + x as usize) * 3;
        samples.get(offset..offset + 3).map(|rgb| {
            [
                u32::from(rgb[0] >> 8),
                u32::from(rgb[1] >> 8),
                u32::from(rgb[2] >> 8),
            ]
        })
    })
}

fn accumulate(area: PixelRect, pixel: impl Fn(u32, u32) -> Option<[u32; 3]>) -> Signature {
    let grid = Grid::for_area(area.width(), area.height());
    let mut sums = vec![[0_u64; 3]; grid.cell_count()];
    let mut counts = vec![0_u64; grid.cell_count()];
    for row in 0..area.height() {
        for column in 0..area.width() {
            let Some(rgb) = pixel(area.x() + column, area.y() + row) else {
                continue;
            };
            let cell = grid.cell_of(column, row);
            for channel in 0..3 {
                sums[cell][channel] += u64::from(rgb[channel]);
            }
            counts[cell] += 1;
        }
    }
    let cells = sums
        .iter()
        .zip(&counts)
        .map(|(sum, count)| {
            let count = (*count).max(1);
            [
                (sum[0] / count) as u8,
                (sum[1] / count) as u8,
                (sum[2] / count) as u8,
            ]
        })
        .collect();
    Signature { cells }
}

fn distance(left: [u8; 3], right: [u8; 3]) -> u16 {
    (0..3)
        .map(|channel| u16::from(left[channel].abs_diff(right[channel])))
        .sum()
}

fn differs(left: [u8; 3], right: [u8; 3]) -> bool {
    distance(left, right) > STATE_DIFFERENCE
}

/// Name the frames that show a transient state or a motion extreme. Motion extremes come first,
/// then the most visible transient states.
pub(crate) fn find_standouts(signatures: &[Signature], grid: Grid) -> Vec<Standout> {
    let frame_count = signatures.len();
    let cell_count = grid.cell_count();
    if frame_count < 3
        || signatures
            .iter()
            .any(|signature| signature.cells.len() != cell_count)
    {
        return Vec::new();
    }

    // Cells that move in most steps are always moving and take no part.
    let steps = frame_count - 1;
    let busy = (0..cell_count)
        .map(|cell| {
            let moves = (1..frame_count)
                .filter(|index| {
                    distance(
                        signatures[*index].cells[cell],
                        signatures[index - 1].cells[cell],
                    ) > STEP_DIFFERENCE
                })
                .count();
            moves * BUSY_DENOMINATOR > steps * BUSY_NUMERATOR
        })
        .collect::<Vec<_>>();

    let first = &signatures[0];
    let last = &signatures[frame_count - 1];
    let is_between = |index: usize, cell: usize| {
        differs(signatures[index].cells[cell], first.cells[cell])
            && differs(signatures[index].cells[cell], last.cells[cell])
    };
    // A cell that is unlike both ends for most of the range is a long process (a slow fade, a
    // drift too gentle to count as moving), not something that came and went. It takes no part.
    let settled = (0..cell_count)
        .map(|cell| {
            !busy[cell]
                && (1..frame_count - 1)
                    .filter(|index| is_between(*index, cell))
                    .count()
                    * 2
                    <= frame_count
        })
        .collect::<Vec<_>>();
    // For each frame, the settled cells that differ from both ends.
    let between = (0..frame_count)
        .map(|index| {
            (0..cell_count)
                .filter(|cell| settled[*cell] && is_between(index, *cell))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    // The quiet cells that ended different from how they began: where things came to rest.
    let rested = (0..cell_count)
        .map(|cell| !busy[cell] && differs(last.cells[cell], first.cells[cell]))
        .collect::<Vec<_>>();

    let mut standouts = Vec::new();
    // One unbroken stretch of in-between frames is one episode. A flash held for six frames is
    // one, and so is one long animation; a flash and a later toast with settled frames between
    // them are two.
    let mut run_start = None;
    for index in 1..frame_count {
        let inside = index < frame_count - 1 && !between[index].is_empty();
        match (inside, run_start) {
            (true, None) => run_start = Some(index),
            (false, Some(start)) => {
                describe_run(&between, &rested, grid, start, index, &mut standouts);
                run_start = None;
            }
            _ => {}
        }
    }

    standouts.sort_by_key(|standout| {
        (
            standout.kind != StandoutKind::MotionExtreme,
            std::cmp::Reverse(standout.strength),
            standout.frame_index,
        )
    });
    standouts
}

/// Add the standouts of one episode: its furthest reach when the mover overshot where it came to
/// rest, and the frame with the most to see.
fn describe_run(
    between: &[Vec<usize>],
    rested: &[bool],
    grid: Grid,
    start: usize,
    end: usize,
    standouts: &mut Vec<Standout>,
) {
    let middle = start + (end - start) / 2;
    let representative = (start..end)
        .max_by_key(|index| {
            (
                between[*index].len(),
                std::cmp::Reverse(index.abs_diff(middle)),
            )
        })
        .expect("a run holds at least one frame");

    // Each separate patch of in-between cells is its own thing: a flash in one corner and a
    // counter in another share a stretch of time and nothing else. For each patch, find where
    // its mover came to rest by following touching cells that ended changed. An unrelated change
    // elsewhere (a scrollbar that faded, a status line) does not touch it and is not its rest.
    // A patch that touches no lasting change ended as it began: a transient state, no more.
    let cell_count = grid.cell_count();
    let mut patch_of = vec![usize::MAX; cell_count];
    let mut in_union = vec![false; cell_count];
    for cell in (start..end).flat_map(|index| between[index].iter().copied()) {
        in_union[cell] = true;
    }
    let neighbours = |cell: usize| {
        let column = cell as u32 % grid.columns;
        let row = cell as u32 / grid.columns;
        (row.saturating_sub(1)..=(row + 1).min(grid.rows - 1)).flat_map(move |near_row| {
            (column.saturating_sub(1)..=(column + 1).min(grid.columns - 1))
                .map(move |near_column| (near_row * grid.columns + near_column) as usize)
        })
    };
    let mut patches = 0;
    for seed in 0..cell_count {
        if !in_union[seed] || patch_of[seed] != usize::MAX {
            continue;
        }
        patch_of[seed] = patches;
        let mut frontier = vec![seed];
        while let Some(cell) = frontier.pop() {
            for near in neighbours(cell) {
                if in_union[near] && patch_of[near] == usize::MAX {
                    patch_of[near] = patches;
                    frontier.push(near);
                }
            }
        }
        patches += 1;
    }

    let mut extreme: Option<(u32, std::cmp::Reverse<usize>)> = None;
    for patch in 0..patches {
        let mut reached = vec![false; cell_count];
        let mut frontier = (0..cell_count)
            .filter(|cell| patch_of[*cell] == patch)
            .collect::<Vec<_>>();
        let mut rest_cells = Vec::new();
        while let Some(cell) = frontier.pop() {
            for near in neighbours(cell) {
                if !reached[near] && rested[near] && patch_of[near] != patch {
                    reached[near] = true;
                    rest_cells.push(near);
                    frontier.push(near);
                }
            }
        }
        // Only something that moved and stayed moved can overshoot.
        let Some(rest) = Reach::of(rest_cells.into_iter(), grid) else {
            continue;
        };
        for (index, cells) in between.iter().enumerate().take(end).skip(start) {
            let Some(reach) = Reach::of(
                cells
                    .iter()
                    .copied()
                    .filter(|cell| patch_of[*cell] == patch),
                grid,
            ) else {
                continue;
            };
            let beyond = reach.beyond(rest);
            // One cell past the rest can be an edge straddling a cell boundary. Two is a reach.
            if beyond >= MOTION_EXTREME_CELLS {
                extreme = extreme.max(Some((beyond, std::cmp::Reverse(index))));
            }
        }
    }
    let extreme = extreme.map(|(_, std::cmp::Reverse(index))| index);

    if let Some(index) = extreme {
        standouts.push(Standout {
            frame_index: index,
            kind: StandoutKind::MotionExtreme,
            strength: between[index].len() as u32,
        });
    }
    if extreme != Some(representative) {
        standouts.push(Standout {
            frame_index: representative,
            kind: StandoutKind::TransientState,
            strength: between[representative].len() as u32,
        });
    }
}

/// A bounding box in cells.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Reach {
    left: u32,
    right: u32,
    top: u32,
    bottom: u32,
}

impl Reach {
    fn of(cells: impl Iterator<Item = usize>, grid: Grid) -> Option<Self> {
        cells.fold(None, |reach: Option<Self>, cell| {
            let column = cell as u32 % grid.columns;
            let row = cell as u32 / grid.columns;
            Some(match reach {
                None => Self {
                    left: column,
                    right: column,
                    top: row,
                    bottom: row,
                },
                Some(reach) => Self {
                    left: reach.left.min(column),
                    right: reach.right.max(column),
                    top: reach.top.min(row),
                    bottom: reach.bottom.max(row),
                },
            })
        })
    }

    /// How many cells this box reaches past `rest` in the direction it reaches furthest.
    fn beyond(self, rest: Self) -> u32 {
        [
            rest.left.saturating_sub(self.left),
            self.right.saturating_sub(rest.right),
            rest.top.saturating_sub(self.top),
            self.bottom.saturating_sub(rest.bottom),
        ]
        .into_iter()
        .max()
        .unwrap_or(0)
    }
}

/// Move tiles onto the standouts.
///
/// `even` is the caller's evenly spaced choice, first and last frame included. Each standout
/// that is not already a tile takes the place of the nearest tile that is neither an end nor
/// another standout, so the count is unchanged and the spacing stays even wherever nothing
/// stood out. With no standouts the choice is returned as it was.
pub(crate) fn choose_indices(even: Vec<usize>, standouts: &[Standout]) -> Vec<usize> {
    let mut chosen = even;
    if chosen.len() < 3 {
        return chosen;
    }
    let mut held = vec![false; chosen.len()];
    held[0] = true;
    *held.last_mut().expect("non-empty") = true;
    for standout in standouts {
        if let Some(position) = chosen
            .iter()
            .position(|index| *index == standout.frame_index)
        {
            held[position] = true;
            continue;
        }
        let nearest = (0..chosen.len())
            .filter(|position| !held[*position])
            .min_by_key(|position| (chosen[*position].abs_diff(standout.frame_index), *position));
        let Some(position) = nearest else {
            break;
        };
        chosen[position] = standout.frame_index;
        held[position] = true;
    }
    chosen.sort_unstable();
    chosen.dedup();
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: u32 = 330;
    const HEIGHT: u32 = 100;

    /// Paint a frame: white ground, a stripe that never stops changing, a slow gradient drift,
    /// and the listed blocks.
    fn frame(index: usize, blocks: &[(u32, u32, u32, u32, [u8; 3])]) -> Signature {
        let dimensions = PixelDimensions::new(WIDTH, HEIGHT).unwrap();
        let mut pixels = vec![255_u8; (WIDTH * HEIGHT * 4) as usize];
        let mut fill = |x: u32, y: u32, w: u32, h: u32, color: [u8; 3]| {
            for row in y..(y + h).min(HEIGHT) {
                for column in x..(x + w).min(WIDTH) {
                    let offset = ((row * WIDTH + column) * 4) as usize;
                    pixels[offset..offset + 3].copy_from_slice(&color);
                }
            }
        };
        // A stripe that jumps colour in every frame, like a clock, and beside it an area that
        // drifts a little each frame, like a canvas gradient: small steps, large over time.
        let shade = (index * 37 % 200) as u8;
        fill(0, 80, 160, 16, [shade, 255 - shade, shade / 2]);
        let drift = (index * 3) as u8;
        fill(160, 80, 160, 16, [100 + drift, 120, 200 - drift]);
        for (x, y, w, h, color) in blocks {
            fill(*x, *y, *w, *h, *color);
        }
        signature_from_rgba8(
            &pixels,
            dimensions,
            PixelRect::new(0, 0, WIDTH, HEIGHT).unwrap(),
        )
    }

    fn grid() -> Grid {
        Grid::for_area(WIDTH, HEIGHT)
    }

    const RED: [u8; 3] = [192, 57, 43];
    const YELLOW: [u8; 3] = [241, 196, 15];
    const GREEN: [u8; 3] = [39, 174, 96];

    #[test]
    fn a_brief_flash_is_found_among_frames_that_otherwise_only_animate() {
        // Twenty frames; a yellow block shows in frames 9, 10 and 11 only.
        let frames = (0..20)
            .map(|index| {
                if (9..=11).contains(&index) {
                    frame(index, &[(200, 16, 64, 32, YELLOW)])
                } else {
                    frame(index, &[])
                }
            })
            .collect::<Vec<_>>();
        let standouts = find_standouts(&frames, grid());
        assert_eq!(standouts.len(), 1, "{standouts:?}");
        assert_eq!(standouts[0].kind, StandoutKind::TransientState);
        assert!((9..=11).contains(&standouts[0].frame_index));

        // Eight evenly spaced tiles hold the flash only by luck. The chosen set holds it by
        // construction, at the same count.
        let even = vec![0, 2, 5, 8, 12, 14, 16, 19];
        let chosen = choose_indices(even, &standouts);
        assert_eq!(chosen.len(), 8);
        assert!(chosen.iter().any(|index| (9..=11).contains(index)));
        assert_eq!((chosen[0], chosen[7]), (0, 19));
    }

    /// A block that slides right from x=16, overshoots to x=244 at frame 12 and settles at 208.
    fn slide_position(index: usize) -> u32 {
        match index {
            0..=1 => 16,
            2..=12 => 24 + (index as u32 - 1) * 20,
            13 => 226,
            _ => 208,
        }
    }

    #[test]
    fn an_overshoot_is_named_as_the_frame_of_furthest_reach() {
        let frames = (0..18)
            .map(|index| frame(index, &[(slide_position(index), 16, 32, 32, RED)]))
            .collect::<Vec<_>>();
        let standouts = find_standouts(&frames, grid());
        // It is listed first, so even a three-tile view can show it.
        assert_eq!(
            standouts[0].kind,
            StandoutKind::MotionExtreme,
            "{standouts:?}"
        );
        assert_eq!(standouts[0].frame_index, 12);
    }

    #[test]
    fn an_unrelated_change_elsewhere_does_not_hide_an_overshoot() {
        // The same slide, while a block appears at the far right in frame 5 and stays: the kind
        // of change a fading scrollbar or a status line makes.
        let frames = (0..18)
            .map(|index| {
                let mut blocks = vec![(slide_position(index), 16, 32, 32, RED)];
                if index >= 5 {
                    blocks.push((304, 48, 26, 16, GREEN));
                }
                frame(index, &blocks)
            })
            .collect::<Vec<_>>();
        let standouts = find_standouts(&frames, grid());
        assert_eq!(
            standouts[0].kind,
            StandoutKind::MotionExtreme,
            "{standouts:?}"
        );
        assert_eq!(standouts[0].frame_index, 12);
    }

    #[test]
    fn a_flash_while_something_else_changes_for_good_is_not_a_motion_extreme() {
        // A counter ticks over at the left (a lasting change with in-between values) while a
        // flash shows at the right. They share a stretch of time and nothing else.
        let frames = (0..20)
            .map(|index| {
                let counter = match index {
                    0..=5 => [20, 20, 20],
                    6..=12 => [90, 200, 120],
                    _ => [200, 60, 60],
                };
                let mut blocks = vec![(16, 16, 16, 32, [10, 10, 10]), (32, 16, 16, 32, counter)];
                if index >= 13 {
                    blocks[0].4 = [120, 220, 250];
                }
                if (9..=11).contains(&index) {
                    blocks.push((240, 16, 64, 32, YELLOW));
                }
                frame(index, &blocks)
            })
            .collect::<Vec<_>>();
        let standouts = find_standouts(&frames, grid());
        assert!(
            standouts
                .iter()
                .all(|standout| standout.kind == StandoutKind::TransientState),
            "{standouts:?}"
        );
        assert!(
            standouts
                .iter()
                .any(|standout| (9..=11).contains(&standout.frame_index)),
            "the flash is still named: {standouts:?}"
        );
    }

    #[test]
    fn a_slide_that_stops_where_it_ends_has_no_motion_extreme() {
        let frames = (0..18)
            .map(|index| {
                frame(
                    index,
                    &[(16 + (index as u32).min(12) * 16, 16, 32, 32, RED)],
                )
            })
            .collect::<Vec<_>>();
        let standouts = find_standouts(&frames, grid());
        assert!(
            standouts
                .iter()
                .all(|standout| standout.kind == StandoutKind::TransientState),
            "{standouts:?}"
        );
        // The slide itself is one episode with one frame to show for it.
        assert_eq!(standouts.len(), 1);
    }

    #[test]
    fn always_moving_and_drifting_areas_and_lasting_changes_are_not_standouts() {
        // Only the stripe and the drift animate: nothing stands out.
        let quiet = (0..24).map(|index| frame(index, &[])).collect::<Vec<_>>();
        assert!(find_standouts(&quiet, grid()).is_empty());

        // Content that pops in and stays is a change of state, not a transient: every frame
        // matches either the first or the last.
        let pop_in = (0..24)
            .map(|index| {
                if index >= 6 {
                    frame(index, &[(0, 0, 320, 48, [223, 240, 216])])
                } else {
                    frame(index, &[])
                }
            })
            .collect::<Vec<_>>();
        assert!(find_standouts(&pop_in, grid()).is_empty());
    }

    #[test]
    fn with_nothing_standing_out_the_even_choice_is_kept() {
        assert_eq!(choose_indices(vec![0, 3, 6, 9], &[]), vec![0, 3, 6, 9]);
        // A standout that is already a tile changes nothing either.
        let already = Standout {
            frame_index: 6,
            kind: StandoutKind::TransientState,
            strength: 4,
        };
        assert_eq!(
            choose_indices(vec![0, 3, 6, 9], &[already]),
            vec![0, 3, 6, 9]
        );
        // Both ends are never given up.
        let near_end = Standout {
            frame_index: 8,
            kind: StandoutKind::MotionExtreme,
            strength: 4,
        };
        assert_eq!(
            choose_indices(vec![0, 3, 6, 9], &[near_end]),
            vec![0, 3, 8, 9]
        );
    }
}
