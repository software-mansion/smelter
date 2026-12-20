use std::sync::Arc;

use ash::vk;

use crate::{
    backends::vulkan::{
        codec::h265::H265Codec, vulkan_decoder::VulkanDecoderError,
        vulkan_encoder::FullEncoderParameters, wrappers::ProfileInfo,
    },
    device::{CodecColorDescription, ColorRange},
    parser::h265::nal::{
        DecPicBufMgr, Pps, ProfileTierLevel, ScalingListData, ShortTermRefPicSet, Sps, Vps,
        VuiParameters,
    },
};

pub(crate) struct VkH265VideoParameterSet {
    pub(crate) vps: vk::native::StdVideoH265VideoParameterSet,
    _profile_tier_level: Box<vk::native::StdVideoH265ProfileTierLevel>,
    _dec_pic_buf_mgr: Box<vk::native::StdVideoH265DecPicBufMgr>,
}

// SAFETY: All raw pointers in `vps` point exclusively into the uniquely-owned,
// immutable heap allocations held by the sibling `Box` fields (or are null).
// Moving this struct across threads preserves the heap addresses.
unsafe impl Send for VkH265VideoParameterSet {}
unsafe impl Sync for VkH265VideoParameterSet {}

fn profile_tier_level(
    params: &FullEncoderParameters<H265Codec>,
) -> vk::native::StdVideoH265ProfileTierLevel {
    vk::native::StdVideoH265ProfileTierLevel {
        flags: vk::native::StdVideoH265ProfileTierLevelFlags {
            _bitfield_align_1: [],
            _bitfield_1: vk::native::StdVideoH265ProfileTierLevelFlags::new_bitfield_1(
                1, 1, 0, 1, 1,
            ),
            __bindgen_padding_0: [0; 3],
        },
        general_profile_idc: params.profile.to_profile_idc(),
        general_level_idc: vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_1,
    }
}

fn dec_pic_buf_mgr(
    params: &FullEncoderParameters<H265Codec>,
) -> vk::native::StdVideoH265DecPicBufMgr {
    let mut dec_pic_buf_mgr = vk::native::StdVideoH265DecPicBufMgr {
        max_num_reorder_pics: [0; 7],
        max_dec_pic_buffering_minus1: [0; 7],
        max_latency_increase_plus1: [0; 7],
    };
    dec_pic_buf_mgr.max_dec_pic_buffering_minus1[0] = params.max_references.get() as u8;
    dec_pic_buf_mgr.max_latency_increase_plus1[0] = 1;
    dec_pic_buf_mgr.max_num_reorder_pics[0] = 0;

    dec_pic_buf_mgr
}

fn vui(
    params: &FullEncoderParameters<H265Codec>,
) -> vk::native::StdVideoH265SequenceParameterSetVui {
    let video_full_range_flag = match params.color_range {
        ColorRange::Full => 1,
        ColorRange::Limited => 0,
    };
    let color_description: CodecColorDescription = params.color_space.into();

    vk::native::StdVideoH265SequenceParameterSetVui {
        flags: vk::native::StdVideoH265SpsVuiFlags {
            _bitfield_align_1: [],
            _bitfield_1: vk::native::StdVideoH265SpsVuiFlags::new_bitfield_1(
                0, // aspect_ratio_info_present_flag,
                0, // overscan_info_present_flag,
                0, // overscan_appropriate_flag,
                1, // video_signal_type_present_flag,
                video_full_range_flag,
                1, // colour_description_present_flag,
                0, // chroma_loc_info_present_flag,
                0, // neutral_chroma_indication_flag,
                0, // field_seq_flag,
                0, // frame_field_info_present_flag,
                0, // default_display_window_flag,
                1, // vui_timing_info_present_flag,
                1, // vui_poc_proportional_to_timing_flag,
                0, // vui_hrd_parameters_present_flag,
                0, // bitstream_restriction_flag,
                0, // tiles_fixed_structure_flag,
                0, // motion_vectors_over_pic_boundaries_flag,
                0, // restricted_ref_pic_lists_flag,
            ),
            __bindgen_padding_0: 0,
        },
        aspect_ratio_idc: 0,
        sar_width: 0,
        sar_height: 0,
        video_format: 5, // unspecified
        colour_primaries: color_description.colour_primaries,
        transfer_characteristics: color_description.transfer_characteristics,
        matrix_coeffs: color_description.matrix_coefficients,
        chroma_sample_loc_type_top_field: 0,
        chroma_sample_loc_type_bottom_field: 0,
        reserved1: 0,
        reserved2: 0,
        def_disp_win_left_offset: 0,
        def_disp_win_right_offset: 0,
        def_disp_win_top_offset: 0,
        def_disp_win_bottom_offset: 0,
        vui_num_units_in_tick: params.framerate.denominator.get(),
        vui_time_scale: params.framerate.numerator,
        vui_num_ticks_poc_diff_one_minus1: 0,
        min_spatial_segmentation_idc: 0,
        reserved3: 0,
        max_bytes_per_pic_denom: 0,
        max_bits_per_min_cu_denom: 0,
        log2_max_mv_length_horizontal: 0,
        log2_max_mv_length_vertical: 0,
        pHrdParameters: std::ptr::null(),
    }
}

