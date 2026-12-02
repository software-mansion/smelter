use std::{
    cmp::Ordering,
    collections::VecDeque,
    time::{Duration, Instant},
};

use super::segment_estimator::SegmentEstimator;

use crate::prelude::*;

/// Width of one bucket; the granularity at which old observations expire.
const BUCKET: Duration = Duration::from_secs(2);

/// Offset window look-back for perfectly steady delivery; the estimated
/// segment size only grows it from here.
const MIN_LOOKBACK: Duration = Duration::from_secs(20);

/// Hard cap of the offset window look-back and of the retained history.
const MAX_LOOKBACK: Duration = Duration::from_secs(120);

/// The offset window covers at least this many segments, so batched delivery
/// (e.g. HLS segments) keeps several bursts in view.
const LOOKBACK_SEGMENTS: u32 = 4;

/// Look-back of the recent upper bound for perfectly steady delivery (see
/// [`EdgeEstimate::recent_upper_bound_pts`]). Short, so a slipped timeline is noticed within a
/// few seconds; it stays robust because the minimum only falls behind when every chunk in the
/// window is slow.
const RECENT_LOOKBACK: Duration = Duration::from_secs(2);

/// The recent look-back covers at least this many segments, so batched delivery keeps a whole
/// burst in view.
const RECENT_LOOKBACK_SEGMENTS: u32 = 2;

/// Look-back of the arrival gap maximum reported in [`DeliveryStats::max_arrival_gap`].
const GAP_LOOKBACK: Duration = Duration::from_secs(60);

/// Continuously estimates the live edge of a stream by observing chunk
/// arrival times.
///
/// For every chunk it samples `offset = arrival_time - pts`. Real production
/// time is not observable from one-way arrivals, so the edge can only be
/// bounded by the recent extremes of the offset:
/// - the minimum (the fastest delivery seen; the same technique as LEDBAT
///   base delay or BBR min_rtt) extrapolates to
///   [`EdgeEstimate::upper_bound`],
/// - the maximum (the slowest delivery seen) to
///   [`EdgeEstimate::lower_bound`].
///
/// An estimate is available from the first observation on and can be queried
/// at any time; it is always the best knowable at that moment, and
/// [`PtsBound::stable`] tells whether to trust each bound (a backlog
/// flush right after connecting keeps extending the upper bound until
/// delivery drops to a real time rate).
///
/// The extremes are tracked per bucket over a sliding window, so the estimate
/// follows changes of the network latency instead of locking to lifetime
/// extremes. The look-back adapts to the observed delivery pattern: it stays
/// at [`MIN_LOOKBACK`] for continuous streams (WebRTC, RTMP) and stretches to
/// cover several segments for batched ones (HLS), up to
/// [`MAX_LOOKBACK`]. Adaptation to a latency change therefore takes up to one
/// window; fast reactions (e.g. buffer corrections) should compare the
/// playback position against delivered content ([`DeliveryStats::last_pts`])
/// instead.
///
/// Only the estimation lives here; what to do with it (buffering, anchoring,
/// offset slewing) is up to the caller.
pub(crate) struct LiveEdgeEstimator {
    /// Instant that pts values are compared against.
    sync_point: Instant,
    /// Bound extensions smaller than this (delivery jitter) do not reset the
    /// stability timers.
    tolerance: Duration,
    /// How long the upper bound has to be stable before chunks count towards
    /// a stable lower bound (see [`PtsBound::stable`]).
    stabilization_period: Duration,
    observations: Option<Observations>,
    /// Arrival times only, so it survives [`reset`](Self::reset).
    segment_estimator: SegmentEstimator,
}

struct Observations {
    first_observation: Instant,
    last_observation: Instant,
    last_pts: Timestamp,
    /// Per-bucket aggregates, oldest first; never empty. Offsets are
    /// `arrival - pts` in nanoseconds relative to the sync point, negative
    /// when pts run ahead of the wall clock.
    buckets: VecDeque<Bucket>,
    min_offset_stability: Stability,
}

