//! Apple VideoToolbox H.265 (HEVC) hardware decoder.

use std::{
    any::Any,
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
    panic::AssertUnwindSafe,
    ptr::NonNull,
    sync::{Arc, Condvar, Mutex, MutexGuard, atomic},
    time::Duration,
};

use objc2_core_foundation as cf;
use objc2_core_media as cm;
use objc2_core_video as cv;
use objc2_video_toolbox as vt;
use rustc_hash::FxHashMap;
use tracing::debug;

#[cfg(feature = "wgpu")]
use crate::VideoTexture;
use crate::{
    DecoderEvent, OutputFrame, RawFrameData, VideoDecoderError,
    backends::video_toolbox::{
        allocate_retained,
        decoder::{Completion, Session, create_decompression_session, download_to_bytes},
        error::{OSStatusExt, VTDecoderError},
    },
    decoders::{EventProcessorH265, VideoDecoderBackendH265},
    device::{ColorRange, ColorSpace, DecoderParametersH265},
    frame_sorter::{DecodeResult, DecodeResultMetadata, FrameSorter},
    parameters::DecoderUsage,
    parser::h265::{
        AccessUnitH265, OutputBytestreamFormatH265, ParserH265, ParserOptionsH265, Pps, Sps, Vps,
        reference_manager::{DecodeInformationH265, DecoderInstructionH265},
    },
};

type ConvertFn<T> =
    Box<dyn Fn(&cf::CFRetained<cv::CVBuffer>) -> Result<T, VTDecoderError> + Send + Sync>;

struct VpsEntry {
    raw: Box<[u8]>,
}

struct SpsEntry {
    raw: Box<[u8]>,
    sps: Sps,
}

struct VTDecoderCoreH265 {
    session: Option<Session>,
    vps: FxHashMap<u8, VpsEntry>,
    sps: FxHashMap<u8, SpsEntry>,
    pps: FxHashMap<(u8, u8), Box<[u8]>>,
    needs_session_update: bool,
    session_color_range: Option<ColorRange>,
    usage: DecoderUsage,
    metal_compatible_output: bool,
}

impl VTDecoderCoreH265 {
    fn new(usage: DecoderUsage, metal_compatible_output: bool) -> Self {
        Self {
            session: None,
            vps: Default::default(),
            sps: Default::default(),
            pps: Default::default(),
            needs_session_update: false,
            session_color_range: None,
            usage,
            metal_compatible_output,
        }
    }

    fn process_vps(&mut self, vps: Vps, raw: Box<[u8]>) {
        self.vps
            .insert(vps.vps_video_parameter_set_id, VpsEntry { raw });
        self.needs_session_update = true;
    }

    fn process_sps(&mut self, sps: Sps, raw: Box<[u8]>) {
        let id = sps.sps_seq_parameter_set_id;
        self.sps.insert(id, SpsEntry { raw, sps });
        self.needs_session_update = true;
    }

    fn process_pps(&mut self, pps: Pps, raw: Box<[u8]>) {
        let sps_id = pps.pps_seq_parameter_set_id;
        let pps_id = pps.pps_pic_parameter_set_id;
        self.pps.insert((sps_id, pps_id), raw);
        self.needs_session_update = true;
    }

    fn submit(
        &mut self,
        decode_info: DecodeInformationH265,
        reset_dpb: bool,
        flags: vt::VTDecodeFrameFlags,
        on_completion: impl Fn(Completion) + Send + 'static,
    ) -> Result<(), VTDecoderError> {
        if reset_dpb || (decode_info.is_irap && self.needs_session_update) {
            self.ensure_session(decode_info.sps_id)?;
        }

        let sps = self.sps.get(&decode_info.sps_id).ok_or_else(|| {
            VTDecoderError::InvalidInputData(format!("Unknown H.265 SPS id {}", decode_info.sps_id))
        })?;
        let (cropped_width, cropped_height) = sps.sps.pixel_dimensions();

        let metadata = DecodeResultMetadata {
            pts: decode_info.pts,
            pic_order_cnt: decode_info.pic_order_cnt,
            max_num_reorder_frames: decode_info.max_num_reorder_frames,
            is_idr: reset_dpb,
            color_space: ColorSpace::from(&sps.sps),
            color_range: ColorRange::from(&sps.sps),
            cropped_width,
            cropped_height,
        };

        let Some(session) = self.session.as_ref() else {
            return Err(VTDecoderError::NoSession);
        };

        let buffer = session.begin_au()?;
        session.append_slice(decode_info.rbsp_bytes.into_boxed_slice(), &buffer)?;
        session.submit(buffer, metadata, flags, on_completion)
    }