impl VkH265VideoParameterSet {
    pub(crate) fn new_encode(params: &FullEncoderParameters<H265Codec>) -> Self {
        let profile_tier_level = Box::new(profile_tier_level(params));

        let dec_pic_buf_mgr = Box::new(dec_pic_buf_mgr(params));

        Self {
            vps: vk::native::StdVideoH265VideoParameterSet {
                reserved1: 0,
                flags: vk::native::StdVideoH265VpsFlags {
                    _bitfield_align_1: [],
                    _bitfield_1: vk::native::StdVideoH265VpsFlags::new_bitfield_1(1, 1, 1, 1),
                    __bindgen_padding_0: [0; 3],
                },
                vps_video_parameter_set_id: 0,
                vps_max_sub_layers_minus1: 0,
                reserved2: 0,
                vps_num_units_in_tick: params.framerate.denominator.get(),
                vps_time_scale: params.framerate.numerator,
                vps_num_ticks_poc_diff_one_minus1: 0,
                reserved3: 0,
                pHrdParameters: std::ptr::null(),
                pDecPicBufMgr: dec_pic_buf_mgr.as_ref(),
                pProfileTierLevel: profile_tier_level.as_ref(),
            },
            _profile_tier_level: profile_tier_level,
            _dec_pic_buf_mgr: dec_pic_buf_mgr,
        }
    }

    pub(crate) fn from_parsed(vps: &Vps) -> Self {
        let profile_tier_level = Box::new(parsed_ptl_to_vk(&vps.profile_tier_level));
        let dec_pic_buf_mgr = Box::new(parsed_dpb_mgr_to_vk(&vps.dec_pic_buf_mgr));

        Self {
            vps: vk::native::StdVideoH265VideoParameterSet {
                flags: vk::native::StdVideoH265VpsFlags {
                    _bitfield_align_1: [],
                    _bitfield_1: vk::native::StdVideoH265VpsFlags::new_bitfield_1(
                        vps.vps_temporal_id_nesting_flag.into(),
                        vps.vps_sub_layer_ordering_info_present_flag.into(),
                        vps.vps_timing_info_present_flag.into(),
                        vps.vps_poc_proportional_to_timing_flag.into(),
                    ),
                    __bindgen_padding_0: [0; 3],
                },
                vps_video_parameter_set_id: vps.vps_video_parameter_set_id,
                vps_max_sub_layers_minus1: vps.vps_max_sub_layers_minus1,
                reserved1: 0,
                reserved2: 0,
                vps_num_units_in_tick: vps.vps_num_units_in_tick,
                vps_time_scale: vps.vps_time_scale,
                vps_num_ticks_poc_diff_one_minus1: vps.vps_num_ticks_poc_diff_one_minus1,
                reserved3: 0,
                pDecPicBufMgr: dec_pic_buf_mgr.as_ref(),
                pHrdParameters: std::ptr::null(),
                pProfileTierLevel: profile_tier_level.as_ref(),
            },
            _profile_tier_level: profile_tier_level,
            _dec_pic_buf_mgr: dec_pic_buf_mgr,
        }
    }
}

pub(crate) struct VkH265SequenceParameterSet {
    pub(crate) sps: vk::native::StdVideoH265SequenceParameterSet,
    _profile_tier_level: Option<Box<vk::native::StdVideoH265ProfileTierLevel>>,
    _dec_pic_buf_mgr: Option<Box<vk::native::StdVideoH265DecPicBufMgr>>,
    _scaling_lists: Option<Box<vk::native::StdVideoH265ScalingLists>>,
    _st_rps: Box<[vk::native::StdVideoH265ShortTermRefPicSet]>,
    _lt_rps: Option<Box<vk::native::StdVideoH265LongTermRefPicsSps>>,
    _vui: Option<Box<vk::native::StdVideoH265SequenceParameterSetVui>>,
}

// SAFETY: All raw pointers in `sps` point exclusively into the uniquely-owned,
// immutable heap allocations held by the sibling `Box` fields (or are null).
// Moving this struct across threads preserves the heap addresses.
unsafe impl Send for VkH265SequenceParameterSet {}
unsafe impl Sync for VkH265SequenceParameterSet {}

