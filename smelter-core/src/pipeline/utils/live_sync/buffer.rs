use std::collections::VecDeque;
use std::time::Duration;

use crate::{
    pipeline::utils::input_sync::InputSyncItem, stats::LiveSyncBufferStats,
    utils::live_sync::edge_estimator::EdgeEstimate,
};

use crate::prelude::*;

/// Buffer measured from the freshest delivered content (the upper bound).
#[derive(Debug, Copy, Clone)]
pub(crate) enum BufferingStrategy {
    /// The slowest content (lower bound) gets at least `min`. The buffer can never be smaller
    /// than the delivery spread (upper minus lower bound, i.e. jitter or the size of a batch), so
    /// if `desired` or `max` do not leave room for it above `min` they are raised to fit (see
    /// [`BufferingStrategy::band`]).
    PriorityLowerBound {
        min: Duration, // compare to lower bound
        max: Duration, // compare to upper bound
        desired: Duration,
    },
    /// The freshest content (upper bound) gets more than `soft_max` only as far as the slowest
    /// content (lower bound) needs it to get `min`, and never more than `hard_max`; content
    /// lagging further behind is late.
    PriorityUpperBound {
        min: Duration, // compare to lower bound
        desired: Duration,
        /// Retarget when the buffer goes over it, unless `min` needs more.
        soft_max: Duration, // compare to upper bound
        /// Never exceeded, even when `min` is not met.
        hard_max: Duration, // compare to upper bound
    },
}

impl BufferingStrategy {
    pub fn desired_buffer(&self) -> Duration {
        match *self {
            BufferingStrategy::PriorityLowerBound { desired, .. }
            | BufferingStrategy::PriorityUpperBound { desired, .. } => desired,
        }
    }

    /// This strategy with `desired` raised so that `min` is still left right before the next
    /// segment arrives. The hard bound wins: `max` is raised to fit it, or it is capped at
    /// `hard_max` (`soft_max` is raised to fit it).
    fn with_segment(mut self, segment: Option<Duration>) -> Self {
        let Some(segment) = segment else {
            return self;
        };
        match &mut self {
            BufferingStrategy::PriorityLowerBound { min, max, desired } => {
                *desired = Duration::max(*desired, *min + segment);
                *max = Duration::max(*max, *desired);
            }
            BufferingStrategy::PriorityUpperBound {
                min,
                desired,
                soft_max,
                hard_max,
            } => {
                *desired = Duration::min(Duration::max(*desired, *min + segment), *hard_max);
                *soft_max = Duration::max(*soft_max, *desired);
            }
        }
        self
    }

    pub fn max_shift(
        &self,
        current: TimestampOffset,
        target: TimestampOffset,
        input_step: Timestamp,
    ) -> Timestamp {
        if current == target {
            return Timestamp::ZERO;
        }

        let desired = self.desired_buffer();
        let ratio = (current - target).abs_duration().as_secs_f64() / desired.as_secs_f64();

        if current > target {
            // shrinking buffer

            // min 1% shrink
            // max 3% shrink, but it can only happen if distance is 3x of desired buffer
            let rate = 0.01 + (0.02 * f64::clamp(ratio / 3.0, 0.0, 1.0));
            input_step.mul_f64(rate)
        } else {
            // increasing buffer

            // max 4% increase, but it can only happen if distance is desired, so buffer is 0
            // min 1% increase to avoid too slow convergence
            let rate = 0.01 + (0.03 * f64::clamp(ratio, 0.0, 1.0));

            input_step.mul_f64(rate)
        }
    }

