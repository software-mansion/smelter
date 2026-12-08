use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{Value as JsonValue, json};
use smelter_core::graphics_context::GraphicsContext;
use tracing::{error, info};

use crate::{
    args::EncoderPreset,
    benchmark_pass::SingleBenchmarkPass,
    maximize_iter::{MaximizeIter, MaximizeU64},
};

#[derive(Debug, Clone, Copy)]
pub enum EncoderOptions {
    FfmpegH264(EncoderPreset),
    VulkanH264,
    Disabled,
}

type BenchPassBuilder = Box<dyn Fn(u64) -> SingleBenchmarkPass>;

#[derive(Clone)]
pub struct Benchmark {
    pub id: &'static str,
    pub bench_pass_builder: Arc<BenchPassBuilder>,
}

pub struct BenchmarkResult {
    pub id: &'static str,
    pub pass: Option<SingleBenchmarkPass>,
    /// Max found by the short checks, before confirming it with long runs.
    pub short_check_pass: Option<SingleBenchmarkPass>,
    /// How long the whole benchmark took (short checks and confirmation runs).
    pub duration: Duration,
}

/// Duration of a single run while searching for the max value.
const SHORT_CHECK_DURATION: Duration = Duration::from_secs(10);
/// Duration of a single confirmation run.
const CONFIRM_DURATION: Duration = Duration::from_secs(300);
/// How many consecutive long runs have to pass to confirm a value.
const CONFIRM_RUNS: u32 = 2;
/// How far above the first value that failed the short checks the confirmation starts.
const CONFIRM_START_OFFSET: u64 = 1;

impl Benchmark {
    /// Finds the max value that passes the short checks. Then, starting `CONFIRM_START_OFFSET`
    /// above the first value that failed, runs long checks of `CONFIRM_DURATION`, going one value
    /// down on failure, until a value passes `CONFIRM_RUNS` times in a row.
    pub fn run(&self, ctx: &GraphicsContext) -> BenchmarkResult {
        let start = Instant::now();
        let mut maximizer = MaximizeU64::new(1);

        let mut last_valid = None;
        let mut prev_success = true;
        while let Some(current) = maximizer.next(prev_success) {
            let pass = self.build_pass(current);
            prev_success = run_pass(&pass, ctx, SHORT_CHECK_DURATION);
            if prev_success {
                last_valid = Some((current, pass));
            }
        }

        let Some((max_value, short_check_pass)) = last_valid else {
            return BenchmarkResult {
                id: self.id,
                pass: None,
                short_check_pass: None,
                duration: start.elapsed(),
            };
        };

        // The short checks end with `max_value` passing and `max_value + 1` failing. Start
        // confirming a bit above that failing value, in case the short checks were pessimistic.
        let confirm_start = max_value + 1 + CONFIRM_START_OFFSET;
        let mut confirmed = None;
        'values: for value in (1..=confirm_start).rev() {
            for run in 1..=CONFIRM_RUNS {
                info!("confirm value {value}, run {run}/{CONFIRM_RUNS} ({CONFIRM_DURATION:?})");
                let pass = self.build_pass(value);
                if !run_pass(&pass, ctx, CONFIRM_DURATION) {
                    continue 'values;
                }
                if run == CONFIRM_RUNS {
                    confirmed = Some(pass);
                    break 'values;
                }
            }
        }

        BenchmarkResult {
            id: self.id,
            pass: confirmed,
            short_check_pass: Some(short_check_pass),
            duration: start.elapsed(),
        }
    }

    fn build_pass(&self, value: u64) -> SingleBenchmarkPass {
        let mut pass = (*self.bench_pass_builder)(value);
        // add first 30 frames to warm_up_time
        pass.warm_up_time += Duration::from_secs_f64(30.0 / pass.framerate as f64);
        pass
    }
}

fn run_pass(pass: &SingleBenchmarkPass, ctx: &GraphicsContext, check_duration: Duration) -> bool {
    let start = Instant::now();
    let success = match pass.run(ctx.clone(), check_duration) {
        Ok(is_success) => is_success,
        Err(err) => {
            error!("Benchmark pass failed: {:#}", err);
            false
        }
    };
    let status_str = match success {
        true => "PASS",
        false => "FAIL",
    };
    info!(
        "{} [{:?} check, took {:?}]: ({:?})",
        status_str,
        check_duration,
        start.elapsed(),
        pass
    );
    success
}

impl BenchmarkResult {
    pub fn json(&self) -> JsonValue {
        let mut value = json!({
          "id": self.id,
          "config": pass_json(self.pass.as_ref()),
          "duration_secs": self.duration.as_secs_f64(),
        });
        if let Some(pass) = &self.short_check_pass {
            value["short_check_config"] = pass_json(Some(pass));
        }
        value
    }

    pub fn text(&self) -> String {
        let mut text = format!("id: {:?}\nresult: {:?}\n", self.id, self.pass);
        if let Some(short) = &self.short_check_pass {
            text += &format!("short check result: {short:?}\n");
        }
        text += &format!("duration: {:?}\n", self.duration);
        text
    }
}

fn pass_json(pass: Option<&SingleBenchmarkPass>) -> JsonValue {
    match pass {
        Some(pass) => json!({
          "input_count": format!("{:?}", pass.input_count),
          "output_count": format!("{:?}", pass.output_count),
          "framerate": format!("{:?}", pass.framerate),
          "output_resolution": match pass.output_resolution.matching_preset() {
              Some(preset) => format!("{preset:?}"),
              None => format!("{:?}", pass.output_resolution),
          },
          "input_file": pass.input_file.label,
          "encoder": format!("{:?}", pass.encoder),
          "decoder": format!("{:?}", pass.decoder),
        }),
        None => JsonValue::Null,
    }
}