impl VkH265SequenceParameterSet {
    pub(crate) fn new_encode(
        params: &FullEncoderParameters<H265Codec>,
        caps: &vk::VideoEncodeH265CapabilitiesKHR<'_>,
    ) -> Self {
        let profile_tier_level = Box::new(profile_tier_level(params));
        let dec_pic_buf_mgr = Box::new(dec_pic_buf_mgr(params));
        let vui = Box::new(vui(params));

        let ctb_log2_size = largest_supported_ctb_log2_size(caps.ctb_sizes);

        let min_cb_log2_size: u32 = 3; // MinCbSizeY = 8
        let log2_diff_max_min_luma_coding_block_size = ctb_log2_size - min_cb_log2_size;

        let min_tb_log2_size: u32 = 2; // MinTbSizeY = 4
        // MaxTbLog2SizeY = min(5, ctb_log2_size) per H.265 spec: MaxTbSizeY can be at most 32
        let max_tb_log2_size = ctb_log2_size.min(5);
        let log2_diff_max_min_luma_transform_block_size = max_tb_log2_size - min_tb_log2_size;

        let sample_adaptive_offset_enabled_flag = caps
            .std_syntax_flags
            .contains(vk::VideoEncodeH265StdFlagsKHR::SAMPLE_ADAPTIVE_OFFSET_ENABLED_FLAG_SET)
            as u32;
        let sps_temporal_mvp_enabled_flag = caps
            .std_syntax_flags
            .contains(vk::VideoEncodeH265StdFlagsKHR::SPS_TEMPORAL_MVP_ENABLED_FLAG_SET)
            as u32;

        Self {
            sps: vk::native::StdVideoH265SequenceParameterSet {
                flags: vk::native::StdVideoH265SpsFlags {
                    _bitfield_align_1: [],
                    _bitfield_1: vk::native::StdVideoH265SpsFlags::new_bitfield_1(
                        1, // sps_temporal_id_nesting_flag
                        0, // separate_colour_plane_flag
                        0, // conformance_window_flag (driver will override if needed)
                        0, // sps_sub_layer_ordering_info_present_flag
                        0, // scaling_list_enabled_flag
                        0, // sps_scaling_list_data_present_flag
                        1, // amp_enabled_flag
                        sample_adaptive_offset_enabled_flag,
                        0, // pcm_enabled_flag
                        0, // pcm_loop_filter_disabled_flag (irrelevant when pcm disabled)
                        0, // long_term_ref_pics_present_flag
                        sps_temporal_mvp_enabled_flag,
                        1, // strong_intra_smoothing_enabled_flag
                        1, // vui_parameters_present_flag
                        0, // sps_extension_present_flag
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0, // range extension
                        0,
                        0,
                        0,
                        0,
                        0, // scc extension
                    ),
                },
                chroma_format_idc:
                    vk::native::StdVideoH265ChromaFormatIdc_STD_VIDEO_H265_CHROMA_FORMAT_IDC_420,
                pic_width_in_luma_samples: params.width.get(),
                pic_height_in_luma_samples: params.height.get(),
                sps_video_parameter_set_id: 0,
                sps_max_sub_layers_minus1: 0,
                sps_seq_parameter_set_id: 0,
                bit_depth_luma_minus8: 0,
                bit_depth_chroma_minus8: 0,
                log2_max_pic_order_cnt_lsb_minus4: 4,
                log2_min_luma_coding_block_size_minus3: (min_cb_log2_size - 3) as u8,
                log2_diff_max_min_luma_coding_block_size: log2_diff_max_min_luma_coding_block_size
                    as u8,
                log2_min_luma_transform_block_size_minus2: (min_tb_log2_size - 2) as u8,
                log2_diff_max_min_luma_transform_block_size:
                    log2_diff_max_min_luma_transform_block_size as u8,
                // max depth = CtbLog2SizeY - MinTbLog2SizeY = ctb_log2_size - min_tb_log2_size
                max_transform_hierarchy_depth_inter: (ctb_log2_size - min_tb_log2_size) as u8,
                max_transform_hierarchy_depth_intra: (ctb_log2_size - min_tb_log2_size) as u8,
                num_short_term_ref_pic_sets: 0, // ref sets are in each slice header
                num_long_term_ref_pics_sps: 0,
                pcm_sample_bit_depth_luma_minus1: 0,   // disabled
                pcm_sample_bit_depth_chroma_minus1: 0, // disabled
                log2_min_pcm_luma_coding_block_size_minus3: 0, // disabled
                log2_diff_max_min_pcm_luma_coding_block_size: 0, //disabled
                reserved1: 0,
                reserved2: 0,
                palette_max_size: 0,                              //disabled
                delta_palette_max_predictor_size: 0,              //disabled
                motion_vector_resolution_control_idc: 0,          //disabled
                sps_num_palette_predictor_initializers_minus1: 0, //disabled
                conf_win_left_offset: 0,
                conf_win_right_offset: 0,
                conf_win_top_offset: 0,
                conf_win_bottom_offset: 0,
                pProfileTierLevel: profile_tier_level.as_ref(),
                pDecPicBufMgr: dec_pic_buf_mgr.as_ref(),
                pScalingLists: std::ptr::null(),
                pShortTermRefPicSet: std::ptr::null(),
                pLongTermRefPicsSps: std::ptr::null(),
                pSequenceParameterSetVui: vui.as_ref(),
                pPredictorPaletteEntries: std::ptr::null(),
            },

            _profile_tier_level: Some(profile_tier_level),
            _dec_pic_buf_mgr: Some(dec_pic_buf_mgr),
            _scaling_lists: None,
            _st_rps: Box::new([]),
            _lt_rps: None,
            _vui: Some(vui),
        }
    }

