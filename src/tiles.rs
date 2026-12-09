//! Which parts of the screen changed, and which still need a sharp
//! (lossless) refresh.
//!
//! The screen is cut into 64x64 tiles. Damage marks tiles as changed; the
//! next video frame reports them as dirty (the viewer drops sharp pixels
//! there). A tile that has not changed for [`REFINE_DELAY`] and has not
//! been refined since its last change is a refinement candidate. When all
//! tiles are refined there is no deadline left, so a still screen costs no
//! wake-ups at all.

use crate::proto::Rect;
use std::time::{Duration, Instant};

pub const TILE: u32 = 64;
pub const REFINE_DELAY: Duration = Duration::from_millis(350);

pub struct Tiles {
    width: u32,
    height: u32,
    columns: u32,
    rows: u32,
    changed_at: Vec<Instant>,
    refined: Vec<bool>,
    video_dirty: Vec<bool>,
    unrefined: usize,
}

impl Tiles {
    pub fn new(width: u32, height: u32, now: Instant) -> Tiles {
        let columns = width.div_ceil(TILE).max(1);
        let rows = height.div_ceil(TILE).max(1);
        let count = (columns * rows) as usize;
        Tiles {
            width,
            height,
            columns,
            rows,
            changed_at: vec![now; count],
            refined: vec![false; count],
            video_dirty: vec![true; count],
            unrefined: count,
        }
    }

    fn tile_rect(&self, column: u32, row: u32) -> Rect {
        let x = column * TILE;
        let y = row * TILE;
        Rect::new(x, y, TILE.min(self.width - x), TILE.min(self.height - y))
    }

    /// Mark a damaged region (clipped to the screen).
    pub fn damage(&mut self, rect: Rect, now: Instant) {
        let Some(rect) = rect.intersect(&Rect::new(0, 0, self.width, self.height)) else {
            return;
        };
        let first_column = rect.x / TILE;
        let last_column = (rect.right() - 1) / TILE;
        let first_row = rect.y / TILE;
        let last_row = (rect.bottom() - 1) / TILE;
        for row in first_row..=last_row {
            for column in first_column..=last_column {
                let index = (row * self.columns + column) as usize;
                self.changed_at[index] = now;
                if self.refined[index] {
                    self.refined[index] = false;
                    self.unrefined += 1;
                }
                self.video_dirty[index] = true;
            }
        }
    }

    pub fn damage_all(&mut self, now: Instant) {
        self.damage(Rect::new(0, 0, self.width, self.height), now);
    }

    pub fn has_video_dirty(&self) -> bool {
        self.video_dirty.iter().any(|dirty| *dirty)
    }

    /// Dirty tiles merged into rectangles, then cleared.
    pub fn take_video_dirty(&mut self) -> Vec<Rect> {
        let rects = self.runs(|tiles, index| tiles.video_dirty[index]);
        self.video_dirty.iter_mut().for_each(|dirty| *dirty = false);
        rects
    }

    /// Horizontal runs of matching tiles per row, then runs with the same
    /// span on consecutive rows merged vertically.
    fn runs(&self, matches: impl Fn(&Tiles, usize) -> bool) -> Vec<Rect> {
        let mut rects: Vec<Rect> = Vec::new();
        let mut open: Vec<usize> = Vec::new();
        for row in 0..self.rows {
            let mut next_open = Vec::new();
            let mut column = 0;
            while column < self.columns {
                if !matches(self, (row * self.columns + column) as usize) {
                    column += 1;
                    continue;
                }
                let start = column;
                while column < self.columns && matches(self, (row * self.columns + column) as usize)
                {
                    column += 1;
                }
                let first = self.tile_rect(start, row);
                let last = self.tile_rect(column - 1, row);
                let span = Rect::new(first.x, first.y, last.right() - first.x, first.h);
                // Extend a rectangle from the row above with the same span.
                if let Some(position) = open
                    .iter()
                    .position(|&index| rects[index].x == span.x && rects[index].w == span.w)
                {
                    let index = open.remove(position);
                    rects[index].h += span.h;
                    next_open.push(index);
                } else {
                    rects.push(span);
                    next_open.push(rects.len() - 1);
                }
            }
            open = next_open;
        }
        rects
    }

