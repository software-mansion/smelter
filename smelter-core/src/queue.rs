mod audio_queue;
mod audio_track;
mod queue_input;
mod queue_thread;
mod side_channel;
#[cfg(test)]
mod tests;
mod utils;
mod video_queue;
mod video_track;

use std::{
    collections::HashMap,
    fmt::Debug,
    path::Path,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use crossbeam_channel::{Sender, bounded};
use smelter_render::{FrameSet, Framerate, InputId};

use crate::audio_mixer::InputSamplesSet;

use crate::prelude::*;

pub(crate) use self::queue_input::{
    IndependentTrackGroup, QueueInput, QueueSender, QueueTrackGroupOptions, WeakQueueInput,
};
pub use self::queue_input::{InputSideChannel, QueueInputOptions, QueueTrackGroupOffset};

use self::{
    audio_queue::AudioQueue,
    queue_thread::{QueueStartEvent, QueueThread},
    video_queue::VideoQueue,
};

const DEFAULT_AUDIO_CHUNK_DURATION: Duration = Duration::from_millis(20); // typical audio packet size
const DEFAULT_TICK_DURATION: Duration = Duration::from_millis(5);

#[derive(Debug, Clone)]
pub struct QueueOptions {
    pub output_framerate: Framerate,
    pub ahead_of_time_processing: bool,
    pub run_late_scheduled_events: bool,
    pub never_drop_output_frames: bool,
    pub side_channel_socket_dir: Option<Arc<Path>>,
    /// Interval of the queue processing tick (both before and after start).
    pub tick_duration: Duration,
}

impl From<&PipelineOptions> for QueueOptions {
    fn from(opt: &PipelineOptions) -> Self {
        Self {
            output_framerate: opt.output_framerate,

            ahead_of_time_processing: opt.ahead_of_time_processing,
            run_late_scheduled_events: opt.run_late_scheduled_events,
            never_drop_output_frames: opt.never_drop_output_frames,
            side_channel_socket_dir: opt.side_channel_socket_dir.clone(),
            tick_duration: DEFAULT_TICK_DURATION,
        }
    }
}

/// - Queue PTS values are measured from `sync_point` (an `Instant` captured at Queue
///   construction).
/// - `start_pts` is the duration from `sync_point` to the moment `start` is called.
/// - A track is a single video or audio stream. A track group is an optional video track and
///   an optional audio track that share a time offset.
/// - Inputs produce per-track PTS relative to the track group's own zero. Moving those into
///   the queue's frame of reference is the job of `VideoQueueTrack` / `AudioQueueTrack`.
///   - `QueueTrackGroupOffset::Pts(Duration::ZERO)` means the group's zero should line up with
///     the queue's `sync_point` — i.e. the group produces timestamps in sync with wall clock
///     (used by realtime protocols like WebRTC, V4L2, DeckLink).
///   - `QueueTrackGroupOffset::Pts(d)` shifts the group so its zero maps to `sync_point + d`
///     (RTMP uses `effective_last_pts + RTMP_BUFFER` to leave room for decoding).
///   - `QueueTrackGroupOffset::FromStart(d)` places the group's zero at `start_pts + d`.
///   - `QueueTrackGroupOffset::None` defers: the offset is fixed on the first received packet.
/// - `TrackGroupOffset` is shared between a group's video and audio so their synchronization
///   from the input side is preserved.
/// - Multiple track groups can be queued back-to-back via `queue_new_track_group`; the next
///   one starts once the current one is done. Callers can force an early swap with
///   `abort_old_track_group`. At most `MAX_PENDING_TRACK_GROUPS` groups can be pending;
///   `queue_new_track_group` blocks until there is room.
/// - A track is done once its EOS was emitted. After queue start it is delivered in a batch.
///   Before start, when there are no batches, the EOS event is emitted once the track ended and
///   has nothing left to play.
/// - Independent track groups (`queue_new_independent_track_group`) start without tracks;
///   tracks are added with `IndependentTrackGroup::add_video_track`/`add_audio_track` and
///   removed by dropping their sender. A track added while the previous one of the same kind
///   is still draining starts after that one delivers EOS. Added tracks share the group
///   offset, so their PTS need to continue the group's timeline. The group ends like any
///   other: once it has no running tracks and another group is pending.
///
/// - Offset initialization:
///   - `Pts(d)`: `group_offset` is set to `d` at construction; it never changes.
///   - `FromStart(d)`: `group_offset` is initialized to `start_pts + d` when the first
///     packet is received after queue start.
///   - `None`: `group_offset` is initialized on the first packet — before queue start to
///     `sync_point.elapsed()` at that moment (via `drop_old_frames_before_start`), after
///     queue start to the current queue PTS at which the packet is observed.
///
/// - Side channel (`QueueInputOptions::side_channel_delay`):
///   - For inputs with a side channel, the receiver shifts incoming PTS by
///     `side_channel_delay`, so that input runs that far behind real time.
///   - The receiver buffer is allowed to grow up to `side_channel_delay` worth of data,
///     so the side-channel subscriber receives frames ahead of when the queue consumes
///     them — leaving the subscriber roughly `side_channel_delay` time to process
///     before the frame is due.
///
/// - Example usage scenarios:
///   - MP4 input:
///     - On seek, create a new track group with `queue_new_track_group`, start new reader
///       threads, then call `abort_old_track_group` to switch immediately.
///     - On loop, create a new track group; `abort_old_track_group` is optional. Skipping
///       it may leak a few extra frames from the previous iteration depending on buffer size.
///   - RTMP server input:
///     - Read `effective_last_pts` (valid before and after start).
///     - Register a track group with `QueueTrackGroupOffset::Pts(effective_last_pts +
///       RTMP_BUFFER)` (`RTMP_BUFFER` is currently 2s) so decoded data has time to land.
///     - Create the track group with both audio and video senders; drop the unused one if no
///       config arrives within 5s.
///   - WHIP / WHEP / V4L2 / DeckLink:
///     - Register a track group with `QueueTrackGroupOffset::Pts(Duration::ZERO)` so input PTS
///       is aligned to `sync_point`.
pub struct Queue {
    queue_ctx: QueueContext,
    video_queue: Mutex<VideoQueue>,
    audio_queue: Mutex<AudioQueue>,
    inputs: Mutex<HashMap<InputId, QueueInput>>,

    output_framerate: Framerate,

    /// Duration of queue output samples set.
    audio_chunk_duration: Duration,

    /// If true do not drop output frames even if queue is behind the
    /// real time clock.
    never_drop_output_frames: bool,

    /// Defines behavior when event is scheduled too late:
    /// true - Event will be executed immediately.
    /// false - Event will be discarded.
    run_late_scheduled_events: bool,

    /// Interval of the queue processing tick (both before and after start).
    tick_duration: Duration,

    start_sender: Mutex<Option<Sender<QueueStartEvent>>>,
    scheduled_event_sender: Sender<ScheduledEvent>,
}

#[derive(Debug, Clone)]
pub struct QueueContext {
    pub sync_point: Instant,
    /// Duration since sync point, represents time of
    /// the queue start
    start_pts: SharedPts,
    last_pts: SharedPts,
    pub(crate) side_channel_socket_dir: Option<Arc<Path>>,
}

impl QueueContext {
    pub(crate) fn effective_last_pts(&self) -> Timestamp {
        self.last_pts
            .value()
            .unwrap_or_else(|| self.sync_point.timestamp_now())
    }

    // PTS of queue start time
    pub fn start_pts(&self) -> Option<Timestamp> {
        self.start_pts.value()
    }
}

#[derive(Debug)]
pub(super) struct QueueVideoOutput {
    // If required this batch can't be dropped even if processing is behind
    pub(super) required: bool,
    pub(super) pts: Timestamp,
    pub(super) frames: HashMap<InputId, QueueVideoFrame>,
}

#[derive(Debug, Clone)]
pub(super) struct QueueVideoFrame {
    pub frame: Option<Frame>,
    /// Track on this input ended.
    pub is_eos: bool,
}

impl QueueVideoFrame {
    pub(super) fn empty() -> Self {
        Self {
            frame: None,
            is_eos: false,
        }
    }
}

impl From<QueueVideoOutput> for FrameSet<InputId> {
    fn from(value: QueueVideoOutput) -> Self {
        Self {
            frames: value
                .frames
                .into_iter()
                .filter_map(|(key, value)| Some((key, value.frame?.into())))
                .collect(),
            pts: value.pts.to_duration_saturating(),
        }
    }
}

#[derive(Debug)]
pub(super) struct QueueAudioOutput {
    pub samples: HashMap<InputId, QueueAudioSamples>,
    pub start_pts: Timestamp,
    pub end_pts: Timestamp,
    pub required: bool,
}

#[derive(Debug, Clone)]
pub(super) struct QueueAudioSamples {
    pub samples: Vec<InputAudioSamples>,
    /// Track on this input ended.
    pub is_eos: bool,
}

impl QueueAudioSamples {
    pub(super) fn empty() -> Self {
        Self {
            samples: vec![],
            is_eos: false,
        }
    }
}

impl From<QueueAudioOutput> for InputSamplesSet {
    fn from(value: QueueAudioOutput) -> Self {
        Self {
            samples: value
                .samples
                .into_iter()
                .map(|(key, value)| (key, value.samples))
                .collect(),
            start_pts: value.start_pts,
            end_pts: value.end_pts,
        }
    }
}

pub struct ScheduledEvent {
    /// Public PTS value (relative to start, not to the sync_point)
    pts: Timestamp,
    callback: Box<dyn FnOnce() + Send>,
    late_policy: LateEventPolicy,
}

/// Defines what happens when an event is scheduled for a PTS the queue already passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LateEventPolicy {
    /// Follow the `run_late_scheduled_events` queue option.
    Default,
    /// Run the event anyway, on the next queue tick.
    AlwaysRun,
}