    pub(crate) fn from_parsed(sps: &Sps) -> Self {
        let profile_tier_level = Box::new(parsed_ptl_to_vk(&sps.profile_tier_level));
        let dec_pic_buf_mgr = Box::new(parsed_dpb_mgr_to_vk(&sps.dec_pic_buf_mgr));
        let scaling_lists = sps
            .scaling_list_data
            .as_ref()
            .map(|sl| Box::new(parsed_scaling_lists_to_vk(sl)));
        let st_rps: Box<[vk::native::StdVideoH265ShortTermRefPicSet]> = sps
            .st_ref_pic_sets
            .iter()
            .map(parsed_st_rps_to_vk)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let lt_rps =
            if sps.long_term_ref_pics_present_flag && !sps.lt_ref_pic_poc_lsb_sps.is_empty() {
                let mut poc_lsb = [0u32; 32];
                let mut used_bits = 0u32;
                for (i, (&poc, &used)) in sps
                    .lt_ref_pic_poc_lsb_sps
                    .iter()
                    .zip(sps.used_by_curr_pic_lt_sps_flag.iter())
                    .take(32)
                    .enumerate()
                {
                    poc_lsb[i] = u32::from(poc);
                    if used {
                        used_bits |= 1u32 << i;
                    }
                }
                Some(Box::new(vk::native::StdVideoH265LongTermRefPicsSps {
                    used_by_curr_pic_lt_sps_flag: used_bits,
                    lt_ref_pic_poc_lsb_sps: poc_lsb,
                }))
            } else {
                None
            };
        let vui = sps
            .vui_parameters
            .as_ref()
            .map(|v| Box::new(parsed_vui_to_vk(v)));

        let p_scaling = scaling_lists
            .as_deref()
            .map_or(std::ptr::null(), std::ptr::from_ref);
        let p_st_rps = if st_rps.is_empty() {
            std::ptr::null()
        } else {
            st_rps.as_ptr()
        };
        let p_lt_rps = lt_rps
            .as_deref()
            .map_or(std::ptr::null(), std::ptr::from_ref);
        let p_vui = vui.as_deref().map_or(std::ptr::null(), std::ptr::from_ref);

        let chroma_format_idc = match sps.chroma_format_idc {
            0 => {
                vk::native::StdVideoH265ChromaFormatIdc_STD_VIDEO_H265_CHROMA_FORMAT_IDC_MONOCHROME
            }
            1 => vk::native::StdVideoH265ChromaFormatIdc_STD_VIDEO_H265_CHROMA_FORMAT_IDC_420,
            2 => vk::native::StdVideoH265ChromaFormatIdc_STD_VIDEO_H265_CHROMA_FORMAT_IDC_422,
            3 => vk::native::StdVideoH265ChromaFormatIdc_STD_VIDEO_H265_CHROMA_FORMAT_IDC_444,
            _ => vk::native::StdVideoH265ChromaFormatIdc_STD_VIDEO_H265_CHROMA_FORMAT_IDC_INVALID,
        };

        Self {
            sps: vk::native::StdVideoH265SequenceParameterSet {
                flags: vk::native::StdVideoH265SpsFlags {
                    _bitfield_align_1: [],
                    _bitfield_1: vk::native::StdVideoH265SpsFlags::new_bitfield_1(
                        sps.sps_temporal_id_nesting_flag.into(),
                        sps.separate_colour_plane_flag.into(),
                        sps.conformance_window_flag.into(),
                        sps.sps_sub_layer_ordering_info_present_flag.into(),
                        sps.scaling_list_enabled_flag.into(),
                        sps.sps_scaling_list_data_present_flag.into(),
                        sps.amp_enabled_flag.into(),
                        sps.sample_adaptive_offset_enabled_flag.into(),
                        sps.pcm_enabled_flag.into(),
                        sps.pcm_loop_filter_disabled_flag.into(),
                        sps.long_term_ref_pics_present_flag.into(),
                        sps.sps_temporal_mvp_enabled_flag.into(),
                        sps.strong_intra_smoothing_enabled_flag.into(),
                        sps.vui_parameters.is_some().into(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                    ),
                },
                chroma_format_idc,
                pic_width_in_luma_samples: sps.pic_width_in_luma_samples,
                pic_height_in_luma_samples: sps.pic_height_in_luma_samples,
                sps_video_parameter_set_id: sps.sps_video_parameter_set_id,
                sps_max_sub_layers_minus1: sps.sps_max_sub_layers_minus1,
                sps_seq_parameter_set_id: sps.sps_seq_parameter_set_id,
                bit_depth_luma_minus8: sps.bit_depth_luma_minus8,
                bit_depth_chroma_minus8: sps.bit_depth_chroma_minus8,
                log2_max_pic_order_cnt_lsb_minus4: sps.log2_max_pic_order_cnt_lsb_minus4,
                log2_min_luma_coding_block_size_minus3: sps.log2_min_luma_coding_block_size_minus3,
                log2_diff_max_min_luma_coding_block_size: sps
                    .log2_diff_max_min_luma_coding_block_size,
                log2_min_luma_transform_block_size_minus2: sps
                    .log2_min_luma_transform_block_size_minus2,
                log2_diff_max_min_luma_transform_block_size: sps
                    .log2_diff_max_min_luma_transform_block_size,
                max_transform_hierarchy_depth_inter: sps.max_transform_hierarchy_depth_inter,
                max_transform_hierarchy_depth_intra: sps.max_transform_hierarchy_depth_intra,
                num_short_term_ref_pic_sets: st_rps.len() as u8,
                num_long_term_ref_pics_sps: sps.lt_ref_pic_poc_lsb_sps.len() as u8,
                pcm_sample_bit_depth_luma_minus1: sps.pcm_sample_bit_depth_luma_minus1,
                pcm_sample_bit_depth_chroma_minus1: sps.pcm_sample_bit_depth_chroma_minus1,
                log2_min_pcm_luma_coding_block_size_minus3: sps
                    .log2_min_pcm_luma_coding_block_size_minus3,
                log2_diff_max_min_pcm_luma_coding_block_size: sps
                    .log2_diff_max_min_pcm_luma_coding_block_size,
                reserved1: 0,
                reserved2: 0,
                palette_max_size: 0,
                delta_palette_max_predictor_size: 0,
                motion_vector_resolution_control_idc: 0,
                sps_num_palette_predictor_initializers_minus1: 0,
                conf_win_left_offset: sps.conf_win_left_offset,
                conf_win_right_offset: sps.conf_win_right_offset,
                conf_win_top_offset: sps.conf_win_top_offset,
                conf_win_bottom_offset: sps.conf_win_bottom_offset,
                pProfileTierLevel: profile_tier_level.as_ref(),
                pDecPicBufMgr: dec_pic_buf_mgr.as_ref(),
                pScalingLists: p_scaling,
                pShortTermRefPicSet: p_st_rps,
                pLongTermRefPicsSps: p_lt_rps,
                pSequenceParameterSetVui: p_vui,
                pPredictorPaletteEntries: std::ptr::null(),
            },
            _profile_tier_level: Some(profile_tier_level),
            _dec_pic_buf_mgr: Some(dec_pic_buf_mgr),
            _scaling_lists: scaling_lists,
            _st_rps: st_rps,
            _lt_rps: lt_rps,
            _vui: vui,
        }
    }
}

fn largest_supported_ctb_log2_size(ctb_sizes: vk::VideoEncodeH265CtbSizeFlagsKHR) -> u32 {
    if ctb_sizes.contains(vk::VideoEncodeH265CtbSizeFlagsKHR::TYPE_64) {
        6
    } else if ctb_sizes.contains(vk::VideoEncodeH265CtbSizeFlagsKHR::TYPE_32) {
        5
    } else {
        4
    }
}

pub(crate) struct VkH265PictureParameterSet {
    pub(crate) pps: vk::native::StdVideoH265PictureParameterSet,
    _scaling_lists: Option<Box<vk::native::StdVideoH265ScalingLists>>,
}

// SAFETY: All raw pointers in `pps` point exclusively into the uniquely-owned,
// immutable heap allocations held by `_scaling_lists` (or are null).
// Moving this struct across threads preserves the heap addresses.
unsafe impl Send for VkH265PictureParameterSet {}
unsafe impl Sync for VkH265PictureParameterSet {}

impl VkH265PictureParameterSet {
    pub(crate) fn new_encode(caps: &vk::VideoEncodeH265CapabilitiesKHR<'_>) -> Self {
        let sign_data_hiding_enabled_flag = caps
            .std_syntax_flags
            .contains(vk::VideoEncodeH265StdFlagsKHR::SIGN_DATA_HIDING_ENABLED_FLAG_SET)
            as u32;
        let transform_skip_enabled_flag = caps
            .std_syntax_flags
            .contains(vk::VideoEncodeH265StdFlagsKHR::TRANSFORM_SKIP_ENABLED_FLAG_SET)
            as u32;

        Self {
            pps: vk::native::StdVideoH265PictureParameterSet {
                flags: vk::native::StdVideoH265PpsFlags {
                    _bitfield_align_1: [],
                    _bitfield_1: vk::native::StdVideoH265PpsFlags::new_bitfield_1(
                        0, // dependent_slice_segments_enabled_flag
                        0, // output_flag_present_flag
                        sign_data_hiding_enabled_flag,
                        0, // cabac_init_present_flag
                        0, // constrained_intra_pred_flag
                        transform_skip_enabled_flag,
                        1, // cu_qp_delta_enabled_flag
                        0, // pps_slice_chroma_qp_offsets_present_flag
                        0, // weighted_pred_flag
                        0, // weighted_bipred_flag
                        0, // transquant_bypass_enabled_flag
                        0, // tiles_enabled_flag
                        0, // entropy_coding_sync_enabled_flag
                        0, // uniform_spacing_flag
                        0, // loop_filter_across_tiles_enabled_flag
                        1, // pps_loop_filter_across_slices_enabled_flag
                        0, // deblocking_filter_control_present_flag
                        0, // deblocking_filter_override_enabled_flag
                        0, // pps_deblocking_filter_disabled_flag
                        0, // pps_scaling_list_data_present_flag
                        0, // lists_modification_present_flag
                        0, // slice_segment_header_extension_present_flag
                        0, // pps_extension_present_flag
                        0, // cross_component_prediction_enabled_flag
                        0, // chroma_qp_offset_list_enabled_flag
                        0, // pps_curr_pic_ref_enabled_flag
                        0, // residual_adaptive_colour_transform_enabled_flag
                        0, // pps_slice_act_qp_offsets_present_flag
                        0, // pps_palette_predictor_initializers_present_flag
                        0, // monochrome_palette_flag
                        0, // pps_range_extension_flag
                    ),
                },
                sps_video_parameter_set_id: 0,
                pps_seq_parameter_set_id: 0,
                pps_pic_parameter_set_id: 0,
                reserved1: 0,
                reserved2: 0,
                num_extra_slice_header_bits: 0,
                num_ref_idx_l0_default_active_minus1: 0,
                num_ref_idx_l1_default_active_minus1: 0,
                init_qp_minus26: 0,
                diff_cu_qp_delta_depth: 1,
                pps_cb_qp_offset: 0,
                pps_cr_qp_offset: 0,
                pps_beta_offset_div2: 0,
                pps_tc_offset_div2: 0,
                log2_parallel_merge_level_minus2: 0,
                log2_max_transform_skip_block_size_minus2: 0,
                diff_cu_chroma_qp_offset_depth: 0,
                chroma_qp_offset_list_len_minus1: 0,
                cb_qp_offset_list: [0; 6],
                cr_qp_offset_list: [0; 6],
                log2_sao_offset_scale_luma: 0,
                log2_sao_offset_scale_chroma: 0,
                pps_act_y_qp_offset_plus5: 0,
                pps_act_cb_qp_offset_plus5: 0,
                pps_act_cr_qp_offset_plus3: 0,
                pps_num_palette_predictor_initializers: 0,
                luma_bit_depth_entry_minus8: 0,
                chroma_bit_depth_entry_minus8: 0,
                num_tile_columns_minus1: 0,
                num_tile_rows_minus1: 0,
                column_width_minus1: [0; 19],
                row_height_minus1: [0; 21],
                reserved3: 0,
                pScalingLists: std::ptr::null(),
                pPredictorPaletteEntries: std::ptr::null(),
            },
            _scaling_lists: None,
        }
    }