/// Snapshot of the live edge estimate at a specific instant.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EdgeEstimate {
    /// Optimistic bound. Pts that would be arriving right now if delivery was
    /// as fast as the fastest recent chunk.
    ///
    /// What we know from that value:
    /// - If we want to maintain buffer in range (MIN, MAX), then upper bound can be
    ///   used to estimate if we did not buffer too much. However check for lower bound has higher
    ///   priority.
    /// - For protocols with large chunks it represents the end of the chunk.
    /// - If upper_bound is stable it grows like real-time or slower. (It is still stable if it grows
    ///   faster within tolerance range.)
    ///   - It can grow faster than real time only on new data (assuming fixed window, e.g. gaps can affect it)
    ///   - It can grow slower than real time only when "forgetting" (assuming fixed window, e.g. gaps can affect it)
    ///   - At the start stability can mean finding the edge
    ///   - For chunks a lot larger than stability period, it will stabilize because no data
    ///     for stability period means that upper bound can't increase.
    ///   - For chunks slightly smaller than stability period. After the chunk upper bound
    ///     is calculated from offset that was established on last part of the chunk. So as
    ///     long distance between arrivals of end of chunks is similar to chunk size it will
    ///     work
    ///   - For chunks a lot smaller than stability period it obviously works (the simplest case)
    pub upper_bound: PtsBound,
    /// Pessimistic bound. Pts that would be arriving right now if delivery
    /// was as slow as the slowest recent chunk.
    ///
    /// What we know from that value:
    /// - If we want to maintain buffer in range (MIN, MAX), then lower bound can be
    ///   used to estimate if we did not buffer too little
    /// - For protocols with large chunks it represents start of the chunk
    /// - If lower_bound is stable it grows like real-time or faster. (It is still stable if it grows
    ///   slower within tolerance range)
    ///   - It can grow slower than real time only on new data (assuming fixed window, e.g. gaps can affect it)
    ///   - It can grow faster than real time only when "forgetting" (assuming fixed window, e.g. gaps can affect it)
    ///   - Breaking stable state might mean degraded performance, but it is too late to treat it as
    ///     a signal because it is set after late packet arrives
    pub lower_bound: PtsBound,
    /// Upper bound over a short look-back; `None` when nothing was observed within it. Never
    /// ahead of `upper_bound`. It falls behind when the timeline slipped (pts advancing slower
    /// than real time) and the full window has not forgotten the old fastest delivery yet.
    pub recent_upper_bound_pts: Option<Timestamp>,
    /// Typical gap between delivery bursts (e.g. the HLS segment interval), see
    /// [`SegmentEstimator`]; `None` until enough gaps were observed.
    pub segment: Option<Duration>,
    /// Plain statistics of what was actually delivered; unlike the bounds
    /// they do not extrapolate.
    pub delivery: DeliveryStats,
}

impl EdgeEstimate {
    /// Estimate over the chunks of both tracks: the freshest upper bound and the slowest lower
    /// bound. `None` only when neither track has an estimate.
    pub fn shared(audio: Option<EdgeEstimate>, video: Option<EdgeEstimate>) -> Option<Self> {
        let (audio, video) = match (audio, video) {
            (Some(audio), Some(video)) => (audio, video),
            (audio, video) => return audio.or(video),
        };
        let upper_bound = match audio.upper_bound.pts.cmp(&video.upper_bound.pts) {
            Ordering::Greater => audio.upper_bound,
            Ordering::Less => video.upper_bound,
            Ordering::Equal => PtsBound {
                pts: audio.upper_bound.pts,
                stable: audio.upper_bound.stable && video.upper_bound.stable,
            },
        };
        // An unstable lower bound sits at the upper bound, so the minimum takes the slowest
        // content either track can vouch for.
        let lower_bound = PtsBound {
            pts: Timestamp::min(audio.lower_bound.pts, video.lower_bound.pts),
            stable: audio.lower_bound.stable || video.lower_bound.stable,
        };
        Some(EdgeEstimate {
            upper_bound,
            lower_bound,
            recent_upper_bound_pts: Option::max(
                audio.recent_upper_bound_pts,
                video.recent_upper_bound_pts,
            ),
            segment: Option::max(audio.segment, video.segment),
            delivery: DeliveryStats {
                last_pts: Timestamp::max(audio.delivery.last_pts, video.delivery.last_pts),
                observed_for: Duration::max(
                    audio.delivery.observed_for,
                    video.delivery.observed_for,
                ),
                max_arrival_gap: Duration::max(
                    audio.delivery.max_arrival_gap,
                    video.delivery.max_arrival_gap,
                ),
                since_last_arrival: Duration::min(
                    audio.delivery.since_last_arrival,
                    video.delivery.since_last_arrival,
                ),
            },
        })
    }

