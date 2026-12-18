use std::{collections::VecDeque, sync::Arc, time::Duration};

use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded};
use smelter_render::InputId;
use tracing::{debug, trace, warn};

use crate::{
    Frame, InstantExt, Ref, Timestamp,
    event::{Event, EventEmitter},
    queue::{
        QueueContext, QueueVideoFrame, queue_input::TrackGroupOffset,
        side_channel::VideoSideChannel, utils::EmitOnceGuard,
    },
};

/// Frames up to this much newer than the requested pts are still used for it. Without it, a frame
/// that matches an output frame but lands slightly after it (rounding, millisecond timestamps in
/// FLV or remuxed MP4) shows one output frame late, and the next frame is skipped.
const FRAME_PTS_TOLERANCE: Duration = Duration::from_millis(2);

pub(crate) struct VideoQueueTrack {
    queue_ctx: QueueContext,
    /// Frames from the channel might have any PTS, they need to be processed
    /// before adding them to the `queue`.
    receiver: VideoInputReceiver,
    /// If stream is required the queue should wait for frames. For optional
    /// inputs a queue will wait only as long as a buffer allows.
    required: bool,
    /// Frames older than this (relative to the requested PTS) are not returned
    /// from `get_frame`. `None` means the last frame is returned indefinitely.
    stale_frame_timeout: Option<Duration>,
    /// Offset of the stream relative to the start. If set to `None`
    /// offset will be resolved automatically on the stream start.
    offset_from_start: Option<Duration>,

    group_offset: TrackGroupOffset,

    paused_pts: Option<Timestamp>,
    paused_frame: Option<Frame>,

    event_delivered_guard: EmitOnceGuard,
    event_playing_guard: EmitOnceGuard,
    event_eos_guard: EmitOnceGuard,
    event_emitter: Arc<EventEmitter>,
    input_id: InputId,
}