impl<T: Clone> Clone for PipelineEvent<T> {
    fn clone(&self) -> Self {
        match self {
            PipelineEvent::Data(data) => PipelineEvent::Data(data.clone()),
            PipelineEvent::EOS => PipelineEvent::EOS,
        }
    }
}

impl Queue {
    pub(crate) fn new(opts: QueueOptions) -> Arc<Self> {
        let queue_ctx = QueueContext {
            sync_point: Instant::now(),
            start_pts: Default::default(),
            last_pts: Default::default(),
            side_channel_socket_dir: opts.side_channel_socket_dir,
        };
        let (queue_start_sender, queue_start_receiver) = bounded(0);
        let (scheduled_event_sender, scheduled_event_receiver) = bounded(0);
        let queue = Arc::new(Queue {
            queue_ctx: queue_ctx.clone(),
            video_queue: Mutex::new(VideoQueue::new(
                queue_ctx.sync_point,
                opts.ahead_of_time_processing,
            )),
            audio_queue: Mutex::new(AudioQueue::new(
                queue_ctx.sync_point,
                opts.ahead_of_time_processing,
            )),
            inputs: Mutex::new(HashMap::new()),

            output_framerate: opts.output_framerate,
            audio_chunk_duration: DEFAULT_AUDIO_CHUNK_DURATION,

            scheduled_event_sender,
            start_sender: Mutex::new(Some(queue_start_sender)),
            never_drop_output_frames: opts.never_drop_output_frames,
            run_late_scheduled_events: opts.run_late_scheduled_events,
            tick_duration: opts.tick_duration,
        });

        // Queue thread holds only a weak reference, it stops when the queue is dropped.
        QueueThread::new(&queue, queue_start_receiver, scheduled_event_receiver).spawn();

        queue
    }

