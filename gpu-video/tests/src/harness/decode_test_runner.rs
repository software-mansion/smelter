use std::{collections::VecDeque, fs::File, io::Read};

use ffmpeg_next::codec::Id;
use gpu_video::{
    VideoAdapterExt,
    parameters::{DecoderParameters, DecoderParametersH265},
};

use crate::{
    Nv12Frame, RunnableTestCase, TestCase, TestRun, TestRunStatus, frame_data_diff,
    gpu_video_dumps_dir_path,
    harness::decoders::{
        Decoder, FfmpegDecoder, GvBytesDecoder, GvBytesDecoderH265, GvWgpuTexturesDecoder,
        GvWgpuTexturesDecoderH265,
    },
};

impl RunnableTestCase for TestCase<DecoderOptions> {
    fn supports_adapter(&self, adapter: &wgpu::Adapter) -> bool {
        adapter
            .video_adapter_info()
            .is_some_and(|info| match self.options {
                DecoderOptions::H264(_) => info.decode_capabilities.h264.is_some(),
                DecoderOptions::H265(_) => info.decode_capabilities.h265.is_some(),
            })
    }

    fn start<'a>(&'a self, device: &wgpu::Device, queue: &wgpu::Queue) -> Box<dyn TestRun + 'a> {
        let (reference_decoder, gv_decoders) = match self.options {
            DecoderOptions::H264(params) => (
                BufferedDecoder::from_decoder(FfmpegDecoder::new(Id::H264)),
                vec![
                    BufferedDecoder::from_decoder(GvBytesDecoder::new(device, params)),
                    BufferedDecoder::from_decoder(GvWgpuTexturesDecoder::new(
                        device, queue, params,
                    )),
                ],
            ),
            DecoderOptions::H265(params) => (
                BufferedDecoder::from_decoder(FfmpegDecoder::new(Id::HEVC)),
                vec![
                    BufferedDecoder::from_decoder(GvBytesDecoderH265::new(device, params)),
                    BufferedDecoder::from_decoder(GvWgpuTexturesDecoderH265::new(
                        device, queue, params,
                    )),
                ],
            ),
        };

        Box::new(DecodeTestRun {
            test_case: self,
            dump: File::open(gpu_video_dumps_dir_path().join(&self.dump_file_path)).unwrap(),
            reference_decoder,
            gv_decoders,
        })
    }
}

struct DecodeTestRun<'a> {
    test_case: &'a TestCase<DecoderOptions>,
    dump: File,
    reference_decoder: BufferedDecoder,
    gv_decoders: Vec<BufferedDecoder>,
}

impl TestRun for DecodeTestRun<'_> {
    fn step(&mut self) -> TestRunStatus {
        let mut buffer = [0; 4096];
        let n = self.dump.read(&mut buffer).unwrap();
        match n {
            0 => {
                self.reference_decoder.flush_frames();
                for decoder in self.gv_decoders.iter_mut() {
                    decoder.flush_frames();
                }
            }
            _ => {
                self.reference_decoder.decode_bytes(&buffer[..n]);
                for decoder in self.gv_decoders.iter_mut() {
                    decoder.decode_bytes(&buffer[..n]);
                }
            }
        }

        while self.reference_decoder.has_next_frame()
            && self.gv_decoders.iter().all(BufferedDecoder::has_next_frame)
        {
            let reference_frame = self.reference_decoder.next_frame().unwrap();
            for decoder in self.gv_decoders.iter_mut() {
                let actual_frame = decoder.next_frame().unwrap();
                self.test_case
                    .compare(decoder.decoder_name(), &reference_frame, &actual_frame);
            }
        }

        if n > 0 {
            return TestRunStatus::Running;
        }

        for decoder in self.gv_decoders.iter() {
            assert_eq!(
                self.reference_decoder.frame_count,
                decoder.frame_count,
                "Test {:?} ({}): Wrong number of decoded frames, (actual) {} != (expected) {}",
                self.test_case.dump_file_path,
                decoder.decoder_name(),
                decoder.frame_count,
                self.reference_decoder.frame_count,
            );
        }
        TestRunStatus::Finished
    }
}

impl TestCase<DecoderOptions> {
    fn compare(
        &self,
        decoder_name: &str,
        (reference_frame, reference_frame_idx): &(Nv12Frame, usize),
        (actual_frame, actual_frame_idx): &(Nv12Frame, usize),
    ) {
        assert_eq!(actual_frame_idx, reference_frame_idx);

        assert_eq!(
            (actual_frame.width, actual_frame.height),
            (reference_frame.width, reference_frame.height),
            "Test {:?} ({decoder_name}, frame {actual_frame_idx}): actual resolution {}x{} != expected resolution {}x{}",
            self.dump_file_path,
            actual_frame.width,
            actual_frame.height,
            reference_frame.width,
            reference_frame.height,
        );

        let diff = frame_data_diff(&actual_frame.data, &reference_frame.data);
        assert!(
            diff <= self.allowed_error,
            "Test {:?} ({decoder_name}, frame {actual_frame_idx}): diff {diff} exceeds allowed error {}",
            self.dump_file_path,
            self.allowed_error
        );
    }
}

pub enum DecoderOptions {
    H264(DecoderParameters),
    H265(DecoderParametersH265),
}

struct BufferedDecoder {
    frames: VecDeque<(Nv12Frame, usize)>,
    frame_count: usize,
    decoder: Box<dyn Decoder>,
}

impl BufferedDecoder {
    fn from_decoder<D: Decoder + 'static>(decoder: D) -> Self {
        Self {
            frames: VecDeque::new(),
            frame_count: 0,
            decoder: Box::new(decoder) as Box<dyn Decoder>,
        }
    }

    fn decoder_name(&self) -> &'static str {
        self.decoder.decoder_name()
    }

    fn decode_bytes(&mut self, data: &[u8]) {
        let frames = self.decoder.decode_bytes(data);
        self.push_frames(frames);
    }

    fn flush_frames(&mut self) {
        let frames = self.decoder.flush_frames();
        self.push_frames(frames);
    }

    fn push_frames(&mut self, frames: Vec<Nv12Frame>) {
        let frames = frames.into_iter().map(|frame| {
            self.frame_count += 1;
            (frame, self.frame_count - 1)
        });
        self.frames.extend(frames);
    }

    fn next_frame(&mut self) -> Option<(Nv12Frame, usize)> {
        self.frames.pop_front()
    }

    fn has_next_frame(&self) -> bool {
        !self.frames.is_empty()
    }
}
