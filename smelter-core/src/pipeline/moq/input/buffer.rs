use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

use tracing::trace;

use crate::{
    pipeline::utils::{input_sync::InputSyncItem, live_sync::LiveSyncBuffer},
    stats::LiveSyncBufferStats,
};

use crate::prelude::*;

/// Shared between the track reader and the chunks of one group.
#[derive(Default)]
pub(super) struct GroupInfo {
    /// Frame count, set once the end of the group is received.
    len: OnceLock<u32>,
}

impl GroupInfo {
    pub fn finalize_group_len(&self, len: u32) {
        _ = self.len.set(len);
    }
}

impl std::fmt::Debug for GroupInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GroupInfo").field("len", &self.len).finish()
    }
}

/// Frame of a moq track with its position in the track.
#[derive(Debug)]
pub(super) struct MoqChunk {
    pub chunk: EncodedInputChunk,
    pub group: u64,
    /// Index of the frame within the group.
    pub index: u32,
    pub group_info: Arc<GroupInfo>,
}

impl InputSyncItem for MoqChunk {
    fn pts(&self) -> Timestamp {
        self.chunk.pts()
    }

    fn size(&self) -> usize {
        self.chunk.size()
    }

    fn apply_anchor(&mut self, anchor: TimestampOffset) {
        self.chunk.apply_anchor(anchor);
    }

    fn mark_decode_only(&mut self) {
        self.chunk.mark_decode_only();
    }
}

/// Orders frames by group and index. Frames of a group arrive in order, so the only gaps are a
/// group that is still being delivered and a group that has not arrived at all. `try_read` holds
/// the next group back behind both; `read` gives up on the missing frames.
#[derive(Default)]
pub(super) struct MoqJitterBuffer {
    chunks: BTreeMap<(u64, u32), MoqChunk>,
    last_released: Option<Position>,
}

struct Position {
    group: u64,
    index: u32,
    group_info: Arc<GroupInfo>,
}

impl Position {
    /// Whether `chunk` comes right after this frame: the next frame of the same group, or the
    /// first frame of the next group when this group is known to end here.
    fn is_followed_by(&self, chunk: &MoqChunk) -> bool {
        let same_group = chunk.group == self.group && chunk.index == self.index + 1;
        let next_group = chunk.group == self.group + 1
            && chunk.index == 0
            && self.group_info.len.get() == Some(&(self.index + 1));
        same_group || next_group
    }
}

impl MoqJitterBuffer {
    fn next_is_continuation(&self) -> bool {
        match (&self.last_released, self.chunks.values().next()) {
            (Some(last), Some(chunk)) => last.is_followed_by(chunk),
            (None, Some(_)) => true,
            (_, None) => false,
        }
    }

    fn pop_first(&mut self) -> Option<MoqChunk> {
        let (_, chunk) = self.chunks.pop_first()?;
        self.last_released = Some(Position {
            group: chunk.group,
            index: chunk.index,
            group_info: chunk.group_info.clone(),
        });
        Some(chunk)
    }
}

impl LiveSyncBuffer for MoqJitterBuffer {
    type Chunk = MoqChunk;

    fn write(&mut self, chunk: MoqChunk) {
        let position = (chunk.group, chunk.index);
        let is_late = self
            .last_released
            .as_ref()
            .is_some_and(|last| position <= (last.group, last.index));
        if is_late {
            trace!(?position, "Dropping late moq chunk");
            return;
        }
        self.chunks.insert(position, chunk);
    }

    fn read(&mut self) -> Option<MoqChunk> {
        self.pop_first()
    }

    fn try_read(&mut self) -> Option<MoqChunk> {
        match self.next_is_continuation() {
            true => self.pop_first(),
            false => None,
        }
    }

    fn peek_next_pts(&self) -> Option<Timestamp> {
        self.chunks.values().next().map(|chunk| chunk.pts())
    }

    fn stats(&self) -> LiveSyncBufferStats {
        let min = self.chunks.values().map(|chunk| chunk.pts()).min();
        let max = self.chunks.values().map(|chunk| chunk.pts()).max();
        LiveSyncBufferStats::Jitter {
            duration: match (min, max) {
                (Some(min), Some(max)) => max - min,
                _ => Timestamp::ZERO,
            },
            waiting_for_gap: !self.chunks.is_empty() && !self.next_is_continuation(),
        }
    }
}