impl VideoQueueTrack {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        queue_ctx: &QueueContext,
        event_emitter: &Arc<EventEmitter>,
        input_ref: &Ref<InputId>,
        required: bool,
        offset_from_start: Option<Duration>,
        group_offset: TrackGroupOffset,
        side_channel: Option<VideoSideChannel>,
        side_channel_delay: Duration,
    ) -> (Self, Sender<Frame>) {
        let (receiver, sender) = VideoInputReceiver::new(side_channel_delay, side_channel);
        let input = Self {
            queue_ctx: queue_ctx.clone(),
            required,
            stale_frame_timeout: None,
            offset_from_start,
            receiver,
            group_offset,
            paused_pts: None,
            paused_frame: None,
            event_delivered_guard: EmitOnceGuard::new(
                Event::VideoInputStreamDelivered(input_ref.id().clone()),
                event_emitter,
            ),
            event_playing_guard: EmitOnceGuard::new(
                Event::VideoInputStreamPlaying(input_ref.id().clone()),
                event_emitter,
            ),
            event_eos_guard: EmitOnceGuard::new(
                Event::VideoInputStreamEos(input_ref.id().clone()),
                event_emitter,
            ),
            event_emitter: event_emitter.clone(),
            input_id: input_ref.id().clone(),
        };
        (input, sender)
    }

    /// The track ended and its EOS was delivered in a batch. Only then it is
    /// safe to replace the track with the next one.
    pub(super) fn eos_sent(&self) -> bool {
        self.event_eos_guard.emited()
    }

    pub(super) fn required(&self) -> bool {
        self.required
    }

    pub(super) fn set_stale_frame_timeout(&mut self, timeout: Duration) {
        self.stale_frame_timeout = Some(timeout);
    }

    pub(super) fn pause(&mut self) {
        if self.paused_pts.is_some() {
            return;
        }
        let pts = self.queue_ctx.last_pts.value().unwrap_or_default();
        let queue_start_pts = self.queue_ctx.start_pts.value();
        let frame = queue_start_pts.and_then(|queue_start_pts| {
            // Partially duplicate get_frame logic, we can't call it directly
            // because we don't want to tiger eos event.
            let offset = self.resolve_offset(pts, queue_start_pts)?;
            self.frame_for_pts(pts - offset)
        });

        self.paused_frame = frame;
        self.paused_pts = Some(pts);

        self.event_emitter
            .emit(Event::VideoInputStreamPaused(self.input_id.clone()));
    }

    pub(super) fn resume(&mut self) {
        if self.paused_pts.is_some() {
            self.paused_pts = None;
            self.paused_frame = None;

            // it will send playing event on next frame
            self.event_playing_guard.reset();
        };
    }

    pub(super) fn paused_event(&self, pts: Timestamp) -> QueueVideoFrame {
        let Some(offset) = self.group_offset.get() else {
            return QueueVideoFrame::empty();
        };
        if let (Some(paused_pts), Some(mut frame)) = (self.paused_pts, self.paused_frame.clone()) {
            frame.pts += offset + (pts - paused_pts);
            return QueueVideoFrame {
                frame: Some(frame),
                is_eos: false,
            };
        }
        QueueVideoFrame::empty()
    }

    /// Return frame for PTS and drop all the older frames. This function does not check
    /// whether stream is required or not.
    pub(super) fn get_frame(
        &mut self,
        pts: Timestamp,
        queue_start_pts: Timestamp,
    ) -> QueueVideoFrame {
        if self.paused_pts.is_some() {
            return self.paused_event(pts);
        }

        let Some(offset) = self.resolve_offset(pts, queue_start_pts) else {
            return QueueVideoFrame {
                frame: None,
                is_eos: self.check_eos(),
            };
        };

        let input_pts = pts - offset;
        trace!(queue_pts=?pts, ?input_pts, "Try get frame");

        let frame = self.frame_for_pts(input_pts).map(|mut frame| {
            self.event_playing_guard.emit();
            frame.pts += offset;
            frame
        });

        QueueVideoFrame {
            frame,
            is_eos: self.check_eos(),
        }
    }

    /// Frame for `input_pts` unless it is older than `stale_frame_timeout`.
    fn frame_for_pts(&mut self, input_pts: Timestamp) -> Option<Frame> {
        let frame = self.receiver.get_for_pts(input_pts)?;
        match self.stale_frame_timeout {
            Some(timeout) if input_pts - frame.pts > timeout.into() => None,
            _ => Some(frame),
        }
    }

    /// True on the first call after the track ended; also emits the EOS event.
    fn check_eos(&mut self) -> bool {
        let is_eos =
            matches!(self.receiver.state(), ReceiverState::Done) && !self.event_eos_guard.emited();
        if is_eos {
            self.event_eos_guard.emit();
        }
        is_eos
    }

    pub(super) fn is_ready_for_pts(&mut self, pts: Timestamp, queue_start_pts: Timestamp) -> bool {
        if self.paused_pts.is_some() {
            return true;
        }

        let offset = self.resolve_offset(pts, queue_start_pts);

        if let Some(offset) = offset {
            let input_pts = pts - offset;
            trace!(queue_pts=?pts, ?input_pts, "Is next frame ready for PTS");
            return self.receiver.is_ready_for_pts(input_pts);
        }

        match self.receiver.state() {
            ReceiverState::New => match self.offset_from_start {
                Some(offset_from_start) => pts < queue_start_pts + offset_from_start,
                None => true,
            },
            ReceiverState::Running => {
                warn!("receiver running, offset should already be resolved");
                true
            }
            ReceiverState::Done => true,
        }
    }

    fn resolve_offset(
        &mut self,
        buffer_pts: Timestamp,
        queue_start_pts: Timestamp,
    ) -> Option<Timestamp> {
        if self.receiver.state() != ReceiverState::Running {
            return self.group_offset.get();
        }
        self.event_delivered_guard.emit();
        let offset = match self.offset_from_start {
            Some(offset_from_start) => self
                .group_offset
                .get_or_init(queue_start_pts + offset_from_start),
            None => self.group_offset.get_or_init(buffer_pts),
        };
        Some(offset)
    }

    /// Drops frames that won't be used for processing. This function should only be called before
    /// queue start.
    ///
    /// No batch can deliver EOS before start, so the EOS event is emitted as soon as the track
    /// ended and has no frames left to play.
    pub(super) fn drop_old_frames_before_start(&mut self) {
        if self.receiver.state() == ReceiverState::New {
            return;
        }

        self.event_delivered_guard.emit();
        if self.offset_from_start.is_none() {
            let now = self.queue_ctx.sync_point.timestamp_now();
            let offset = self.group_offset.get_or_init(now);
            self.receiver.drop_before_pts(now - offset);
        }
        if self.receiver.state() == ReceiverState::Done {
            self.event_eos_guard.emit();
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum ReceiverState {
    New,
    Running,
    Done,
}

pub(crate) struct VideoInputReceiver {
    max_size: Duration,
    receiver: Receiver<Frame>,
    buffer: VecDeque<Frame>,
    disconnected: bool,
    state: ReceiverState,
    delay: Duration,
    side_channel: Option<VideoSideChannel>,
}

impl VideoInputReceiver {
    pub fn new(delay: Duration, side_channel: Option<VideoSideChannel>) -> (Self, Sender<Frame>) {
        let (sender, receiver) = bounded(1);
        let track = Self {
            max_size: Duration::from_millis(100),
            receiver,
            buffer: VecDeque::new(),
            disconnected: false,
            state: ReceiverState::New,
            delay,
            side_channel,
        };
        (track, sender)
    }

    /// Get for pts returns the frame for specified pts.
    ///
    /// Frame pts always needs to be older (lower value), up to `FRAME_PTS_TOLERANCE`. If it is
    /// not return None, this behavior diverges from `is_ready_for_pts`.
    fn get_for_pts(&mut self, pts: Timestamp) -> Option<Frame> {
        if self.state == ReceiverState::Done {
            return None;
        }
        let pts = pts + FRAME_PTS_TOLERANCE;
        self.prepare_for_pts(pts);
        match self.buffer.front() {
            Some(front) if front.pts > pts => return None,
            None => return None,
            _ => {}
        }
        if self.disconnected && self.buffer.len() == 1 {
            let frame = self.buffer.pop_front();
            self.maybe_transition_to_done();
            frame
        } else {
            self.buffer.front().cloned()
        }
    }

    /// Drop frames older than `pts`. The last one is kept as the current frame, unless the
    /// sender was dropped; after EOS it would not be shown anymore.
    fn drop_before_pts(&mut self, pts: Timestamp) {
        let pts = pts + FRAME_PTS_TOLERANCE;
        self.prepare_for_pts(pts);
        if self.disconnected
            && self.buffer.len() == 1
            && self.buffer.front().is_some_and(|frame| frame.pts <= pts)
        {
            self.buffer.pop_front();
            self.maybe_transition_to_done();
        }
    }

    /// Receiver is ready for pts if:
    /// - it already finished
    /// - it has any frame in buffer that is newer than pts
    ///
    /// If first pts is newer it is still considered ready, but get_for_pts
    /// will not return that frame for that pts
    fn is_ready_for_pts(&mut self, pts: Timestamp) -> bool {
        if self.disconnected {
            return true;
        }
        let pts = pts + FRAME_PTS_TOLERANCE;
        self.prepare_for_pts(pts);
        let mut iter = self.buffer.iter();
        match (iter.next(), iter.next()) {
            (Some(first), _) if first.pts > pts => true,
            (_, Some(second)) if second.pts > pts => true,
            _ => false,
        }
    }

    /// After this call, only the front frame of `self.buffer` might be older than `pts`;
    /// all remaining frames are newer.
    fn prepare_for_pts(&mut self, pts: Timestamp) {
        loop {
            self.try_enqueue();
            let mut dropped = false;

            // if second element is older than pts then we can drop firs one
            while let Some(second) = self.buffer.get(1)
                && second.pts <= pts
            {
                self.buffer.pop_front();
                dropped = true;
            }
            // If we dropped any frames, there may be room to enqueue more.
            if !dropped {
                self.maybe_transition_to_done();
                return;
            }
        }
    }

    fn try_enqueue(&mut self) {
        let side_channel_size = match self.side_channel {
            Some(_) => self.delay,
            None => Duration::ZERO,
        };

        loop {
            if self.disconnected {
                return;
            }

            if self.size() >= self.max_size && self.size() >= side_channel_size {
                return;
            }
            match self.receiver.try_recv() {
                Ok(mut frame) => {
                    trace!(pts=?frame.pts, pending=self.receiver.len(), "Enqueue frame");
                    frame.pts += self.delay;
                    if let Some(side_channel) = &mut self.side_channel {
                        side_channel.send_frame(&frame);
                    }
                    self.buffer.push_back(frame);
                    self.state = ReceiverState::Running;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    debug!("Queue video channel disconnected");
                    self.disconnected = true;
                    self.maybe_transition_to_done();
                    return;
                }
            }
        }
    }

    fn state(&mut self) -> ReceiverState {
        self.try_enqueue();
        self.state
    }

    fn maybe_transition_to_done(&mut self) {
        if self.disconnected && self.buffer.is_empty() {
            self.state = ReceiverState::Done;
            debug!("Queue video input done")
        }
    }

    pub fn size(&self) -> Duration {
        match (self.buffer.front(), self.buffer.back()) {
            (Some(front), Some(back)) => (back.pts - front.pts).to_duration_saturating(),
            _ => Duration::ZERO,
        }
    }
}