    /// Whether the tracks are known to be on different timelines.
    pub fn timelines_diverged(audio: Option<&EdgeEstimate>, video: Option<&EdgeEstimate>) -> bool {
        // looser than the converge threshold, so a mode cannot flap between the two
        const SPLIT_THRESHOLD: Duration = Duration::from_secs(5);
        Self::is_timeline_shared(audio, video, SPLIT_THRESHOLD) == Some(false)
    }

    /// Whether the tracks are known to be on the same timeline.
    pub fn timelines_converged(audio: Option<&EdgeEstimate>, video: Option<&EdgeEstimate>) -> bool {
        const MERGE_THRESHOLD: Duration = Duration::from_secs(3);
        Self::is_timeline_shared(audio, video, MERGE_THRESHOLD) == Some(true)
    }

    /// Heuristic that decides if two tracks are on the same timeline. Live edges closer than
    /// `threshold` are treated as the same timeline, unless the lower bounds are further apart
    /// than that. `None` when there is not enough information to decide either way.
    fn is_timeline_shared(
        audio: Option<&EdgeEstimate>,
        video: Option<&EdgeEstimate>,
        threshold: Duration,
    ) -> Option<bool> {
        let (audio, video) = (audio?, video?);

        // A timeline that falls behind shows in the lower bound at once, in the upper bound only
        // after the old minimum leaves the window, so lower bounds that far apart are enough
        let (audio_lower, video_lower) = (audio.lower_bound, video.lower_bound);
        let lower_diff = (audio_lower.pts - video_lower.pts).abs();
        if audio_lower.stable && video_lower.stable && lower_diff >= Timestamp::from(threshold) {
            return Some(false);
        }

        let (audio, video) = (audio.upper_bound, video.upper_bound);

        let diff = (audio.pts - video.pts).abs();
        // If diff is that large we ignore stability, timelines have to be diverged
        if diff >= Timestamp::from_secs(120) {
            return Some(false);
        }

        // If diff is over the threshold we check stability too before deciding
        if diff < Timestamp::from(threshold) {
            return match audio.stable && video.stable {
                true => Some(true),
                false => None,
            };
        }

        match (audio.stable, video.stable) {
            (true, true) => Some(false),
            // unstable track ahead of the stable one only diverges further;
            // behind it could be backlog
            (true, false) => match video.pts < audio.pts {
                true => None,
                false => Some(false),
            },
            (false, true) => match audio.pts < video.pts {
                true => None,
                false => Some(false),
            },
            (false, false) => None,
        }
    }
}

/// One side of the live edge estimate.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PtsBound {
    pub pts: Timestamp,
    /// Upper bound: not pushed outward (beyond the jitter tolerance) by an
    /// observed chunk for at least the stabilization period. The bound
    /// tightening as old extremes rotate out of the window does not reset it.
    ///
    /// Lower bound: the window holds a chunk observed while the upper bound
    /// was already stable. Earlier chunks are left out, because they may be
    /// part of a backlog flush (e.g. preloaded HLS segments), where old
    /// content arrives together with newer content and its offset says
    /// nothing about delivery speed. Without such a chunk the lower bound
    /// equals the upper bound.
    pub stable: bool,
}

/// Observed delivery statistics of the stream.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DeliveryStats {
    /// Largest observed pts (not the last received one, so decode order does
    /// not matter); the newest delivered content.
    #[allow(dead_code)]
    pub last_pts: Timestamp,
    /// Time since the first observed chunk.
    pub observed_for: Duration,
    /// Largest recent gap between consecutive chunk arrivals (including the
    /// one in progress). Close to zero for continuous delivery; approximates
    /// the segment interval for batched delivery like HLS.
    #[allow(dead_code)]
    pub max_arrival_gap: Duration,
    /// Time since the newest observed arrival; the arrival gap currently in
    /// progress.
    #[allow(dead_code)]
    pub since_last_arrival: Duration,
}

impl LiveEdgeEstimator {
    pub fn new(sync_point: Instant, tolerance: Duration, stabilization_period: Duration) -> Self {
        Self {
            sync_point,
            tolerance,
            stabilization_period,
            observations: None,
            segment_estimator: SegmentEstimator::new(sync_point),
        }
    }

    /// Forget the timeline: every pts based observation is dropped, the segment estimate stays.
    pub fn reset(&mut self) {
        self.observations = None;
    }

    /// See [`EdgeEstimate::segment`]; unlike the estimate, it is available right after a reset.
    pub fn segment(&self) -> Option<Duration> {
        self.segment_estimator.estimate()
    }