    fn wait_for_pending_frames(&self) -> Result<(), VTDecoderError> {
        let Some(session) = self.session.as_ref() else {
            return Ok(());
        };
        unsafe { session.session.wait_for_asynchronous_frames().osstatus()? };
        Ok(())
    }

    fn ensure_session(&mut self, sps_id: u8) -> Result<(), VTDecoderError> {
        let color_range = self
            .sps
            .get(&sps_id)
            .map(|sps| ColorRange::from(&sps.sps))
            .unwrap_or(ColorRange::Limited);

        let range_changed = self.session_color_range != Some(color_range);

        if !self.needs_session_update && !range_changed && self.session.is_some() {
            return Ok(());
        }

        if self.vps.is_empty() || self.sps.is_empty() || self.pps.is_empty() {
            return Err(VTDecoderError::NoSession);
        }

        let count = self.vps.len() + self.sps.len() + self.pps.len();
        let mut parameters = Vec::with_capacity(count);
        let mut counts = Vec::with_capacity(count);

        for vps in self.vps.values() {
            if vps.raw.len() <= 4 {
                continue;
            }
            parameters.push(NonNull::from(&vps.raw[4]));
            counts.push(vps.raw.len() - 4);
        }

        for sps in self.sps.values() {
            if sps.raw.len() <= 4 {
                continue;
            }
            parameters.push(NonNull::from(&sps.raw[4]));
            counts.push(sps.raw.len() - 4);
        }

        for pps in self.pps.values() {
            if pps.len() <= 4 {
                continue;
            }
            parameters.push(NonNull::from(&pps[4]));
            counts.push(pps.len() - 4);
        }

        if parameters.is_empty() {
            return Err(VTDecoderError::NoSession);
        }

        let format_description = unsafe {
            allocate_retained(|ptr| {
                cm::CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    None,
                    parameters.len(),
                    NonNull::from(parameters.first().unwrap()),
                    NonNull::from(counts.first().unwrap()),
                    4,
                    None,
                    ptr,
                )
            })?
        };

        let can_reuse_session = !range_changed
            && self.session.as_ref().is_some_and(|session| unsafe {
                session
                    .session
                    .can_accept_format_description(&format_description)
            });

        if can_reuse_session {
            self.session.as_mut().unwrap().format_description = format_description;
            self.needs_session_update = false;
            return Ok(());
        }

        let session = create_decompression_session(
            &format_description,
            color_range,
            self.metal_compatible_output,
            self.usage,
        )?;

        self.session = Some(Session {
            session,
            format_description,
        });
        self.needs_session_update = false;
        self.session_color_range = Some(color_range);

        Ok(())
    }
}

pub(crate) struct VTDecoderH265<T> {
    event_processor: EventProcessorH265,
    decoder: VTDecoderCoreH265,
    shared: Arc<Shared<T>>,
    max_in_flight: u64,
    decode_flags: vt::VTDecodeFrameFlags,
}

impl VTDecoderH265<RawFrameData> {
    pub(super) fn new_bytes(
        parameters: DecoderParametersH265,
        on_frame_callback: Box<dyn FnMut(OutputFrame<RawFrameData>) + Send>,
    ) -> Self {
        let convert = Box::new(|buffer: &_| download_to_bytes(buffer).map_err(Into::into));
        Self::new(parameters, convert, on_frame_callback, false)
    }
}

#[cfg(feature = "wgpu")]
impl VTDecoderH265<VideoTexture> {
    pub(super) fn new_wgpu_textures(
        wgpu_device: wgpu::Device,
        parameters: DecoderParametersH265,
        on_frame_callback: Box<dyn FnMut(OutputFrame<VideoTexture>) + Send>,
    ) -> Result<Self, super::error::VTInitError> {
        use super::decoder::wgpu_api::{make_textures, to_video_texture};

        let textures = make_textures(&wgpu_device)?;
        let convert = Box::new(move |buffer: &cf::CFRetained<cv::CVBuffer>| {
            to_video_texture(&wgpu_device, &textures, buffer)
        });
        Ok(Self::new(parameters, convert, on_frame_callback, true))
    }
}

