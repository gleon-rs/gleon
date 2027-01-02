//! Where a comparison failed: its failing pixels, grouped into clusters.
//!
//! The failing pixels of a mismatch are the strict differences of pixel mode, or the pixels an
//! SSIM failure is reported at ([`SsimAnalysis::failing_region`](crate::SsimAnalysis::failing_region)
//! bounds them); never text, which its worst tile describes. They are counted on a grid of
//! [`TILE`] squares, and the squares with failing pixels that touch (8-connected) form one
//! cluster. So a changed word is one cluster and not one per glyph, and changes with an empty
//! square between them are apart. A cluster has the exact bounding box and number of its failing
//! pixels.
//!
//! The workspace grows with the squares, not with the failing pixels: five bytes per square, and
//! while grouping the indices of the squares still to visit (a quarter of them when every pixel
//! fails).

use serde::{Deserialize, Serialize};

use crate::Region;

/// Side of the squares failing pixels are grouped by.
///
/// Pixels at most this far apart on both axes always share a cluster. Pixels two sides or more
/// apart on one axis never do, unless failing pixels between them connect the two; in between it
/// depends on where the grid cuts them.
pub const TILE: u32 = 8;

/// The most clusters a comparison lists ([`Clusters::largest`]); it counts all of them.
pub const MAX_LISTED: usize = 8;

/// Failing pixels close to each other.
///
/// In SSIM mode these are the changed pixels among the failing ones, so a cluster can have fewer
/// than the analysis counts: that one also counts the unchanged pixels around a change, in
/// whose windows it fails. Only a failing area without any changed pixel is counted whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Cluster {
    /// Bounding box of the cluster's failing pixels.
    pub rect: Region,
    /// Its failing pixels.
    #[cfg_attr(feature = "schemars", schemars(range(min = 1)))]
    pub pixels: u64,
}

/// The clusters of a mismatch.
///
/// Serialized only when there are some: a case report without any has no `clusters`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Clusters {
    /// How many there are.
    #[cfg_attr(feature = "schemars", schemars(range(min = 1)))]
    pub count: u64,
    /// Those with the most failing pixels, at most 8, the largest first; equal ones in reading
    /// order of their first square.
    #[cfg_attr(feature = "schemars", schemars(length(min = 1, max = MAX_LISTED)))]
    pub largest: Vec<Cluster>,
}

/// The failing pixels of one [`TILE`] square: their number and their bounding box inside it.
#[derive(Debug, Clone, Copy, Default)]
struct Square {
    /// Failing pixels, at most `TILE * TILE` (0: none, the bounds mean nothing).
    pixels: u8,
    x0: u8,
    y0: u8,
    x1: u8,
    y1: u8,
}

/// The bounding box and failing pixels of a cluster while its squares are gathered.
#[derive(Debug, Clone, Copy)]
struct Gathered {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    pixels: u64,
}

/// The failing pixels of a `width` x `height` comparison, square by square.
#[derive(Debug)]
pub(crate) struct Grid {
    width: usize,
    height: usize,
    columns: usize,
    squares: Vec<Square>,
}

impl Grid {
    const TILE: usize = TILE as usize;

    /// A grid without failing pixels.
    pub(crate) fn new(width: usize, height: usize) -> Self {
        let columns = width.div_ceil(Self::TILE).max(1);
        Self {
            width,
            height,
            columns,
            squares: vec![Square::default(); columns * height.div_ceil(Self::TILE)],
        }
    }

