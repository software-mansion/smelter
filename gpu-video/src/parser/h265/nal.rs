//! ITU-T H.265 (HEVC) NAL unit, VPS, SPS, PPS, scaling list, ST-RPS, VUI and
//! slice segment header parsing.

use super::bitreader::{BitReader, BitReaderError, nal_to_rbsp, nal_to_rbsp_prefix};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error(transparent)]
    BitReader(#[from] BitReaderError),
    #[error("NAL unit too short for 2-byte HEVC header")]
    NalTooShort,
    #[error("forbidden_zero_bit is non-zero in HEVC NAL header")]
    ForbiddenZeroBitSet,
    #[error("invalid nuh_temporal_id_plus1 (must be >= 1)")]
    InvalidTemporalId,
    #[error("referenced VPS {0} not found")]
    MissingVps(u8),
    #[error("referenced SPS {0} not found")]
    MissingSps(u8),
    #[error("referenced PPS {0} not found")]
    MissingPps(u8),
    #[error("invalid syntax value for {field}: {value}")]
    InvalidValue { field: &'static str, value: u64 },
}

/// HEVC NAL unit types (ITU-T H.265 Table 7-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NalUnitType {
    TrailN = 0,
    TrailR = 1,
    TsaN = 2,
    TsaR = 3,
    StsaN = 4,
    StsaR = 5,
    RadlN = 6,
    RadlR = 7,
    RaslN = 8,
    RaslR = 9,
    BlaWLp = 16,
    BlaWRadl = 17,
    BlaNLp = 18,
    IdrWRadl = 19,
    IdrNLp = 20,
    CraNut = 21,
    VpsNut = 32,
    SpsNut = 33,
    PpsNut = 34,
    AudNut = 35,
    EosNut = 36,
    EobNut = 37,
    FdNut = 38,
    PrefixSeiNut = 39,
    SuffixSeiNut = 40,
    Other(u8),
}

impl NalUnitType {
    pub fn from_raw(raw: u8) -> Self {
        match raw {
            0 => Self::TrailN,
            1 => Self::TrailR,
            2 => Self::TsaN,
            3 => Self::TsaR,
            4 => Self::StsaN,
            5 => Self::StsaR,
            6 => Self::RadlN,
            7 => Self::RadlR,
            8 => Self::RaslN,
            9 => Self::RaslR,
            16 => Self::BlaWLp,
            17 => Self::BlaWRadl,
            18 => Self::BlaNLp,
            19 => Self::IdrWRadl,
            20 => Self::IdrNLp,
            21 => Self::CraNut,
            32 => Self::VpsNut,
            33 => Self::SpsNut,
            34 => Self::PpsNut,
            35 => Self::AudNut,
            36 => Self::EosNut,
            37 => Self::EobNut,
            38 => Self::FdNut,
            39 => Self::PrefixSeiNut,
            40 => Self::SuffixSeiNut,
            other => Self::Other(other),
        }
    }

    pub fn raw(self) -> u8 {
        match self {
            Self::TrailN => 0,
            Self::TrailR => 1,
            Self::TsaN => 2,
            Self::TsaR => 3,
            Self::StsaN => 4,
            Self::StsaR => 5,
            Self::RadlN => 6,
            Self::RadlR => 7,
            Self::RaslN => 8,
            Self::RaslR => 9,
            Self::BlaWLp => 16,
            Self::BlaWRadl => 17,
            Self::BlaNLp => 18,
            Self::IdrWRadl => 19,
            Self::IdrNLp => 20,
            Self::CraNut => 21,
            Self::VpsNut => 32,
            Self::SpsNut => 33,
            Self::PpsNut => 34,
            Self::AudNut => 35,
            Self::EosNut => 36,
            Self::EobNut => 37,
            Self::FdNut => 38,
            Self::PrefixSeiNut => 39,
            Self::SuffixSeiNut => 40,
            Self::Other(v) => v,
        }
    }

    pub fn is_vcl(self) -> bool {
        self.raw() <= 31
    }

    pub fn is_irap(self) -> bool {
        (16..=23).contains(&self.raw())
    }

    pub fn is_idr(self) -> bool {
        matches!(self, Self::IdrWRadl | Self::IdrNLp)
    }

    pub fn is_bla(self) -> bool {
        matches!(self, Self::BlaWLp | Self::BlaWRadl | Self::BlaNLp)
    }

    pub fn is_cra(self) -> bool {
        matches!(self, Self::CraNut)
    }

    pub fn is_rasl(self) -> bool {
        matches!(self, Self::RaslN | Self::RaslR)
    }

    pub fn is_radl(self) -> bool {
        matches!(self, Self::RadlN | Self::RadlR)
    }