    /// Record a chunk with `pts` that arrived at `now`.
    pub fn observe(&mut self, now: Instant, pts: Timestamp) {
        self.segment_estimator.observe(now);

        let arrival_ns = self.sync_point.timestamp_at(now).as_nanos();
        let offset_ns = arrival_ns.saturating_sub(pts.as_nanos());
        let now_index = self.bucket_index(now);

        let Some(observations) = &mut self.observations else {
            self.observations = Some(Observations {
                first_observation: now,
                last_observation: now,
                last_pts: pts,
                buckets: VecDeque::from([Bucket {
                    index: now_index,
                    min_offset_ns: offset_ns,
                    max_offset_ns: None,
                    max_gap: Duration::ZERO,
                }]),
                min_offset_stability: Stability::new(now, offset_ns),
            });
            return;
        };

        // judged before this chunk updates the upper bound, so a later
        // extension does not disqualify chunks observed earlier
        let upper_stable = observations.upper_stable(now, self.stabilization_period);
        observations.record(now, now_index, offset_ns, pts, upper_stable);

        let segment = self.segment_estimator.estimate();
        let (min_offset_ns, _) = observations.offset_bounds_ns(now_index, segment);
        observations
            .min_offset_stability
            .track(now, min_offset_ns, signed_ns(self.tolerance));
    }

    /// Current estimate; `None` until the first observation.
    pub fn estimate(&self, now: Instant) -> Option<EdgeEstimate> {
        let observations = self.observations.as_ref()?;
        let now_index = self.bucket_index(now);
        let segment = self.segment_estimator.estimate();
        let (min_offset_ns, max_offset_ns) = observations.offset_bounds_ns(now_index, segment);
        let now_ns = self.sync_point.timestamp_at(now).as_nanos();
        // negative only when pts run ahead of the wall clock
        let bound_pts = |offset_ns: i64| Timestamp::from_nanos(now_ns.saturating_sub(offset_ns));
        let upper_bound = PtsBound {
            pts: bound_pts(min_offset_ns),
            stable: observations.upper_stable(now, self.stabilization_period),
        };
        // without a stable sample the lower bound falls back to the upper one
        let lower_bound = match max_offset_ns {
            Some(max_offset_ns) => PtsBound {
                pts: bound_pts(max_offset_ns),
                stable: true,
            },
            None => PtsBound {
                pts: upper_bound.pts,
                stable: false,
            },
        };
        let recent_upper_bound_pts = observations
            .recent_min_offset_ns(now_index, segment)
            .map(bound_pts);
        Some(EdgeEstimate {
            upper_bound,
            lower_bound,
            recent_upper_bound_pts,
            segment,
            delivery: DeliveryStats {
                last_pts: observations.last_pts,
                observed_for: now.saturating_duration_since(observations.first_observation),
                max_arrival_gap: observations.max_arrival_gap(now, now_index),
                since_last_arrival: now.saturating_duration_since(observations.last_observation),
            },
        })
    }

    fn bucket_index(&self, at: Instant) -> u64 {
        (at.saturating_duration_since(self.sync_point).as_nanos() / BUCKET.as_nanos()) as u64
    }
}

fn buckets_in(window: Duration) -> u64 {
    window.as_nanos().div_ceil(BUCKET.as_nanos()) as u64
}

fn signed_ns(duration: Duration) -> i64 {
    i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)
}

/// Stability tracking of the offset minimum: how long since it was last
/// extended downward (i.e. revealed new information about delivery).
struct Stability {
    /// Minimum when the timer was last reset.
    reference_ns: i64,
    since: Instant,
}

impl Stability {
    fn new(now: Instant, offset_ns: i64) -> Self {
        Self {
            reference_ns: offset_ns,
            since: now,
        }
    }

    /// Only an extension beyond the tolerance resets the timer; a tightening
    /// (the old minimum rotating out of the window) re-bases the reference so
    /// later extensions are measured against the current level, but does not
    /// reset stability.
    fn track(&mut self, now: Instant, current_ns: i64, tolerance_ns: i64) {
        let extension_ns = self.reference_ns.saturating_sub(current_ns);
        if extension_ns > tolerance_ns {
            self.reference_ns = current_ns;
            self.since = now;
        } else if extension_ns < 0 {
            self.reference_ns = current_ns;
        }
    }
}

struct Bucket {
    index: u64,
    min_offset_ns: i64,
    /// Maximum over the chunks observed while the upper bound was already
    /// stable (see [`PtsBound::stable`]); `None` if there were none.
    max_offset_ns: Option<i64>,
    /// Largest gap between consecutive arrivals, attributed to the bucket
    /// where the gap ended.
    max_gap: Duration,
}