    pub fn ctx(&self) -> QueueContext {
        self.queue_ctx.clone()
    }

    pub(crate) fn never_drop_output_frames(&self) -> bool {
        self.never_drop_output_frames
    }

    pub(crate) fn add_input(&self, input_id: &InputId, queue_input: QueueInput) {
        let weak = queue_input.downgrade();

        self.video_queue
            .lock()
            .unwrap()
            .add_input(input_id, weak.clone());
        self.audio_queue.lock().unwrap().add_input(input_id, weak);

        self.inputs
            .lock()
            .unwrap()
            .insert(input_id.clone(), queue_input);
    }

    pub fn remove_input(&self, input_id: &InputId) {
        self.inputs.lock().unwrap().remove(input_id);
        self.video_queue.lock().unwrap().remove_input(input_id);
        self.audio_queue.lock().unwrap().remove_input(input_id);
    }

    pub(super) fn start(
        self: &Arc<Self>,
        video_sender: Sender<QueueVideoOutput>,
        audio_sender: Sender<QueueAudioOutput>,
    ) {
        if let Some(sender) = self.start_sender.lock().unwrap().take() {
            let queue_start_pts = self.queue_ctx.sync_point.timestamp_now();
            self.queue_ctx.start_pts.update(queue_start_pts);
            sender
                .send(QueueStartEvent {
                    audio_sender,
                    video_sender,
                    queue_start_pts,
                })
                .unwrap()
        }
    }

    pub fn schedule_event(
        &self,
        pts: Timestamp,
        late_policy: LateEventPolicy,
        callback: Box<dyn FnOnce() + Send>,
    ) {
        self.scheduled_event_sender
            .send(ScheduledEvent {
                pts,
                callback,
                late_policy,
            })
            .unwrap();
    }
}

impl Debug for ScheduledEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScheduledEvent")
            .field("pts", &self.pts)
            .field("callback", &"<callback>".to_string())
            .finish()
    }
}

#[derive(Debug, Default, Clone)]
pub(super) struct SharedPts(Arc<RwLock<Option<Timestamp>>>);

impl SharedPts {
    /// Monotonic, PTS never goes back (e.g. when a late scheduled event is handled).
    fn update(&self, pts: Timestamp) {
        let mut guard = self.0.write().unwrap();
        if guard.is_none_or(|current| pts > current) {
            *guard = Some(pts);
        }
    }

    fn value(&self) -> Option<Timestamp> {
        *self.0.read().unwrap()
    }
}
