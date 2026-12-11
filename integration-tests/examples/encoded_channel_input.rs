#![recursion_limit = "256"]

use core::panic;
use std::{
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use integration_tests::{media::TestSample, paths::integration_tests_root};
use smelter::{config::read_config, logger, state::pipeline_options_from_config};
use smelter_core::{codecs::*, event::Event, protocols::*, *};
use smelter_render::{
    InputId, OutputId, Resolution,
    error::ErrorStack,
    scene::{Component, InputStreamComponent, Scene},
};

const RESOLUTION: Resolution = Resolution {
    width: 1280,
    height: 720,
};

// Start pipeline with input that receives encoded video/audio via Rust channels.
//
// Encoded chunks are produced by a second pipeline:
// - source pipeline: MP4 file -> encoded channel output
// - main pipeline: encoded channel input -> MP4 file
fn main() {
    ffmpeg_next::format::network::init();
    let config = read_config();
    logger::init_logger(config.logger.clone());
    let root_dir = integration_tests_root();

    let source_pipeline = new_pipeline(&config);
    let pipeline = new_pipeline(&config);

    let mp4_input_id = InputId("mp4_input".into());
    let encoded_output_id = OutputId("encoded_output".into());
    let encoded_input_id = InputId("encoded_input".into());
    let mp4_output_id = OutputId("mp4_output".into());

    // Source pipeline: MP4 file -> encoded channel output
    Pipeline::register_input(
        &source_pipeline,
        mp4_input_id.clone(),
        RegisterInputOptions::Mp4(Mp4InputOptions {
            source: Mp4InputSource::File(
                TestSample::BigBuckBunnyH264AAC
                    .ensure_path()
                    .unwrap()
                    .into(),
            ),
            should_loop: false,
            video_decoders: Mp4InputVideoDecoders {
                h264: Some(VideoDecoderOptions::FfmpegH264),
            },
            seek: None,
            offset: Some(Duration::ZERO),
            queue_options: QueueInputOptions {
                required: true,
                ..Default::default()
            },
        }),
    )
    .unwrap();

    let encoded_output = Pipeline::register_encoded_data_output(
        &source_pipeline,
        encoded_output_id.clone(),
        RegisterEncodedDataOutputOptions {
            output_options: EncodedDataOutputOptions {
                video: Some(VideoEncoderOptions::FfmpegH264(FfmpegH264EncoderOptions {
                    encoder_name: None,
                    bitrate: None,
                    keyframe_interval: Duration::from_millis(5000),
                    resolution: RESOLUTION,
                    pixel_format: OutputPixelFormat::YUV420P,
                    raw_options: vec![("preset".into(), "ultrafast".into())],
                    // Decoder of the encoded input expects Annex B
                    bitstream_format: H264BitstreamFormat::AnnexB,
                    low_latency: false,
                })),
                audio: Some(AudioEncoderOptions::Opus(OpusEncoderOptions {
                    channels: AudioChannels::Stereo,
                    preset: OpusEncoderPreset::Voip,
                    sample_rate: 48000,
                    forward_error_correction: false,
                    packet_loss: 0,
                })),
            },
            video: Some(RegisterOutputVideoOptions {
                initial: input_scene(&mp4_input_id),
            }),
            audio: Some(audio_options(&mp4_input_id)),
        },
    )
    .unwrap();

    // Main pipeline: encoded channel input -> MP4 file
    let sender = Pipeline::register_encoded_data_input(
        &pipeline,
        encoded_input_id.clone(),
        EncodedDataInputOptions {
            video: Some(VideoDecoderOptions::FfmpegH264),
            audio: Some(AudioDecoderOptions::Opus),
            required: true,
            offset: QueueTrackGroupOffset::FromStart(Duration::ZERO),
        },
    )
    .unwrap();

    Pipeline::register_output(
        &pipeline,
        mp4_output_id.clone(),
        RegisterOutputOptions {
            output_options: ProtocolOutputOptions::Mp4(Mp4OutputOptions {
                output_path: root_dir
                    .join("examples/encoded_channel_input_output.mp4")
                    .into(),
                video: Some(VideoEncoderOptions::FfmpegH264(FfmpegH264EncoderOptions {
                    encoder_name: None,
                    bitrate: None,
                    keyframe_interval: Duration::from_millis(5000),
                    resolution: RESOLUTION,
                    pixel_format: OutputPixelFormat::YUV420P,
                    raw_options: vec![("preset".into(), "ultrafast".into())],
                    bitstream_format: H264BitstreamFormat::Avcc,
                    low_latency: false,
                })),
                audio: Some(AudioEncoderOptions::FdkAac(FdkAacEncoderOptions {
                    channels: AudioChannels::Stereo,
                    sample_rate: 48000,
                    bitstream_format: AacBitstreamFormat::Raw,
                })),
                raw_options: vec![],
                start_at: None,
            }),
            video: Some(RegisterOutputVideoOptions {
                initial: input_scene(&encoded_input_id),
            }),
            audio: Some(audio_options(&encoded_input_id)),
        },
    )
    .unwrap();

    let events = pipeline.lock().unwrap().subscribe_pipeline_events();

    Pipeline::start(&pipeline);
    Pipeline::start(&source_pipeline);

    let EncodedDataInputSender { video, audio } = sender;
    let (video, audio) = (video.unwrap(), audio.unwrap());
    let forward = thread::spawn(move || {
        for event in encoded_output.receiver.iter() {
            let EncodedOutputEvent::Data(chunk) = event else {
                continue;
            };
            let sender = match chunk.kind {
                MediaKind::Video(_) => &video,
                MediaKind::Audio(_) => &audio,
            };
            let chunk = EncodedInputChunk {
                data: chunk.data,
                pts: chunk.pts,
                dts: chunk.dts,
                kind: chunk.kind,
            };
            if sender.send(chunk).is_err() {
                return;
            }
        }
        // Senders are dropped here, which signals EOS on the encoded input.
    });

    thread::sleep(Duration::from_secs(20));

    // Closes the encoded output channel, so the forwarding thread finishes.
    source_pipeline
        .lock()
        .unwrap()
        .unregister_output(&encoded_output_id)
        .unwrap();
    forward.join().unwrap();

    // Give decoders time to process remaining chunks, then finish the MP4 output and wait
    // until the file is written.
    thread::sleep(Duration::from_secs(2));
    pipeline
        .lock()
        .unwrap()
        .unregister_output(&mp4_output_id)
        .unwrap();
    for event in events.iter() {
        if let Event::OutputDone(output_id) = event
            && output_id == mp4_output_id
        {
            break;
        }
    }
}

fn new_pipeline(config: &smelter::config::Config) -> Arc<Mutex<Pipeline>> {
    let pipeline = Pipeline::new(PipelineOptions {
        whip_whep_server: PipelineWhipWhepServerOptions::Disable,
        rtmp_server: PipelineRtmpServerOptions::Disable,
        ..pipeline_options_from_config(config, &None)
    })
    .unwrap_or_else(|err| {
        panic!(
            "Failed to start compositor.\n{}",
            ErrorStack::new(&err).into_string()
        )
    });
    Arc::new(Mutex::new(pipeline))
}

fn input_scene(input_id: &InputId) -> Scene {
    Scene::ComponentTree(Component::InputStream(InputStreamComponent {
        id: None,
        input_id: input_id.clone(),
    }))
}

fn audio_options(input_id: &InputId) -> RegisterOutputAudioOptions {
    RegisterOutputAudioOptions {
        initial: AudioMixerConfig {
            inputs: vec![AudioMixerInputConfig {
                input_id: input_id.clone(),
                volume: 1.0,
            }],
        },
        mixing_strategy: AudioMixingStrategy::SumClip,
        channels: AudioChannels::Stereo,
    }
}
