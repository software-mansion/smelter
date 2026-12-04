use std::time::Instant;

use tracing::trace;

use crate::pipeline::decoder::DecoderInputProbe;

use crate::prelude::*;

/// Which decoded content a decoder thread presents. Chosen by the input when it spawns the
/// decoder; fixed for the decoder's lifetime.
///
/// Decoders buffer and reorder, and a chunk does not have to map onto a single frame, so the
/// decision is never tied to the chunk content came from. It uses only the pts of the decoded
/// content, and for [`PresentStrategy::DropPast`] a clock and whether more input is waiting.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum PresentStrategy {
    /// Present everything.
    #[default]
    Always,
    /// Drop content older than the timestamp, e.g. pre-roll decoded from the keyframe before a
    /// seek point. The newest frame before the threshold is still presented, unless the first
    /// frame at or after the threshold lands exactly on it. Audio batches that end after the
    /// threshold are kept whole.
    ///
    /// The threshold is absolute, so an input that restarts its timeline within one decoder
    /// must not use it.
    DropOlder(Timestamp),
    /// Drop content that is already past due while newer input is waiting to be decoded, e.g. a
    /// burst delivered by a live input that fell behind. The value is the queue sync point, so pts
    /// have to be on its timeline (as with live sync).
    ///
    /// A late frame is presented if nothing newer is known to come, so a stream that is behind
    /// keeps showing its newest content instead of freezing.
    DropPast(Instant),
}

/// Applies a [`PresentStrategy`] to the frames a video decoder returns.
pub(crate) struct VideoPresentFilter {
    strategy: PresentStrategy,
    /// Tells if more input is waiting for the decoder. Without it, input never counts as waiting.
    input: Option<DecoderInputProbe>,
    /// Newest frame below the threshold. Whether it is presented depends on the frames that
    /// follow it.
    held: Option<Frame>,
}

impl Default for VideoPresentFilter {
    fn default() -> Self {
        Self::new(PresentStrategy::Always, None)
    }
}

impl VideoPresentFilter {
    pub fn new(strategy: PresentStrategy, input: Option<DecoderInputProbe>) -> Self {
        Self {
            strategy,
            input,
            held: None,
        }
    }

    /// Call with the frames of every decode call, in the order the decoder returned them.
    pub fn filter(&mut self, frames: Vec<Frame>) -> Vec<Frame> {
        let mut output = Vec::with_capacity(frames.len() + 1);
        match self.strategy {
            PresentStrategy::Always => return frames,
            PresentStrategy::DropOlder(start) => {
                for frame in frames {
                    self.drop_older(start, frame, &mut output);
                }
            }
            PresentStrategy::DropPast(sync_point) => {
                for frame in frames {
                    self.drop_past(sync_point, frame, &mut output);
                }
                // Nothing waits to be decoded, so nothing newer is known to come. The next decode
                // call would block on input, so the held frame can't wait for it.
                if !self.is_input_waiting() {
                    output.extend(self.held.take());
                }
            }
        }
        output
    }

    /// Call with the frames of the final flush of the decoder.
    pub fn finish(&mut self, frames: Vec<Frame>) -> Vec<Frame> {
        let mut output = self.filter(frames);
        output.extend(self.held.take());
        output
    }

    fn drop_older(&mut self, start: Timestamp, frame: Frame, output: &mut Vec<Frame>) {
        if frame.pts < start {
            if let Some(held) = self.held.replace(frame) {
                trace!(pts=?held.pts, "Dropping frame before start");
            }
            return;
        }

        if let Some(held) = self.held.take() {
            match frame.pts == start {
                true => trace!(pts=?held.pts, "Dropping frame before start"),
                false => output.push(held),
            }
        }
        output.push(frame);
    }

    fn drop_past(&mut self, sync_point: Instant, frame: Frame, output: &mut Vec<Frame>) {
        // A newer frame decides about the held one: if the newer one is late too, it replaces
        // it, otherwise the held one is what should be visible until the newer one is due.
        if frame.pts < sync_point.timestamp_now() {
            if let Some(held) = self.held.replace(frame) {
                trace!(pts=?held.pts, "Dropping late frame");
            }
        } else {
            output.extend(self.held.take());
            output.push(frame);
        }
    }

    fn is_input_waiting(&self) -> bool {
        self.input.as_ref().is_some_and(|input| !input.is_empty())
    }
}

/// Applies a [`PresentStrategy`] to the batches an audio decoder returns.
///
/// Batches are dropped only if they end before the threshold. Batches that overlap it are kept
/// whole, the mixer drops the part before it. There is no "newest content" to keep like for
/// video: a batch that is entirely in the past would not be played anyway.
#[derive(Default)]
pub(crate) struct AudioPresentFilter {
    strategy: PresentStrategy,
}

impl AudioPresentFilter {
    pub fn new(strategy: PresentStrategy) -> Self {
        Self { strategy }
    }

    pub fn filter(&self, mut batches: Vec<InputAudioSamples>) -> Vec<InputAudioSamples> {
        let threshold = match self.strategy {
            PresentStrategy::Always => return batches,
            PresentStrategy::DropOlder(start) => start,
            PresentStrategy::DropPast(sync_point) => sync_point.timestamp_now(),
        };
        batches.retain(|batch| {
            let keep = batch.end_pts() > threshold;
            if !keep {
                trace!(pts=?batch.start_pts, "Dropping audio batch");
            }
            keep
        });
        batches
    }
}
