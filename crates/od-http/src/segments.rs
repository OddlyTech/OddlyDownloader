//! Segment bookkeeping for IDM-style dynamic segmentation.
//!
//! The file is covered by contiguous segments. Each segment is downloaded by at
//! most one connection. When a connection becomes free it takes an unassigned
//! segment, or splits the segment with the most bytes left: the new connection
//! downloads the upper half while the current owner's end is moved down.

use serde::{Deserialize, Serialize};

/// Split points are rounded up to this alignment so writes stay page friendly.
pub const SPLIT_ALIGN: u64 = 64 * 1024;

/// A half-open byte range `[start, end)` of which `[start, done)` is on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub start: u64,
    /// Next byte to be written; everything before it is complete.
    pub done: u64,
    pub end: u64,
}

impl Segment {
    pub fn remaining(&self) -> u64 {
        self.end - self.done
    }

    pub fn is_complete(&self) -> bool {
        self.done >= self.end
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    segment: Segment,
    assigned: bool,
    /// Bytes received by the owning connection, flushed or not. Splits are
    /// placed after this so a connection never loses data it already holds.
    received: u64,
}

impl Slot {
    fn new(segment: Segment, assigned: bool) -> Self {
        Self {
            segment,
            assigned,
            received: segment.done,
        }
    }

    fn splittable(&self) -> u64 {
        self.segment
            .end
            .saturating_sub(self.received.max(self.segment.done))
    }
}

/// All segments of one download plus their assignment state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentPlan {
    total: u64,
    slots: Vec<Slot>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("resume segments do not cover the resource exactly")]
pub struct InvalidSegments;

impl SegmentPlan {
    /// One segment covering the whole file, initially owned by the first
    /// connection (the one that probed the server).
    pub fn new_assigned(total: u64) -> Self {
        Self {
            total,
            slots: vec![Slot::new(
                Segment {
                    start: 0,
                    done: 0,
                    end: total,
                },
                true,
            )],
        }
    }

