use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::{
    DecoderEvent, EncodedInputChunk, ParserErrorH264, ParserErrorH265, ReferenceManagementError,
    VideoBackendError,
    device::CorruptedStateHandling,
    parser::{
        decoder_instructions::{DecoderInstruction, compile_to_decoder_instructions},
        h264::{AccessUnit, ParserH264},
        h265::{
            AccessUnitH265, ParserH265,
            reference_manager::{DecoderInstructionH265, ReferenceContextH265},
        },
        reference_manager::ReferenceContext,
    },
};

#[cfg(feature = "wgpu")]
mod wgpu_api;

#[cfg(all(test, supported))]
mod h265_gpu_tests;

#[cfg(feature = "wgpu")]
pub use wgpu_api::*;

pub(crate) trait VideoDecoderBackend: Send {
    fn process_event_bytes(
        &mut self,
        event: DecoderEvent<'_, AccessUnit>,
    ) -> Result<(), VideoDecoderError>;
}

pub(crate) trait VideoDecoderBackendH265: Send {
    fn process_event_bytes(
        &mut self,
        event: DecoderEvent<'_, AccessUnitH265>,
    ) -> Result<(), VideoDecoderError>;
}

pub(crate) struct EventProcessorH265 {
    parser: ParserH265,
    reference_ctx: ReferenceContextH265,
    decode_failed: Arc<AtomicBool>,
}