    /// Anchors this strategy accepts for `estimation`, and the one it aims for.
    ///
    /// The slowest content (lower bound) gets at least `min`, the freshest (upper bound) at most
    /// the max and ideally `desired`. When the delivery spread does not fit, the hard bound wins.
    /// Adjusted to the segment size of the estimate (see [`with_segment`](Self::with_segment)).
    pub(super) fn band(&self, estimation: &EdgeEstimate, now_pts: Timestamp) -> Band {
        let (lower_bound, upper_bound) = (estimation.lower_bound, estimation.upper_bound);
        let strategy = self.with_segment(estimation.segment);

        // bigger anchor/offset also represent bigger buffer or mapped pts, so you can think
        // about clamping anchor/offset as clamping output pts or buffer ranges
        let (lower, upper, target) = match strategy {
            BufferingStrategy::PriorityLowerBound { min, max, desired } => {
                let map_lower_to_min = Timestamp::offset(lower_bound.pts, now_pts + min);
                let map_upper_to_max = Timestamp::offset(upper_bound.pts, now_pts + max);
                let map_upper_to_desired = Timestamp::offset(upper_bound.pts, now_pts + desired);
                (
                    map_lower_to_min,
                    TimestampOffset::max(map_upper_to_max, map_lower_to_min),
                    TimestampOffset::max(map_upper_to_desired, map_lower_to_min),
                )
            }
            BufferingStrategy::PriorityUpperBound {
                min,
                desired,
                soft_max,
                hard_max,
            } => {
                let map_lower_to_min = Timestamp::offset(lower_bound.pts, now_pts + min);
                let map_upper_to_soft_max = Timestamp::offset(upper_bound.pts, now_pts + soft_max);
                let map_upper_to_hard_max = Timestamp::offset(upper_bound.pts, now_pts + hard_max);
                let map_upper_to_desired = Timestamp::offset(upper_bound.pts, now_pts + desired);
                (
                    TimestampOffset::min(map_lower_to_min, map_upper_to_hard_max),
                    // Use soft limit as long as it does not conflict with lower_bound min. If it
                    // conflicts then use what min needs, up to the hard limit. We can't just use
                    // hard limit because it will block re-target from triggering.
                    TimestampOffset::max(
                        map_upper_to_soft_max,
                        TimestampOffset::min(map_lower_to_min, map_upper_to_hard_max),
                    ),
                    TimestampOffset::min(
                        TimestampOffset::max(map_upper_to_desired, map_lower_to_min),
                        map_upper_to_hard_max,
                    ),
                )
            }
        };
        Band {
            lower: lower_bound.stable.then_some(lower),
            upper,
            target,
        }
    }
}

/// Range of anchors a [`BufferingStrategy`] accepts, and the anchor it aims for when the current
/// one falls outside of it. A larger anchor presents the same content later (more buffer).
#[derive(Debug, Clone, Copy)]
pub(super) struct Band {
    /// Smallest accepted anchor; `None` while the lower bound of the estimate is not stable (see
    /// [`PtsBound::stable`](super::edge_estimator::PtsBound::stable)), so it is not judged.
    pub lower: Option<TimestampOffset>,
    /// Largest accepted anchor.
    pub upper: TimestampOffset,
    pub target: TimestampOffset,
}

impl Band {
    pub fn contains(&self, anchor: TimestampOffset) -> bool {
        self.lower.is_none_or(|lower| anchor >= lower) && anchor <= self.upper
    }
}

/// Storage for the chunks a [`LiveSyncTrack`] holds between write and read.
/// Abstracts the buffering policy: a plain FIFO releases everything in write
/// order, while e.g. a jitter buffer can reorder out-of-order delivery and
/// hold items behind a gap that might still be filled.
///
/// Buffers are created from the type alone (`Default`); an input picks the
/// policy of its tracks by naming the buffer type.
///
/// [`LiveSyncTrack`]: super::LiveSyncTrack
pub(crate) trait LiveSyncBuffer: Default + Send + 'static {
    /// Element buffered by this buffer.
    type Chunk: InputSyncItem;

    /// Adds an item to the buffer.
    fn write(&mut self, item: Self::Chunk);

    /// Removes and returns the next item; `None` only when the buffer is
    /// empty. Implementations that hold items back (e.g. a jitter buffer
    /// waiting on a gap) give up on the missing data and return the next
    /// item they have.
    fn read(&mut self) -> Option<Self::Chunk>;

    /// Removes and returns the next item only when it is a direct
    /// continuation of the data read so far; `None` when the buffer is empty
    /// or the next item is behind a gap that might still be filled.
    fn try_read(&mut self) -> Option<Self::Chunk>;

    /// Pts of the item [`read`](Self::read) would produce; `None` only when
    /// the buffer is empty.
    fn peek_next_pts(&self) -> Option<Timestamp>;

    /// Snapshot of the buffered content for stats.
    fn stats(&self) -> LiveSyncBufferStats;
}

/// Plain FIFO buffer: items come out in write order and nothing is ever held
/// back, so [`read`](LiveSyncBuffer::read) and
/// [`try_read`](LiveSyncBuffer::try_read) behave the same.
pub(crate) struct FifoBuffer<T> {
    queue: VecDeque<T>,
}

