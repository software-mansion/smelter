use std::sync::Arc;
use tracing::warn;

use smelter_render::error::ErrorStack;

use crate::pipeline::{
    decoder::{
        AudioDecoder, AudioPresentFilter, DecoderStatsSender, EncodedInputEvent, VideoDecoder,
        VideoPresentFilter,
    },
    utils::input_sync::TrackKind,
};

use crate::prelude::*;

pub(crate) struct VideoDecoderStream<Decoder, Source>
where
    Decoder: VideoDecoder,
    Source: Iterator<Item = PipelineEvent<EncodedInputEvent>>,
{
    decoder: Decoder,
    present_filter: VideoPresentFilter,
    stats: DecoderStatsSender,
    source: Source,
}

impl<Decoder, Source> VideoDecoderStream<Decoder, Source>
where
    Decoder: VideoDecoder,
    Source: Iterator<Item = PipelineEvent<EncodedInputEvent>>,
{
    pub fn new(
        ctx: Arc<PipelineCtx>,
        input_ref: Ref<InputId>,
        source: Source,
        present_filter: VideoPresentFilter,
    ) -> Result<Self, DecoderInitError> {
        let decoder = Decoder::new(&ctx, None)?;
        Ok(Self {
            decoder,
            present_filter,
            stats: DecoderStatsSender::new(&ctx, input_ref, TrackKind::Video),
            source,
        })
    }
}

impl<Decoder, Source> Iterator for VideoDecoderStream<Decoder, Source>
where
    Decoder: VideoDecoder,
    Source: Iterator<Item = PipelineEvent<EncodedInputEvent>>,
{
    type Item = Vec<Frame>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.source.next() {
            Some(PipelineEvent::Data(event)) => {
                self.stats.on_event(&event);
                let frames = self.decoder.decode(event);
                Some(self.present_filter.filter(frames))
            }
            Some(PipelineEvent::EOS) | None => {
                let frames = self.present_filter.finish(self.decoder.flush());
                match frames.is_empty() {
                    false => Some(frames),
                    true => None,
                }
            }
        }
    }
}

pub(crate) struct AudioDecoderStream<Decoder, Source>
where
    Decoder: AudioDecoder,
    Source: Iterator<Item = PipelineEvent<EncodedInputEvent>>,
{
    decoder: Decoder,
    present_filter: AudioPresentFilter,
    stats: DecoderStatsSender,
    source: Source,
}

impl<Decoder, Source> AudioDecoderStream<Decoder, Source>
where
    Decoder: AudioDecoder,
    Source: Iterator<Item = PipelineEvent<EncodedInputEvent>>,
{
    pub fn new(
        ctx: Arc<PipelineCtx>,
        input_ref: Ref<InputId>,
        options: Decoder::Options,
        source: Source,
        present_filter: AudioPresentFilter,
    ) -> Result<Self, DecoderInitError> {
        let decoder = Decoder::new(&ctx, options)?;
        Ok(Self {
            decoder,
            present_filter,
            stats: DecoderStatsSender::new(&ctx, input_ref, TrackKind::Audio),
            source,
        })
    }
}

impl<Decoder, Source> Iterator for AudioDecoderStream<Decoder, Source>
where
    Decoder: AudioDecoder,
    Source: Iterator<Item = PipelineEvent<EncodedInputEvent>>,
{
    type Item = Vec<InputAudioSamples>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.source.next() {
            Some(PipelineEvent::Data(event)) => {
                self.stats.on_event(&event);
                match self.decoder.decode(event) {
                    Ok(samples) => Some(self.present_filter.filter(samples)),
                    Err(err) => {
                        warn!(
                            "Audio decoder error: {}",
                            ErrorStack::new(&err).into_string()
                        );
                        Some(vec![])
                    }
                }
            }
            Some(PipelineEvent::EOS) | None => {
                let samples = self.present_filter.filter(self.decoder.flush());
                match samples.is_empty() {
                    false => Some(samples),
                    true => None,
                }
            }
        }
    }
}