impl<T: Send + 'static> VTDecoderH265<T> {
    fn new(
        parameters: DecoderParametersH265,
        convert: ConvertFn<T>,
        on_frame_callback: Box<dyn FnMut(OutputFrame<T>) + Send>,
        metal_compatible_output: bool,
    ) -> Self {
        let event_processor = EventProcessorH265::new(
            ParserH265::new(ParserOptionsH265 {
                input_format: parameters.bytestream_format,
                output_format: OutputBytestreamFormatH265::Hvcc,
            }),
            parameters.corrupted_state_handling,
        );
        let max_in_flight = parameters.max_in_flight_submissions as u64;
        let decode_flags = if max_in_flight > 0 {
            vt::VTDecodeFrameFlags::Frame_EnableAsynchronousDecompression
        } else {
            vt::VTDecodeFrameFlags::empty()
        };

        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    next_submission_index: 0,
                    next_to_emit: 0,
                    completed: BinaryHeap::new(),
                    frame_sorter: FrameSorter::default(),
                    on_frame_callback,
                    decode_failed: event_processor.decode_failed_flag(),
                    panic: None,
                }),
                convert,
                changed: Condvar::new(),
            }),
            event_processor,
            decoder: VTDecoderCoreH265::new(parameters.usage_flags, metal_compatible_output),
            max_in_flight,
            decode_flags,
        }
    }

    pub(super) fn process_event(
        &mut self,
        event: DecoderEvent<'_, AccessUnitH265>,
    ) -> Result<(), VideoDecoderError> {
        let flush = matches!(event, DecoderEvent::Flush);
        let instructions = self.event_processor.process_event(event)?;

        for instruction in instructions {
            match instruction {
                DecoderInstructionH265::Vps { vps, raw_bytes } => {
                    self.decoder.process_vps(vps, raw_bytes)
                }
                DecoderInstructionH265::Sps { sps, raw_bytes } => {
                    self.decoder.process_sps(sps, raw_bytes)
                }
                DecoderInstructionH265::Pps { pps, raw_bytes } => {
                    self.decoder.process_pps(pps, raw_bytes)
                }
                DecoderInstructionH265::Decode { decode_info, .. } => {
                    self.submit(decode_info, false)?
                }
                DecoderInstructionH265::Idr { decode_info, .. } => {
                    self.submit(decode_info, true)?
                }
                DecoderInstructionH265::Drop { .. } => {}
            }
        }

        if flush {
            self.decoder.wait_for_pending_frames()?;

            let mut state = self
                .shared
                .wait_while(Duration::MAX, |state| state.in_flight() > 0)?;
            state.flush_sorter();
        }

        Ok(())
    }

    fn submit(
        &mut self,
        decode_info: DecodeInformationH265,
        reset_dpb: bool,
    ) -> Result<(), VideoDecoderError> {
        let emit_output = decode_info.pic_output_flag;
        let submission_index = self.allocate_submission_index()?;

        let shared = self.shared.clone();
        let result = self.decoder.submit(
            decode_info,
            reset_dpb,
            self.decode_flags,
            move |completion| {
                let completion = if emit_output {
                    completion
                } else {
                    match completion {
                        Completion::Frame(_) => Completion::Dropped,
                        other => other,
                    }
                };
                shared.complete(submission_index, completion)
            },
        );

        self.shared.check_for_panic();

        if let Err(err) = result {
            self.shared.complete(submission_index, Completion::Failed);
            return Err(err.into());
        }

        Ok(())
    }

    fn allocate_submission_index(&self) -> Result<u64, VideoDecoderError> {
        let mut state = if self.max_in_flight > 0 {
            self.shared.wait_while(Duration::MAX, |state| {
                state.in_flight() >= self.max_in_flight
            })?
        } else {
            self.shared.state.lock().unwrap()
        };

        let submission_index = state.next_submission_index;
        state.next_submission_index += 1;
        Ok(submission_index)
    }
}

impl VideoDecoderBackendH265 for VTDecoderH265<RawFrameData> {
    fn process_event_bytes(
        &mut self,
        event: DecoderEvent<'_, AccessUnitH265>,
    ) -> Result<(), VideoDecoderError> {
        self.process_event(event)
    }
}

