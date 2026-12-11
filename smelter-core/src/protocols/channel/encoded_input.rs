use core::fmt;
use std::time::Duration;

use crossbeam_channel::{SendError, SendTimeoutError, TrySendError};

use crate::{
    pipeline::decoder::EncodedInputEvent,
    utils::channel::{self, Sender},
};

use crate::prelude::*;

pub struct EncodedInputChunk {
    pub data: bytes::Bytes,
    pub pts: Timestamp,
    pub dts: Option<Timestamp>,
    pub kind: MediaKind,
}

impl fmt::Debug for EncodedInputChunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let len = self.data.len();
        let first_bytes = &self.data[0..usize::min(10, len)];
        f.debug_struct("EncodedChunk")
            .field("data", &format!("len={len}, {first_bytes:?}"))
            .field("pts", &self.pts)
            .field("dts", &self.dts)
            .field("kind", &self.kind)
            .finish()
    }
}

/// Options to configure input that receives encoded audio and video chunks via channels.
#[derive(Debug, Clone)]
pub struct EncodedDataInputOptions {
    /// Decoder for the video track. `None` means the input has no video.
    pub video: Option<VideoDecoderOptions>,
    /// Decoder for the audio track. `None` means the input has no audio.
    pub audio: Option<AudioDecoderOptions>,
    pub required: bool,
    /// Defines how PTS of delivered chunks maps onto the queue timeline. PTS values are passed
    /// through decoders to the queue unchanged.
    pub offset: QueueTrackGroupOffset,
}

/// Senders are connected to decoder threads. Dropping all clones of a sender signals end of
/// stream for that track.
#[derive(Debug)]
pub struct EncodedDataInputSender {
    pub video: Option<EncodedChunkSender>,
    pub audio: Option<EncodedChunkSender>,
}

/// Sends encoded chunks of a single track to its decoder.
///
/// Every chunk has to hold a whole unit of the codec: for H264 one access unit in Annex B
/// format, for VP8/VP9 one frame, for Opus one packet, for AAC one raw AAC frame (no ADTS).
///
/// The channel is bounded by the PTS range of buffered chunks, `send` blocks when the decoder
/// falls behind.
#[derive(Debug, Clone)]
pub struct EncodedChunkSender {
    sender: Sender<PipelineEvent<EncodedInputEvent>>,
}

impl EncodedChunkSender {
    pub(crate) fn new(sender: Sender<PipelineEvent<EncodedInputEvent>>) -> Self {
        Self { sender }
    }

    /// Blocks until there is room in the channel. Fails if the input was unregistered.
    pub fn send(&self, chunk: EncodedInputChunk) -> Result<(), SendError<EncodedInputChunk>> {
        self.sender
            .send(wrap(chunk))
            .map_err(|channel::SendError(event)| SendError(unwrap(event)))
    }

    /// Fails immediately if the channel is full or the input was unregistered.
    pub fn try_send(
        &self,
        chunk: EncodedInputChunk,
    ) -> Result<(), TrySendError<EncodedInputChunk>> {
        self.sender.try_send(wrap(chunk)).map_err(|err| match err {
            channel::TrySendError::Full(event) => TrySendError::Full(unwrap(event)),
            channel::TrySendError::Disconnected(event) => TrySendError::Disconnected(unwrap(event)),
        })
    }

    /// Blocks until there is room in the channel or the timeout elapses. Fails if the input
    /// was unregistered.
    pub fn send_timeout(
        &self,
        chunk: EncodedInputChunk,
        timeout: Duration,
    ) -> Result<(), SendTimeoutError<EncodedInputChunk>> {
        self.sender
            .send_timeout(wrap(chunk), timeout)
            .map_err(|err| match err {
                channel::SendTimeoutError::Timeout(event) => {
                    SendTimeoutError::Timeout(unwrap(event))
                }
                channel::SendTimeoutError::Disconnected(event) => {
                    SendTimeoutError::Disconnected(unwrap(event))
                }
            })
    }
}

fn wrap(chunk: EncodedInputChunk) -> PipelineEvent<EncodedInputEvent> {
    PipelineEvent::Data(EncodedInputEvent::Chunk(chunk))
}

fn unwrap(event: PipelineEvent<EncodedInputEvent>) -> EncodedInputChunk {
    match event {
        PipelineEvent::Data(EncodedInputEvent::Chunk(chunk)) => chunk,
        _ => unreachable!("Only chunks are sent through EncodedChunkSender"),
    }
}