    /// Counts the pixel at (`x`, `y`) as failing; once per pixel.
    ///
    /// # Panics
    /// Panics if the pixel lies outside the comparison.
    pub(crate) fn add(&mut self, x: usize, y: usize) {
        assert!(
            x < self.width && y < self.height,
            "the pixel ({x}, {y}) lies outside {}x{}",
            self.width,
            self.height
        );
        #[expect(
            clippy::cast_possible_truncation,
            reason = "an offset inside a square is below TILE"
        )]
        let (left, top) = ((x % Self::TILE) as u8, (y % Self::TILE) as u8);
        let square = &mut self.squares[(y / Self::TILE) * self.columns + x / Self::TILE];
        *square = if square.pixels == 0 {
            Square {
                pixels: 1,
                x0: left,
                y0: top,
                x1: left,
                y1: top,
            }
        } else {
            Square {
                pixels: square.pixels.saturating_add(1),
                x0: square.x0.min(left),
                y0: square.y0.min(top),
                x1: square.x1.max(left),
                y1: square.y1.max(top),
            }
        };
    }

    /// The clusters of the failing pixels counted so far.
    pub(crate) fn clusters(mut self) -> Clusters {
        let columns = self.columns;
        let rows = self.squares.len() / columns;
        let mut clusters = Clusters::default();
        let mut pending: Vec<usize> = Vec::new();
        for start in 0..self.squares.len() {
            let Some(mut gathered) = self.take(start, None) else {
                continue;
            };
            pending.push(start);
            while let Some(index) = pending.pop() {
                let (column, row) = (index % columns, index / columns);
                for near_row in row.saturating_sub(1)..=(row + 1).min(rows - 1) {
                    for near_column in column.saturating_sub(1)..=(column + 1).min(columns - 1) {
                        let near = near_row * columns + near_column;
                        if let Some(grown) = self.take(near, Some(gathered)) {
                            gathered = grown;
                            pending.push(near);
                        }
                    }
                }
            }
            clusters.count += 1;
            let cluster = gathered.cluster();
            // Kept sorted: after the listed ones that are not smaller.
            let at = clusters
                .largest
                .partition_point(|listed| listed.pixels >= cluster.pixels);
            if at < MAX_LISTED {
                clusters.largest.truncate(MAX_LISTED - 1);
                clusters.largest.insert(at, cluster);
            }
        }
        clusters
    }

    /// Empties the square at `index` into `gathered` (a new cluster without one); `None` for a
    /// square without failing pixels, so a square is taken once.
    fn take(&mut self, index: usize, gathered: Option<Gathered>) -> Option<Gathered> {
        let square = std::mem::take(&mut self.squares[index]);
        if square.pixels == 0 {
            return None;
        }
        let left = (index % self.columns) * Self::TILE;
        let top = (index / self.columns) * Self::TILE;
        let own = Gathered {
            x0: left + usize::from(square.x0),
            y0: top + usize::from(square.y0),
            x1: left + usize::from(square.x1),
            y1: top + usize::from(square.y1),
            pixels: u64::from(square.pixels),
        };
        Some(gathered.map_or(own, |gathered| Gathered {
            x0: gathered.x0.min(own.x0),
            y0: gathered.y0.min(own.y0),
            x1: gathered.x1.max(own.x1),
            y1: gathered.y1.max(own.y1),
            pixels: gathered.pixels + own.pixels,
        }))
    }
}

impl Gathered {
    fn cluster(self) -> Cluster {
        let to_u32 = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
        Cluster {
            rect: Region {
                x: to_u32(self.x0),
                y: to_u32(self.y0),
                width: to_u32(self.x1 - self.x0 + 1),
                height: to_u32(self.y1 - self.y0 + 1),
            },
            pixels: self.pixels,
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::pedantic,
    clippy::nursery,
    reason = "test code: panics are assertions, and pedantic/nursery style lints are not enforced in tests"
)]
mod tests {
    use super::*;

    fn clusters(width: usize, height: usize, failing: &[(usize, usize)]) -> Clusters {
        let mut grid = Grid::new(width, height);
        for &(x, y) in failing {
            grid.add(x, y);
        }
        grid.clusters()
    }

    fn cluster(x: u32, y: u32, width: u32, height: u32, pixels: u64) -> Cluster {
        Cluster {
            rect: Region {
                x,
                y,
                width,
                height,
            },
            pixels,
        }
    }

    #[test]
    fn test_no_failing_pixel_is_no_cluster() {
        assert_eq!(clusters(64, 64, &[]), Clusters::default());
        // Images without pixels have no squares to scan.
        assert_eq!(clusters(0, 0, &[]), Clusters::default());
        assert_eq!(clusters(0, 9, &[]), Clusters::default());
        assert_eq!(clusters(9, 0, &[]), Clusters::default());
    }