impl EventProcessorH265 {
    pub(crate) fn new(
        parser: ParserH265,
        corrupted_state_handling: CorruptedStateHandling,
    ) -> Self {
        Self {
            parser,
            reference_ctx: ReferenceContextH265::new(corrupted_state_handling),
            decode_failed: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn decode_failed_flag(&self) -> Arc<AtomicBool> {
        self.decode_failed.clone()
    }

    pub(crate) fn process_event(
        &mut self,
        event: DecoderEvent<'_, AccessUnitH265>,
    ) -> Result<Vec<DecoderInstructionH265>, VideoDecoderError> {
        if self.decode_failed.swap(false, Ordering::Relaxed) {
            self.reference_ctx.mark_corrupted_state();
        }

        let access_units = match event {
            DecoderEvent::DecodeChunk(chunk) => self.parser.parse(chunk.data, chunk.pts)?,
            DecoderEvent::DecodeParsedFrame(au) => vec![au],
            DecoderEvent::SignalFrameEnd | DecoderEvent::Flush => self.parser.flush()?,
            DecoderEvent::SignalDataLoss => {
                self.parser.reset_stream_buffers();
                self.reference_ctx.mark_corrupted_state();
                return Ok(Vec::new());
            }
        };

        Ok(self.reference_ctx.compile_access_units(access_units)?)
    }
}

/// Turns decoder events into decoder instructions and keeps the parser and reference state.
///
/// Backends set the shared `decode_failed` flag from their completion threads when a submitted
/// frame fails to decode. The flag is consumed at the start of the next event, which marks the
/// reference state as corrupted.
pub(crate) struct EventProcessorH264 {
    parser: ParserH264,
    reference_ctx: ReferenceContext,
    decode_failed: Arc<AtomicBool>,
}

impl EventProcessorH264 {
    pub(crate) fn new(
        parser: ParserH264,
        corrupted_state_handling: CorruptedStateHandling,
    ) -> Self {
        Self {
            parser,
            reference_ctx: ReferenceContext::new(corrupted_state_handling),
            decode_failed: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn decode_failed_flag(&self) -> Arc<AtomicBool> {
        self.decode_failed.clone()
    }

    pub(crate) fn process_event(
        &mut self,
        event: DecoderEvent<'_, AccessUnit>,
    ) -> Result<Vec<DecoderInstruction>, VideoDecoderError> {
        if self.decode_failed.swap(false, Ordering::Relaxed) {
            self.reference_ctx.mark_corrupted_state();
        }

        let access_units = match event {
            DecoderEvent::DecodeChunk(chunk) => self.parser.parse(chunk.data, chunk.pts)?,
            DecoderEvent::DecodeParsedFrame(au) => vec![au],
            DecoderEvent::SignalFrameEnd | DecoderEvent::Flush => self.parser.flush()?,
            DecoderEvent::SignalDataLoss => {
                self.reference_ctx.mark_corrupted_state();
                return Ok(Vec::new());
            }
        };

        Ok(compile_to_decoder_instructions(
            &mut self.reference_ctx,
            access_units,
        )?)
    }
}

/// An H.264 (AVC) decoder that outputs frames stored as [`Vec<u8>`] with the raw pixel data.
pub struct BytesDecoderH264 {
    pub(crate) backend: Box<dyn VideoDecoderBackend>,
}

impl BytesDecoderH264 {
    /// The decoded frames are sent via the callback provided at creation.
    ///
    /// If [`DecoderParameters::max_in_flight_submissions`](crate::parameters::DecoderParameters::max_in_flight_submissions)
    /// decode submissions are already in flight, this blocks until all submissions above the limit finish.
    ///
    /// Calling this from within the provided callback can lead to a deadlock.
    pub fn decode(&mut self, frame: EncodedInputChunk<'_>) -> Result<(), VideoDecoderError> {
        self.process_event(DecoderEvent::DecodeChunk(frame))
    }

    /// Flush all frames from the decoder.
    /// This blocks until all frames have been sent via the provided callback.
    ///
    /// Make sure that this is done when you have the knowledge that no more frames will be coming
    /// that need to be presented before the already decoded frames.
    ///
    /// Calling this from within the provided callback can lead to a deadlock.
    pub fn flush(&mut self) -> Result<(), VideoDecoderError> {
        self.process_event(DecoderEvent::Flush)
    }

    /// Process a [`DecoderEvent`]. For most use cases, using [`Self::decode`] and [`Self::flush`] is enough.
    /// Use this only when you need more fine-grained control.
    ///
    /// If the provided event does any decoding operation and [`DecoderParameters::max_in_flight_submissions`](crate::parameters::DecoderParameters::max_in_flight_submissions)
    /// decode submissions are already in flight, this blocks until all submissions above the limit finish.
    ///
    /// Calling this from within the provided callback can lead to a deadlock.
    pub fn process_event(
        &mut self,
        event: DecoderEvent<'_, AccessUnit>,
    ) -> Result<(), VideoDecoderError> {
        self.backend.process_event_bytes(event)
    }
}

/// An H.265 (HEVC) decoder that outputs frames stored as [`Vec<u8>`] with the raw NV12 pixel data.
pub struct BytesDecoderH265 {
    pub(crate) backend: Box<dyn VideoDecoderBackendH265>,
}

impl BytesDecoderH265 {
    /// The decoded frames are sent via the callback provided at creation.
    ///
    /// If [`DecoderParametersH265::max_in_flight_submissions`](crate::parameters::DecoderParametersH265::max_in_flight_submissions)
    /// decode submissions are already in flight, this blocks until all submissions above the limit finish.
    ///
    /// Calling this from within the provided callback can lead to a deadlock.
    pub fn decode(&mut self, frame: EncodedInputChunk<'_>) -> Result<(), VideoDecoderError> {
        self.process_event(DecoderEvent::DecodeChunk(frame))
    }

    /// Flush all frames from the decoder.
    /// This blocks until all frames have been sent via the provided callback.
    ///
    /// Calling this from within the provided callback can lead to a deadlock.
    pub fn flush(&mut self) -> Result<(), VideoDecoderError> {
        self.process_event(DecoderEvent::Flush)
    }

    /// Process a [`DecoderEvent`].
    pub fn process_event(
        &mut self,
        event: DecoderEvent<'_, AccessUnitH265>,
    ) -> Result<(), VideoDecoderError> {
        self.backend.process_event_bytes(event)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum VideoDecoderError {
    #[error("The device does not support decoding")]
    DecoderUnsupported,

    #[error("Invalid input data for the decoder: {0}.")]
    InvalidInputData(String),

    #[error("H264 parser error: {0}")]
    ParserError(#[from] ParserErrorH264),

    #[error("H265 parser error: {0}")]
    ParserErrorH265(#[from] ParserErrorH265),

    #[error("Reference management error: {0}")]
    ReferenceManagementError(#[from] ReferenceManagementError),

    #[cfg(feature = "wgpu")]
    #[error(
        "VideoDevice was created without wgpu support. Initialize wgpu::Device using VideoAdapterExt::request_device_with_video_support"
    )]
    VideoDeviceWithoutWgpu,

    #[error("Decode submission timed out")]
    DecodeSubmissionTimeout,

    #[error("Decoder error: {0}")]
    BackendError(VideoBackendError),
}