    /// Regions ready for a lossless refresh at `now`, as runs of at most
    /// `max_tiles` tiles in a row, at most `max_rects` of them. They count
    /// as refined from here on (until they change again).
    pub fn take_refine(&mut self, now: Instant, max_tiles: u32, max_rects: usize) -> Vec<Rect> {
        let mut out = Vec::new();
        if self.unrefined == 0 {
            return out;
        }
        'rows: for row in 0..self.rows {
            let mut column = 0;
            while column < self.columns {
                let ready = |tiles: &Tiles, column: u32| {
                    let index = (row * tiles.columns + column) as usize;
                    !tiles.refined[index]
                        && !tiles.video_dirty[index]
                        && now.duration_since(tiles.changed_at[index]) >= REFINE_DELAY
                };
                if !ready(self, column) {
                    column += 1;
                    continue;
                }
                let start = column;
                while column < self.columns && column - start < max_tiles && ready(self, column) {
                    let index = (row * self.columns + column) as usize;
                    self.refined[index] = true;
                    self.unrefined -= 1;
                    column += 1;
                }
                let first = self.tile_rect(start, row);
                let last = self.tile_rect(column - 1, row);
                out.push(Rect::new(first.x, first.y, last.right() - first.x, first.h));
                if out.len() >= max_rects {
                    break 'rows;
                }
            }
        }
        out
    }

    /// When the next tile becomes ready for refinement, if any. Tiles still
    /// waiting for a video frame do not count (the frame comes first).
    pub fn next_refine_at(&self) -> Option<Instant> {
        if self.unrefined == 0 {
            return None;
        }
        self.refined
            .iter()
            .zip(&self.changed_at)
            .zip(&self.video_dirty)
            .filter(|((refined, _), dirty)| !**refined && !**dirty)
            .map(|((_, changed), _)| *changed + REFINE_DELAY)
            .min()
    }

    pub fn unrefined(&self) -> usize {
        self.unrefined
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damage_marks_overlapping_tiles_only() {
        let now = Instant::now();
        let mut tiles = Tiles::new(256, 128, now);
        tiles.take_video_dirty();
        tiles.damage(Rect::new(70, 10, 10, 10), now);
        assert_eq!(tiles.take_video_dirty(), vec![Rect::new(64, 0, 64, 64)]);
        assert!(!tiles.has_video_dirty());
        tiles.damage(Rect::new(60, 60, 10, 10), now);
        assert_eq!(tiles.take_video_dirty(), vec![Rect::new(0, 0, 128, 128)]);
    }

    #[test]
    fn edge_tiles_are_clipped_to_the_screen() {
        let now = Instant::now();
        let mut tiles = Tiles::new(100, 70, now);
        assert_eq!(tiles.take_video_dirty(), vec![Rect::new(0, 0, 100, 70)]);
        tiles.damage(Rect::new(90, 65, 500, 500), now);
        assert_eq!(tiles.take_video_dirty(), vec![Rect::new(64, 64, 36, 6)]);
        tiles.damage(Rect::new(5000, 5000, 5, 5), now);
        assert!(!tiles.has_video_dirty());
    }

    #[test]
    fn refinement_waits_for_stillness_then_stops() {
        let start = Instant::now();
        let mut tiles = Tiles::new(128, 64, start);
        tiles.take_video_dirty();
        assert!(tiles.take_refine(start, 8, 100).is_empty());
        assert_eq!(tiles.next_refine_at(), Some(start + REFINE_DELAY));
        let later = start + REFINE_DELAY;
        assert_eq!(
            tiles.take_refine(later, 8, 100),
            vec![Rect::new(0, 0, 128, 64)]
        );
        assert_eq!(tiles.unrefined(), 0);
        assert_eq!(tiles.next_refine_at(), None);
        // A change makes the tile unrefined again, after its video frame.
        let change = later + Duration::from_millis(10);
        tiles.damage(Rect::new(65, 1, 1, 1), change);
        assert_eq!(tiles.next_refine_at(), None, "video frame comes first");
        tiles.take_video_dirty();
        assert_eq!(tiles.next_refine_at(), Some(change + REFINE_DELAY));
        assert!(tiles.take_refine(change, 8, 100).is_empty());
        assert_eq!(
            tiles.take_refine(change + REFINE_DELAY, 8, 100),
            vec![Rect::new(64, 0, 64, 64)]
        );
    }

    #[test]
    fn refine_runs_are_bounded() {
        let start = Instant::now();
        let mut tiles = Tiles::new(640, 128, start);
        tiles.take_video_dirty();
        let ready = start + REFINE_DELAY;
        let first = tiles.take_refine(ready, 4, 2);
        assert_eq!(
            first,
            vec![Rect::new(0, 0, 256, 64), Rect::new(256, 0, 256, 64)]
        );
        let rest = tiles.take_refine(ready, 4, 100);
        assert_eq!(rest.len(), 4);
        assert_eq!(tiles.unrefined(), 0);
    }

    #[test]
    fn vertical_merge_of_equal_spans() {
        let now = Instant::now();
        let mut tiles = Tiles::new(512, 512, now);
        tiles.take_video_dirty();
        tiles.damage(Rect::new(64, 64, 128, 192), now);
        tiles.damage(Rect::new(400, 0, 1, 1), now);
        let mut rects = tiles.take_video_dirty();
        rects.sort_by_key(|rect| (rect.y, rect.x));
        assert_eq!(
            rects,
            vec![Rect::new(384, 0, 64, 64), Rect::new(64, 64, 128, 192)]
        );
    }
}