    /// Restores persisted segments; none of them is assigned yet.
    pub fn from_segments(total: u64, mut segments: Vec<Segment>) -> Result<Self, InvalidSegments> {
        if segments.is_empty() || segments.len() > 16_384 {
            return Err(InvalidSegments);
        }
        segments.sort_by_key(|segment| segment.start);
        let mut end = 0;
        for segment in &segments {
            if segment.start != end
                || segment.done < segment.start
                || segment.done > segment.end
                || segment.end > total
                || (segment.start == segment.end && total != 0)
            {
                return Err(InvalidSegments);
            }
            end = segment.end;
        }
        if end != total {
            return Err(InvalidSegments);
        }
        Ok(Self {
            total,
            slots: segments
                .into_iter()
                .map(|segment| Slot::new(segment, false))
                .collect(),
        })
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn segments(&self) -> Vec<Segment> {
        self.slots.iter().map(|slot| slot.segment).collect()
    }

    pub fn segment(&self, index: usize) -> Segment {
        self.slots[index].segment
    }

    pub fn completed_bytes(&self) -> u64 {
        self.slots
            .iter()
            .map(|slot| slot.segment.done - slot.segment.start)
            .sum()
    }

    pub fn is_complete(&self) -> bool {
        self.slots.iter().all(|slot| slot.segment.is_complete())
    }

    /// Hands out work to a free connection, or `None` when nothing is left
    /// that is worth a new connection.
    ///
    /// Unassigned unfinished segments are handed out first (lowest offset
    /// first). Otherwise the assigned segment with the most bytes left is
    /// split, provided both halves would be at least `min_split` bytes.
    pub fn acquire(&mut self, min_split: u64) -> Option<usize> {
        if let Some(index) = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| !slot.assigned && !slot.segment.is_complete())
            .min_by_key(|(_, slot)| slot.segment.done)
            .map(|(index, _)| index)
        {
            self.slots[index].assigned = true;
            return Some(index);
        }

        let (index, largest) = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.assigned)
            .max_by_key(|(_, slot)| slot.splittable())
            .map(|(index, slot)| (index, *slot))?;
        let min_split = min_split.max(1);
        let remaining = largest.splittable();
        if remaining < min_split.saturating_mul(2) {
            return None;
        }
        let from = largest.received.max(largest.segment.done);
        let end = largest.segment.end;
        let mid = (from + remaining / 2)
            .div_ceil(SPLIT_ALIGN)
            .checked_mul(SPLIT_ALIGN)?;
        if mid <= from || mid >= end || end - mid < min_split {
            return None;
        }
        self.slots[index].segment.end = mid;
        self.slots.push(Slot::new(
            Segment {
                start: mid,
                done: mid,
                end,
            },
            true,
        ));
        Some(self.slots.len() - 1)
    }

    /// Accounts for a chunk of `len` bytes that arrived for segment `index`
    /// at `position`, and returns how many of them still belong to it (the
    /// segment may have been split meanwhile) together with its current end.
    pub fn record_received(&mut self, index: usize, position: u64, len: u64) -> (u64, u64) {
        let slot = &mut self.slots[index];
        let usable = len.min(slot.segment.end.saturating_sub(position));
        slot.received = slot.received.max(position + usable);
        (usable, slot.segment.end)
    }

    /// Records bytes written for segment `index`.
    pub fn record_written(&mut self, index: usize, done: u64) {
        let slot = &mut self.slots[index];
        debug_assert!(done >= slot.segment.done && done <= slot.segment.end);
        slot.segment.done = done.min(slot.segment.end);
        slot.received = slot.received.max(slot.segment.done);
    }

    /// Current end of segment `index`.
    pub fn end_of(&self, index: usize) -> u64 {
        self.slots[index].segment.end
    }

    /// Returns a segment to the pool, e.g. after its connection failed.
    /// Bytes received but not written are dropped and fetched again.
    pub fn release(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        slot.assigned = false;
        slot.received = slot.segment.done;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Segments must tile `[0, total)` without gaps or overlaps.
    fn assert_tiles(plan: &SegmentPlan) {
        let mut segments = plan.segments();
        segments.sort_by_key(|segment| segment.start);
        let mut cursor = 0;
        for segment in &segments {
            assert_eq!(segment.start, cursor, "gap or overlap at {cursor}");
            assert!(segment.start <= segment.done && segment.done <= segment.end);
            cursor = segment.end;
        }
        assert_eq!(cursor, plan.total());
    }

    #[test]
    fn splits_the_largest_remaining_segment_in_aligned_halves() {
        let mib = 1024 * 1024;
        let mut plan = SegmentPlan::new_assigned(64 * mib);
        let second = plan.acquire(mib).unwrap();
        assert_eq!(plan.segment(0).end, 32 * mib);
        assert_eq!(
            plan.segment(second),
            Segment {
                start: 32 * mib,
                done: 32 * mib,
                end: 64 * mib
            }
        );
        // Progress on the first segment makes the second one the largest.
        plan.record_written(0, 20 * mib);
        let third = plan.acquire(mib).unwrap();
        assert_eq!(plan.segment(third).start, 48 * mib);
        assert_tiles(&plan);
        assert!(plan.segment(third).start.is_multiple_of(SPLIT_ALIGN));
    }

    #[test]
    fn stops_splitting_below_twice_the_minimum() {
        let mut plan = SegmentPlan::new_assigned(3 * 1024 * 1024);
        assert!(plan.acquire(1024 * 1024).is_some());
        assert!(plan.acquire(1024 * 1024).is_none());
        assert_tiles(&plan);
    }

    #[test]
    fn released_segments_are_reused_before_splitting() {
        let mut plan = SegmentPlan::new_assigned(100 * 1024 * 1024);
        let second = plan.acquire(1024 * 1024).unwrap();
        plan.record_written(second, plan.segment(second).start + 4096);
        plan.release(second);
        assert_eq!(plan.acquire(1024 * 1024), Some(second));
    }

    #[test]
    fn splits_never_cut_into_received_but_unwritten_bytes() {
        let mib = 1024 * 1024;
        let mut plan = SegmentPlan::new_assigned(8 * mib);
        // The owner holds 5 MiB in memory but has written nothing yet.
        let (usable, _) = plan.record_received(0, 0, 5 * mib);
        assert_eq!(usable, 5 * mib);
        let second = plan.acquire(mib).unwrap();
        assert!(plan.segment(second).start >= 5 * mib);
        // A chunk crossing the new end is cut at it.
        let (usable, end) = plan.record_received(0, 5 * mib, 4 * mib);
        assert_eq!(end, plan.segment(second).start);
        assert_eq!(usable, end - 5 * mib);
    }

    #[test]
    fn many_splits_with_random_progress_keep_the_tiling_valid() {
        let total = 1_000_003_u64;
        let mut plan = SegmentPlan::new_assigned(total);
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut owned = vec![0_usize];
        for _ in 0..500 {
            if let Some(index) = plan.acquire(4096) {
                owned.push(index);
            }
            let index = owned[(next() % owned.len() as u64) as usize];
            let segment = plan.segment(index);
            if !segment.is_complete() {
                let step = (next() % 50_000).min(segment.remaining());
                plan.record_written(index, segment.done + step);
            }
            assert_tiles(&plan);
        }
    }

    #[test]
    fn restored_plans_hand_out_lowest_offsets_first() {
        let plan_segments = vec![
            Segment {
                start: 0,
                done: 10,
                end: 100,
            },
            Segment {
                start: 100,
                done: 150,
                end: 200,
            },
        ];
        let mut plan = SegmentPlan::from_segments(200, plan_segments).unwrap();
        assert_eq!(plan.acquire(1), Some(0));
        assert_eq!(plan.acquire(1), Some(1));
        assert_eq!(plan.completed_bytes(), 10 + 50);
    }

    #[test]
    fn rejects_corrupt_resume_tables() {
        for segments in [
            vec![],
            vec![Segment {
                start: 1,
                done: 1,
                end: 100,
            }],
            vec![Segment {
                start: 0,
                done: 101,
                end: 100,
            }],
            vec![Segment {
                start: 0,
                done: 0,
                end: 99,
            }],
            vec![Segment {
                start: 0,
                done: 0,
                end: 101,
            }],
            vec![
                Segment {
                    start: 0,
                    done: 0,
                    end: 60,
                },
                Segment {
                    start: 50,
                    done: 50,
                    end: 100,
                },
            ],
        ] {
            assert_eq!(
                SegmentPlan::from_segments(100, segments),
                Err(InvalidSegments)
            );
        }
    }

    #[test]
    fn very_large_ranges_do_not_overflow_alignment() {
        let mut plan = SegmentPlan::new_assigned(u64::MAX);
        plan.record_received(0, 0, u64::MAX - 10);
        assert_eq!(plan.acquire(1), None);
    }
}