    /// A cluster has the exact bounds and number of its pixels, not those of its squares.
    #[test]
    fn test_a_cluster_has_the_bounds_of_its_pixels() {
        assert_eq!(
            clusters(64, 64, &[(19, 33), (21, 38), (20, 35)]),
            Clusters {
                count: 1,
                largest: vec![cluster(19, 33, 3, 6, 3)],
            }
        );
    }

    /// Pixels of squares that touch, also by a corner, are one cluster: the glyphs of a word.
    /// An empty square between them keeps them apart.
    #[test]
    fn test_touching_squares_are_one_cluster() {
        // Squares (0, 0) and (1, 1) touch by a corner; (3, 1) is one empty square away.
        assert_eq!(
            clusters(64, 64, &[(7, 7), (8, 8), (24, 8)]),
            Clusters {
                count: 2,
                largest: vec![cluster(7, 7, 2, 2, 2), cluster(24, 8, 1, 1, 1)],
            }
        );
        // Far pixels are one cluster when failing pixels between them connect their squares.
        let line: Vec<_> = (0..40).map(|x| (x, 3)).collect();
        assert_eq!(
            clusters(64, 64, &line),
            Clusters {
                count: 1,
                largest: vec![cluster(0, 3, 40, 1, 40)],
            }
        );
    }

    /// The last row and column of squares may be cut by the image.
    #[test]
    fn test_pixels_at_the_edges_of_an_image() {
        assert_eq!(
            clusters(10, 9, &[(9, 8), (0, 0)]),
            Clusters {
                count: 1,
                largest: vec![cluster(0, 0, 10, 9, 2)],
            }
        );
        assert_eq!(
            clusters(1, 1, &[(0, 0)]),
            Clusters {
                count: 1,
                largest: vec![cluster(0, 0, 1, 1, 1)],
            }
        );
    }

    /// Every cluster is counted; the largest are listed, the largest first, equal ones in
    /// reading order.
    #[test]
    fn test_the_largest_clusters_are_listed_in_order() {
        // 12 clusters on a diagonal, two squares apart: cluster `i` has `i % 4 + 1` pixels.
        let failing: Vec<_> = (0..12usize)
            .flat_map(|i| (0..=i % 4).map(move |pixel| (i * 16 + pixel, i * 16)))
            .collect();
        let found = clusters(192, 192, &failing);
        assert_eq!(found.count, 12);
        assert_eq!(
            found
                .largest
                .iter()
                .map(|cluster| (cluster.rect.x / 16, cluster.pixels))
                .collect::<Vec<_>>(),
            [
                (3, 4),
                (7, 4),
                (11, 4),
                (2, 3),
                (6, 3),
                (10, 3),
                (1, 2),
                (5, 2)
            ]
        );
    }

    /// Clusters of equal size are listed by their first square, not by their first pixel.
    #[test]
    fn test_equal_clusters_are_in_the_order_of_their_squares() {
        // (16, 0) is above (7, 7), but its square comes second.
        assert_eq!(
            clusters(64, 64, &[(16, 0), (7, 7)]),
            Clusters {
                count: 2,
                largest: vec![cluster(7, 7, 1, 1, 1), cluster(16, 0, 1, 1, 1)],
            }
        );
    }

    /// A cluster has more pixels than one square can count.
    #[test]
    fn test_full_squares_add_up() {
        let failing: Vec<_> = (0..48).flat_map(|x| (0..8).map(move |y| (x, y))).collect();
        assert_eq!(
            clusters(64, 64, &failing),
            Clusters {
                count: 1,
                largest: vec![cluster(0, 0, 48, 8, 384)],
            }
        );
    }