    /// True if this VCL NAL unit is a sub-layer non-reference picture (SLNR).
    pub fn is_slnr(self) -> bool {
        matches!(
            self,
            Self::TrailN | Self::TsaN | Self::StsaN | Self::RadlN | Self::RaslN
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalUnitHeader {
    pub nal_unit_type: NalUnitType,
    pub nuh_layer_id: u8,
    pub nuh_temporal_id_plus1: u8,
}

impl NalUnitHeader {
    pub fn parse(bytes: &[u8]) -> Result<Self, ParseError> {
        if bytes.len() < 2 {
            return Err(ParseError::NalTooShort);
        }
        if (bytes[0] & 0x80) != 0 {
            return Err(ParseError::ForbiddenZeroBitSet);
        }
        let nal_unit_type = NalUnitType::from_raw((bytes[0] >> 1) & 0x3f);
        let nuh_layer_id = ((bytes[0] & 0x01) << 5) | ((bytes[1] >> 3) & 0x1f);
        let nuh_temporal_id_plus1 = bytes[1] & 0x07;
        if nuh_temporal_id_plus1 == 0 {
            return Err(ParseError::InvalidTemporalId);
        }
        Ok(Self {
            nal_unit_type,
            nuh_layer_id,
            nuh_temporal_id_plus1,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileTierLevel {
    pub general_profile_space: u8,
    pub general_tier_flag: bool,
    pub general_profile_idc: u8,
    pub general_profile_compatibility_flags: u32,
    pub general_progressive_source_flag: bool,
    pub general_interlaced_source_flag: bool,
    pub general_non_packed_constraint_flag: bool,
    pub general_frame_only_constraint_flag: bool,
    pub general_level_idc: u8,
}

fn parse_profile_tier_level(
    r: &mut BitReader<'_>,
    profile_present_flag: bool,
    max_num_sub_layers_minus1: u8,
) -> Result<ProfileTierLevel, ParseError> {
    let mut ptl = ProfileTierLevel {
        general_profile_space: 0,
        general_tier_flag: false,
        general_profile_idc: 0,
        general_profile_compatibility_flags: 0,
        general_progressive_source_flag: false,
        general_interlaced_source_flag: false,
        general_non_packed_constraint_flag: false,
        general_frame_only_constraint_flag: false,
        general_level_idc: 0,
    };

    if profile_present_flag {
        ptl.general_profile_space = r.read_bits(2)? as u8;
        ptl.general_tier_flag = r.read_bit()?;
        ptl.general_profile_idc = r.read_bits(5)? as u8;
        ptl.general_profile_compatibility_flags = r.read_bits(32)?;
        ptl.general_progressive_source_flag = r.read_bit()?;
        ptl.general_interlaced_source_flag = r.read_bit()?;
        ptl.general_non_packed_constraint_flag = r.read_bit()?;
        ptl.general_frame_only_constraint_flag = r.read_bit()?;
        // Remaining 44 constraint indicator flags
        r.skip_bits(44)?;
    }

    ptl.general_level_idc = r.read_bits(8)? as u8;

    let mut sub_layer_profile_present = [false; 8];
    let mut sub_layer_level_present = [false; 8];
    for i in 0..usize::from(max_num_sub_layers_minus1) {
        sub_layer_profile_present[i] = r.read_bit()?;
        sub_layer_level_present[i] = r.read_bit()?;
    }
    if max_num_sub_layers_minus1 > 0 {
        for _ in max_num_sub_layers_minus1..8 {
            r.skip_bits(2)?;
        }
    }
    for i in 0..usize::from(max_num_sub_layers_minus1) {
        if sub_layer_profile_present[i] {
            r.skip_bits(88)?;
        }
        if sub_layer_level_present[i] {
            r.skip_bits(8)?;
        }
    }

    Ok(ptl)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DecPicBufMgr {
    pub max_dec_pic_buffering_minus1: [u8; 7],
    pub max_num_reorder_pics: [u8; 7],
    pub max_latency_increase_plus1: [u32; 7],
}

/// Default 4x4 scaling list (flat 16) per ITU-T H.265 §7.4.5.
const DEFAULT_SCALING_LIST_4X4: [u8; 16] = [16; 16];

/// Default 8x8/16x16/32x32 intra scaling list in up-right diagonal scan order
/// (ITU-T H.265 Table 7-5).
const DEFAULT_SCALING_LIST_8X8_INTRA: [u8; 64] = [
    16, 16, 16, 16, 17, 18, 21, 24, 16, 16, 16, 16, 17, 19, 22, 25, 16, 16, 17, 18, 20, 22, 25, 29,
    16, 16, 18, 21, 24, 27, 31, 36, 17, 17, 20, 24, 30, 35, 41, 47, 18, 19, 22, 27, 35, 44, 54, 65,
    21, 22, 25, 31, 41, 54, 70, 88, 24, 25, 29, 36, 47, 65, 88, 115,
];

/// Default 8x8/16x16/32x32 inter scaling list in up-right diagonal scan order
/// (ITU-T H.265 Table 7-6).
const DEFAULT_SCALING_LIST_8X8_INTER: [u8; 64] = [
    16, 16, 16, 16, 17, 18, 20, 24, 16, 16, 16, 17, 18, 20, 24, 25, 16, 16, 17, 18, 20, 24, 25, 28,
    16, 17, 18, 20, 24, 25, 28, 33, 17, 18, 20, 24, 25, 28, 33, 41, 18, 20, 24, 25, 28, 33, 41, 54,
    20, 24, 25, 28, 33, 41, 54, 71, 24, 25, 28, 33, 41, 54, 71, 91,
];

/// Up-right diagonal scan order for 4x4 (maps scan index -> raster index).
const DIAG_SCAN_4X4: [usize; 16] = [0, 4, 1, 8, 5, 2, 12, 9, 6, 3, 13, 10, 7, 14, 11, 15];

/// Up-right diagonal scan order for 8x8 (maps scan index -> raster index).
const DIAG_SCAN_8X8: [usize; 64] = [
    0, 8, 1, 16, 9, 2, 24, 17, 10, 3, 32, 25, 18, 11, 4, 40, 33, 26, 19, 12, 5, 48, 41, 34, 27, 20,
    13, 6, 56, 49, 42, 35, 28, 21, 14, 7, 57, 50, 43, 36, 29, 22, 15, 58, 51, 44, 37, 30, 23, 59,
    52, 45, 38, 31, 60, 53, 46, 39, 61, 54, 47, 62, 55, 63,
];

fn default_scaling_list_8x8_diag(matrix_id: usize) -> [u8; 64] {
    let raster = if matrix_id < 3 {
        &DEFAULT_SCALING_LIST_8X8_INTRA
    } else {
        &DEFAULT_SCALING_LIST_8X8_INTER
    };
    let mut diag = [0u8; 64];
    for (scan_idx, &raster_idx) in DIAG_SCAN_8X8.iter().enumerate() {
        diag[scan_idx] = raster[raster_idx];
    }
    diag
}

fn default_scaling_list_4x4_diag() -> [u8; 16] {
    let mut diag = [0u8; 16];
    for (scan_idx, &raster_idx) in DIAG_SCAN_4X4.iter().enumerate() {
        diag[scan_idx] = DEFAULT_SCALING_LIST_4X4[raster_idx];
    }
    diag
}

/// HEVC scaling lists stored in up-right diagonal scan order (matching
/// ITU-T H.265 §7.3.4 and Vulkan `StdVideoH265ScalingLists`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalingListData {
    pub scaling_list_4x4: [[u8; 16]; 6],
    pub scaling_list_8x8: [[u8; 64]; 6],
    pub scaling_list_16x16: [[u8; 64]; 6],
    pub scaling_list_32x32: [[u8; 64]; 2],
    pub scaling_list_dc_coef_16x16: [u8; 6],
    pub scaling_list_dc_coef_32x32: [u8; 2],
}

impl Default for ScalingListData {
    fn default() -> Self {
        let mut s = Self {
            scaling_list_4x4: [default_scaling_list_4x4_diag(); 6],
            scaling_list_8x8: [[0; 64]; 6],
            scaling_list_16x16: [[0; 64]; 6],
            scaling_list_32x32: [[0; 64]; 2],
            scaling_list_dc_coef_16x16: [16; 6],
            scaling_list_dc_coef_32x32: [16; 2],
        };
        for m in 0..6 {
            s.scaling_list_8x8[m] = default_scaling_list_8x8_diag(m);
            s.scaling_list_16x16[m] = default_scaling_list_8x8_diag(m);
        }
        s.scaling_list_32x32[0] = default_scaling_list_8x8_diag(0);
        s.scaling_list_32x32[1] = default_scaling_list_8x8_diag(3);
        s
    }
}

fn parse_scaling_list_data(r: &mut BitReader<'_>) -> Result<ScalingListData, ParseError> {
    let mut data = ScalingListData::default();

    for size_id in 0..4usize {
        let matrix_step = if size_id == 3 { 3 } else { 1 };
        let mut matrix_id = 0usize;
        while matrix_id < 6 {
            let slot = if size_id == 3 {
                matrix_id / 3
            } else {
                matrix_id
            };
            let pred_mode_flag = r.read_bit()?;
            if !pred_mode_flag {
                let pred_matrix_id_delta = r.read_ue()? as usize;
                let step = if size_id == 3 { 3 } else { 1 };
                let delta = pred_matrix_id_delta.saturating_mul(step);
                if delta == 0 {
                    // Use default scaling list
                    match size_id {
                        0 => data.scaling_list_4x4[slot] = default_scaling_list_4x4_diag(),
                        1 => data.scaling_list_8x8[slot] = default_scaling_list_8x8_diag(matrix_id),
                        2 => {
                            data.scaling_list_16x16[slot] =
                                default_scaling_list_8x8_diag(matrix_id);
                            data.scaling_list_dc_coef_16x16[slot] = 16;
                        }
                        3 => {
                            data.scaling_list_32x32[slot] =
                                default_scaling_list_8x8_diag(matrix_id);
                            data.scaling_list_dc_coef_32x32[slot] = 16;
                        }
                        _ => unreachable!(),
                    }
                } else {
                    let ref_matrix_id =
                        matrix_id
                            .checked_sub(delta)
                            .ok_or(ParseError::InvalidValue {
                                field: "scaling_list_pred_matrix_id_delta",
                                value: pred_matrix_id_delta as u64,
                            })?;
                    let ref_slot = if size_id == 3 {
                        ref_matrix_id / 3
                    } else {
                        ref_matrix_id
                    };
                    match size_id {
                        0 => data.scaling_list_4x4[slot] = data.scaling_list_4x4[ref_slot],
                        1 => data.scaling_list_8x8[slot] = data.scaling_list_8x8[ref_slot],
                        2 => {
                            data.scaling_list_16x16[slot] = data.scaling_list_16x16[ref_slot];
                            data.scaling_list_dc_coef_16x16[slot] =
                                data.scaling_list_dc_coef_16x16[ref_slot];
                        }
                        3 => {
                            data.scaling_list_32x32[slot] = data.scaling_list_32x32[ref_slot];
                            data.scaling_list_dc_coef_32x32[slot] =
                                data.scaling_list_dc_coef_32x32[ref_slot];
                        }
                        _ => unreachable!(),
                    }
                }
            } else {
                let mut next_coef: i32 = 8;
                let coef_num = 64usize.min(1usize << (4 + (size_id << 1)));
                if size_id > 1 {
                    let dc_minus8 = r.read_se()?;
                    let dc = dc_minus8.checked_add(8).ok_or(ParseError::InvalidValue {
                        field: "scaling_list_dc_coef_minus8",
                        value: dc_minus8 as u64,
                    })?;
                    if !(1..=255).contains(&dc) {
                        return Err(ParseError::InvalidValue {
                            field: "scaling_list_dc_coef_minus8",
                            value: dc_minus8 as u64,
                        });
                    }
                    next_coef = dc;
                    if size_id == 2 {
                        data.scaling_list_dc_coef_16x16[slot] = dc as u8;
                    } else {
                        data.scaling_list_dc_coef_32x32[slot] = dc as u8;
                    }
                }
                for i in 0..coef_num {
                    let delta_coef = r.read_se()?;
                    if !(-128..=127).contains(&delta_coef) {
                        return Err(ParseError::InvalidValue {
                            field: "scaling_list_delta_coef",
                            value: delta_coef as u64,
                        });
                    }
                    next_coef = (next_coef + delta_coef).rem_euclid(256);
                    let val = next_coef as u8;
                    match size_id {
                        0 => data.scaling_list_4x4[slot][i] = val,
                        1 => data.scaling_list_8x8[slot][i] = val,
                        2 => data.scaling_list_16x16[slot][i] = val,
                        3 => data.scaling_list_32x32[slot][i] = val,
                        _ => unreachable!(),
                    }
                }
            }
            matrix_id += matrix_step;
        }
    }

    Ok(data)
}

/// Parsed and resolved short-term reference picture set (ITU-T H.265 §7.3.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortTermRefPicSet {
    // Raw syntax fields preserved for Vulkan `StdVideoH265ShortTermRefPicSet`.
    pub inter_ref_pic_set_prediction_flag: bool,
    pub delta_idx_minus1: u32,
    pub delta_rps_sign: bool,
    pub abs_delta_rps_minus1: u16,
    pub used_by_curr_pic_flag_bits: u16,
    pub use_delta_flag_bits: u16,
    pub raw_num_negative_pics: u8,
    pub raw_num_positive_pics: u8,
    pub raw_delta_poc_s0_minus1: [u16; 16],
    pub raw_delta_poc_s1_minus1: [u16; 16],
    pub raw_used_by_curr_pic_s0_bits: u16,
    pub raw_used_by_curr_pic_s1_bits: u16,

    // Resolved delta POCs & used flags for DPB/RPS derivation (§8.3.2).
    pub delta_poc_s0: Vec<i32>,
    pub used_by_curr_pic_s0: Vec<bool>,
    pub delta_poc_s1: Vec<i32>,
    pub used_by_curr_pic_s1: Vec<bool>,
}

impl ShortTermRefPicSet {
    pub fn num_negative_pics(&self) -> usize {
        self.delta_poc_s0.len()
    }

    pub fn num_positive_pics(&self) -> usize {
        self.delta_poc_s1.len()
    }

    pub fn num_delta_pocs(&self) -> usize {
        self.delta_poc_s0.len() + self.delta_poc_s1.len()
    }
}

pub(crate) fn parse_st_ref_pic_set(
    r: &mut BitReader<'_>,
    st_rps_idx: usize,
    num_short_term_ref_pic_sets: usize,
    prev_sets: &[ShortTermRefPicSet],
) -> Result<ShortTermRefPicSet, ParseError> {
    let inter_pred = if st_rps_idx != 0 {
        r.read_bit()?
    } else {
        false
    };

    if inter_pred {
        let delta_idx_minus1 = if st_rps_idx == num_short_term_ref_pic_sets {
            r.read_ue()?
        } else {
            0
        };
        let delta_idx = usize::try_from(delta_idx_minus1)
            .ok()
            .and_then(|d| d.checked_add(1))
            .ok_or(ParseError::InvalidValue {
                field: "delta_idx_minus1",
                value: u64::from(delta_idx_minus1),
            })?;
        let ref_rps_idx = st_rps_idx
            .checked_sub(delta_idx)
            .ok_or(ParseError::InvalidValue {
                field: "delta_idx_minus1",
                value: u64::from(delta_idx_minus1),
            })?;
        let ref_rps = prev_sets.get(ref_rps_idx).ok_or(ParseError::InvalidValue {
            field: "delta_idx_minus1",
            value: u64::from(delta_idx_minus1),
        })?;

        let delta_rps_sign = r.read_bit()?;
        let abs_delta_rps_minus1 = r.read_ue()?;
        if abs_delta_rps_minus1 > 32767 {
            return Err(ParseError::InvalidValue {
                field: "abs_delta_rps_minus1",
                value: u64::from(abs_delta_rps_minus1),
            });
        }
        let delta_rps: i32 =
            (1 - 2 * i32::from(delta_rps_sign)) * (abs_delta_rps_minus1 as i32 + 1);

        let num_delta_pocs = ref_rps.num_delta_pocs();
        if num_delta_pocs > 15 {
            return Err(ParseError::InvalidValue {
                field: "NumDeltaPocs[RefRpsIdx]",
                value: num_delta_pocs as u64,
            });
        }

        let mut used_by_curr_pic_flag = [false; 16];
        let mut use_delta_flag = [true; 16];
        let mut used_bits = 0u16;
        let mut use_delta_bits = 0u16;

        for j in 0..=num_delta_pocs {
            let used = r.read_bit()?;
            used_by_curr_pic_flag[j] = used;
            if used {
                used_bits |= 1u16 << j;
                use_delta_flag[j] = true;
                use_delta_bits |= 1u16 << j;
            } else {
                let use_delta = r.read_bit()?;
                use_delta_flag[j] = use_delta;
                if use_delta {
                    use_delta_bits |= 1u16 << j;
                }
            }
        }

        // Derive DeltaPocS0 / UsedByCurrPicS0 (ITU-T H.265 eq. 7-61)
        let mut delta_poc_s0 = Vec::new();
        let mut used_by_curr_pic_s0 = Vec::new();
        let ref_neg = ref_rps.num_negative_pics();
        let ref_pos = ref_rps.num_positive_pics();

        for j in (0..ref_pos).rev() {
            let d_poc = ref_rps.delta_poc_s1[j] + delta_rps;
            if d_poc < 0 && use_delta_flag[ref_neg + j] {
                delta_poc_s0.push(d_poc);
                used_by_curr_pic_s0.push(used_by_curr_pic_flag[ref_neg + j]);
            }
        }
        if delta_rps < 0 && use_delta_flag[num_delta_pocs] {
            delta_poc_s0.push(delta_rps);
            used_by_curr_pic_s0.push(used_by_curr_pic_flag[num_delta_pocs]);
        }
        for j in 0..ref_neg {
            let d_poc = ref_rps.delta_poc_s0[j] + delta_rps;
            if d_poc < 0 && use_delta_flag[j] {
                delta_poc_s0.push(d_poc);
                used_by_curr_pic_s0.push(used_by_curr_pic_flag[j]);
            }
        }

        // Derive DeltaPocS1 / UsedByCurrPicS1 (ITU-T H.265 eq. 7-62)
        let mut delta_poc_s1 = Vec::new();
        let mut used_by_curr_pic_s1 = Vec::new();
        for j in (0..ref_neg).rev() {
            let d_poc = ref_rps.delta_poc_s0[j] + delta_rps;
            if d_poc > 0 && use_delta_flag[j] {
                delta_poc_s1.push(d_poc);
                used_by_curr_pic_s1.push(used_by_curr_pic_flag[j]);
            }
        }
        if delta_rps > 0 && use_delta_flag[num_delta_pocs] {
            delta_poc_s1.push(delta_rps);
            used_by_curr_pic_s1.push(used_by_curr_pic_flag[num_delta_pocs]);
        }
        for j in 0..ref_pos {
            let d_poc = ref_rps.delta_poc_s1[j] + delta_rps;
            if d_poc > 0 && use_delta_flag[ref_neg + j] {
                delta_poc_s1.push(d_poc);
                used_by_curr_pic_s1.push(used_by_curr_pic_flag[ref_neg + j]);
            }
        }

        if delta_poc_s0.len() + delta_poc_s1.len() > 16 {
            return Err(ParseError::InvalidValue {
                field: "NumDeltaPocs",
                value: (delta_poc_s0.len() + delta_poc_s1.len()) as u64,
            });
        }

        Ok(ShortTermRefPicSet {
            inter_ref_pic_set_prediction_flag: true,
            delta_idx_minus1,
            delta_rps_sign,
            abs_delta_rps_minus1: abs_delta_rps_minus1 as u16,
            used_by_curr_pic_flag_bits: used_bits,
            use_delta_flag_bits: use_delta_bits,
            raw_num_negative_pics: 0,
            raw_num_positive_pics: 0,
            raw_delta_poc_s0_minus1: [0; 16],
            raw_delta_poc_s1_minus1: [0; 16],
            raw_used_by_curr_pic_s0_bits: 0,
            raw_used_by_curr_pic_s1_bits: 0,
            delta_poc_s0,
            used_by_curr_pic_s0,
            delta_poc_s1,
            used_by_curr_pic_s1,
        })
    } else {
        let num_negative_pics = r.read_ue()? as usize;
        let num_positive_pics = r.read_ue()? as usize;
        if num_negative_pics > 16
            || num_positive_pics > 16
            || num_negative_pics + num_positive_pics > 16
        {
            return Err(ParseError::InvalidValue {
                field: "num_negative_pics/num_positive_pics",
                value: (num_negative_pics + num_positive_pics) as u64,
            });
        }

        let mut raw_delta_poc_s0_minus1 = [0u16; 16];
        let mut raw_used_s0_bits = 0u16;
        let mut delta_poc_s0 = Vec::with_capacity(num_negative_pics);
        let mut used_by_curr_pic_s0 = Vec::with_capacity(num_negative_pics);
        let mut acc = 0i32;
        for (i, slot) in raw_delta_poc_s0_minus1
            .iter_mut()
            .enumerate()
            .take(num_negative_pics)
        {
            let d = r.read_ue()?;
            if d > 32767 {
                return Err(ParseError::InvalidValue {
                    field: "delta_poc_s0_minus1",
                    value: u64::from(d),
                });
            }
            let used = r.read_bit()?;
            *slot = d as u16;
            if used {
                raw_used_s0_bits |= 1u16 << i;
            }
            acc -= d as i32 + 1;
            delta_poc_s0.push(acc);
            used_by_curr_pic_s0.push(used);
        }

        let mut raw_delta_poc_s1_minus1 = [0u16; 16];
        let mut raw_used_s1_bits = 0u16;
        let mut delta_poc_s1 = Vec::with_capacity(num_positive_pics);
        let mut used_by_curr_pic_s1 = Vec::with_capacity(num_positive_pics);
        let mut acc = 0i32;
        for (i, slot) in raw_delta_poc_s1_minus1
            .iter_mut()
            .enumerate()
            .take(num_positive_pics)
        {
            let d = r.read_ue()?;
            if d > 32767 {
                return Err(ParseError::InvalidValue {
                    field: "delta_poc_s1_minus1",
                    value: u64::from(d),
                });
            }
            let used = r.read_bit()?;
            *slot = d as u16;
            if used {
                raw_used_s1_bits |= 1u16 << i;
            }
            acc += d as i32 + 1;
            delta_poc_s1.push(acc);
            used_by_curr_pic_s1.push(used);
        }

        Ok(ShortTermRefPicSet {
            inter_ref_pic_set_prediction_flag: false,
            delta_idx_minus1: 0,
            delta_rps_sign: false,
            abs_delta_rps_minus1: 0,
            used_by_curr_pic_flag_bits: 0,
            use_delta_flag_bits: 0,
            raw_num_negative_pics: num_negative_pics as u8,
            raw_num_positive_pics: num_positive_pics as u8,
            raw_delta_poc_s0_minus1,
            raw_delta_poc_s1_minus1,
            raw_used_by_curr_pic_s0_bits: raw_used_s0_bits,
            raw_used_by_curr_pic_s1_bits: raw_used_s1_bits,
            delta_poc_s0,
            used_by_curr_pic_s0,
            delta_poc_s1,
            used_by_curr_pic_s1,
        })
    }
}

/// Skips `hrd_parameters()` per ITU-T H.265 §E.2.2 so subsequent VUI/VPS syntax parses cleanly.
fn skip_hrd_parameters(
    r: &mut BitReader<'_>,
    common_inf_present: bool,
    max_num_sub_layers_minus1: u8,
) -> Result<(), ParseError> {
    let mut nal_hrd = false;
    let mut vcl_hrd = false;
    let mut sub_pic_hrd = false;

    if common_inf_present {
        nal_hrd = r.read_bit()?;
        vcl_hrd = r.read_bit()?;
        if nal_hrd || vcl_hrd {
            sub_pic_hrd = r.read_bit()?;
            if sub_pic_hrd {
                r.skip_bits(8 + 5 + 1 + 5)?;
            }
            r.skip_bits(4 + 4)?;
            if sub_pic_hrd {
                r.skip_bits(4)?;
            }
            r.skip_bits(5 + 5 + 5)?;
        }
    }

    for _ in 0..=max_num_sub_layers_minus1 {
        let fixed_general = r.read_bit()?;
        let fixed_within_cvs = if !fixed_general { r.read_bit()? } else { true };
        let mut low_delay = false;
        let mut cpb_cnt_minus1 = 0u32;
        if fixed_within_cvs {
            let _ = r.read_ue()?; // elemental_duration_in_tc_minus1
        } else {
            low_delay = r.read_bit()?;
        }
        if !low_delay {
            cpb_cnt_minus1 = r.read_ue()?;
            if cpb_cnt_minus1 > 31 {
                return Err(ParseError::InvalidValue {
                    field: "cpb_cnt_minus1",
                    value: u64::from(cpb_cnt_minus1),
                });
            }
        }
        for present in [nal_hrd, vcl_hrd] {
            if present {
                for _ in 0..=cpb_cnt_minus1 {
                    let _ = r.read_ue()?; // bit_rate_value_minus1
                    let _ = r.read_ue()?; // cpb_size_value_minus1
                    if sub_pic_hrd {
                        let _ = r.read_ue()?; // cpb_size_du_value_minus1
                        let _ = r.read_ue()?; // bit_rate_du_value_minus1
                    }
                    let _ = r.read_bit()?; // cbr_flag
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VuiParameters {
    pub aspect_ratio_info_present_flag: bool,
    pub aspect_ratio_idc: u8,
    pub sar_width: u16,
    pub sar_height: u16,
    pub overscan_info_present_flag: bool,
    pub overscan_appropriate_flag: bool,
    pub video_signal_type_present_flag: bool,
    pub video_format: u8,
    pub video_full_range_flag: bool,
    pub colour_description_present_flag: bool,
    pub colour_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coeffs: u8,
    pub chroma_loc_info_present_flag: bool,
    pub chroma_sample_loc_type_top_field: u8,
    pub chroma_sample_loc_type_bottom_field: u8,
    pub neutral_chroma_indication_flag: bool,
    pub field_seq_flag: bool,
    pub frame_field_info_present_flag: bool,
    pub default_display_window_flag: bool,
    pub def_disp_win_left_offset: u16,
    pub def_disp_win_right_offset: u16,
    pub def_disp_win_top_offset: u16,
    pub def_disp_win_bottom_offset: u16,
    pub vui_timing_info_present_flag: bool,
    pub vui_num_units_in_tick: u32,
    pub vui_time_scale: u32,
    pub vui_poc_proportional_to_timing_flag: bool,
    pub vui_num_ticks_poc_diff_one_minus1: u32,
    pub bitstream_restriction_flag: bool,
    pub tiles_fixed_structure_flag: bool,
    pub motion_vectors_over_pic_boundaries_flag: bool,
    pub restricted_ref_pic_lists_flag: bool,
    pub min_spatial_segmentation_idc: u16,
    pub max_bytes_per_pic_denom: u8,
    pub max_bits_per_min_cu_denom: u8,
    pub log2_max_mv_length_horizontal: u8,
    pub log2_max_mv_length_vertical: u8,
}

fn parse_vui_parameters(
    r: &mut BitReader<'_>,
    sps_max_sub_layers_minus1: u8,
) -> Result<VuiParameters, ParseError> {
    let mut vui = VuiParameters {
        video_format: 5,
        colour_primaries: 2,
        transfer_characteristics: 2,
        matrix_coeffs: 2,
        ..Default::default()
    };

    vui.aspect_ratio_info_present_flag = r.read_bit()?;
    if vui.aspect_ratio_info_present_flag {
        vui.aspect_ratio_idc = r.read_bits(8)? as u8;
        if vui.aspect_ratio_idc == 255 {
            vui.sar_width = r.read_bits(16)? as u16;
            vui.sar_height = r.read_bits(16)? as u16;
        }
    }

    vui.overscan_info_present_flag = r.read_bit()?;
    if vui.overscan_info_present_flag {
        vui.overscan_appropriate_flag = r.read_bit()?;
    }

    vui.video_signal_type_present_flag = r.read_bit()?;
    if vui.video_signal_type_present_flag {
        vui.video_format = r.read_bits(3)? as u8;
        vui.video_full_range_flag = r.read_bit()?;
        vui.colour_description_present_flag = r.read_bit()?;
        if vui.colour_description_present_flag {
            vui.colour_primaries = r.read_bits(8)? as u8;
            vui.transfer_characteristics = r.read_bits(8)? as u8;
            vui.matrix_coeffs = r.read_bits(8)? as u8;
        }
    }

    vui.chroma_loc_info_present_flag = r.read_bit()?;
    if vui.chroma_loc_info_present_flag {
        vui.chroma_sample_loc_type_top_field = r.read_ue()? as u8;
        vui.chroma_sample_loc_type_bottom_field = r.read_ue()? as u8;
    }

    vui.neutral_chroma_indication_flag = r.read_bit()?;
    vui.field_seq_flag = r.read_bit()?;
    vui.frame_field_info_present_flag = r.read_bit()?;

    vui.default_display_window_flag = r.read_bit()?;
    if vui.default_display_window_flag {
        vui.def_disp_win_left_offset = r.read_ue()? as u16;
        vui.def_disp_win_right_offset = r.read_ue()? as u16;
        vui.def_disp_win_top_offset = r.read_ue()? as u16;
        vui.def_disp_win_bottom_offset = r.read_ue()? as u16;
    }

    vui.vui_timing_info_present_flag = r.read_bit()?;
    if vui.vui_timing_info_present_flag {
        vui.vui_num_units_in_tick = r.read_bits(32)?;
        vui.vui_time_scale = r.read_bits(32)?;
        vui.vui_poc_proportional_to_timing_flag = r.read_bit()?;
        if vui.vui_poc_proportional_to_timing_flag {
            vui.vui_num_ticks_poc_diff_one_minus1 = r.read_ue()?;
        }
        let vui_hrd_present = r.read_bit()?;
        if vui_hrd_present {
            skip_hrd_parameters(r, true, sps_max_sub_layers_minus1)?;
        }
    }

    vui.bitstream_restriction_flag = r.read_bit()?;
    if vui.bitstream_restriction_flag {
        vui.tiles_fixed_structure_flag = r.read_bit()?;
        vui.motion_vectors_over_pic_boundaries_flag = r.read_bit()?;
        vui.restricted_ref_pic_lists_flag = r.read_bit()?;
        vui.min_spatial_segmentation_idc = r.read_ue()? as u16;
        vui.max_bytes_per_pic_denom = r.read_ue()? as u8;
        vui.max_bits_per_min_cu_denom = r.read_ue()? as u8;
        vui.log2_max_mv_length_horizontal = r.read_ue()? as u8;
        vui.log2_max_mv_length_vertical = r.read_ue()? as u8;
    }

    Ok(vui)
}

/// Parsed HEVC Video Parameter Set (ITU-T H.265 §7.3.2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vps {
    pub vps_video_parameter_set_id: u8,
    pub vps_max_sub_layers_minus1: u8,
    pub vps_temporal_id_nesting_flag: bool,
    pub profile_tier_level: ProfileTierLevel,
    pub vps_sub_layer_ordering_info_present_flag: bool,
    pub dec_pic_buf_mgr: DecPicBufMgr,
    pub vps_timing_info_present_flag: bool,
    pub vps_num_units_in_tick: u32,
    pub vps_time_scale: u32,
    pub vps_poc_proportional_to_timing_flag: bool,
    pub vps_num_ticks_poc_diff_one_minus1: u32,
}

impl Vps {
    pub fn parse(nal_payload: &[u8]) -> Result<Self, ParseError> {
        let rbsp = nal_to_rbsp(nal_payload);
        let mut r = BitReader::new(&rbsp);

        let vps_video_parameter_set_id = r.read_bits(4)? as u8;
        r.skip_bits(2)?; // vps_base_layer_internal_flag, vps_base_layer_available_flag
        r.skip_bits(6)?; // vps_max_layers_minus1
        let vps_max_sub_layers_minus1 = r.read_bits(3)? as u8;
        if vps_max_sub_layers_minus1 > 6 {
            return Err(ParseError::InvalidValue {
                field: "vps_max_sub_layers_minus1",
                value: u64::from(vps_max_sub_layers_minus1),
            });
        }
        let vps_temporal_id_nesting_flag = r.read_bit()?;
        r.skip_bits(16)?; // vps_reserved_0xffff_16bits

        let profile_tier_level = parse_profile_tier_level(&mut r, true, vps_max_sub_layers_minus1)?;

        let vps_sub_layer_ordering_info_present_flag = r.read_bit()?;
        let mut dec_pic_buf_mgr = DecPicBufMgr::default();
        let start = if vps_sub_layer_ordering_info_present_flag {
            0
        } else {
            usize::from(vps_max_sub_layers_minus1)
        };
        for i in start..=usize::from(vps_max_sub_layers_minus1) {
            dec_pic_buf_mgr.max_dec_pic_buffering_minus1[i] = r.read_ue()? as u8;
            dec_pic_buf_mgr.max_num_reorder_pics[i] = r.read_ue()? as u8;
            dec_pic_buf_mgr.max_latency_increase_plus1[i] = r.read_ue()?;
        }

        let vps_max_layer_id = r.read_bits(6)?;
        let vps_num_layer_sets_minus1 = r.read_ue()?;
        if vps_num_layer_sets_minus1 > 1023 {
            return Err(ParseError::InvalidValue {
                field: "vps_num_layer_sets_minus1",
                value: u64::from(vps_num_layer_sets_minus1),
            });
        }
        for _ in 1..=vps_num_layer_sets_minus1 {
            r.skip_bits((vps_max_layer_id as usize) + 1)?;
        }

        let vps_timing_info_present_flag = r.read_bit()?;
        let mut vps_num_units_in_tick = 0;
        let mut vps_time_scale = 0;
        let mut vps_poc_proportional_to_timing_flag = false;
        let mut vps_num_ticks_poc_diff_one_minus1 = 0;
        if vps_timing_info_present_flag {
            vps_num_units_in_tick = r.read_bits(32)?;
            vps_time_scale = r.read_bits(32)?;
            vps_poc_proportional_to_timing_flag = r.read_bit()?;
            if vps_poc_proportional_to_timing_flag {
                vps_num_ticks_poc_diff_one_minus1 = r.read_ue()?;
            }
        }

        Ok(Self {
            vps_video_parameter_set_id,
            vps_max_sub_layers_minus1,
            vps_temporal_id_nesting_flag,
            profile_tier_level,
            vps_sub_layer_ordering_info_present_flag,
            dec_pic_buf_mgr,
            vps_timing_info_present_flag,
            vps_num_units_in_tick,
            vps_time_scale,
            vps_poc_proportional_to_timing_flag,
            vps_num_ticks_poc_diff_one_minus1,
        })
    }
}

/// Parsed HEVC Sequence Parameter Set (ITU-T H.265 §7.3.2.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    pub sps_video_parameter_set_id: u8,
    pub sps_max_sub_layers_minus1: u8,
    pub sps_temporal_id_nesting_flag: bool,
    pub profile_tier_level: ProfileTierLevel,
    pub sps_seq_parameter_set_id: u8,
    pub chroma_format_idc: u8,
    pub separate_colour_plane_flag: bool,
    pub pic_width_in_luma_samples: u32,
    pub pic_height_in_luma_samples: u32,
    pub conformance_window_flag: bool,
    pub conf_win_left_offset: u32,
    pub conf_win_right_offset: u32,
    pub conf_win_top_offset: u32,
    pub conf_win_bottom_offset: u32,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    pub sps_sub_layer_ordering_info_present_flag: bool,
    pub dec_pic_buf_mgr: DecPicBufMgr,
    pub log2_min_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_luma_coding_block_size: u8,
    pub log2_min_luma_transform_block_size_minus2: u8,
    pub log2_diff_max_min_luma_transform_block_size: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pub scaling_list_enabled_flag: bool,
    pub sps_scaling_list_data_present_flag: bool,
    pub scaling_list_data: Option<ScalingListData>,
    pub amp_enabled_flag: bool,
    pub sample_adaptive_offset_enabled_flag: bool,
    pub pcm_enabled_flag: bool,
    pub pcm_sample_bit_depth_luma_minus1: u8,
    pub pcm_sample_bit_depth_chroma_minus1: u8,
    pub log2_min_pcm_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_pcm_luma_coding_block_size: u8,
    pub pcm_loop_filter_disabled_flag: bool,
    pub st_ref_pic_sets: Vec<ShortTermRefPicSet>,
    pub long_term_ref_pics_present_flag: bool,
    pub lt_ref_pic_poc_lsb_sps: Vec<u16>,
    pub used_by_curr_pic_lt_sps_flag: Vec<bool>,
    pub sps_temporal_mvp_enabled_flag: bool,
    pub strong_intra_smoothing_enabled_flag: bool,
    pub vui_parameters: Option<VuiParameters>,
}

impl Sps {
    pub fn parse(nal_payload: &[u8]) -> Result<Self, ParseError> {
        let rbsp = nal_to_rbsp(nal_payload);
        let mut r = BitReader::new(&rbsp);

        let sps_video_parameter_set_id = r.read_bits(4)? as u8;
        let sps_max_sub_layers_minus1 = r.read_bits(3)? as u8;
        if sps_max_sub_layers_minus1 > 6 {
            return Err(ParseError::InvalidValue {
                field: "sps_max_sub_layers_minus1",
                value: u64::from(sps_max_sub_layers_minus1),
            });
        }
        let sps_temporal_id_nesting_flag = r.read_bit()?;
        let profile_tier_level = parse_profile_tier_level(&mut r, true, sps_max_sub_layers_minus1)?;

        let sps_seq_parameter_set_id = r.read_ue()?;
        if sps_seq_parameter_set_id > 15 {
            return Err(ParseError::InvalidValue {
                field: "sps_seq_parameter_set_id",
                value: u64::from(sps_seq_parameter_set_id),
            });
        }
        let chroma_format_idc_raw = r.read_ue()?;
        if chroma_format_idc_raw > 3 {
            return Err(ParseError::InvalidValue {
                field: "chroma_format_idc",
                value: u64::from(chroma_format_idc_raw),
            });
        }
        let chroma_format_idc = chroma_format_idc_raw as u8;
        let separate_colour_plane_flag = if chroma_format_idc == 3 {
            r.read_bit()?
        } else {
            false
        };

        let pic_width_in_luma_samples = r.read_ue()?;
        let pic_height_in_luma_samples = r.read_ue()?;
        if pic_width_in_luma_samples == 0 || pic_height_in_luma_samples == 0 {
            return Err(ParseError::InvalidValue {
                field: "pic_width/height_in_luma_samples",
                value: 0,
            });
        }

        let conformance_window_flag = r.read_bit()?;
        let (
            conf_win_left_offset,
            conf_win_right_offset,
            conf_win_top_offset,
            conf_win_bottom_offset,
        ) = if conformance_window_flag {
            (r.read_ue()?, r.read_ue()?, r.read_ue()?, r.read_ue()?)
        } else {
            (0, 0, 0, 0)
        };

        let bit_depth_luma_minus8_raw = r.read_ue()?;
        let bit_depth_chroma_minus8_raw = r.read_ue()?;
        if bit_depth_luma_minus8_raw > 8 || bit_depth_chroma_minus8_raw > 8 {
            return Err(ParseError::InvalidValue {
                field: "bit_depth_minus8",
                value: u64::from(bit_depth_luma_minus8_raw.max(bit_depth_chroma_minus8_raw)),
            });
        }
        let bit_depth_luma_minus8 = bit_depth_luma_minus8_raw as u8;
        let bit_depth_chroma_minus8 = bit_depth_chroma_minus8_raw as u8;

        let log2_max_poc_lsb_raw = r.read_ue()?;
        if log2_max_poc_lsb_raw > 12 {
            return Err(ParseError::InvalidValue {
                field: "log2_max_pic_order_cnt_lsb_minus4",
                value: u64::from(log2_max_poc_lsb_raw),
            });
        }
        let log2_max_pic_order_cnt_lsb_minus4 = log2_max_poc_lsb_raw as u8;

        let sps_sub_layer_ordering_info_present_flag = r.read_bit()?;
        let mut dec_pic_buf_mgr = DecPicBufMgr::default();
        let start = if sps_sub_layer_ordering_info_present_flag {
            0
        } else {
            usize::from(sps_max_sub_layers_minus1)
        };
        for i in start..=usize::from(sps_max_sub_layers_minus1) {
            let max_buf = r.read_ue()?;
            let max_reorder = r.read_ue()?;
            if max_buf > 15 || max_reorder > max_buf {
                return Err(ParseError::InvalidValue {
                    field: "sps_max_dec_pic_buffering_minus1/reorder",
                    value: u64::from(max_buf.max(max_reorder)),
                });
            }
            dec_pic_buf_mgr.max_dec_pic_buffering_minus1[i] = max_buf as u8;
            dec_pic_buf_mgr.max_num_reorder_pics[i] = max_reorder as u8;
            dec_pic_buf_mgr.max_latency_increase_plus1[i] = r.read_ue()?;
        }

        let log2_min_luma_coding_block_size_minus3 = r.read_ue()? as u8;
        let log2_diff_max_min_luma_coding_block_size = r.read_ue()? as u8;
        let log2_min_luma_transform_block_size_minus2 = r.read_ue()? as u8;
        let log2_diff_max_min_luma_transform_block_size = r.read_ue()? as u8;
        let max_transform_hierarchy_depth_inter = r.read_ue()? as u8;
        let max_transform_hierarchy_depth_intra = r.read_ue()? as u8;

        let scaling_list_enabled_flag = r.read_bit()?;
        let mut sps_scaling_list_data_present_flag = false;
        let mut scaling_list_data = None;
        if scaling_list_enabled_flag {
            sps_scaling_list_data_present_flag = r.read_bit()?;
            if sps_scaling_list_data_present_flag {
                scaling_list_data = Some(parse_scaling_list_data(&mut r)?);
            }
        }

        let amp_enabled_flag = r.read_bit()?;
        let sample_adaptive_offset_enabled_flag = r.read_bit()?;

        let pcm_enabled_flag = r.read_bit()?;
        let (
            pcm_sample_bit_depth_luma_minus1,
            pcm_sample_bit_depth_chroma_minus1,
            log2_min_pcm_luma_coding_block_size_minus3,
            log2_diff_max_min_pcm_luma_coding_block_size,
            pcm_loop_filter_disabled_flag,
        ) = if pcm_enabled_flag {
            (
                r.read_bits(4)? as u8,
                r.read_bits(4)? as u8,
                r.read_ue()? as u8,
                r.read_ue()? as u8,
                r.read_bit()?,
            )
        } else {
            (0, 0, 0, 0, false)
        };

        let num_short_term_ref_pic_sets = r.read_ue()? as usize;
        if num_short_term_ref_pic_sets > 64 {
            return Err(ParseError::InvalidValue {
                field: "num_short_term_ref_pic_sets",
                value: num_short_term_ref_pic_sets as u64,
            });
        }
        let mut st_ref_pic_sets = Vec::with_capacity(num_short_term_ref_pic_sets);
        for i in 0..num_short_term_ref_pic_sets {
            let rps =
                parse_st_ref_pic_set(&mut r, i, num_short_term_ref_pic_sets, &st_ref_pic_sets)?;
            st_ref_pic_sets.push(rps);
        }

        let long_term_ref_pics_present_flag = r.read_bit()?;
        let mut lt_ref_pic_poc_lsb_sps = Vec::new();
        let mut used_by_curr_pic_lt_sps_flag = Vec::new();
        if long_term_ref_pics_present_flag {
            let num_lt = r.read_ue()? as usize;
            if num_lt > 32 {
                return Err(ParseError::InvalidValue {
                    field: "num_long_term_ref_pics_sps",
                    value: num_lt as u64,
                });
            }
            let poc_lsb_bits = log2_max_pic_order_cnt_lsb_minus4 + 4;
            for _ in 0..num_lt {
                lt_ref_pic_poc_lsb_sps.push(r.read_bits(poc_lsb_bits)? as u16);
                used_by_curr_pic_lt_sps_flag.push(r.read_bit()?);
            }
        }

        let sps_temporal_mvp_enabled_flag = r.read_bit()?;
        let strong_intra_smoothing_enabled_flag = r.read_bit()?;

        let vui_parameters_present_flag = r.read_bit()?;
        let vui_parameters = if vui_parameters_present_flag {
            Some(parse_vui_parameters(&mut r, sps_max_sub_layers_minus1)?)
        } else {
            None
        };

        let sps = Self {
            sps_video_parameter_set_id,
            sps_max_sub_layers_minus1,
            sps_temporal_id_nesting_flag,
            profile_tier_level,
            sps_seq_parameter_set_id: sps_seq_parameter_set_id as u8,
            chroma_format_idc,
            separate_colour_plane_flag,
            pic_width_in_luma_samples,
            pic_height_in_luma_samples,
            conformance_window_flag,
            conf_win_left_offset,
            conf_win_right_offset,
            conf_win_top_offset,
            conf_win_bottom_offset,
            bit_depth_luma_minus8,
            bit_depth_chroma_minus8,
            log2_max_pic_order_cnt_lsb_minus4,
            sps_sub_layer_ordering_info_present_flag,
            dec_pic_buf_mgr,
            log2_min_luma_coding_block_size_minus3,
            log2_diff_max_min_luma_coding_block_size,
            log2_min_luma_transform_block_size_minus2,
            log2_diff_max_min_luma_transform_block_size,
            max_transform_hierarchy_depth_inter,
            max_transform_hierarchy_depth_intra,
            scaling_list_enabled_flag,
            sps_scaling_list_data_present_flag,
            scaling_list_data,
            amp_enabled_flag,
            sample_adaptive_offset_enabled_flag,
            pcm_enabled_flag,
            pcm_sample_bit_depth_luma_minus1,
            pcm_sample_bit_depth_chroma_minus1,
            log2_min_pcm_luma_coding_block_size_minus3,
            log2_diff_max_min_pcm_luma_coding_block_size,
            pcm_loop_filter_disabled_flag,
            st_ref_pic_sets,
            long_term_ref_pics_present_flag,
            lt_ref_pic_poc_lsb_sps,
            used_by_curr_pic_lt_sps_flag,
            sps_temporal_mvp_enabled_flag,
            strong_intra_smoothing_enabled_flag,
            vui_parameters,
        };

        let (cropped_w, cropped_h) = sps.pixel_dimensions();
        if cropped_w == 0 || cropped_h == 0 {
            return Err(ParseError::InvalidValue {
                field: "conformance_window",
                value: 0,
            });
        }

        Ok(sps)
    }

    pub fn ctb_size_y(&self) -> u32 {
        let log2_min_cb = u32::from(self.log2_min_luma_coding_block_size_minus3) + 3;
        let log2_ctb = log2_min_cb + u32::from(self.log2_diff_max_min_luma_coding_block_size);
        1u32 << log2_ctb.min(6)
    }

    pub fn pic_size_in_ctbs_y(&self) -> u32 {
        let ctb = self.ctb_size_y();
        let w = self.pic_width_in_luma_samples.div_ceil(ctb);
        let h = self.pic_height_in_luma_samples.div_ceil(ctb);
        w.saturating_mul(h)
    }

    pub fn max_pic_order_cnt_lsb(&self) -> i32 {
        1i32 << (u32::from(self.log2_max_pic_order_cnt_lsb_minus4) + 4)
    }

    /// Cropped pixel dimensions `(width, height)` applying the conformance window.
    pub fn pixel_dimensions(&self) -> (u32, u32) {
        if !self.conformance_window_flag {
            return (
                self.pic_width_in_luma_samples,
                self.pic_height_in_luma_samples,
            );
        }
        let (sub_w, sub_h) = match self.chroma_format_idc {
            1 => (2u32, 2u32), // 4:2:0
            2 => (2u32, 1u32), // 4:2:2
            _ => (1u32, 1u32), // 4:0:0 or 4:4:4
        };
        let crop_x = sub_w.saturating_mul(
            self.conf_win_left_offset
                .saturating_add(self.conf_win_right_offset),
        );
        let crop_y = sub_h.saturating_mul(
            self.conf_win_top_offset
                .saturating_add(self.conf_win_bottom_offset),
        );
        (
            self.pic_width_in_luma_samples.saturating_sub(crop_x),
            self.pic_height_in_luma_samples.saturating_sub(crop_y),
        )
    }

    pub fn max_dec_pic_buffering(&self) -> u32 {
        let idx = usize::from(self.sps_max_sub_layers_minus1);
        u32::from(self.dec_pic_buf_mgr.max_dec_pic_buffering_minus1[idx]) + 1
    }

    pub fn max_num_reorder_pics(&self) -> u64 {
        let idx = usize::from(self.sps_max_sub_layers_minus1);
        u64::from(self.dec_pic_buf_mgr.max_num_reorder_pics[idx])
    }
}

/// Parsed HEVC Picture Parameter Set (ITU-T H.265 §7.3.2.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pps {
    pub pps_pic_parameter_set_id: u8,
    pub pps_seq_parameter_set_id: u8,
    pub dependent_slice_segments_enabled_flag: bool,
    pub output_flag_present_flag: bool,
    pub num_extra_slice_header_bits: u8,
    pub sign_data_hiding_enabled_flag: bool,
    pub cabac_init_present_flag: bool,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub init_qp_minus26: i8,
    pub constrained_intra_pred_flag: bool,
    pub transform_skip_enabled_flag: bool,
    pub cu_qp_delta_enabled_flag: bool,
    pub diff_cu_qp_delta_depth: u8,
    pub pps_cb_qp_offset: i8,
    pub pps_cr_qp_offset: i8,
    pub pps_slice_chroma_qp_offsets_present_flag: bool,
    pub weighted_pred_flag: bool,
    pub weighted_bipred_flag: bool,
    pub transquant_bypass_enabled_flag: bool,
    pub tiles_enabled_flag: bool,
    pub entropy_coding_sync_enabled_flag: bool,
    pub num_tile_columns_minus1: u8,
    pub num_tile_rows_minus1: u8,
    pub uniform_spacing_flag: bool,
    pub column_width_minus1: [u16; 19],
    pub row_height_minus1: [u16; 21],
    pub loop_filter_across_tiles_enabled_flag: bool,
    pub pps_loop_filter_across_slices_enabled_flag: bool,
    pub deblocking_filter_control_present_flag: bool,
    pub deblocking_filter_override_enabled_flag: bool,
    pub pps_deblocking_filter_disabled_flag: bool,
    pub pps_beta_offset_div2: i8,
    pub pps_tc_offset_div2: i8,
    pub pps_scaling_list_data_present_flag: bool,
    pub scaling_list_data: Option<ScalingListData>,
    pub lists_modification_present_flag: bool,
    pub log2_parallel_merge_level_minus2: u8,
    pub slice_segment_header_extension_present_flag: bool,
}

impl Pps {
    pub fn parse(nal_payload: &[u8]) -> Result<Self, ParseError> {
        let rbsp = nal_to_rbsp(nal_payload);
        let mut r = BitReader::new(&rbsp);

        let pps_pic_parameter_set_id = r.read_ue()?;
        if pps_pic_parameter_set_id > 63 {
            return Err(ParseError::InvalidValue {
                field: "pps_pic_parameter_set_id",
                value: u64::from(pps_pic_parameter_set_id),
            });
        }
        let pps_seq_parameter_set_id = r.read_ue()?;
        if pps_seq_parameter_set_id > 15 {
            return Err(ParseError::InvalidValue {
                field: "pps_seq_parameter_set_id",
                value: u64::from(pps_seq_parameter_set_id),
            });
        }
        let dependent_slice_segments_enabled_flag = r.read_bit()?;
        let output_flag_present_flag = r.read_bit()?;
        let num_extra_slice_header_bits = r.read_bits(3)? as u8;
        let sign_data_hiding_enabled_flag = r.read_bit()?;
        let cabac_init_present_flag = r.read_bit()?;
        let num_ref_idx_l0_default_active_minus1 = r.read_ue()? as u8;
        let num_ref_idx_l1_default_active_minus1 = r.read_ue()? as u8;
        let init_qp_minus26 = r.read_se()? as i8;
        let constrained_intra_pred_flag = r.read_bit()?;
        let transform_skip_enabled_flag = r.read_bit()?;
        let cu_qp_delta_enabled_flag = r.read_bit()?;
        let diff_cu_qp_delta_depth = if cu_qp_delta_enabled_flag {
            r.read_ue()? as u8
        } else {
            0
        };
        let pps_cb_qp_offset = r.read_se()? as i8;
        let pps_cr_qp_offset = r.read_se()? as i8;
        let pps_slice_chroma_qp_offsets_present_flag = r.read_bit()?;
        let weighted_pred_flag = r.read_bit()?;
        let weighted_bipred_flag = r.read_bit()?;
        let transquant_bypass_enabled_flag = r.read_bit()?;
        let tiles_enabled_flag = r.read_bit()?;
        let entropy_coding_sync_enabled_flag = r.read_bit()?;

        let mut num_tile_columns_minus1 = 0u8;
        let mut num_tile_rows_minus1 = 0u8;
        let mut uniform_spacing_flag = true;
        let mut column_width_minus1 = [0u16; 19];
        let mut row_height_minus1 = [0u16; 21];
        let mut loop_filter_across_tiles_enabled_flag = true;

        if tiles_enabled_flag {
            let cols = r.read_ue()? as usize;
            let rows = r.read_ue()? as usize;
            if cols > 19 || rows > 21 {
                return Err(ParseError::InvalidValue {
                    field: "num_tile_columns/rows_minus1",
                    value: (cols.max(rows)) as u64,
                });
            }
            num_tile_columns_minus1 = cols as u8;
            num_tile_rows_minus1 = rows as u8;
            uniform_spacing_flag = r.read_bit()?;
            if !uniform_spacing_flag {
                for slot in column_width_minus1.iter_mut().take(cols) {
                    *slot = r.read_ue()? as u16;
                }
                for slot in row_height_minus1.iter_mut().take(rows) {
                    *slot = r.read_ue()? as u16;
                }
            }
            loop_filter_across_tiles_enabled_flag = r.read_bit()?;
        }

        let pps_loop_filter_across_slices_enabled_flag = r.read_bit()?;
        let deblocking_filter_control_present_flag = r.read_bit()?;
        let mut deblocking_filter_override_enabled_flag = false;
        let mut pps_deblocking_filter_disabled_flag = false;
        let mut pps_beta_offset_div2 = 0i8;
        let mut pps_tc_offset_div2 = 0i8;
        if deblocking_filter_control_present_flag {
            deblocking_filter_override_enabled_flag = r.read_bit()?;
            pps_deblocking_filter_disabled_flag = r.read_bit()?;
            if !pps_deblocking_filter_disabled_flag {
                pps_beta_offset_div2 = r.read_se()? as i8;
                pps_tc_offset_div2 = r.read_se()? as i8;
            }
        }

        let pps_scaling_list_data_present_flag = r.read_bit()?;
        let scaling_list_data = if pps_scaling_list_data_present_flag {
            Some(parse_scaling_list_data(&mut r)?)
        } else {
            None
        };

        let lists_modification_present_flag = r.read_bit()?;
        let log2_parallel_merge_level_minus2 = r.read_ue()? as u8;
        let slice_segment_header_extension_present_flag = r.read_bit()?;

        Ok(Self {
            pps_pic_parameter_set_id: pps_pic_parameter_set_id as u8,
            pps_seq_parameter_set_id: pps_seq_parameter_set_id as u8,
            dependent_slice_segments_enabled_flag,
            output_flag_present_flag,
            num_extra_slice_header_bits,
            sign_data_hiding_enabled_flag,
            cabac_init_present_flag,
            num_ref_idx_l0_default_active_minus1,
            num_ref_idx_l1_default_active_minus1,
            init_qp_minus26,
            constrained_intra_pred_flag,
            transform_skip_enabled_flag,
            cu_qp_delta_enabled_flag,
            diff_cu_qp_delta_depth,
            pps_cb_qp_offset,
            pps_cr_qp_offset,
            pps_slice_chroma_qp_offsets_present_flag,
            weighted_pred_flag,
            weighted_bipred_flag,
            transquant_bypass_enabled_flag,
            tiles_enabled_flag,
            entropy_coding_sync_enabled_flag,
            num_tile_columns_minus1,
            num_tile_rows_minus1,
            uniform_spacing_flag,
            column_width_minus1,
            row_height_minus1,
            loop_filter_across_tiles_enabled_flag,
            pps_loop_filter_across_slices_enabled_flag,
            deblocking_filter_control_present_flag,
            deblocking_filter_override_enabled_flag,
            pps_deblocking_filter_disabled_flag,
            pps_beta_offset_div2,
            pps_tc_offset_div2,
            pps_scaling_list_data_present_flag,
            scaling_list_data,
            lists_modification_present_flag,
            log2_parallel_merge_level_minus2,
            slice_segment_header_extension_present_flag,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceType {
    B = 0,
    P = 1,
    I = 2,
}

/// Long-term reference entry signaled in a slice header (ITU-T H.265 §7.3.6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceLongTermRef {
    pub poc_lsb_lt: u16,
    pub used_by_curr_pic_lt_flag: bool,
    pub delta_poc_msb_present_flag: bool,
    pub delta_poc_msb_cycle_lt: u32,
}

/// Parsed HEVC slice segment header (up through short-term and long-term RPS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceHeader {
    pub nal_header: NalUnitHeader,
    pub first_slice_segment_in_pic_flag: bool,
    pub no_output_of_prior_pics_flag: bool,
    pub slice_pic_parameter_set_id: u8,
    pub dependent_slice_segment_flag: bool,
    pub slice_type: SliceType,
    pub pic_output_flag: bool,
    pub slice_pic_order_cnt_lsb: u16,
    pub short_term_ref_pic_set_sps_flag: bool,
    /// Number of RBSP bits consumed by the inline `st_ref_pic_set` in this slice
    /// header (`0` when `short_term_ref_pic_set_sps_flag` is `true`).
    pub num_bits_for_st_ref_pic_set_in_slice: u16,
    /// `NumDeltaPocs[RefRpsIdx]` for Vulkan `StdVideoDecodeH265PictureInfo` when
    /// using an inline ST-RPS with inter-RPS prediction (`0` otherwise).
    pub num_delta_pocs_of_ref_rps_idx: u8,
    pub active_st_rps: Option<ShortTermRefPicSet>,
    pub long_term_refs: Vec<SliceLongTermRef>,
}

/// Upper bound for the RBSP size of the slice header fields parsed by
/// [`SliceHeader::parse`]. The longest case (inline `st_ref_pic_set` with 16
/// pictures plus 16 long-term references, every field at its 32-bit
/// Exp-Golomb maximum) stays well below this, while slice data can be megabytes.
const MAX_SLICE_HEADER_RBSP_BYTES: usize = 1024;

fn ceil_log2(v: u32) -> u8 {
    if v <= 1 {
        0
    } else {
        (32 - (v - 1).leading_zeros()) as u8
    }
}

impl SliceHeader {
    pub fn parse<'p, FPps, FSps>(
        nal_header: NalUnitHeader,
        nal_payload: &[u8],
        get_pps: FPps,
        get_sps: FSps,
    ) -> Result<Self, ParseError>
    where
        FPps: Fn(u8) -> Option<&'p Pps>,
        FSps: Fn(u8) -> Option<&'p Sps>,
    {
        let rbsp = nal_to_rbsp_prefix(nal_payload, MAX_SLICE_HEADER_RBSP_BYTES);
        let mut r = BitReader::new(&rbsp);

        let first_slice_segment_in_pic_flag = r.read_bit()?;
        let no_output_of_prior_pics_flag = if nal_header.nal_unit_type.is_irap() {
            r.read_bit()?
        } else {
            false
        };
        let slice_pic_parameter_set_id = r.read_ue()?;
        if slice_pic_parameter_set_id > 63 {
            return Err(ParseError::InvalidValue {
                field: "slice_pic_parameter_set_id",
                value: u64::from(slice_pic_parameter_set_id),
            });
        }
        let pps_id = slice_pic_parameter_set_id as u8;
        let pps = get_pps(pps_id).ok_or(ParseError::MissingPps(pps_id))?;
        let sps = get_sps(pps.pps_seq_parameter_set_id)
            .ok_or(ParseError::MissingSps(pps.pps_seq_parameter_set_id))?;

        let mut dependent_slice_segment_flag = false;
        if !first_slice_segment_in_pic_flag {
            if pps.dependent_slice_segments_enabled_flag {
                dependent_slice_segment_flag = r.read_bit()?;
            }
            let addr_bits = ceil_log2(sps.pic_size_in_ctbs_y());
            if addr_bits > 0 {
                r.skip_bits(usize::from(addr_bits))?;
            }
        }

        if dependent_slice_segment_flag {
            return Ok(Self {
                nal_header,
                first_slice_segment_in_pic_flag,
                no_output_of_prior_pics_flag,
                slice_pic_parameter_set_id: pps_id,
                dependent_slice_segment_flag: true,
                slice_type: SliceType::I,
                pic_output_flag: true,
                slice_pic_order_cnt_lsb: 0,
                short_term_ref_pic_set_sps_flag: false,
                num_bits_for_st_ref_pic_set_in_slice: 0,
                num_delta_pocs_of_ref_rps_idx: 0,
                active_st_rps: None,
                long_term_refs: Vec::new(),
            });
        }

        if pps.num_extra_slice_header_bits > 0 {
            r.skip_bits(usize::from(pps.num_extra_slice_header_bits))?;
        }

        let slice_type = match r.read_ue()? {
            0 => SliceType::B,
            1 => SliceType::P,
            2 => SliceType::I,
            other => {
                return Err(ParseError::InvalidValue {
                    field: "slice_type",
                    value: u64::from(other),
                });
            }
        };

        let pic_output_flag = if pps.output_flag_present_flag {
            r.read_bit()?
        } else {
            true
        };

        if sps.separate_colour_plane_flag {
            r.skip_bits(2)?; // colour_plane_id
        }

        let mut slice_pic_order_cnt_lsb = 0u16;
        let mut short_term_ref_pic_set_sps_flag = false;
        let mut num_bits_for_st_ref_pic_set_in_slice = 0u16;
        let mut num_delta_pocs_of_ref_rps_idx = 0u8;
        let mut active_st_rps = None;
        let mut long_term_refs = Vec::new();

        if !nal_header.nal_unit_type.is_idr() {
            let poc_bits = sps.log2_max_pic_order_cnt_lsb_minus4 + 4;
            slice_pic_order_cnt_lsb = r.read_bits(poc_bits)? as u16;
            short_term_ref_pic_set_sps_flag = r.read_bit()?;

            if !short_term_ref_pic_set_sps_flag {
                let bits_before = r.bits_read();
                let rps = parse_st_ref_pic_set(
                    &mut r,
                    sps.st_ref_pic_sets.len(),
                    sps.st_ref_pic_sets.len(),
                    &sps.st_ref_pic_sets,
                )?;
                let bits_after = r.bits_read();
                num_bits_for_st_ref_pic_set_in_slice =
                    u16::try_from(bits_after - bits_before).unwrap_or(u16::MAX);
                if rps.inter_ref_pic_set_prediction_flag {
                    let ref_idx = sps
                        .st_ref_pic_sets
                        .len()
                        .saturating_sub(rps.delta_idx_minus1 as usize + 1);
                    if let Some(ref_rps) = sps.st_ref_pic_sets.get(ref_idx) {
                        num_delta_pocs_of_ref_rps_idx = ref_rps.num_delta_pocs() as u8;
                    }
                }
                active_st_rps = Some(rps);
            } else if sps.st_ref_pic_sets.len() > 1 {
                let idx_bits = ceil_log2(sps.st_ref_pic_sets.len() as u32);
                let idx = r.read_bits(idx_bits)? as usize;
                let rps =
                    sps.st_ref_pic_sets
                        .get(idx)
                        .cloned()
                        .ok_or(ParseError::InvalidValue {
                            field: "short_term_ref_pic_set_idx",
                            value: idx as u64,
                        })?;
                active_st_rps = Some(rps);
            } else if let Some(first) = sps.st_ref_pic_sets.first() {
                active_st_rps = Some(first.clone());
            }

            if sps.long_term_ref_pics_present_flag {
                let num_long_term_sps = if !sps.lt_ref_pic_poc_lsb_sps.is_empty() {
                    r.read_ue()? as usize
                } else {
                    0
                };
                let num_long_term_pics = r.read_ue()? as usize;
                let total_lt = num_long_term_sps.saturating_add(num_long_term_pics);
                if total_lt > 16 {
                    return Err(ParseError::InvalidValue {
                        field: "num_long_term_sps + num_long_term_pics",
                        value: total_lt as u64,
                    });
                }

                let lt_sps_idx_bits = ceil_log2(sps.lt_ref_pic_poc_lsb_sps.len() as u32);
                let mut prev_delta_msb_cycle = 0u32;
                for i in 0..total_lt {
                    let (poc_lsb_lt, used_by_curr_pic_lt_flag) = if i < num_long_term_sps {
                        let idx = if sps.lt_ref_pic_poc_lsb_sps.len() > 1 {
                            r.read_bits(lt_sps_idx_bits)? as usize
                        } else {
                            0
                        };
                        let poc = *sps.lt_ref_pic_poc_lsb_sps.get(idx).ok_or(
                            ParseError::InvalidValue {
                                field: "lt_idx_sps",
                                value: idx as u64,
                            },
                        )?;
                        let used = *sps.used_by_curr_pic_lt_sps_flag.get(idx).unwrap_or(&false);
                        (poc, used)
                    } else {
                        let poc = r.read_bits(poc_bits)? as u16;
                        let used = r.read_bit()?;
                        (poc, used)
                    };

                    let delta_poc_msb_present_flag = r.read_bit()?;
                    let delta_poc_msb_cycle_lt = if delta_poc_msb_present_flag {
                        let delta = r.read_ue()?;
                        let cycle = if i == 0 || i == num_long_term_sps {
                            delta
                        } else {
                            prev_delta_msb_cycle.saturating_add(delta)
                        };
                        prev_delta_msb_cycle = cycle;
                        cycle
                    } else {
                        if i == 0 || i == num_long_term_sps {
                            prev_delta_msb_cycle = 0;
                        }
                        0
                    };

                    long_term_refs.push(SliceLongTermRef {
                        poc_lsb_lt,
                        used_by_curr_pic_lt_flag,
                        delta_poc_msb_present_flag,
                        delta_poc_msb_cycle_lt,
                    });
                }
            }
        }

        Ok(Self {
            nal_header,
            first_slice_segment_in_pic_flag,
            no_output_of_prior_pics_flag,
            slice_pic_parameter_set_id: pps_id,
            dependent_slice_segment_flag: false,
            slice_type,
            pic_output_flag,
            slice_pic_order_cnt_lsb,
            short_term_ref_pic_set_sps_flag,
            num_bits_for_st_ref_pic_set_in_slice,
            num_delta_pocs_of_ref_rps_idx,
            active_st_rps,
            long_term_refs,
        })
    }
}
