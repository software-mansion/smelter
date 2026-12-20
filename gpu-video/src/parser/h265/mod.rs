//! ITU-T H.265 (HEVC) bitstream parser producing [`AccessUnitH265`] frames.

use rustc_hash::FxHashMap;

use super::h264::{AvccPrefixLength, InputBytestreamFormatH264};
use super::nalu_splitter::NALUSplitter;

pub(crate) mod au_splitter;
pub(crate) mod bitreader;
pub mod nal;
#[cfg(supported)]
pub(crate) mod reference_manager;

pub use au_splitter::{AccessUnitH265, NaluH265, ParsedNaluH265};
pub use nal::{
    NalUnitHeader, NalUnitType, ParseError as ParserErrorH265, Pps, SliceHeader, Sps, Vps,
};

/// Format of the H.265 bytestream fed to [`ParserH265`].
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputBytestreamFormatH265 {
    /// NAL units are separated by start codes (`0x000001` or `0x00000001`).
    #[default]
    AnnexB,
    /// Each NAL unit is prefixed with its length as a 1, 2 or 4-byte big-endian
    /// integer (hvcC box in MP4 / Matroska `CodecPrivate`).
    Hvcc { prefix_length: AvccPrefixLength },
}

/// Format of the H.265 bytestream produced by [`ParserH265`].
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputBytestreamFormatH265 {
    /// Each NAL unit is prefixed with a `0x00000001` start code (required by Vulkan Video).
    #[default]
    AnnexB,
    /// Each NAL unit is prefixed with its 4-byte big-endian length (required by VideoToolbox).
    #[cfg_attr(not(any(video_toolbox, feature = "expose-parsers")), allow(dead_code))]
    Hvcc,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParserOptionsH265 {
    pub input_format: InputBytestreamFormatH265,
    pub output_format: OutputBytestreamFormatH265,
}

#[derive(Default)]
pub struct ParserH265 {
    nalu_splitter: NALUSplitter,
    output_format: OutputBytestreamFormatH265,
    au_splitter: au_splitter::AUSplitterH265,
    sps: FxHashMap<u8, Sps>,
    pps: FxHashMap<u8, Pps>,
}

impl ParserH265 {
    pub fn new(options: ParserOptionsH265) -> Self {
        let splitter_fmt = match options.input_format {
            InputBytestreamFormatH265::AnnexB => InputBytestreamFormatH264::AnnexB,
            InputBytestreamFormatH265::Hvcc { prefix_length } => {
                InputBytestreamFormatH264::Avcc { prefix_length }
            }
        };
        Self {
            nalu_splitter: NALUSplitter::new(splitter_fmt),
            output_format: options.output_format,
            ..Default::default()
        }
    }

    pub fn parse(
        &mut self,
        bytes: &[u8],
        pts: Option<u64>,
    ) -> Result<Vec<AccessUnitH265>, ParserErrorH265> {
        let raw_nalus = self.nalu_splitter.push(bytes, pts);
        self.process_raw_nalus(raw_nalus)
    }

    pub fn flush(&mut self) -> Result<Vec<AccessUnitH265>, ParserErrorH265> {
        let raw_nalus = self.nalu_splitter.flush();
        let mut aus = self.process_raw_nalus(raw_nalus)?;
        if let Some(last) = self.au_splitter.flush() {
            aus.push(last);
        }
        Ok(aus)
    }

    /// Discards any partial NAL unit or access unit buffered from before a
    /// data-loss boundary while preserving parsed SPS/PPS tables.
    pub(crate) fn reset_stream_buffers(&mut self) {
        let _ = self.nalu_splitter.flush();
        let _ = self.au_splitter.flush();
    }

    fn process_raw_nalus(
        &mut self,
        raw_nalus: Vec<(Vec<u8>, Option<u64>)>,
    ) -> Result<Vec<AccessUnitH265>, ParserErrorH265> {
        let mut access_units = Vec::new();
        for (mut nalu_bytes, pts) in raw_nalus {
            // NALUSplitter always prepends the 4-byte [0, 0, 0, 1] start code.
            if nalu_bytes.len() < 6 {
                continue;
            }
            let payload_with_header = &nalu_bytes[4..];
            let header = NalUnitHeader::parse(payload_with_header)?;
            let body = &payload_with_header[2..];

            let parsed = match header.nal_unit_type {
                NalUnitType::VpsNut => ParsedNaluH265::Vps(Vps::parse(body)?),
                NalUnitType::SpsNut => {
                    let sps = Sps::parse(body)?;
                    self.sps.insert(sps.sps_seq_parameter_set_id, sps.clone());
                    ParsedNaluH265::Sps(sps)
                }
                NalUnitType::PpsNut => {
                    let pps = Pps::parse(body)?;
                    self.pps.insert(pps.pps_pic_parameter_set_id, pps.clone());
                    ParsedNaluH265::Pps(pps)
                }
                t if t.is_vcl() => {
                    let slice = SliceHeader::parse(
                        header,
                        body,
                        |id| self.pps.get(&id).cloned(),
                        |id| self.sps.get(&id).cloned(),
                    )?;
                    ParsedNaluH265::Slice(slice)
                }
                _ => ParsedNaluH265::Other(header),
            };

            if matches!(self.output_format, OutputBytestreamFormatH265::Hvcc) {
                let len = (nalu_bytes.len() - 4) as u32;
                nalu_bytes[..4].copy_from_slice(&len.to_be_bytes());
            }

            let nalu = NaluH265 {
                parsed,
                raw_bytes: nalu_bytes.into_boxed_slice(),
                pts,
            };
            if let Some(au) = self.au_splitter.push(nalu) {
                access_units.push(au);
            }
        }
        Ok(access_units)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        bits_in_cur: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                bits_in_cur: 0,
            }
        }

        fn write_bit(&mut self, bit: bool) {
            self.cur = (self.cur << 1) | u8::from(bit);
            self.bits_in_cur += 1;
            if self.bits_in_cur == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.bits_in_cur = 0;
            }
        }

        fn write_bits(&mut self, val: u32, count: u8) {
            for i in (0..count).rev() {
                self.write_bit(((val >> i) & 1) != 0);
            }
        }

        fn write_ue(&mut self, val: u32) {
            let code_num = val + 1;
            let bits = 32 - code_num.leading_zeros() as u8;
            for _ in 0..(bits - 1) {
                self.write_bit(false);
            }
            self.write_bits(code_num, bits);
        }

        fn write_se(&mut self, val: i32) {
            let code_num = if val <= 0 {
                (-val * 2) as u32
            } else {
                (val * 2 - 1) as u32
            };
            self.write_ue(code_num);
        }

        fn finish_rbsp(mut self) -> Vec<u8> {
            // rbsp_trailing_bits: 1 followed by zeros to byte boundary
            self.write_bit(true);
            while self.bits_in_cur != 0 {
                self.write_bit(false);
            }
            // Insert emulation prevention bytes (0x00 0x00 0x00..0x03 -> 0x00 0x00 0x03 ..)
            let mut out = Vec::with_capacity(self.bytes.len() + 8);
            let mut zeros = 0u8;
            for b in self.bytes {
                if zeros == 2 && b <= 3 {
                    out.push(0x03);
                    zeros = 0;
                }
                out.push(b);
                if b == 0 {
                    zeros = zeros.saturating_add(1);
                } else {
                    zeros = 0;
                }
            }
            out
        }
    }

    fn wrap_nalu(nal_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0, 0, 1];
        // forbidden_zero_bit(1)=0 | nal_unit_type(6) | nuh_layer_id(6)=0 | nuh_temporal_id_plus1(3)=1
        out.push(nal_type << 1);
        out.push(0x01);
        out.extend_from_slice(payload);
        out
    }

    fn write_ptl(w: &mut BitWriter) {
        w.write_bits(0, 2); // general_profile_space
        w.write_bit(false); // general_tier_flag
        w.write_bits(1, 5); // general_profile_idc = Main
        w.write_bits(0x6000_0000, 32); // compatibility flags
        w.write_bit(true); // progressive
        w.write_bit(false); // interlaced
        w.write_bit(false); // non_packed
        w.write_bit(true); // frame_only
        w.write_bits(0, 32); // 44 reserved zero bits (32 + 12)
        w.write_bits(0, 12);
        w.write_bits(93, 8); // general_level_idc = 3.1
    }

    fn build_synthetic_vps() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bits(0, 4); // vps_id
        w.write_bit(true); // base_layer_internal
        w.write_bit(true); // base_layer_available
        w.write_bits(0, 6); // max_layers_minus1
        w.write_bits(0, 3); // max_sub_layers_minus1
        w.write_bit(true); // temporal_id_nesting
        w.write_bits(0xffff, 16); // reserved
        write_ptl(&mut w);
        w.write_bit(false); // sub_layer_ordering_info_present
        w.write_ue(4); // max_dec_pic_buffering_minus1
        w.write_ue(2); // max_num_reorder_pics
        w.write_ue(0); // max_latency_increase_plus1
        w.write_bits(0, 6); // max_layer_id
        w.write_ue(0); // num_layer_sets_minus1
        w.write_bit(false); // timing_info_present
        w.write_bit(false); // extension_flag
        wrap_nalu(32, &w.finish_rbsp())
    }

    /// Builds an SPS with:
    /// - log2_max_pic_order_cnt_lsb_minus4 = 0 (MaxPicOrderCntLsb = 16, easy wraparound test!)
    /// - 2 short-term RPS entries (entry 1 uses inter-RPS prediction from entry 0!)
    /// - long_term_ref_pics_present_flag = true with 1 SPS LTR entry (poc_lsb = 0, used = true)
    fn build_synthetic_sps_with_ltr_and_inter_rps() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bits(0, 4); // vps_id
        w.write_bits(0, 3); // max_sub_layers_minus1
        w.write_bit(true); // temporal_id_nesting
        write_ptl(&mut w);
        w.write_ue(0); // sps_id
        w.write_ue(1); // chroma_format_idc = 420
        w.write_ue(320); // pic_width_in_luma_samples
        w.write_ue(240); // pic_height_in_luma_samples
        w.write_bit(false); // conformance_window_flag
        w.write_ue(0); // bit_depth_luma_minus8
        w.write_ue(0); // bit_depth_chroma_minus8
        w.write_ue(0); // log2_max_pic_order_cnt_lsb_minus4 => MaxPicOrderCntLsb = 16
        w.write_bit(false); // sub_layer_ordering_info_present
        w.write_ue(4); // max_dec_pic_buffering_minus1
        w.write_ue(0); // max_num_reorder_pics
        w.write_ue(0); // max_latency_increase_plus1
        w.write_ue(0); // log2_min_luma_cb_size_minus3
        w.write_ue(3); // log2_diff_max_min_luma_cb_size
        w.write_ue(0); // log2_min_luma_tb_size_minus2
        w.write_ue(3); // log2_diff_max_min_luma_tb_size
        w.write_ue(0); // max_transform_hierarchy_depth_inter
        w.write_ue(0); // max_transform_hierarchy_depth_intra
        w.write_bit(false); // scaling_list_enabled
        w.write_bit(false); // amp_enabled
        w.write_bit(false); // sao_enabled
        w.write_bit(false); // pcm_enabled

        w.write_ue(2); // num_short_term_ref_pic_sets = 2
        // Entry 0: delta_poc_s0 = [-1] (used)
        w.write_ue(1);
        w.write_ue(0);
        w.write_ue(0);
        w.write_bit(true);
        // Entry 1: predicted from Entry 0 with delta_rps = -1 => [-2 (used), -1 (used)]
        w.write_bit(true); // inter_ref_pic_set_prediction_flag
        w.write_bit(true); // delta_rps_sign = 1 => delta_rps = -1
        w.write_ue(0); // abs_delta_rps_minus1 = 0
        w.write_bit(true); // used_by_curr_pic_flag[0] (for ref -1 -> -2)
        w.write_bit(true); // used_by_curr_pic_flag[1] (for ref 0 -> -1)

        // Long-term ref pics in SPS:
        w.write_bit(true); // long_term_ref_pics_present_flag
        w.write_ue(1); // num_long_term_ref_pics_sps = 1
        w.write_bits(0, 4); // lt_ref_pic_poc_lsb_sps[0] = 0 (4 bits since log2_max_poc_lsb = 4)
        w.write_bit(true); // used_by_curr_pic_lt_sps_flag[0]

        w.write_bit(false); // temporal_mvp
        w.write_bit(false); // strong_intra_smoothing
        w.write_bit(false); // vui_parameters_present
        w.write_bit(false); // sps_extension_present
        wrap_nalu(33, &w.finish_rbsp())
    }

    fn build_synthetic_pps() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_ue(0); // pps_id
        w.write_ue(0); // sps_id
        w.write_bit(false); // dependent_slice_segments_enabled
        w.write_bit(false); // output_flag_present
        w.write_bits(0, 3); // num_extra_slice_header_bits
        w.write_bit(false); // sign_data_hiding
        w.write_bit(false); // cabac_init_present
        w.write_ue(0); // num_ref_idx_l0_default_active_minus1
        w.write_ue(0); // num_ref_idx_l1_default_active_minus1
        w.write_se(0); // init_qp_minus26
        w.write_bit(false); // constrained_intra_pred
        w.write_bit(false); // transform_skip_enabled
        w.write_bit(false); // cu_qp_delta_enabled
        w.write_se(0); // cb_qp_offset
        w.write_se(0); // cr_qp_offset
        w.write_bit(false); // slice_chroma_qp_offsets_present
        w.write_bit(false); // weighted_pred
        w.write_bit(false); // weighted_bipred
        w.write_bit(false); // transquant_bypass
        w.write_bit(false); // tiles_enabled
        w.write_bit(false); // entropy_coding_sync
        w.write_bit(true); // loop_filter_across_slices
        w.write_bit(false); // deblocking_filter_control_present
        w.write_bit(false); // pps_scaling_list_data_present
        w.write_bit(false); // lists_modification_present
        w.write_ue(0); // log2_parallel_merge_level_minus2
        w.write_bit(false); // slice_segment_header_extension_present
        w.write_bit(false); // pps_extension_present
        wrap_nalu(34, &w.finish_rbsp())
    }

    fn build_idr_slice() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bit(true); // first_slice_segment_in_pic
        w.write_bit(false); // no_output_of_prior_pics
        w.write_ue(0); // pps_id
        w.write_ue(2); // slice_type = I
        wrap_nalu(19, &w.finish_rbsp())
    }

    /// Builds a TRAIL_R P-slice with given `poc_lsb`, using SPS ST-RPS `st_idx`,
    /// optional SPS LTR reference, and optional inline slice LTR reference.
    fn build_p_slice(
        poc_lsb: u32,
        st_idx: u8,
        use_sps_ltr: bool,
        inline_ltr: Option<(u32, bool, Option<u32>)>,
    ) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bit(true); // first_slice_segment_in_pic
        w.write_ue(0); // pps_id
        w.write_ue(1); // slice_type = P
        w.write_bits(poc_lsb, 4); // slice_pic_order_cnt_lsb (4 bits)
        w.write_bit(true); // short_term_ref_pic_set_sps_flag
        w.write_bits(u32::from(st_idx), 1); // short_term_ref_pic_set_idx (1 bit for 2 sets)

        // Long-term ref pics:
        w.write_ue(u32::from(use_sps_ltr)); // num_long_term_sps
        w.write_ue(u32::from(inline_ltr.is_some())); // num_long_term_pics
        if use_sps_ltr {
            // When num_long_term_ref_pics_sps == 1, lt_idx_sps takes 0 bits (ceil(log2(1)) == 0).
            w.write_bit(false); // delta_poc_msb_present_flag[0]
        }
        if let Some((lt_lsb, used, msb_cycle)) = inline_ltr {
            w.write_bits(lt_lsb, 4);
            w.write_bit(used);
            w.write_bit(msb_cycle.is_some());
            if let Some(cycle) = msb_cycle {
                w.write_ue(cycle);
            }
        }
        wrap_nalu(1, &w.finish_rbsp())
    }

    #[test]
    fn parses_inter_rps_prediction_ltr_poc_wraparound_and_hvcc_output() {
        let mut stream = Vec::new();
        stream.extend(build_synthetic_vps());
        stream.extend(build_synthetic_sps_with_ltr_and_inter_rps());
        stream.extend(build_synthetic_pps());
        // POC 0 (IDR)
        stream.extend(build_idr_slice());
        // POC 1 (ST-RPS 0: [-1], plus SPS LTR pointing to POC 0)
        stream.extend(build_p_slice(1, 0, true, None));
        // POC 2 (ST-RPS 1 predicted from 0: [-2, -1], plus SPS LTR pointing to POC 0)
        stream.extend(build_p_slice(2, 1, true, None));
        // Advance POC across wraparound (MaxPicOrderCntLsb = 16): 2 -> 9 -> 15 -> 16 (lsb 0)
        // POC 9: inline ST-RPS? Use SPS ST-RPS? Here we just test parser + POC wraparound with inline LTR!
        stream.extend(build_p_slice(10, 0, true, Some((2, true, Some(0)))));
        // POC 17 (lsb = 1; prev_lsb = 10; 10 - 1 = 9 >= 8 => MSB wraps +16 => POC = 17!)
        stream.extend(build_p_slice(1, 0, true, None));

        // Verify Hvcc output format prefixes NALUs with 4-byte big-endian length.
        let mut hvcc_parser = ParserH265::new(ParserOptionsH265 {
            input_format: InputBytestreamFormatH265::AnnexB,
            output_format: OutputBytestreamFormatH265::Hvcc,
        });
        let mut hvcc_aus = hvcc_parser.parse(&stream, Some(42)).unwrap();
        hvcc_aus.extend(hvcc_parser.flush().unwrap());
        assert_eq!(hvcc_aus.len(), 5);
        for nalu in &hvcc_aus[0].0 {
            let len = u32::from_be_bytes(nalu.raw_bytes[..4].try_into().unwrap()) as usize;
            assert_eq!(len, nalu.raw_bytes.len() - 4);
        }

        // Verify inter-RPS prediction derived [-2, -1] on SPS ST-RPS[1].
        let sps = hvcc_aus[0]
            .0
            .iter()
            .find_map(|n| match &n.parsed {
                ParsedNaluH265::Sps(s) => Some(s),
                _ => None,
            })
            .expect("SPS missing");
        assert_eq!(sps.st_ref_pic_sets.len(), 2);
        assert_eq!(sps.st_ref_pic_sets[0].delta_poc_s0, vec![-1]);
        assert_eq!(sps.st_ref_pic_sets[1].delta_poc_s0, vec![-1, -2]);
        assert_eq!(sps.lt_ref_pic_poc_lsb_sps, vec![0]);

        // Verify ReferenceContextH265 tracks LTR + POC MSB wraparound.
        #[cfg(supported)]
        {
            use crate::device::CorruptedStateHandling;
            use crate::parser::h265::reference_manager::{
                DecoderInstructionH265, ReferenceContextH265,
            };

            let mut ctx = ReferenceContextH265::new(CorruptedStateHandling::Tolerant);
            let instructions = ctx.compile_access_units(hvcc_aus).unwrap();
            let mut decoded = Vec::new();
            for inst in instructions {
                match inst {
                    DecoderInstructionH265::Idr { decode_info, .. }
                    | DecoderInstructionH265::Decode { decode_info, .. } => {
                        decoded.push(decode_info);
                    }
                    _ => {}
                }
            }
            assert_eq!(decoded.len(), 5);
            assert_eq!(decoded[0].pic_order_cnt, 0);
            assert_eq!(decoded[1].pic_order_cnt, 1);
            assert_eq!(decoded[1].ref_pic_set_lt_curr.len(), 1);
            assert_eq!(decoded[2].pic_order_cnt, 2);
            assert_eq!(decoded[2].ref_pic_set_st_curr_before.len(), 2);
            assert_eq!(decoded[2].ref_pic_set_lt_curr.len(), 1);
            assert_eq!(decoded[3].pic_order_cnt, 10);
            // Both SPS LTR (POC 0) and inline slice LTR (POC 2) resolved in RefPicSetLtCurr!
            assert_eq!(decoded[3].ref_pic_set_lt_curr.len(), 2);
            assert!(decoded[3].active_references.iter().any(|r| r.is_long_term));
            // POC MSB wrapped by +16: lsb=1 -> POC=17!
            assert_eq!(decoded[4].pic_order_cnt, 17);
        }
    }

    #[test]
    fn adversarial_truncation_and_fuzzing_never_panics() {
        let mut valid_stream = Vec::new();
        valid_stream.extend(build_synthetic_vps());
        valid_stream.extend(build_synthetic_sps_with_ltr_and_inter_rps());
        valid_stream.extend(build_synthetic_pps());
        valid_stream.extend(build_idr_slice());
        valid_stream.extend(build_p_slice(1, 0, true, Some((0, true, Some(0)))));

        // 1. Truncate valid stream at every single byte boundary.
        for cut in 0..=valid_stream.len() {
            let mut p = ParserH265::default();
            let _ = p.parse(&valid_stream[..cut], None);
            let _ = p.flush();
        }

        // 2. Deterministic pseudo-random fuzzing across all NAL types (0..63),
        //    both Annex B and HVCC.
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next_u8 = || -> u8 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as u8
        };

        for iter in 0..400u32 {
            let nal_type = (iter % 64) as u8;
            let len = (next_u8() as usize) % 64;
            let mut body = Vec::with_capacity(len);
            for _ in 0..len {
                body.push(next_u8());
            }
            let nalu = wrap_nalu(nal_type, &body);
            let mut p = ParserH265::default();
            // Feed valid VPS/SPS/PPS first on odd iterations so slice parser is exercised deeply.
            if iter % 2 == 1 {
                let _ = p.parse(&build_synthetic_vps(), None);
                let _ = p.parse(&build_synthetic_sps_with_ltr_and_inter_rps(), None);
                let _ = p.parse(&build_synthetic_pps(), None);
            }
            let _ = p.parse(&nalu, None);
            let _ = p.flush();
        }
    }

    #[test]
    fn rejects_truncation_bypass_and_invalid_crop_and_scaling_overflow() {
        // A. chroma_format_idc = 257 (truncates to 1 if cast to u8 before bounds check!)
        let mut w = BitWriter::new();
        w.write_bits(0, 4);
        w.write_bits(0, 3);
        w.write_bit(true);
        write_ptl(&mut w);
        w.write_ue(0); // sps_id
        w.write_ue(257); // INVALID chroma_format_idc
        w.write_ue(320);
        w.write_ue(240);
        w.write_bit(false);
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(0);
        assert!(
            Sps::parse(&w.finish_rbsp()).is_err(),
            "chroma_format_idc=257 must be rejected (no u8 truncation bypass)"
        );

        // B. log2_max_pic_order_cnt_lsb_minus4 = 256 (truncates to 0 if cast to u8 first!)
        let mut w = BitWriter::new();
        w.write_bits(0, 4);
        w.write_bits(0, 3);
        w.write_bit(true);
        write_ptl(&mut w);
        w.write_ue(0);
        w.write_ue(1);
        w.write_ue(320);
        w.write_ue(240);
        w.write_bit(false);
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(256); // INVALID log2_max_pic_order_cnt_lsb_minus4
        assert!(
            Sps::parse(&w.finish_rbsp()).is_err(),
            "log2_max_pic_order_cnt_lsb_minus4=256 must be rejected"
        );

        // C. Conformance window cropping >= coded dimensions -> pixel_dimensions would be 0!
        let mut w = BitWriter::new();
        w.write_bits(0, 4);
        w.write_bits(0, 3);
        w.write_bit(true);
        write_ptl(&mut w);
        w.write_ue(0);
        w.write_ue(1); // 4:2:0 => sub_w=2, sub_h=2
        w.write_ue(320);
        w.write_ue(240);
        w.write_bit(true); // conformance_window_flag
        w.write_ue(100); // left
        w.write_ue(100); // right => 2*(100+100)=400 >= 320!
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(0);
        w.write_bit(false);
        w.write_ue(1);
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(3);
        w.write_ue(0);
        w.write_ue(3);
        w.write_ue(0);
        w.write_ue(0);
        w.write_bit(false);
        w.write_bit(false);
        w.write_bit(false);
        w.write_bit(false);
        w.write_ue(0);
        w.write_bit(false);
        w.write_bit(false);
        w.write_bit(false);
        w.write_bit(false);
        w.write_bit(false);
        assert!(
            Sps::parse(&w.finish_rbsp()).is_err(),
            "conformance crop >= coded dimensions must be rejected"
        );

        // D. Out-of-range scaling_list_delta_coef (-300, spec allows -128..=127)
        let mut w = BitWriter::new();
        w.write_bits(0, 4);
        w.write_bits(0, 3);
        w.write_bit(true);
        write_ptl(&mut w);
        w.write_ue(0);
        w.write_ue(1);
        w.write_ue(320);
        w.write_ue(240);
        w.write_bit(false);
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(0);
        w.write_bit(false);
        w.write_ue(1);
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(3);
        w.write_ue(0);
        w.write_ue(3);
        w.write_ue(0);
        w.write_ue(0);
        w.write_bit(true); // scaling_list_enabled
        w.write_bit(true); // sps_scaling_list_data_present
        w.write_bit(true); // pred_mode_flag = 1 (explicit coefs for sizeId=0, matrixId=0)
        w.write_se(-300); // INVALID delta_coef!
        assert!(
            Sps::parse(&w.finish_rbsp()).is_err(),
            "scaling_list_delta_coef = -300 must be rejected"
        );
    }
}
