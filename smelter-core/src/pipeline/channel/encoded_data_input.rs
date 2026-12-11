use std::{sync::Arc, time::Duration};

use crate::{
    QueueInputOptions,
    pipeline::{
        decoder::{
            DecoderThreadHandle, PresentPolicy,
            decoder_thread_audio::{AudioDecoderThread, AudioDecoderThreadOptions},
            decoder_thread_video::{VideoDecoderThread, VideoDecoderThreadOptions},
            fdk_aac::FdkAacDecoder,
            ffmpeg_h264::FfmpegH264Decoder,
            ffmpeg_vp8::FfmpegVp8Decoder,
            ffmpeg_vp9::FfmpegVp9Decoder,
            libopus::OpusDecoder,
            vulkan_h264::VulkanH264Decoder,
        },
        input::Input,
        utils::H264AvccToAnnexB,
    },
    queue::{QueueInput, QueueSender, QueueTrackGroupOptions},
    utils::InitializableThread,
};

use crate::prelude::*;

/// Capacity (PTS range of buffered chunks) of the channel between the caller and a decoder.
const CHUNK_BUFFER_DURATION: Duration = Duration::from_secs(1);

/// EncodedData input - receives encoded video and audio chunks via in-process channels,
/// decodes them, and feeds frames/samples into the queue.
///
/// ## Timestamps
///
/// - Queue track groups are created immediately, with the `QueueTrackGroupOffset` provided in
///   options.
/// - PTS of chunks is not modified, decoded frames/samples keep it. Caller is responsible for
///   producing PTS values that match the selected offset mode:
///   - `QueueTrackGroupOffset::Pts(offset)` - PTS relative to `sync_point + offset`
///   - `QueueTrackGroupOffset::FromStart(offset)` - PTS of first frame should be zero
///   - `QueueTrackGroupOffset::None` - PTS of first frame should be zero
/// - End of stream is signaled by dropping the sender.
///
/// ### Unsupported scenarios
/// - If ahead of time processing is enabled, initial registration will happen on pts already
///   processed by the queue, but queue will wait and eventually stream will show up, with
///   the portion at the start cut off.
pub struct EncodedDataInput;

impl EncodedDataInput {
    pub fn new_input(
        ctx: Arc<PipelineCtx>,
        input_ref: Ref<InputId>,
        options: EncodedDataInputOptions,
    ) -> Result<(Input, EncodedDataInputSender, QueueInput), InputInitError> {
        if options.video == Some(VideoDecoderOptions::VulkanH264)
            && !ctx.graphics_context.has_vulkan_decoder_support()
        {
            return Err(InputInitError::DecoderError(
                DecoderInitError::VulkanContextRequiredForVulkanDecoder,
            ));
        }

        let queue_input = QueueInput::new(
            &ctx,
            &input_ref,
            QueueInputOptions {
                required: options.required,
                ..Default::default()
            },
        );
        queue_input.set_stale_frame_timeout(ctx.stale_frame_timeout);
        let (video_sender, audio_sender) =
            queue_input.queue_new_track_group(QueueTrackGroupOptions {
                video: options.video.is_some(),
                audio: options.audio.is_some(),
                offset: options.offset,
            });

        let video = match (options.video, video_sender) {
            (Some(decoder), Some(sender)) => {
                Some(spawn_video_decoder(&ctx, &input_ref, decoder, sender)?)
            }
            _ => None,
        };
        let audio = match (options.audio, audio_sender) {
            (Some(decoder), Some(sender)) => {
                Some(spawn_audio_decoder(&ctx, &input_ref, decoder, sender)?)
            }
            _ => None,
        };

        Ok((
            Input::EncodedDataChannel,
            EncodedDataInputSender {
                video: video.map(|handle| EncodedChunkSender::new(handle.chunk_sender)),
                audio: audio.map(|handle| EncodedChunkSender::new(handle.chunk_sender)),
            },
            queue_input,
        ))
    }
}

fn spawn_video_decoder(
    ctx: &Arc<PipelineCtx>,
    input_ref: &Ref<InputId>,
    decoder: VideoDecoderOptions,
    frame_sender: QueueSender<Frame>,
) -> Result<DecoderThreadHandle, DecoderInitError> {
    let options = VideoDecoderThreadOptions::<H264AvccToAnnexB> {
        ctx: ctx.clone(),
        input_ref: input_ref.clone(),
        transformer: None,
        frame_sender,
        input_buffer_size: CHUNK_BUFFER_DURATION,
        present_policy: PresentPolicy::Always,
    };
    let input_ref = input_ref.clone();
    match decoder {
        VideoDecoderOptions::FfmpegH264 => {
            VideoDecoderThread::<FfmpegH264Decoder, _>::spawn(input_ref, options)
        }
        VideoDecoderOptions::FfmpegVp8 => {
            VideoDecoderThread::<FfmpegVp8Decoder, _>::spawn(input_ref, options)
        }
        VideoDecoderOptions::FfmpegVp9 => {
            VideoDecoderThread::<FfmpegVp9Decoder, _>::spawn(input_ref, options)
        }
        VideoDecoderOptions::VulkanH264 => {
            VideoDecoderThread::<VulkanH264Decoder, _>::spawn(input_ref, options)
        }
    }
}

fn spawn_audio_decoder(
    ctx: &Arc<PipelineCtx>,
    input_ref: &Ref<InputId>,
    decoder: AudioDecoderOptions,
    samples_sender: QueueSender<InputAudioSamples>,
) -> Result<DecoderThreadHandle, DecoderInitError> {
    match decoder {
        AudioDecoderOptions::Opus => AudioDecoderThread::<OpusDecoder>::spawn(
            input_ref.clone(),
            AudioDecoderThreadOptions {
                ctx: ctx.clone(),
                input_ref: input_ref.clone(),
                decoder_options: OpusDecoderOptions { opus_head: None },
                samples_sender,
                input_buffer_size: CHUNK_BUFFER_DURATION,
                present_policy: PresentPolicy::Always,
            },
        ),
        AudioDecoderOptions::FdkAac(decoder_options) => AudioDecoderThread::<FdkAacDecoder>::spawn(
            input_ref.clone(),
            AudioDecoderThreadOptions {
                ctx: ctx.clone(),
                input_ref: input_ref.clone(),
                decoder_options,
                samples_sender,
                input_buffer_size: CHUNK_BUFFER_DURATION,
                present_policy: PresentPolicy::Always,
            },
        ),
    }
}