impl Observations {
    /// Whether the offset minimum has not been extended for at least
    /// `stabilization_period` (see [`PtsBound::stable`]).
    fn upper_stable(&self, now: Instant, stabilization_period: Duration) -> bool {
        now.saturating_duration_since(self.min_offset_stability.since) > stabilization_period
    }

    /// Record one chunk: update delivery stats, fold the offset into the
    /// bucket for `now_index` and trim buckets beyond the retention window.
    fn record(
        &mut self,
        now: Instant,
        now_index: u64,
        offset_ns: i64,
        pts: Timestamp,
        upper_stable: bool,
    ) {
        let gap = now.saturating_duration_since(self.last_observation);
        self.last_observation = now;
        self.last_pts = Timestamp::max(self.last_pts, pts);

        let max_offset_ns = upper_stable.then_some(offset_ns);
        match self.buckets.back_mut() {
            Some(bucket) if bucket.index == now_index => {
                bucket.min_offset_ns = i64::min(bucket.min_offset_ns, offset_ns);
                bucket.max_offset_ns = Option::max(bucket.max_offset_ns, max_offset_ns);
                bucket.max_gap = Duration::max(bucket.max_gap, gap);
            }
            _ => self.buckets.push_back(Bucket {
                index: now_index,
                min_offset_ns: offset_ns,
                max_offset_ns,
                max_gap: gap,
            }),
        }
        let oldest_retained = now_index.saturating_sub(buckets_in(MAX_LOOKBACK) - 1);
        while self.buckets.len() > 1
            && self
                .buckets
                .front()
                .is_some_and(|bucket| bucket.index < oldest_retained)
        {
            self.buckets.pop_front();
        }
    }

    /// Largest recent gap between consecutive arrivals, including the one in
    /// progress at `now`.
    fn max_arrival_gap(&self, now: Instant, now_index: u64) -> Duration {
        let oldest_valid = now_index.saturating_sub(buckets_in(GAP_LOOKBACK) - 1);
        // seeded with the gap in progress: an ongoing stall has no bucket yet
        let mut max_gap = now.saturating_duration_since(self.last_observation);
        for bucket in &self.buckets {
            if bucket.index >= oldest_valid {
                max_gap = Duration::max(max_gap, bucket.max_gap);
            }
        }
        max_gap
    }

    /// Offset extremes `(min, max)` over the window; the look-back scales
    /// with the segment size so batched delivery keeps several bursts in
    /// view. Falls back to the newest bucket when nothing was observed
    /// within the window (prolonged stall), so the last known regime keeps
    /// being reported. The maximum is `None` if the window holds no stable
    /// sample.
    fn offset_bounds_ns(&self, now_index: u64, segment: Option<Duration>) -> (i64, Option<i64>) {
        let lookback = Duration::clamp(
            segment.unwrap_or_default() * LOOKBACK_SEGMENTS,
            MIN_LOOKBACK,
            MAX_LOOKBACK,
        );
        let oldest_valid = now_index.saturating_sub(buckets_in(lookback) - 1);
        let mut bounds: Option<(i64, Option<i64>)> = None;
        for bucket in &self.buckets {
            if bucket.index < oldest_valid {
                continue;
            }
            bounds = Some(match bounds {
                None => (bucket.min_offset_ns, bucket.max_offset_ns),
                Some((min, max)) => (
                    i64::min(min, bucket.min_offset_ns),
                    Option::max(max, bucket.max_offset_ns),
                ),
            });
        }
        bounds.unwrap_or_else(|| {
            let newest = self.buckets.back().expect("never empty");
            (newest.min_offset_ns, newest.max_offset_ns)
        })
    }

    /// Offset minimum over the recent look-back; `None` when nothing was observed within it.
    fn recent_min_offset_ns(&self, now_index: u64, segment: Option<Duration>) -> Option<i64> {
        let lookback = Duration::clamp(
            segment.unwrap_or_default() * RECENT_LOOKBACK_SEGMENTS,
            RECENT_LOOKBACK,
            MAX_LOOKBACK,
        );
        let oldest_valid = now_index.saturating_sub(buckets_in(lookback) - 1);
        self.buckets
            .iter()
            .filter(|bucket| bucket.index >= oldest_valid)
            .map(|bucket| bucket.min_offset_ns)
            .min()
    }
}
