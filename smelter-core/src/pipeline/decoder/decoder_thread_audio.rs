use std::{marker::PhantomData, sync::Arc, time::Duration};

use tracing::warn;

use crate::{
    pipeline::decoder::{
        AudioDecoderStream, AudioPresentFilter, DecoderThreadHandle, PresentStrategy,
    },
    queue::QueueSender,
    utils::{InitializableThread, ThreadMetadata, channel::duration_bounded},
};

use crate::prelude::*;

use super::AudioDecoder;

pub(crate) struct AudioDecoderThreadOptions<Decoder: AudioDecoder> {
    pub ctx: Arc<PipelineCtx>,
    pub input_ref: Ref<InputId>,
    pub decoder_options: Decoder::Options,
    pub samples_sender: QueueSender<InputAudioSamples>,
    pub input_buffer_size: Duration,
    pub present_strategy: PresentStrategy,
}

pub(crate) struct AudioDecoderThread<Decoder: AudioDecoder> {
    stream: Box<dyn Iterator<Item = InputAudioSamples>>,
    samples_sender: QueueSender<InputAudioSamples>,
    _decoder: PhantomData<Decoder>,
}

impl<Decoder> InitializableThread for AudioDecoderThread<Decoder>
where
    Decoder: AudioDecoder + 'static,
{
    type InitOptions = AudioDecoderThreadOptions<Decoder>;

    type SpawnOutput = DecoderThreadHandle;
    type SpawnError = DecoderInitError;

    fn init(options: Self::InitOptions) -> Result<(Self, Self::SpawnOutput), Self::SpawnError> {
        let AudioDecoderThreadOptions {
            ctx,
            input_ref,
            decoder_options,
            samples_sender,
            input_buffer_size: buffer_size,
            present_strategy,
        } = options;

        let (chunk_sender, chunk_receiver) = duration_bounded(buffer_size);

        let decoded_stream = AudioDecoderStream::<Decoder, _>::new(
            ctx,
            input_ref,
            decoder_options,
            chunk_receiver.into_iter(),
            AudioPresentFilter::new(present_strategy),
        )?;

        let state = Self {
            stream: Box::new(decoded_stream.flatten()),
            samples_sender,
            _decoder: PhantomData,
        };
        let output = DecoderThreadHandle { chunk_sender };
        Ok((state, output))
    }

    fn run(self) {
        for event in self.stream {
            if self.samples_sender.send(event).is_err() {
                warn!("Failed to send decoded audio samples from decoder. Channel closed.");
                return;
            }
        }
    }

    fn metadata() -> ThreadMetadata {
        ThreadMetadata {
            thread_name: format!("Audio Decoder ({})", Decoder::LABEL),
            thread_instance_name: "Input".to_string(),
        }
    }
}
