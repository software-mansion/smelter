use std::{
    mem::{self, MaybeUninit},
    os::raw::{c_int, c_void},
    ptr,
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use fdk_aac_sys as fdk;
use tracing::{error, info, trace, warn};

use crate::prelude::*;

use super::{AudioEncoder, AudioEncoderConfig, MAX_PTS_DEVIATION};

/// FDK-AAC encoder.
/// Implementation is based on the fdk-aac encoder documentation:
/// https://github.com/mstorsjo/fdk-aac/blob/master/documentation/aacEncoder.pdf
pub struct FdkAacEncoder {
    encoder: FdkHandle,
    input_buffer: Vec<i16>,
    output_buffer: Vec<u8>,
    sample_rate: u32,
    samples_per_frame: u32,
    codec_delay: Duration,

    /// This logic relies on input samples being continuous between gaps from dropped batches.
    /// `maybe_reset_on_discontinuity` recovers from those gaps.
    first_input_pts: Option<Timestamp>,
    encoded_samples: u64,
    /// Samples (per channel) received since `first_input_pts`.
    received_samples: u64,
}

impl AudioEncoder for FdkAacEncoder {
    const LABEL: &'static str = "FDK AAC encoder";

    type Options = FdkAacEncoderOptions;

    fn new(
        _ctx: &Arc<PipelineCtx>,
        options: Self::Options,
    ) -> Result<(Self, AudioEncoderConfig), EncoderInitError> {
        info!(?options, "Initializing FDK AAC encoder");
        // For mono and stereo audio, those values are the same, but it's not the case for other channel modes.
        // Leaving as it is, to avoid potential issues when other channel options will be added.
        let (channels, channel_mode) = match options.channels {
            AudioChannels::Mono => (1, fdk::CHANNEL_MODE_MODE_1 as u32),
            AudioChannels::Stereo => (2, fdk::CHANNEL_MODE_MODE_2 as u32),
        };
        let mut maybe_info = MaybeUninit::uninit();
        let info;

        // Section 2.3 of the fdk-aac Encoder documentation - encoder initialization.
        let encoder = FdkHandle::open(channels)?;
        unsafe {
            check(fdk::aacEncoder_SetParam(
                encoder.0,
                fdk::AACENC_PARAM_AACENC_AOT,
                fdk::AUDIO_OBJECT_TYPE_AOT_AAC_LC as u32,
            ))?;
            // VBR mode 5 - highest quality variable bitrate
            check(fdk::aacEncoder_SetParam(
                encoder.0,
                fdk::AACENC_PARAM_AACENC_BITRATEMODE,
                5,
            ))?;
            check(fdk::aacEncoder_SetParam(
                encoder.0,
                fdk::AACENC_PARAM_AACENC_SAMPLERATE,
                options.sample_rate,
            ))?;
            let transmux = match options.bitstream_format {
                AacBitstreamFormat::Raw => fdk::TRANSPORT_TYPE_TT_MP4_RAW,
                AacBitstreamFormat::Adts => fdk::TRANSPORT_TYPE_TT_MP4_ADTS,
            };
            check(fdk::aacEncoder_SetParam(
                encoder.0,
                fdk::AACENC_PARAM_AACENC_TRANSMUX,
                transmux as u32,
            ))?;
            check(fdk::aacEncoder_SetParam(
                encoder.0,
                fdk::AACENC_PARAM_AACENC_SBR_MODE,
                0,
            ))?;
            check(fdk::aacEncoder_SetParam(
                encoder.0,
                fdk::AACENC_PARAM_AACENC_CHANNELMODE,
                channel_mode,
            ))?;
            check(fdk::aacEncoder_SetParam(
                encoder.0,
                fdk::AACENC_PARAM_AACENC_AFTERBURNER,
                1,
            ))?;

            // Section 2.2.3 of the fdk-aac Encoder documentation:
            // "Call aacEncEncode() with NULL parameters to initialize encoder instance with present parameter set."
            check(fdk::aacEncEncode(
                encoder.0,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
            ))?;

            check(fdk::aacEncInfo(encoder.0, maybe_info.as_mut_ptr()))?;
            info = maybe_info.assume_init();
        }

        let codec_delay = Duration::from_secs_f64(info.nDelay as f64 / options.sample_rate as f64);
        Ok((
            Self {
                encoder,
                input_buffer: Vec::new(),
                output_buffer: vec![0; info.maxOutBufBytes as usize],
                sample_rate: options.sample_rate,
                codec_delay,
                first_input_pts: None,
                encoded_samples: 0,
                received_samples: 0,
                samples_per_frame: info.frameLength,
            },
            AudioEncoderConfig {
                extradata: match options.bitstream_format {
                    AacBitstreamFormat::Raw => Some(Bytes::copy_from_slice(
                        &info.confBuf[..info.confSize as usize],
                    )),
                    // FDK returns the ASC here too, but ADTS frames already carry their config.
                    AacBitstreamFormat::Adts => None,
                },
                initial_padding: Some(codec_delay),
                samples_per_frame: info.frameLength,
            },
        ))
    }

    fn encode(&mut self, output_samples: OutputAudioSamples) -> Vec<EncodedOutputChunk> {
        trace!(?output_samples, "FDK AAC encoder received samples.");
        self.maybe_reset_on_discontinuity(output_samples.start_pts);
        self.enqueue_samples(output_samples);
        self.call_fdk_encode(false)
    }

    fn flush(&mut self) -> Vec<EncodedOutputChunk> {
        if self.first_input_pts.is_none() {
            return vec![];
        }
        self.call_fdk_encode(true)
    }

    fn set_packet_loss(&mut self, _packet_loss: i32) {}
}

impl FdkAacEncoder {
    // Batches are dropped when the output is not consuming them.
    fn maybe_reset_on_discontinuity(&mut self, start_pts: Timestamp) {
        let Some(first_input_pts) = self.first_input_pts else {
            return;
        };
        let expected_pts = first_input_pts
            + Duration::from_secs_f64(self.received_samples as f64 / self.sample_rate as f64);
        let diff_pts = start_pts - expected_pts;
        if diff_pts.abs_duration() <= MAX_PTS_DEVIATION {
            return;
        }
        warn!(?diff_pts, "Discontinuity in FDK AAC encoder input.");

        // Samples still buffered inside FDK are shifted too, new samples get the correct pts.
        self.first_input_pts = Some(first_input_pts + diff_pts);
    }

    /// Drops all buffered samples. Pts tracking starts again from the next batch.
    fn reset_after_error(&mut self) {
        self.input_buffer.clear();
        self.first_input_pts = None;
        self.encoded_samples = 0;
        self.received_samples = 0;

        // After an encode error FDK already has `INIT_ALL` scheduled, but its input buffer might
        // still be full. Setting `INIT_ALL` again would be ignored, because FDK skips values equal
        // to the current one, so the buffer needs to be reset first.
        for flags in [
            fdk::AACENC_CTRLFLAGS_AACENC_RESET_INBUFFER,
            fdk::AACENC_CTRLFLAGS_AACENC_INIT_ALL,
        ] {
            let result = unsafe {
                fdk::aacEncoder_SetParam(
                    self.encoder.0,
                    fdk::AACENC_PARAM_AACENC_CONTROL_STATE,
                    flags,
                )
            };
            if result != fdk::AACENC_ERROR_AACENC_OK {
                error!("Failed to reset FDK AAC encoder: {result}");
            }
        }
    }

    fn call_fdk_encode(&mut self, flush: bool) -> Vec<EncodedOutputChunk> {
        let mut output = vec![];

        loop {
            // According to aacEncEncode docs, numInSamples should be set to -1 to flush the encoder.
            let num_in_samples = match flush {
                true => -1,
                false => self.input_buffer.len() as c_int,
            };

            let in_args = fdk::AACENC_InArgs {
                numInSamples: num_in_samples,
                numAncBytes: 0,
            };

            // FDK docs 2.5 states that "the input buffer should be handled as a modulo buffer". I couldn't find what "modulo buffer" means.
            // Code examples in docs use static array and move samples after each `encode` call (it's not a circular buffer).
            // Circular/ring buffer (sth like VecDeque) can't be used, since it doesn't guarantee contiguous memory layout.
            // So, Vec is used here instead. This approach does additional heap allocation after every `fdk::aacEncEncode` call (on drain),
            // but is safer / more readable (no buffer overflows etc.).
            //
            // Calling `drain` on the input buffer will reallocate it, so the buffer descriptions are created right before calling `aacEncEncode`.
            // It's unsafe to use pointers obtained by calling `as_ptr()` and `as_ptr_mut()` after moving / reallocating the buffer.
            let mut in_buf = self.input_buffer.as_ptr();
            let mut in_buf_ident: c_int = fdk::AACENC_BufferIdentifier_IN_AUDIO_DATA as c_int;
            let mut in_buf_size: c_int = (self.input_buffer.len() * mem::size_of::<i16>()) as c_int;
            let mut in_buf_el_size: c_int = mem::size_of::<i16>() as c_int;

            let in_desc = fdk::AACENC_BufDesc {
                numBufs: 1,
                bufs: &mut in_buf as *mut _ as *mut *mut c_void,
                bufferIdentifiers: &mut in_buf_ident as *mut _,
                bufSizes: &mut in_buf_size as *mut _,
                bufElSizes: &mut in_buf_el_size as *mut _,
            };

            let mut out_buf = self.output_buffer.as_mut_ptr();
            let mut out_buf_ident: c_int = fdk::AACENC_BufferIdentifier_OUT_BITSTREAM_DATA as c_int;
            let mut out_buf_size: c_int = self.output_buffer.len() as c_int;
            let mut out_buf_el_size: c_int = mem::size_of::<u8>() as c_int;

            let out_desc = fdk::AACENC_BufDesc {
                numBufs: 1,
                bufs: &mut out_buf as *mut _ as *mut *mut c_void,
                bufferIdentifiers: &mut out_buf_ident as *mut _,
                bufSizes: &mut out_buf_size as *mut _,
                bufElSizes: &mut out_buf_el_size as *mut _,
            };

            let mut out_args: fdk::AACENC_OutArgs = unsafe { mem::zeroed() };
            let result = unsafe {
                fdk::aacEncEncode(self.encoder.0, &in_desc, &out_desc, &in_args, &mut out_args)
            };

            match result {
                fdk::AACENC_ERROR_AACENC_OK => {}
                // Returned when flushing is finished.
                fdk::AACENC_ERROR_AACENC_ENCODE_EOF => break,
                err => {
                    error!("FDK AAC encoding error: {err}");
                    self.reset_after_error();
                    break;
                }
            }

            self.input_buffer.drain(..(out_args.numInSamples as usize));

            if out_args.numOutBytes > 0 {
                // assume that encoder is always producing batches representing full frame
                let frame_start = self.encoded_samples;
                self.encoded_samples += self.samples_per_frame as u64;

                let first_pts = self.first_input_pts.unwrap_or_default();
                let offset = Duration::from_secs_f64(frame_start as f64 / self.sample_rate as f64);
                let pts = first_pts + offset - self.codec_delay;

                output.push(EncodedOutputChunk {
                    data: Bytes::copy_from_slice(
                        &self.output_buffer[..out_args.numOutBytes as usize],
                    ),
                    pts,
                    dts: None,
                    is_keyframe: true,
                    kind: MediaKind::Audio(AudioCodec::Aac),
                });
            } else {
                break;
            }
        }
        output
    }

    fn enqueue_samples(&mut self, samples: OutputAudioSamples) {
        if self.first_input_pts.is_none() {
            self.first_input_pts = Some(samples.start_pts);
        };
        self.received_samples += samples.samples.len() as u64;

        match samples.samples {
            AudioSamples::Mono(mono_samples) => {
                self.input_buffer.extend(
                    mono_samples
                        .iter()
                        .map(|val| (val.clamp(-1.0, 1.0) * i16::MAX as f64) as i16),
                );
            }
            AudioSamples::Stereo(stereo_samples) => {
                for (l, r) in stereo_samples {
                    self.input_buffer
                        .push((l.clamp(-1.0, 1.0) * i16::MAX as f64) as i16);
                    self.input_buffer
                        .push((r.clamp(-1.0, 1.0) * i16::MAX as f64) as i16);
                }
            }
        }
    }
}

/// Owns the FDK encoder, so it's also closed when initialization fails.
struct FdkHandle(*mut fdk::AACENCODER);

impl FdkHandle {
    fn open(max_channels: u32) -> Result<Self, EncoderInitError> {
        let mut encoder = ptr::null_mut();
        check(unsafe { fdk::aacEncOpen(&mut encoder, 0, max_channels) })?;
        Ok(Self(encoder))
    }
}

impl Drop for FdkHandle {
    fn drop(&mut self) {
        unsafe {
            let result = fdk::aacEncClose(&mut self.0);
            if result != fdk::AACENC_ERROR_AACENC_OK {
                error!("aacEncClose failed with error: {:?}", result);
            }
        }
    }
}

fn check(result: fdk::AACENC_ERROR) -> Result<(), EncoderInitError> {
    if result == fdk::AACENC_ERROR_AACENC_OK {
        Ok(())
    } else {
        Err(EncoderInitError::AacError(result))
    }
}