impl<T> Default for FifoBuffer<T> {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
        }
    }
}

impl<T: InputSyncItem + Send + 'static> LiveSyncBuffer for FifoBuffer<T> {
    type Chunk = T;

    fn write(&mut self, item: T) {
        self.queue.push_back(item);
    }

    fn read(&mut self) -> Option<T> {
        self.queue.pop_front()
    }

    fn try_read(&mut self) -> Option<T> {
        self.read()
    }

    fn peek_next_pts(&self) -> Option<Timestamp> {
        self.queue.front().map(|chunk| chunk.pts())
    }

    fn stats(&self) -> LiveSyncBufferStats {
        let min = self.queue.iter().map(|chunk| chunk.pts()).min();
        let max = self.queue.iter().map(|chunk| chunk.pts()).max();
        LiveSyncBufferStats::Fifo {
            duration: match (min, max) {
                (Some(min), Some(max)) => max - min,
                _ => Timestamp::ZERO,
            },
        }
    }
}

pub(crate) type ChunkBuffer = FifoBuffer<EncodedInputChunk>;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::BufferingStrategy;
    use crate::{
        Timestamp, TimestampOffset,
        utils::live_sync::edge_estimator::{DeliveryStats, EdgeEstimate, PtsBound},
    };

    const NOW: Timestamp = Timestamp::from_secs(100);

    const STRATEGY: BufferingStrategy = BufferingStrategy::PriorityLowerBound {
        min: Duration::from_secs(1),
        desired: Duration::from_secs(2),
        max: Duration::from_secs(5),
    };

    /// Freshest content arrives right now, the slowest `lateness` behind it.
    fn estimate(lateness: Timestamp) -> EdgeEstimate {
        EdgeEstimate {
            upper_bound: PtsBound {
                pts: NOW,
                stable: true,
            },
            lower_bound: PtsBound {
                pts: NOW - lateness,
                stable: true,
            },
            recent_upper_bound_pts: Some(NOW),
            segment: None,
            delivery: DeliveryStats {
                last_pts: NOW,
                observed_for: Duration::from_secs(60),
                since_last_arrival: Duration::ZERO,
            },
        }
    }

    /// Buffer of the freshest content under `anchor`.
    fn buffer(anchor: TimestampOffset) -> Timestamp {
        anchor.to_output_pts(NOW) - NOW
    }

    #[test]
    fn lateness_goes_over_max() {
        // 6s late needs 7s of buffer, over `max`
        let band = STRATEGY.band(&estimate(Timestamp::from_secs(6)), NOW);
        assert_eq!(buffer(band.target), Timestamp::from_secs(7));
        assert_eq!(buffer(band.upper), Timestamp::from_secs(7));
    }

    #[test]
    fn lateness_within_max() {
        let band = STRATEGY.band(&estimate(Timestamp::from_secs(2)), NOW);
        assert_eq!(buffer(band.target), Timestamp::from_secs(3));
    }

    const HARD_UPPER: BufferingStrategy = BufferingStrategy::PriorityUpperBound {
        min: Duration::from_secs(1),
        desired: Duration::from_secs(2),
        soft_max: Duration::from_secs(4),
        hard_max: Duration::from_secs(5),
    };

    #[test]
    fn hard_upper_bound_caps_lateness_at_hard_max() {
        // 6s late would need 7s of buffer
        let band = HARD_UPPER.band(&estimate(Timestamp::from_secs(6)), NOW);
        assert_eq!(buffer(band.target), Timestamp::from_secs(5));
        assert_eq!(buffer(band.upper), Timestamp::from_secs(5));
        assert!(band.contains(band.target));
    }

    #[test]
    fn hard_upper_bound_lateness_over_soft_max() {
        // 3.5s late needs 4.5s of buffer, over `soft_max` but within `hard_max`
        let band = HARD_UPPER.band(&estimate(Timestamp::from_millis(3500)), NOW);
        assert_eq!(buffer(band.target), Timestamp::from_millis(4500));
        assert_eq!(buffer(band.upper), Timestamp::from_millis(4500));
    }

    #[test]
    fn hard_upper_bound_lateness_within_max() {
        let band = HARD_UPPER.band(&estimate(Timestamp::from_secs(2)), NOW);
        assert_eq!(buffer(band.target), Timestamp::from_secs(3));
        assert!(!band.contains(band.target - Timestamp::from_millis(100)));
    }
}