/// Resolves the buffer options into concrete `(min, desired, soft_max, hard_max)` values.
///
/// The provided `max` is the soft one: above it the buffer converges back on `desired`. The hard
/// one leaves more headroom above it for content that needs `min`: the same distance again plus
/// a second, so stretching up to it is more aggressive than squashing back from above `max`.
pub(super) fn resolve_buffer_options(
    options: LiveInputBufferOptions,
) -> (Duration, Duration, Duration, Duration) {
    // minimal delta between bounds
    const D: Duration = Duration::from_millis(100);
    const DEFAULT: Duration = Duration::from_secs(2);

    // provided values below the floors are raised instead of rejected
    let options = LiveInputBufferOptions {
        min: options.min.map(|min| Duration::max(min, D)),
        desired: options.desired.map(|desired| Duration::max(desired, D * 2)),
        max: options.max.map(|max| Duration::max(max, D * 3)),
    };

    let desired = match options.desired {
        Some(desired) => desired,
        None => match (options.min, options.max) {
            (Some(min), Some(max)) => (min + max) / 2,
            (Some(min), None) => Duration::max(min + D, DEFAULT),
            (None, Some(max)) => Duration::min(max.saturating_sub(D), DEFAULT),
            (None, None) => DEFAULT,
        },
    };
    // provided values are respected, with small guardrail margins to stop oscillation
    let max = Duration::max(options.max.unwrap_or(desired * 2), desired + D);
    let min = Duration::clamp(options.min.unwrap_or(desired / 2), D, desired - D);
    let hard_max = max + (max - desired) + Duration::from_secs(1);
    (min, desired, max, hard_max)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn resolve(
        min: Option<u64>,
        desired: Option<u64>,
        max: Option<u64>,
    ) -> (Duration, Duration, Duration, Duration) {
        resolve_buffer_options(LiveInputBufferOptions {
            desired: desired.map(ms),
            min: min.map(ms),
            max: max.map(ms),
        })
    }

    #[test]
    fn defaults() {
        assert_eq!(
            resolve(None, None, None),
            (ms(1000), ms(2000), ms(4000), ms(7000))
        );
    }

    #[test]
    fn desired_only() {
        assert_eq!(
            resolve(None, Some(4000), None),
            (ms(2000), ms(4000), ms(8000), ms(13000))
        );
        assert_eq!(
            resolve(None, Some(500), None),
            (ms(250), ms(500), ms(1000), ms(2500))
        );
    }

    #[test]
    fn min_only() {
        // desired follows a larger min
        assert_eq!(
            resolve(Some(5000), None, None),
            (ms(5000), ms(5100), ms(10200), ms(16300))
        );
        assert_eq!(
            resolve(Some(500), None, None),
            (ms(500), ms(2000), ms(4000), ms(7000))
        );
    }

    #[test]
    fn max_only() {
        // desired follows a smaller max
        assert_eq!(
            resolve(None, None, Some(1000)),
            (ms(450), ms(900), ms(1000), ms(2100))
        );
        assert_eq!(
            resolve(None, None, Some(20000)),
            (ms(1000), ms(2000), ms(20000), ms(39000))
        );
    }

    #[test]
    fn min_and_max() {
        assert_eq!(
            resolve(Some(1000), None, Some(3000)),
            (ms(1000), ms(2000), ms(3000), ms(5000))
        );
        assert_eq!(
            resolve(Some(4000), None, Some(20000)),
            (ms(4000), ms(12000), ms(20000), ms(29000))
        );
    }

    #[test]
    fn all_provided() {
        assert_eq!(
            resolve(Some(1000), Some(4000), Some(20000)),
            (ms(1000), ms(4000), ms(20000), ms(37000))
        );
        // a tight band is respected as provided
        assert_eq!(
            resolve(Some(3500), Some(4000), Some(4500)),
            (ms(3500), ms(4000), ms(4500), ms(6000))
        );
    }

    #[test]
    fn degenerate_bands() {
        // min == desired == max keeps only the 100ms guardrail margins
        assert_eq!(
            resolve(Some(2000), Some(2000), Some(2000)),
            (ms(1900), ms(2000), ms(2100), ms(3200))
        );
        assert_eq!(
            resolve(Some(500), Some(500), Some(500)),
            (ms(400), ms(500), ms(600), ms(1700))
        );
        // min == max without desired
        assert_eq!(
            resolve(Some(3000), None, Some(3000)),
            (ms(2900), ms(3000), ms(3100), ms(4200))
        );
        // band narrower than the 100ms margin
        assert_eq!(
            resolve(Some(550), Some(600), Some(700)),
            (ms(500), ms(600), ms(700), ms(1800))
        );
    }

    #[test]
    fn values_below_floors_are_raised() {
        // min >= D, desired >= 2D, max >= 3D (reachable only when bypassing
        // the API validation of >= 500ms)
        assert_eq!(
            resolve(Some(0), Some(2), Some(4)),
            (ms(100), ms(200), ms(300), ms(1400))
        );
        assert_eq!(
            resolve(None, Some(100), None),
            (ms(100), ms(200), ms(400), ms(1600))
        );
        assert_eq!(
            resolve(Some(50), Some(4000), None),
            (ms(100), ms(4000), ms(8000), ms(13000))
        );
        assert_eq!(
            resolve(None, None, Some(100)),
            (ms(100), ms(200), ms(300), ms(1400))
        );
    }
}
