use std::time::{Duration, Instant};

use super::{buffer::LiveSyncBuffer, edge_estimator::EdgeEstimate, mode::Mode};
use crate::{
    InstantExt, Timestamp, TimestampOffset,
    pipeline::utils::input_sync::{InputSyncStatsSender, TrackKind},
    stats::{
        InputSyncMode, InputSyncTrackStatsEvent, LiveSyncStatsEvent, LiveSyncTrackState,
        LiveSyncTrackStateSnapshot,
    },
};

/// How often snapshots are reported.
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(200);

/// Reports the state of one live sync track to the stats module.
pub(super) struct LiveSyncTrackStats {
    sender: InputSyncStatsSender,
    kind: TrackKind,
    sync_point: Instant,
    last_snapshot: Option<Instant>,
    last_state: Option<LiveSyncTrackState>,
}

impl LiveSyncTrackStats {
    pub fn new(sender: &InputSyncStatsSender, kind: TrackKind, sync_point: Instant) -> Self {
        sender.send(
            kind,
            InputSyncTrackStatsEvent::TrackAdded(InputSyncMode::Live),
        );
        Self {
            sender: sender.clone(),
            kind,
            sync_point,
            last_snapshot: None,
            last_state: None,
        }
    }

    pub fn report_bytes_received(&self, size: usize) {
        self.sender
            .send(self.kind, InputSyncTrackStatsEvent::BytesReceived(size));
    }

    pub fn report_discontinuity(&self) {
        self.send(LiveSyncStatsEvent::Discontinuity);
    }

    pub fn report_chunk_received(&self, output_pts: Timestamp) {
        self.send(LiveSyncStatsEvent::ChunkReceived {
            effective_buffer_ns: self.effective_buffer(output_pts).as_nanos(),
        });
    }

    pub fn report_chunk_released(&self, output_pts: Timestamp) {
        self.send(LiveSyncStatsEvent::ChunkReleased {
            effective_buffer_ns: self.effective_buffer(output_pts).as_nanos(),
        });
    }

    /// How much time content at `output_pts` has to reach the queue as of now; negative when it
    /// is already late.
    fn effective_buffer(&self, output_pts: Timestamp) -> Timestamp {
        output_pts - self.sync_point.timestamp_now()
    }

    /// Reports the state the track is in when it differs from the last report, and a snapshot
    /// throttled to [`SNAPSHOT_INTERVAL`], so it can be called after every tick. `estimate` is
    /// the track's own.
    pub fn report_state(
        &mut self,
        mode: Option<Mode>,
        buffer: &impl LiveSyncBuffer,
        estimate: Option<EdgeEstimate>,
    ) {
        let state = match mode {
            Some(Mode::Shared(shared)) if shared.is_started(self.kind) => {
                LiveSyncTrackState::StartedShared
            }
            Some(Mode::Independent(independent)) if independent.anchor(self.kind).is_some() => {
                LiveSyncTrackState::StartedIndependent
            }
            _ => LiveSyncTrackState::WaitingForStart,
        };
        if self.last_state != Some(state) {
            self.last_state = Some(state);
            self.send(LiveSyncStatsEvent::StateChanged(state));
        }

        let now = Instant::now();
        if let Some(last) = self.last_snapshot
            && now.saturating_duration_since(last) < SNAPSHOT_INTERVAL
        {
            return;
        }
        self.last_snapshot = Some(now);
        // (current, target) of the anchor the track applies; `None` before it started
        let anchors =
            mode.and_then(|mode| Some((mode.anchor(self.kind)?, mode.target(self.kind)?)));
        let target_offset_distance = match anchors {
            Some((current, target)) => current - target,
            None => TimestampOffset::ZERO,
        };
        let live_edge_distance = |bound_pts: Timestamp| {
            let (current, _) = anchors?;
            Some(self.effective_buffer(current.to_output_pts(bound_pts)))
        };
        self.send(LiveSyncStatsEvent::StateSnapshot(
            LiveSyncTrackStateSnapshot {
                buffer: buffer.stats(),
                target_offset_distance,
                live_edge_lower_bound_distance: estimate
                    .and_then(|estimate| live_edge_distance(estimate.lower_bound.pts)),
                live_edge_upper_bound_distance: estimate
                    .and_then(|estimate| live_edge_distance(estimate.upper_bound.pts)),
                live_edge_recent_upper_bound_distance: estimate
                    .and_then(|estimate| live_edge_distance(estimate.recent_upper_bound_pts?)),
                segment_duration: estimate.and_then(|estimate| estimate.segment),
            },
        ));
    }

    fn send(&self, event: LiveSyncStatsEvent) {
        self.sender
            .send(self.kind, InputSyncTrackStatsEvent::Live(event));
    }
}

impl Drop for LiveSyncTrackStats {
    fn drop(&mut self) {
        self.sender
            .send(self.kind, InputSyncTrackStatsEvent::TrackRemoved);
    }
}