    pub(crate) fn from_parsed(pps: &Pps, vps_id: u8) -> Self {
        let scaling_lists = pps
            .scaling_list_data
            .as_ref()
            .map(|sl| Box::new(parsed_scaling_lists_to_vk(sl)));
        let p_scaling = scaling_lists
            .as_deref()
            .map_or(std::ptr::null(), std::ptr::from_ref);

        Self {
            pps: vk::native::StdVideoH265PictureParameterSet {
                flags: vk::native::StdVideoH265PpsFlags {
                    _bitfield_align_1: [],
                    _bitfield_1: vk::native::StdVideoH265PpsFlags::new_bitfield_1(
                        pps.dependent_slice_segments_enabled_flag.into(),
                        pps.output_flag_present_flag.into(),
                        pps.sign_data_hiding_enabled_flag.into(),
                        pps.cabac_init_present_flag.into(),
                        pps.constrained_intra_pred_flag.into(),
                        pps.transform_skip_enabled_flag.into(),
                        pps.cu_qp_delta_enabled_flag.into(),
                        pps.pps_slice_chroma_qp_offsets_present_flag.into(),
                        pps.weighted_pred_flag.into(),
                        pps.weighted_bipred_flag.into(),
                        pps.transquant_bypass_enabled_flag.into(),
                        pps.tiles_enabled_flag.into(),
                        pps.entropy_coding_sync_enabled_flag.into(),
                        pps.uniform_spacing_flag.into(),
                        pps.loop_filter_across_tiles_enabled_flag.into(),
                        pps.pps_loop_filter_across_slices_enabled_flag.into(),
                        pps.deblocking_filter_control_present_flag.into(),
                        pps.deblocking_filter_override_enabled_flag.into(),
                        pps.pps_deblocking_filter_disabled_flag.into(),
                        pps.pps_scaling_list_data_present_flag.into(),
                        pps.lists_modification_present_flag.into(),
                        pps.slice_segment_header_extension_present_flag.into(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                    ),
                },
                pps_pic_parameter_set_id: pps.pps_pic_parameter_set_id,
                pps_seq_parameter_set_id: pps.pps_seq_parameter_set_id,
                sps_video_parameter_set_id: vps_id,
                num_extra_slice_header_bits: pps.num_extra_slice_header_bits,
                num_ref_idx_l0_default_active_minus1: pps.num_ref_idx_l0_default_active_minus1,
                num_ref_idx_l1_default_active_minus1: pps.num_ref_idx_l1_default_active_minus1,
                init_qp_minus26: pps.init_qp_minus26,
                diff_cu_qp_delta_depth: pps.diff_cu_qp_delta_depth,
                pps_cb_qp_offset: pps.pps_cb_qp_offset,
                pps_cr_qp_offset: pps.pps_cr_qp_offset,
                pps_beta_offset_div2: pps.pps_beta_offset_div2,
                pps_tc_offset_div2: pps.pps_tc_offset_div2,
                log2_parallel_merge_level_minus2: pps.log2_parallel_merge_level_minus2,
                log2_max_transform_skip_block_size_minus2: 0,
                diff_cu_chroma_qp_offset_depth: 0,
                chroma_qp_offset_list_len_minus1: 0,
                cb_qp_offset_list: [0; 6],
                cr_qp_offset_list: [0; 6],
                log2_sao_offset_scale_luma: 0,
                log2_sao_offset_scale_chroma: 0,
                pps_act_y_qp_offset_plus5: 0,
                pps_act_cb_qp_offset_plus5: 0,
                pps_act_cr_qp_offset_plus3: 0,
                pps_num_palette_predictor_initializers: 0,
                luma_bit_depth_entry_minus8: 0,
                chroma_bit_depth_entry_minus8: 0,
                num_tile_columns_minus1: pps.num_tile_columns_minus1,
                num_tile_rows_minus1: pps.num_tile_rows_minus1,
                reserved1: 0,
                reserved2: 0,
                column_width_minus1: pps.column_width_minus1,
                row_height_minus1: pps.row_height_minus1,
                reserved3: 0,
                pScalingLists: p_scaling,
                pPredictorPaletteEntries: std::ptr::null(),
            },
            _scaling_lists: scaling_lists,
        }
    }
}

fn parsed_ptl_to_vk(ptl: &ProfileTierLevel) -> vk::native::StdVideoH265ProfileTierLevel {
    vk::native::StdVideoH265ProfileTierLevel {
        flags: vk::native::StdVideoH265ProfileTierLevelFlags {
            _bitfield_align_1: [],
            _bitfield_1: vk::native::StdVideoH265ProfileTierLevelFlags::new_bitfield_1(
                ptl.general_tier_flag.into(),
                ptl.general_progressive_source_flag.into(),
                ptl.general_interlaced_source_flag.into(),
                ptl.general_non_packed_constraint_flag.into(),
                ptl.general_frame_only_constraint_flag.into(),
            ),
            __bindgen_padding_0: [0; 3],
        },
        general_profile_idc: h265_profile_idc_to_vk(ptl.general_profile_idc),
        general_level_idc: h265_level_idc_to_vk(ptl.general_level_idc),
    }
}

fn parsed_dpb_mgr_to_vk(dpb: &DecPicBufMgr) -> vk::native::StdVideoH265DecPicBufMgr {
    vk::native::StdVideoH265DecPicBufMgr {
        max_latency_increase_plus1: dpb.max_latency_increase_plus1,
        max_dec_pic_buffering_minus1: dpb.max_dec_pic_buffering_minus1,
        max_num_reorder_pics: dpb.max_num_reorder_pics,
    }
}

fn parsed_scaling_lists_to_vk(sl: &ScalingListData) -> vk::native::StdVideoH265ScalingLists {
    vk::native::StdVideoH265ScalingLists {
        ScalingList4x4: sl.scaling_list_4x4,
        ScalingList8x8: sl.scaling_list_8x8,
        ScalingList16x16: sl.scaling_list_16x16,
        ScalingList32x32: sl.scaling_list_32x32,
        ScalingListDCCoef16x16: sl.scaling_list_dc_coef_16x16,
        ScalingListDCCoef32x32: sl.scaling_list_dc_coef_32x32,
    }
}

fn parsed_st_rps_to_vk(rps: &ShortTermRefPicSet) -> vk::native::StdVideoH265ShortTermRefPicSet {
    vk::native::StdVideoH265ShortTermRefPicSet {
        flags: vk::native::StdVideoH265ShortTermRefPicSetFlags {
            _bitfield_align_1: [],
            _bitfield_1: vk::native::StdVideoH265ShortTermRefPicSetFlags::new_bitfield_1(
                rps.inter_ref_pic_set_prediction_flag.into(),
                rps.delta_rps_sign.into(),
            ),
            __bindgen_padding_0: [0; 3],
        },
        delta_idx_minus1: rps.delta_idx_minus1,
        use_delta_flag: rps.use_delta_flag_bits,
        abs_delta_rps_minus1: rps.abs_delta_rps_minus1,
        used_by_curr_pic_flag: rps.used_by_curr_pic_flag_bits,
        used_by_curr_pic_s0_flag: rps.raw_used_by_curr_pic_s0_bits,
        used_by_curr_pic_s1_flag: rps.raw_used_by_curr_pic_s1_bits,
        reserved1: 0,
        reserved2: 0,
        reserved3: 0,
        num_negative_pics: rps.raw_num_negative_pics,
        num_positive_pics: rps.raw_num_positive_pics,
        delta_poc_s0_minus1: rps.raw_delta_poc_s0_minus1,
        delta_poc_s1_minus1: rps.raw_delta_poc_s1_minus1,
    }
}

fn parsed_vui_to_vk(vui: &VuiParameters) -> vk::native::StdVideoH265SequenceParameterSetVui {
    vk::native::StdVideoH265SequenceParameterSetVui {
        flags: vk::native::StdVideoH265SpsVuiFlags {
            _bitfield_align_1: [],
            _bitfield_1: vk::native::StdVideoH265SpsVuiFlags::new_bitfield_1(
                vui.aspect_ratio_info_present_flag.into(),
                vui.overscan_info_present_flag.into(),
                vui.overscan_appropriate_flag.into(),
                vui.video_signal_type_present_flag.into(),
                vui.video_full_range_flag.into(),
                vui.colour_description_present_flag.into(),
                vui.chroma_loc_info_present_flag.into(),
                vui.neutral_chroma_indication_flag.into(),
                vui.field_seq_flag.into(),
                vui.frame_field_info_present_flag.into(),
                vui.default_display_window_flag.into(),
                vui.vui_timing_info_present_flag.into(),
                vui.vui_poc_proportional_to_timing_flag.into(),
                0, // vui_hrd_parameters_present_flag
                vui.bitstream_restriction_flag.into(),
                vui.tiles_fixed_structure_flag.into(),
                vui.motion_vectors_over_pic_boundaries_flag.into(),
                vui.restricted_ref_pic_lists_flag.into(),
            ),
            __bindgen_padding_0: 0,
        },
        aspect_ratio_idc: vui.aspect_ratio_idc as vk::native::StdVideoH265AspectRatioIdc,
        sar_width: vui.sar_width,
        sar_height: vui.sar_height,
        video_format: vui.video_format,
        colour_primaries: vui.colour_primaries,
        transfer_characteristics: vui.transfer_characteristics,
        matrix_coeffs: vui.matrix_coeffs,
        chroma_sample_loc_type_top_field: vui.chroma_sample_loc_type_top_field,
        chroma_sample_loc_type_bottom_field: vui.chroma_sample_loc_type_bottom_field,
        reserved1: 0,
        reserved2: 0,
        def_disp_win_left_offset: vui.def_disp_win_left_offset,
        def_disp_win_right_offset: vui.def_disp_win_right_offset,
        def_disp_win_top_offset: vui.def_disp_win_top_offset,
        def_disp_win_bottom_offset: vui.def_disp_win_bottom_offset,
        vui_num_units_in_tick: vui.vui_num_units_in_tick,
        vui_time_scale: vui.vui_time_scale,
        vui_num_ticks_poc_diff_one_minus1: vui.vui_num_ticks_poc_diff_one_minus1,
        min_spatial_segmentation_idc: vui.min_spatial_segmentation_idc,
        reserved3: 0,
        max_bytes_per_pic_denom: vui.max_bytes_per_pic_denom,
        max_bits_per_min_cu_denom: vui.max_bits_per_min_cu_denom,
        log2_max_mv_length_horizontal: vui.log2_max_mv_length_horizontal,
        log2_max_mv_length_vertical: vui.log2_max_mv_length_vertical,
        pHrdParameters: std::ptr::null(),
    }
}

pub(crate) fn h265_profile_idc_to_vk(profile_idc: u8) -> vk::native::StdVideoH265ProfileIdc {
    match profile_idc {
        1 => vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN,
        2 => vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10,
        3 => vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_STILL_PICTURE,
        4 => vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_FORMAT_RANGE_EXTENSIONS,
        _ => vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_INVALID,
    }
}

pub(crate) fn h265_level_idc_to_vk(level_idc: u8) -> vk::native::StdVideoH265LevelIdc {
    match level_idc {
        30 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_1_0,
        60 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_2_0,
        63 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_2_1,
        90 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_3_0,
        93 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_3_1,
        120 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_4_0,
        123 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_4_1,
        150 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_0,
        153 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_1,
        156 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_2,
        180 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_0,
        183 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_1,
        186 => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_2,
        _ => vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_2,
    }
}

pub(crate) struct H265DecodeProfileInfo<'a> {
    pub(crate) profile_info: Arc<ProfileInfo<'a>>,
    pub(crate) profile_idc: vk::native::StdVideoH265ProfileIdc,
}

impl PartialEq for H265DecodeProfileInfo<'_> {
    fn eq(&self, other: &Self) -> bool {
        other.profile_info.profile_info.chroma_subsampling
            == self.profile_info.profile_info.chroma_subsampling
            && other.profile_info.profile_info.luma_bit_depth
                == self.profile_info.profile_info.luma_bit_depth
            && other.profile_info.profile_info.chroma_bit_depth
                == self.profile_info.profile_info.chroma_bit_depth
            && other.profile_idc == self.profile_idc
    }
}

