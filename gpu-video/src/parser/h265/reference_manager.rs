//! ITU-T H.265 §8.3.1 (POC) and §8.3.2 (Reference Picture Set & DPB management)
//! compiling parsed Access Units into backend-agnostic decoder instructions.

use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::device::CorruptedStateHandling;
use crate::parser::reference_manager::{ReferenceId, ReferenceManagementError};

use super::au_splitter::{AccessUnitH265, ParsedNaluH265};
use super::nal::{NalUnitType, Pps, SliceHeader, Sps, Vps};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReferencePictureInfoH265 {
    pub(crate) reference_id: ReferenceId,
    pub(crate) pic_order_cnt: i32,
    pub(crate) is_long_term: bool,
    pub(crate) unused_for_reference: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct DecodeInformationH265 {
    pub(crate) rbsp_bytes: Vec<u8>,
    #[cfg_attr(video_toolbox, expect(dead_code))]
    pub(crate) slice_offsets: Vec<usize>,
    #[cfg_attr(video_toolbox, expect(dead_code))]
    pub(crate) vps_id: u8,
    pub(crate) sps_id: u8,
    #[cfg_attr(video_toolbox, expect(dead_code))]
    pub(crate) pps_id: u8,
    pub(crate) pic_order_cnt: i32,
    pub(crate) is_irap: bool,
    #[cfg_attr(video_toolbox, expect(dead_code))]
    pub(crate) is_idr: bool,
    #[cfg_attr(video_toolbox, expect(dead_code))]
    pub(crate) is_reference: bool,
    pub(crate) pic_output_flag: bool,
    #[cfg_attr(video_toolbox, expect(dead_code))]
    pub(crate) short_term_ref_pic_set_sps_flag: bool,
    #[cfg_attr(video_toolbox, expect(dead_code))]
    pub(crate) num_bits_for_st_ref_pic_set_in_slice: u16,
    #[cfg_attr(video_toolbox, expect(dead_code))]
    pub(crate) num_delta_pocs_of_ref_rps_idx: u8,
    pub(crate) max_num_reorder_frames: u64,
    pub(crate) pts: Option<u64>,
    /// All active DPB reference pictures kept for this picture (all 5 RPS sets).
    #[cfg_attr(all(video_toolbox, not(test)), expect(dead_code))]
    pub(crate) active_references: Vec<ReferencePictureInfoH265>,
    /// `ReferenceId`s belonging to `RefPicSetStCurrBefore` (max 8 entries).
    #[cfg_attr(all(video_toolbox, not(test)), expect(dead_code))]
    pub(crate) ref_pic_set_st_curr_before: Vec<ReferenceId>,
    /// `ReferenceId`s belonging to `RefPicSetStCurrAfter` (max 8 entries).
    #[cfg_attr(video_toolbox, expect(dead_code))]
    pub(crate) ref_pic_set_st_curr_after: Vec<ReferenceId>,
    /// `ReferenceId`s belonging to `RefPicSetLtCurr` (max 8 entries).
    #[cfg_attr(all(video_toolbox, not(test)), expect(dead_code))]
    pub(crate) ref_pic_set_lt_curr: Vec<ReferenceId>,
}

#[derive(Debug, Clone)]
pub(crate) enum DecoderInstructionH265 {
    Vps {
        vps: Vps,
        #[cfg_attr(vulkan, expect(unused))]
        raw_bytes: Box<[u8]>,
    },
    Sps {
        sps: Sps,
        #[cfg_attr(vulkan, expect(unused))]
        raw_bytes: Box<[u8]>,
    },
    Pps {
        pps: Pps,
        #[cfg_attr(vulkan, expect(unused))]
        raw_bytes: Box<[u8]>,
    },
    Idr {
        decode_info: DecodeInformationH265,
        #[cfg_attr(video_toolbox, expect(dead_code))]
        reference_id: ReferenceId,
    },
    Decode {
        decode_info: DecodeInformationH265,
        #[cfg_attr(video_toolbox, expect(dead_code))]
        reference_id: ReferenceId,
    },
    Drop {
        #[cfg_attr(video_toolbox, expect(dead_code))]
        reference_ids: Vec<ReferenceId>,
    },
}

#[derive(Debug, Clone, Copy)]
struct DpbEntry {
    reference_id: ReferenceId,
    pic_order_cnt: i32,
}

pub(crate) struct ReferenceContextH265 {
    // Shared, because every picture needs its active SPS/PPS while `self` is
    // mutated; cloning an `Arc` avoids deep-copying RPS sets and scaling lists.
    sps: FxHashMap<u8, Arc<Sps>>,
    pps: FxHashMap<u8, Arc<Pps>>,
    dpb: Vec<DpbEntry>,
    next_ref_id: usize,
    prev_tid0_poc_lsb: i32,
    prev_tid0_poc_msb: i32,
    first_picture_received: bool,
    no_rasl_output_for_curr_irap: bool,
    corrupted_state: bool,
    corrupted_state_handling: CorruptedStateHandling,
}

impl ReferenceContextH265 {
    pub(crate) fn new(corrupted_state_handling: CorruptedStateHandling) -> Self {
        Self {
            sps: FxHashMap::default(),
            pps: FxHashMap::default(),
            dpb: Vec::new(),
            next_ref_id: 0,
            prev_tid0_poc_lsb: 0,
            prev_tid0_poc_msb: 0,
            first_picture_received: false,
            no_rasl_output_for_curr_irap: true,
            corrupted_state: false,
            corrupted_state_handling,
        }
    }

    pub(crate) fn mark_corrupted_state(&mut self) {
        self.corrupted_state = true;
    }

    fn alloc_ref_id(&mut self) -> ReferenceId {
        let id = ReferenceId(self.next_ref_id);
        self.next_ref_id = self.next_ref_id.wrapping_add(1);
        id
    }

    pub(crate) fn compile_access_units(
        &mut self,
        access_units: Vec<AccessUnitH265>,
    ) -> Result<Vec<DecoderInstructionH265>, ReferenceManagementError> {
        let mut instructions = Vec::new();
        for AccessUnitH265(nalus) in access_units {
            let mut slices: Vec<(SliceHeader, Box<[u8]>, Option<u64>)> = Vec::new();
            for nalu in nalus {
                match nalu.parsed {
                    ParsedNaluH265::Vps(vps) => {
                        instructions.push(DecoderInstructionH265::Vps {
                            vps,
                            raw_bytes: nalu.raw_bytes,
                        });
                    }
                    ParsedNaluH265::Sps(sps) => {
                        self.sps
                            .insert(sps.sps_seq_parameter_set_id, Arc::new(sps.clone()));
                        instructions.push(DecoderInstructionH265::Sps {
                            sps,
                            raw_bytes: nalu.raw_bytes,
                        });
                    }
                    ParsedNaluH265::Pps(pps) => {
                        self.pps
                            .insert(pps.pps_pic_parameter_set_id, Arc::new(pps.clone()));
                        instructions.push(DecoderInstructionH265::Pps {
                            pps,
                            raw_bytes: nalu.raw_bytes,
                        });
                    }
                    ParsedNaluH265::Slice(header) => {
                        slices.push((header, nalu.raw_bytes, nalu.pts));
                    }
                    ParsedNaluH265::Other(header) => {
                        if matches!(
                            header.nal_unit_type,
                            NalUnitType::EosNut | NalUnitType::EobNut
                        ) {
                            self.first_picture_received = false;
                        }
                    }
                }
            }

            if !slices.is_empty() {
                let mut pic_inst = self.put_picture(slices)?;
                instructions.append(&mut pic_inst);
            }
        }
        Ok(instructions)
    }

    fn put_picture(
        &mut self,
        slices: Vec<(SliceHeader, Box<[u8]>, Option<u64>)>,
    ) -> Result<Vec<DecoderInstructionH265>, ReferenceManagementError> {
        // Find the first independent slice header in this picture.
        let (first_header, pts) = match slices
            .iter()
            .find(|(h, _, _)| !h.dependent_slice_segment_flag)
        {
            Some((h, _, pts)) => (h.clone(), *pts),
            None => return Ok(Vec::new()),
        };

        let nal_type = first_header.nal_header.nal_unit_type;
        let is_irap = nal_type.is_irap();
        let is_idr = nal_type.is_idr();
        let is_bla = nal_type.is_bla();

        // Determine NoRaslOutputFlag per ITU-T H.265 §8.1.3.
        let no_rasl_output = if is_irap {
            is_idr || is_bla || !self.first_picture_received || self.corrupted_state
        } else {
            false
        };

        if is_irap {
            self.no_rasl_output_for_curr_irap = no_rasl_output;
            if no_rasl_output {
                self.corrupted_state = false;
            }
        }

        // Skip RASL pictures when NoRaslOutputFlag == 1 for the associated IRAP
        // (open-GOP CRA leading pictures whose references are before the CRA).
        if nal_type.is_rasl() && self.no_rasl_output_for_curr_irap {
            return Ok(Vec::new());
        }

        if self.corrupted_state {
            match self.corrupted_state_handling {
                CorruptedStateHandling::Strict => {
                    return Err(ReferenceManagementError::CorruptedState);
                }
                CorruptedStateHandling::Tolerant => {}
            }
        }

        if !self.first_picture_received && !is_irap {
            match self.corrupted_state_handling {
                CorruptedStateHandling::Strict => {
                    return Err(ReferenceManagementError::CorruptedState);
                }
                CorruptedStateHandling::Tolerant => {}
            }
        }

        let pps = self
            .pps
            .get(&first_header.slice_pic_parameter_set_id)
            .ok_or_else(|| {
                ReferenceManagementError::IncorrectData(format!(
                    "missing PPS id {}",
                    first_header.slice_pic_parameter_set_id
                ))
            })?
            .clone();
        let sps = self
            .sps
            .get(&pps.pps_seq_parameter_set_id)
            .ok_or_else(|| {
                ReferenceManagementError::IncorrectData(format!(
                    "missing SPS id {}",
                    pps.pps_seq_parameter_set_id
                ))
            })?
            .clone();

        // Derive PicOrderCntVal per ITU-T H.265 §8.3.1.
        let max_poc_lsb = sps.max_pic_order_cnt_lsb();
        let poc_lsb = if is_idr {
            0
        } else {
            i32::from(first_header.slice_pic_order_cnt_lsb)
        };
        let poc_msb = if is_irap && no_rasl_output {
            0
        } else if poc_lsb < self.prev_tid0_poc_lsb
            && (self.prev_tid0_poc_lsb - poc_lsb) >= (max_poc_lsb / 2)
        {
            self.prev_tid0_poc_msb.wrapping_add(max_poc_lsb)
        } else if poc_lsb > self.prev_tid0_poc_lsb
            && (poc_lsb - self.prev_tid0_poc_lsb) > (max_poc_lsb / 2)
        {
            self.prev_tid0_poc_msb.wrapping_sub(max_poc_lsb)
        } else {
            self.prev_tid0_poc_msb
        };
        let pic_order_cnt = poc_msb.wrapping_add(poc_lsb);

        let temporal_id = first_header.nal_header.nuh_temporal_id_plus1 - 1;
        if temporal_id == 0 && !nal_type.is_rasl() && !nal_type.is_radl() && !nal_type.is_slnr() {
            self.prev_tid0_poc_lsb = poc_lsb;
            self.prev_tid0_poc_msb = poc_msb;
        }
        self.first_picture_received = true;

        // Concatenate slice NALUs and record slice segment offsets.
        let total_len: usize = slices.iter().map(|(_, b, _)| b.len()).sum();
        let mut rbsp_bytes = Vec::with_capacity(total_len);
        let mut slice_offsets = Vec::with_capacity(slices.len());
        for (_, raw, _) in &slices {
            slice_offsets.push(rbsp_bytes.len());
            rbsp_bytes.extend_from_slice(raw);
        }

        let mut instructions = Vec::new();
        let mut active_references = Vec::new();
        let mut ref_pic_set_st_curr_before = Vec::new();
        let mut ref_pic_set_st_curr_after = Vec::new();
        let mut ref_pic_set_lt_curr = Vec::new();

        // Reset DPB on IDR, BLA, or a CRA that starts decoding (NoRaslOutputFlag == 1).
        let reset_dpb = is_idr || is_bla || (is_irap && no_rasl_output);
        if reset_dpb {
            if !self.dpb.is_empty() {
                let dropped = self.dpb.drain(..).map(|e| e.reference_id).collect();
                instructions.push(DecoderInstructionH265::Drop {
                    reference_ids: dropped,
                });
            }
        } else {
            // Build RPS lists (ITU-T H.265 §8.3.2) and track which DPB entries stay alive.
            let mut keep_ids: Vec<(ReferenceId, bool)> = Vec::new();
            let mut missing_required_ref = false;

            if let Some(st_rps) = &first_header.active_st_rps {
                for (&delta, &used) in st_rps
                    .delta_poc_s0
                    .iter()
                    .zip(st_rps.used_by_curr_pic_s0.iter())
                {
                    let target_poc = pic_order_cnt.wrapping_add(delta);
                    if let Some(entry) = self.dpb.iter().find(|e| e.pic_order_cnt == target_poc) {
                        if used && ref_pic_set_st_curr_before.len() < 8 {
                            ref_pic_set_st_curr_before.push(entry.reference_id);
                        }
                        if !keep_ids.iter().any(|(id, _)| *id == entry.reference_id) {
                            keep_ids.push((entry.reference_id, false));
                        }
                    } else if used {
                        missing_required_ref = true;
                    }
                }

                for (&delta, &used) in st_rps
                    .delta_poc_s1
                    .iter()
                    .zip(st_rps.used_by_curr_pic_s1.iter())
                {
                    let target_poc = pic_order_cnt.wrapping_add(delta);
                    if let Some(entry) = self.dpb.iter().find(|e| e.pic_order_cnt == target_poc) {
                        if used && ref_pic_set_st_curr_after.len() < 8 {
                            ref_pic_set_st_curr_after.push(entry.reference_id);
                        }
                        if !keep_ids.iter().any(|(id, _)| *id == entry.reference_id) {
                            keep_ids.push((entry.reference_id, false));
                        }
                    } else if used {
                        missing_required_ref = true;
                    }
                }
            }

            let poc_lsb_mask = max_poc_lsb - 1;
            for lt in &first_header.long_term_refs {
                let found = if lt.delta_poc_msb_present_flag {
                    let target_poc = pic_order_cnt
                        .wrapping_sub((lt.delta_poc_msb_cycle_lt as i32).wrapping_mul(max_poc_lsb))
                        .wrapping_sub(pic_order_cnt & poc_lsb_mask)
                        .wrapping_add(i32::from(lt.poc_lsb_lt));
                    self.dpb.iter().find(|e| e.pic_order_cnt == target_poc)
                } else {
                    let target_lsb = i32::from(lt.poc_lsb_lt);
                    self.dpb
                        .iter()
                        .find(|e| (e.pic_order_cnt & poc_lsb_mask) == target_lsb)
                };

                if let Some(entry) = found {
                    if lt.used_by_curr_pic_lt_flag && ref_pic_set_lt_curr.len() < 8 {
                        ref_pic_set_lt_curr.push(entry.reference_id);
                    }
                    if let Some(existing) = keep_ids
                        .iter_mut()
                        .find(|(id, _)| *id == entry.reference_id)
                    {
                        existing.1 = true;
                    } else {
                        keep_ids.push((entry.reference_id, true));
                    }
                } else if lt.used_by_curr_pic_lt_flag {
                    missing_required_ref = true;
                }
            }

            if missing_required_ref
                && self.corrupted_state_handling == CorruptedStateHandling::Strict
            {
                self.corrupted_state = true;
                return Err(ReferenceManagementError::CorruptedState);
            }

            // Evict DPB entries not in any of the 5 RPS sets.
            let mut dropped = Vec::new();
            self.dpb.retain(|entry| {
                let kept = keep_ids.iter().any(|(id, _)| *id == entry.reference_id);
                if !kept {
                    dropped.push(entry.reference_id);
                }
                kept
            });
            if !dropped.is_empty() {
                instructions.push(DecoderInstructionH265::Drop {
                    reference_ids: dropped,
                });
            }

            for entry in &self.dpb {
                let is_long_term = keep_ids
                    .iter()
                    .find(|(id, _)| *id == entry.reference_id)
                    .map(|(_, lt)| *lt)
                    .unwrap_or(false);
                active_references.push(ReferencePictureInfoH265 {
                    reference_id: entry.reference_id,
                    pic_order_cnt: entry.pic_order_cnt,
                    is_long_term,
                    unused_for_reference: false,
                });
            }
        }

        let reference_id = self.alloc_ref_id();
        // Every decoded picture occupies a DPB slot until dropped by a subsequent
        // picture's RPS; mark SLNR pictures as non-reference in picture info while
        // still allocating a DPB slot (which will be dropped on the next picture).
        let is_reference = !nal_type.is_slnr();
        self.dpb.push(DpbEntry {
            reference_id,
            pic_order_cnt,
        });

        let decode_info = DecodeInformationH265 {
            rbsp_bytes,
            slice_offsets,
            vps_id: sps.sps_video_parameter_set_id,
            sps_id: sps.sps_seq_parameter_set_id,
            pps_id: pps.pps_pic_parameter_set_id,
            pic_order_cnt,
            is_irap,
            is_idr,
            is_reference,
            pic_output_flag: first_header.pic_output_flag,
            short_term_ref_pic_set_sps_flag: first_header.short_term_ref_pic_set_sps_flag,
            num_bits_for_st_ref_pic_set_in_slice: first_header.num_bits_for_st_ref_pic_set_in_slice,
            num_delta_pocs_of_ref_rps_idx: first_header.num_delta_pocs_of_ref_rps_idx,
            max_num_reorder_frames: sps.max_num_reorder_pics(),
            pts,
            active_references,
            ref_pic_set_st_curr_before,
            ref_pic_set_st_curr_after,
            ref_pic_set_lt_curr,
        };

        if reset_dpb {
            instructions.push(DecoderInstructionH265::Idr {
                decode_info,
                reference_id,
            });
        } else {
            instructions.push(DecoderInstructionH265::Decode {
                decode_info,
                reference_id,
            });
        }

        Ok(instructions)
    }
}