    /// Pixels apart by the side of a square on both axes always share a cluster; by two sides on
    /// one axis never, and in between by where they lie on the grid.
    #[test]
    fn test_distances_that_share_a_cluster() {
        let tile = TILE as usize;
        for (x, y) in (0..tile).flat_map(|x| (0..tile).map(move |y| (x, y))) {
            let count = |dx, dy| clusters(64, 64, &[(x, y), (x + dx, y + dy)]).count;
            assert_eq!(count(tile, tile), 1, "({x}, {y})");
            assert_eq!(count(2 * tile, 0), 2, "({x}, {y})");
            assert_eq!(count(0, 2 * tile), 2, "({x}, {y})");
        }
        assert_eq!(clusters(64, 64, &[(0, 0), (15, 15)]).count, 1);
        assert_eq!(clusters(64, 64, &[(7, 7), (16, 16)]).count, 2);
    }

    /// A pixel beside the image is refused, also where the last square reaches beyond it or the
    /// next row of squares begins.
    #[test]
    fn test_pixels_outside_the_image_are_refused() {
        for (x, y) in [(10, 0), (15, 0), (16, 0), (0, 9), (0, 15), (0, 16)] {
            let added = std::panic::catch_unwind(|| Grid::new(10, 9).add(x, y));
            assert!(added.is_err(), "({x}, {y})");
        }
    }

    /// The grid finds what a flood fill over squares finds, on generated frames.
    #[test]
    fn test_clusters_match_a_reference_on_generated_frames() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for frame in 0..200 {
            let (width, height) = (1 + (next() % 70) as usize, 1 + (next() % 70) as usize);
            let density = 1 + next() % 40;
            let mut failing = Vec::new();
            for y in 0..height {
                for x in 0..width {
                    if next() % 400 < density {
                        failing.push((x, y));
                    }
                }
            }
            let found = clusters(width, height, &failing);
            let (count, mut all) = reference(width, height, &failing);
            all.sort_by_key(|cluster| std::cmp::Reverse(cluster.pixels));
            all.truncate(MAX_LISTED);
            assert_eq!(found.count, count, "frame {frame}");
            assert_eq!(found.largest, all, "frame {frame}");
            assert_eq!(
                found.count == 0,
                failing.is_empty(),
                "frame {frame}: pixels without a cluster"
            );
        }
    }

    /// Clusters by labels merged until nothing changes, in the order of their first square.
    fn reference(width: usize, height: usize, failing: &[(usize, usize)]) -> (u64, Vec<Cluster>) {
        let tile = TILE as usize;
        let (columns, rows) = (width.div_ceil(tile), height.div_ceil(tile));
        let mut label: Vec<Option<usize>> = vec![None; columns * rows];
        for &(x, y) in failing {
            let index = (y / tile) * columns + x / tile;
            label[index] = Some(index);
        }
        let mut changed = true;
        while changed {
            changed = false;
            for index in 0..label.len() {
                if label[index].is_none() {
                    continue;
                }
                let (column, row) = (index % columns, index / columns);
                for near_row in row.saturating_sub(1)..=(row + 1).min(rows - 1) {
                    for near_column in column.saturating_sub(1)..=(column + 1).min(columns - 1) {
                        if let Some(other) = label[near_row * columns + near_column]
                            && other < label[index].unwrap()
                        {
                            label[index] = Some(other);
                            changed = true;
                        }
                    }
                }
            }
        }
        let mut firsts: Vec<usize> = label.iter().flatten().copied().collect();
        firsts.sort_unstable();
        firsts.dedup();
        let found = firsts
            .iter()
            .map(|&first| {
                let own: Vec<_> = failing
                    .iter()
                    .filter(|&&(x, y)| label[(y / tile) * columns + x / tile] == Some(first))
                    .collect();
                let x0 = own.iter().map(|p| p.0).min().unwrap();
                let y0 = own.iter().map(|p| p.1).min().unwrap();
                let x1 = own.iter().map(|p| p.0).max().unwrap();
                let y1 = own.iter().map(|p| p.1).max().unwrap();
                cluster(
                    x0 as u32,
                    y0 as u32,
                    (x1 - x0 + 1) as u32,
                    (y1 - y0 + 1) as u32,
                    own.len() as u64,
                )
            })
            .collect();
        (firsts.len() as u64, found)
    }
}