impl Eq for H265DecodeProfileInfo<'_> {}

impl<'a> H265DecodeProfileInfo<'a> {
    pub(crate) fn from_sps_decode(
        sps: &Sps,
        decode_usage_info: vk::VideoDecodeUsageInfoKHR<'a>,
    ) -> Result<Self, VulkanDecoderError> {
        let profile_idc = h265_profile_idc_to_vk(sps.profile_tier_level.general_profile_idc);
        if profile_idc != vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN {
            return Err(VulkanDecoderError::InvalidInputData(format!(
                "unsupported h265 profile_idc: {} (only Main 8-bit is supported)",
                sps.profile_tier_level.general_profile_idc
            )));
        }

        if sps.chroma_format_idc != 1 {
            return Err(VulkanDecoderError::InvalidInputData(format!(
                "unsupported h265 chroma_format_idc: {}",
                sps.chroma_format_idc
            )));
        }
        if sps.bit_depth_luma_minus8 != 0 || sps.bit_depth_chroma_minus8 != 0 {
            return Err(VulkanDecoderError::InvalidInputData(format!(
                "unsupported h265 bit depth: luma={} chroma={}",
                sps.bit_depth_luma_minus8 + 8,
                sps.bit_depth_chroma_minus8 + 8
            )));
        }

        let h265_profile_info: Box<dyn vk::ExtendsVideoProfileInfoKHR + Send + Sync> =
            Box::new(vk::VideoDecodeH265ProfileInfoKHR::default().std_profile_idc(profile_idc));
        let decode_usage_info: Box<dyn vk::ExtendsVideoProfileInfoKHR + Send + Sync> =
            Box::new(decode_usage_info);

        let profile_info = vk::VideoProfileInfoKHR::default()
            .video_codec_operation(vk::VideoCodecOperationFlagsKHR::DECODE_H265)
            .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
            .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
            .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8);

        Ok(Self {
            profile_info: Arc::new(ProfileInfo::new(
                profile_info,
                vec![h265_profile_info, decode_usage_info],
            )),
            profile_idc,
        })
    }
}

pub(crate) fn vk_to_h265_level_idc(
    level_idc: vk::native::StdVideoH265LevelIdc,
) -> Result<u8, VulkanDecoderError> {
    match level_idc {
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_1_0 => Ok(30),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_2_0 => Ok(60),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_2_1 => Ok(63),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_3_0 => Ok(90),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_3_1 => Ok(93),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_4_0 => Ok(120),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_4_1 => Ok(123),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_0 => Ok(150),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_1 => Ok(153),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_2 => Ok(156),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_0 => Ok(180),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_1 => Ok(183),
        vk::native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_2 => Ok(186),
        _ => Err(VulkanDecoderError::InvalidInputData(format!(
            "unknown StdVideoH265LevelIdc: {level_idc}"
        ))),
    }
}