#[cfg(feature = "wgpu")]
impl crate::decoders::WgpuVideoDecoderBackendH265 for VTDecoderH265<VideoTexture> {
    fn process_event_textures(
        &mut self,
        event: DecoderEvent<'_, AccessUnitH265>,
    ) -> Result<(), VideoDecoderError> {
        self.process_event(event)
    }
}

struct Shared<T> {
    state: Mutex<State<T>>,
    convert: ConvertFn<T>,
    changed: Condvar,
}

struct State<T> {
    next_submission_index: u64,
    next_to_emit: u64,
    completed: BinaryHeap<Reverse<Entry<T>>>,
    frame_sorter: FrameSorter<T>,
    on_frame_callback: Box<dyn FnMut(OutputFrame<T>) + Send>,
    decode_failed: Arc<atomic::AtomicBool>,
    panic: Option<Box<dyn Any + Send>>,
}

impl<T: Send + 'static> Shared<T> {
    fn wait_while(
        &self,
        timeout: Duration,
        condition: impl FnMut(&mut State<T>) -> bool,
    ) -> Result<MutexGuard<'_, State<T>>, VideoDecoderError> {
        let state = self.state.lock().unwrap();
        let (mut state, result) = self
            .changed
            .wait_timeout_while(state, timeout, condition)
            .unwrap();

        if let Some(payload) = state.panic.take() {
            drop(state);
            std::panic::resume_unwind(payload);
        }

        if result.timed_out() {
            return Err(VideoDecoderError::DecodeSubmissionTimeout);
        }

        Ok(state)
    }

    fn check_for_panic(&self) {
        let panic = self.state.lock().unwrap().panic.take();
        if let Some(payload) = panic {
            std::panic::resume_unwind(payload);
        }
    }

    fn complete(&self, submission_index: u64, completion: Completion) {
        let converted = self.convert(completion);

        let mut state = self.state.lock().unwrap();
        state.completed.push(Reverse(Entry {
            submission_index,
            converted,
        }));

        while state
            .completed
            .peek()
            .is_some_and(|Reverse(entry)| entry.submission_index == state.next_to_emit)
        {
            let Reverse(entry) = state.completed.pop().unwrap();
            state.next_to_emit += 1;
            if state.panic.is_none() {
                let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    state.emit(entry.converted);
                }));
                if let Err(payload) = result {
                    state.panic = Some(payload);
                }
            }
        }

        self.changed.notify_all();
    }

    fn convert(&self, completion: Completion) -> Converted<T> {
        let frame = match completion {
            Completion::Frame(frame) => frame,
            Completion::Dropped => return Converted::Dropped,
            Completion::Failed => return Converted::Failed,
        };

        match (self.convert)(&frame.frame) {
            Ok(converted) => Converted::Frame(DecodeResult {
                frame: converted,
                metadata: frame.metadata,
            }),
            Err(err) => {
                debug!("Failed to convert a decoded H.265 frame: {err}");
                Converted::Failed
            }
        }
    }
}

impl<T> State<T> {
    fn in_flight(&self) -> u64 {
        self.next_submission_index - self.next_to_emit
    }

    fn emit(&mut self, converted: Converted<T>) {
        let frame = match converted {
            Converted::Frame(frame) => frame,
            Converted::Dropped => {
                debug!("Skipping an H.265 frame dropped by VideoToolbox");
                return;
            }
            Converted::Failed => {
                self.decode_failed.store(true, atomic::Ordering::Relaxed);
                return;
            }
        };

        for frame in self.frame_sorter.put(frame) {
            (self.on_frame_callback)(frame);
        }
    }

    fn flush_sorter(&mut self) {
        for frame in self.frame_sorter.flush() {
            (self.on_frame_callback)(frame);
        }
    }
}

enum Converted<T> {
    Frame(DecodeResult<T>),
    Dropped,
    Failed,
}

struct Entry<T> {
    submission_index: u64,
    converted: Converted<T>,
}

impl<T> PartialEq for Entry<T> {
    fn eq(&self, other: &Self) -> bool {
        self.submission_index == other.submission_index
    }
}

impl<T> Eq for Entry<T> {}

impl<T> PartialOrd for Entry<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for Entry<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.submission_index.cmp(&other.submission_index)
    }
}
