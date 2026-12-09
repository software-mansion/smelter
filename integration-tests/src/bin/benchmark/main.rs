use std::{fs, sync::Arc, time::Duration};

use benchmark::{Benchmark, EncoderOptions};
use benchmark_pass::{InputFile, InputFileKind, SingleBenchmarkPass};
use clap::Parser;
use smelter_core::graphics_context::{GraphicsContext, GraphicsContextOptions};

use scenes::TILES_1_TO_N;
use smelter::{
    config::{LoggerConfig, read_config},
    logger,
};
use smelter_render::RenderingMode;
use suite::{full_benchmark_suite, minimal_benchmark_suite};
use tracing::{info, warn};

mod args;
mod benchmark;
mod benchmark_pass;
mod maximize_iter;
mod scenes;
mod suite;
mod utils;

use args::{Args, BenchmarkSuite, NumericArgument, Resolution, ResolutionArgument, VideoEncoder};
use utils::{ensure_default_mp4, generate_yuv_from_mp4};

use crate::suite::{
    c5_docs_benchmark_suite, decoder_only_benchmark_suite, encoder_only_benchmark_suite,
    g4dn_docs_benchmark_suite, high_res_benchmark_suite, vulkan_only_benchmark_suite,
};

fn main() {
    let args = Args::parse();
    let config = read_config();
    ffmpeg_next::format::network::init();
    let logger_config = LoggerConfig {
        stdio_level: "smelter_core=error,gpu-video=info,benchmark=info".into(),
        ..config.logger
    };
    logger::init_logger(logger_config);

    let ctx = GraphicsContext::new(GraphicsContextOptions {
        features: wgpu::Features::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING,
        ..Default::default()
    })
    .unwrap();

    if cfg!(debug_assertions) {
        warn!(
            "This benchmark is running in debug mode. Make sure to run in release mode for reliable results."
        );
    }

    let benchmarks = match args.suite {
        BenchmarkSuite::Full => full_benchmark_suite(&ctx),
        BenchmarkSuite::Minimal => minimal_benchmark_suite(&ctx),
        BenchmarkSuite::VulkanOnly => vulkan_only_benchmark_suite(&ctx),
        BenchmarkSuite::EncoderOnly => encoder_only_benchmark_suite(&ctx),
        BenchmarkSuite::DecoderOnly => decoder_only_benchmark_suite(&ctx),
        BenchmarkSuite::HighRes => high_res_benchmark_suite(&ctx),
        BenchmarkSuite::AwsG4dnDocs => g4dn_docs_benchmark_suite(&ctx),
        BenchmarkSuite::AwsC5Docs => c5_docs_benchmark_suite(&ctx),
        BenchmarkSuite::None => benchmark_from_args(args.clone()),
    };

    let start = std::time::Instant::now();
    let results: Vec<_> = benchmarks
        .iter()
        .map(|benchmark| {
            info!("benchmark: {}", benchmark.id);
            let result = benchmark.run(&ctx);
            info!("benchmark {} took {:?}", benchmark.id, result.duration);
            result
        })
        .collect();
    let total_duration = start.elapsed();

    std::thread::sleep(std::time::Duration::from_millis(250));

    if args.json {
        let value = serde_json::Value::Array(results.iter().map(|r| r.json()).collect());
        println!("{}", serde_json::to_string_pretty(&value).unwrap())
    } else {
        for result in &results {
            println!("{}", result.text())
        }
        println!("total duration: {total_duration:?}");
    }

    if let Some(path) = args.json_file {
        let value = serde_json::Value::Array(results.iter().map(|r| r.json()).collect());
        fs::write(path, serde_json::to_string_pretty(&value).unwrap()).unwrap()
    };
}

fn benchmark_from_args(args: Args) -> Vec<Benchmark> {
    let input_path = args
        .input_path
        .clone()
        .unwrap_or_else(|| ensure_default_mp4().unwrap());
    [Benchmark {
        id: "from_args",
        bench_pass_builder: Arc::new(Box::new(move |value: u64| {
            let (input_count, output_count, framerate, output_resolution) = match (
                args.input_count,
                args.output_count,
                args.framerate,
                args.output_resolution,
            ) {
                (
                    NumericArgument::Maximize,
                    NumericArgument::Constant(output_count),
                    NumericArgument::Constant(framerate),
                    ResolutionArgument::Constant(output_resolution),
                ) => (value, output_count, framerate, output_resolution),
                (
                    NumericArgument::Constant(input_count),
                    NumericArgument::Maximize,
                    NumericArgument::Constant(framerate),
                    ResolutionArgument::Constant(output_resolution),
                ) => (input_count, value, framerate, output_resolution),
                (
                    NumericArgument::Constant(input_count),
                    NumericArgument::Constant(output_count),
                    NumericArgument::Maximize,
                    ResolutionArgument::Constant(output_resolution),
                ) => (input_count, output_count, value, output_resolution),
                (
                    NumericArgument::Constant(input_count),
                    NumericArgument::Constant(output_count),
                    NumericArgument::Constant(framerate),
                    ResolutionArgument::Maximize,
                ) => (
                    input_count,
                    output_count,
                    framerate,
                    Resolution {
                        width: 256 * value as usize,
                        height: 144 * value as usize,
                    },
                ),
                (_, _, _, _) => panic!("Exactly one maximize is required"),
            };

            SingleBenchmarkPass {
                builder: TILES_1_TO_N.builder,
                resources: vec![],

                input_count,
                output_count,
                framerate,
                output_resolution,

                input_file: InputFile {
                    label: "from_args",
                    kind: match args.disable_decoder {
                        true => InputFileKind::Raw(generate_yuv_from_mp4(&input_path).unwrap()),
                        false => InputFileKind::Mp4(input_path.clone()),
                    },
                },
                encoder: match args.disable_encoder {
                    true => EncoderOptions::Disabled,
                    false => match args.video_encoder {
                        VideoEncoder::FfmpegH264 => EncoderOptions::FfmpegH264(args.encoder_preset),
                        VideoEncoder::VulkanH264 => EncoderOptions::VulkanH264,
                    },
                },

                decoder: args.video_decoder.into(),

                warm_up_time: Duration::from_secs(2),
                rendering_mode: RenderingMode::GpuOptimized,
            }
        })),
    }]
    .into()
}
