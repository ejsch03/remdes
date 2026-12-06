//! The HEVC headers VA-API leaves to the program: the parameter sets that start each
//! keyframe, and each slice's header (H.265, section 7.3). The driver writes the rest.

/// What every picture of a sequence (from one keyframe to the next) shares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sequence {
    /// Full-resolution color (4:4:4) instead of 4:2:0.
    pub yuv444: bool,
    /// The picture shown; even, and no larger than `coded`.
    pub size: (u32, u32),
    /// The picture coded: whole coding blocks, of which the decoder crops `size`.
    pub coded: (u32, u32),
    pub level_idc: u8,
    /// Pictures the decoder keeps, the one it decodes included.
    pub dpb_size: u32,
    /// Log2 of the smallest coding block, and of the coding tree block.
    pub min_cb: u32,
    pub ctb: u32,
    /// Log2 of the smallest and largest transform blocks.
    pub min_tb: u32,
    pub max_tb: u32,
    pub depth_inter: u32,
    pub depth_intra: u32,
    pub amp: bool,
    pub sao: bool,
    pub strong_intra_smoothing: bool,
    pub transform_skip: bool,
    pub cu_qp_delta: bool,
    /// Predicted pictures are coded as B slices whose two lists are the same.
    pub low_delay_b: bool,
}

/// The quantizer slices start from, before the bitrate control moves it.
pub const INIT_QP: u32 = 30;

/// Bits of the picture order count in slice headers: far more than ever lies between two
/// pictures a decoder sees.
const POC_LSB_BITS: u32 = 16;

/// NAL unit types.
pub const TRAIL_R: u8 = 1;
pub const IDR_W_RADL: u8 = 19;
const VPS: u8 = 32;
const SPS: u8 = 33;
const PPS: u8 = 34;

/// Slice types.
pub const SLICE_B: u32 = 0;
pub const SLICE_P: u32 = 1;
pub const SLICE_I: u32 = 2;

impl Sequence {
    pub fn ctb_size(&self) -> u32 {
        1 << self.ctb
    }

    /// Coding tree blocks across and down.
    pub fn ctbs(&self) -> (u32, u32) {
        let size = self.ctb_size();
        (self.coded.0.div_ceil(size), self.coded.1.div_ceil(size))
    }

    /// The profile: Main, or the range extensions for 4:4:4.
    pub fn profile_idc(&self) -> u8 {
        if self.yuv444 { 4 } else { 1 }
    }

    /// The video, sequence and picture parameter sets, as NAL units.
    pub fn parameter_sets(&self) -> Vec<u8> {
        let mut out = Vec::new();
        nal(&mut out, VPS, &self.vps());
        nal(&mut out, SPS, &self.sps());
        nal(&mut out, PPS, &self.pps());
        out
    }

    fn profile_tier_level(&self, w: &mut Bits) {
        let profile = self.profile_idc();
        w.u(2, 0); // general_profile_space
        w.flag(false); // general_tier_flag: Main
        w.u(5, profile.into());
        let mut compatible = 1u32 << (31 - profile);
        if profile == 1 {
            compatible |= 1 << (31 - 2); // Main pictures are Main 10 ones too
        }
        w.u(32, compatible);
        w.flag(true); // general_progressive_source_flag
        w.flag(false); // general_interlaced_source_flag
        w.flag(true); // general_non_packed_constraint_flag
        w.flag(true); // general_frame_only_constraint_flag
        if profile == 4 {
            // Main 4:4:4: 8 bits, no other constraint on chroma.
            w.flag(true); // general_max_12bit_constraint_flag
            w.flag(true); // general_max_10bit_constraint_flag
            w.flag(true); // general_max_8bit_constraint_flag
            w.flag(false); // general_max_422chroma_constraint_flag
            w.flag(false); // general_max_420chroma_constraint_flag
            w.flag(false); // general_max_monochrome_constraint_flag
            w.flag(false); // general_intra_constraint_flag
            w.flag(false); // general_one_picture_only_constraint_flag
            w.flag(true); // general_lower_bit_rate_constraint_flag
            w.u(32, 0); // general_reserved_zero_34bits
            w.u(2, 0);
        } else {
            w.u(32, 0); // general_reserved_zero_43bits
            w.u(11, 0);
        }
        w.flag(false); // general_inbld_flag
        w.u(8, self.level_idc.into());
    }

    fn vps(&self) -> Vec<u8> {
        let mut w = Bits::default();
        w.u(4, 0); // vps_video_parameter_set_id
        w.flag(true); // vps_base_layer_internal_flag
        w.flag(true); // vps_base_layer_available_flag
        w.u(6, 0); // vps_max_layers_minus1
        w.u(3, 0); // vps_max_sub_layers_minus1
        w.flag(true); // vps_temporal_id_nesting_flag
        w.u(16, 0xffff); // vps_reserved_0xffff_16bits
        self.profile_tier_level(&mut w);
        w.flag(false); // vps_sub_layer_ordering_info_present_flag
        self.ordering(&mut w);
        w.u(6, 0); // vps_max_layer_id
        w.ue(0); // vps_num_layer_sets_minus1
        w.flag(false); // vps_timing_info_present_flag
        w.flag(false); // vps_extension_flag
        w.trailing_bits();
        w.bytes
    }

    /// How many pictures decoders keep, and that they never wait to show one.
    fn ordering(&self, w: &mut Bits) {
        w.ue(self.dpb_size - 1); // max_dec_pic_buffering_minus1
        w.ue(0); // max_num_reorder_pics
        w.ue(0); // max_latency_increase_plus1
    }

    fn sps(&self) -> Vec<u8> {
        let mut w = Bits::default();
        w.u(4, 0); // sps_video_parameter_set_id
        w.u(3, 0); // sps_max_sub_layers_minus1
        w.flag(true); // sps_temporal_id_nesting_flag
        self.profile_tier_level(&mut w);
        w.ue(0); // sps_seq_parameter_set_id
        w.ue(if self.yuv444 { 3 } else { 1 }); // chroma_format_idc
        if self.yuv444 {
            w.flag(false); // separate_colour_plane_flag
        }
        w.ue(self.coded.0);
        w.ue(self.coded.1);
        let cropped = (self.coded.0 - self.size.0, self.coded.1 - self.size.1);
        w.flag(cropped != (0, 0)); // conformance_window_flag
        if cropped != (0, 0) {
            // In chroma samples.
            let sub = if self.yuv444 { 1 } else { 2 };
            w.ue(0);
            w.ue(cropped.0 / sub);
            w.ue(0);
            w.ue(cropped.1 / sub);
        }
        w.ue(0); // bit_depth_luma_minus8
        w.ue(0); // bit_depth_chroma_minus8
        w.ue(POC_LSB_BITS - 4); // log2_max_pic_order_cnt_lsb_minus4
        w.flag(false); // sps_sub_layer_ordering_info_present_flag
        self.ordering(&mut w);
        w.ue(self.min_cb - 3);
        w.ue(self.ctb - self.min_cb);
        w.ue(self.min_tb - 2);
        w.ue(self.max_tb - self.min_tb);
        w.ue(self.depth_inter);
        w.ue(self.depth_intra);
        w.flag(false); // scaling_list_enabled_flag
        w.flag(self.amp);
        w.flag(self.sao);
        w.flag(false); // pcm_enabled_flag
        w.ue(0); // num_short_term_ref_pic_sets: each slice brings its own
        w.flag(false); // long_term_ref_pics_present_flag
        // Temporal motion vector prediction would read the motion of the picture predicted
        // from, which drivers may not keep for older ones (see `Encoder::invalidate`).
        w.flag(false); // sps_temporal_mvp_enabled_flag
        w.flag(self.strong_intra_smoothing);
        w.flag(true); // vui_parameters_present_flag
        self.vui(&mut w);
        w.flag(false); // sps_extension_present_flag
        w.trailing_bits();
        w.bytes
    }

    /// Tells decoders how to turn YUV back into RGB: as NVENC's streams do, BT.601
    /// limited-range coefficients (what `convert` uses) for sRGB with BT.709 primaries.
    fn vui(&self, w: &mut Bits) {
        w.flag(false); // aspect_ratio_info_present_flag
        w.flag(false); // overscan_info_present_flag
        w.flag(true); // video_signal_type_present_flag
        w.u(3, 5); // video_format: unspecified
        w.flag(false); // video_full_range_flag
        w.flag(true); // colour_description_present_flag
        w.u(8, 1); // colour_primaries: BT.709
        w.u(8, 13); // transfer_characteristics: sRGB
        w.u(8, 5); // matrix_coeffs: BT.470BG (BT.601)
        w.flag(false); // chroma_loc_info_present_flag
        w.flag(false); // neutral_chroma_indication_flag
        w.flag(false); // field_seq_flag
        w.flag(false); // frame_field_info_present_flag
        w.flag(false); // default_display_window_flag
        w.flag(false); // vui_timing_info_present_flag
        w.flag(false); // bitstream_restriction_flag
    }

    fn pps(&self) -> Vec<u8> {
        let mut w = Bits::default();
        w.ue(0); // pps_pic_parameter_set_id
        w.ue(0); // pps_seq_parameter_set_id
        w.flag(false); // dependent_slice_segments_enabled_flag
        w.flag(false); // output_flag_present_flag
        w.u(3, 0); // num_extra_slice_header_bits
        w.flag(false); // sign_data_hiding_enabled_flag
        w.flag(false); // cabac_init_present_flag
        w.ue(0); // num_ref_idx_l0_default_active_minus1
        w.ue(0); // num_ref_idx_l1_default_active_minus1
        w.se(INIT_QP as i32 - 26); // init_qp_minus26
        w.flag(false); // constrained_intra_pred_flag
        w.flag(self.transform_skip);
        w.flag(self.cu_qp_delta);
        if self.cu_qp_delta {
            w.ue(self.diff_cu_qp_delta_depth());
        }
        w.se(0); // pps_cb_qp_offset
        w.se(0); // pps_cr_qp_offset
        w.flag(false); // pps_slice_chroma_qp_offsets_present_flag
        w.flag(false); // weighted_pred_flag
        w.flag(false); // weighted_bipred_flag
        w.flag(false); // transquant_bypass_enabled_flag
        w.flag(false); // tiles_enabled_flag
        w.flag(false); // entropy_coding_sync_enabled_flag
        w.flag(true); // pps_loop_filter_across_slices_enabled_flag
        w.flag(false); // deblocking_filter_control_present_flag
        w.flag(false); // pps_scaling_list_data_present_flag
        w.flag(false); // lists_modification_present_flag
        w.ue(0); // log2_parallel_merge_level_minus2
        w.flag(false); // slice_segment_header_extension_present_flag
        w.flag(false); // pps_extension_present_flag
        w.trailing_bits();
        w.bytes
    }

    /// The quantizer may change in every coding block, however small.
    pub fn diff_cu_qp_delta_depth(&self) -> u32 {
        self.ctb - self.min_cb
    }
}

/// One slice of a picture.
pub struct Slice<'a> {
    pub idr: bool,
    /// Its first coding tree block, in raster order.
    pub address: u32,
    pub poc: i32,
    /// The earlier pictures decoders keep, newest first, and whether this one is predicted
    /// from each: the decoder lets go of any other.
    pub kept: &'a [(i32, bool)],
    pub qp_delta: i32,
}

impl Slice<'_> {
    pub fn slice_type(&self, seq: &Sequence) -> u32 {
        match (self.idr, seq.low_delay_b) {
            (true, _) => SLICE_I,
            (false, true) => SLICE_B,
            (false, false) => SLICE_P,
        }
    }

    pub fn nal_type(&self) -> u8 {
        if self.idr { IDR_W_RADL } else { TRAIL_R }
    }

    /// Its header, as the start of a NAL unit: the driver adds what's coded.
    pub fn header(&self, seq: &Sequence) -> Vec<u8> {
        let mut w = Bits::default();
        w.flag(self.address == 0); // first_slice_segment_in_pic_flag
        if self.idr {
            w.flag(false); // no_output_of_prior_pics_flag
        }
        w.ue(0); // slice_pic_parameter_set_id
        if self.address != 0 {
            let (across, down) = seq.ctbs();
            let bits = (across * down).next_power_of_two().trailing_zeros();
            w.u(bits, self.address); // slice_segment_address
        }
        let slice_type = self.slice_type(seq);
        w.ue(slice_type);
        if !self.idr {
            w.u(POC_LSB_BITS, self.poc as u32 & ((1 << POC_LSB_BITS) - 1));
            w.flag(false); // short_term_ref_pic_set_sps_flag
            // st_ref_pic_set(0): the pictures kept, as differences from the last one.
            w.ue(self.kept.len() as u32); // num_negative_pics
            w.ue(0); // num_positive_pics
            let mut previous = self.poc;
            for &(poc, used) in self.kept {
                w.ue((previous - poc - 1) as u32); // delta_poc_s0_minus1
                w.flag(used); // used_by_curr_pic_s0_flag
                previous = poc;
            }
        }
        if seq.sao {
            w.flag(true); // slice_sao_luma_flag
            w.flag(true); // slice_sao_chroma_flag
        }
        if slice_type != SLICE_I {
            w.flag(false); // num_ref_idx_active_override_flag: one picture in each list
            if slice_type == SLICE_B {
                w.flag(false); // mvd_l1_zero_flag
            }
            w.ue(0); // five_minus_max_num_merge_cand
        }
        w.se(self.qp_delta);
        // With deblocking on, as it is unless a slice turns it off.
        w.flag(true); // slice_loop_filter_across_slices_enabled_flag
        w.byte_alignment();
        let mut out = Vec::new();
        nal(&mut out, self.nal_type(), &w.bytes);
        out
    }
}

/// Bits written most significant first.
#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    /// Bits used in the last byte; 0 when it's full (or there's none).
    used: u32,
}

impl Bits {
    fn bit(&mut self, bit: bool) {
        if self.used == 0 {
            self.bytes.push(0);
        }
        if bit {
            *self.bytes.last_mut().unwrap() |= 0x80 >> self.used;
        }
        self.used = (self.used + 1) % 8;
    }

    fn flag(&mut self, flag: bool) {
        self.bit(flag);
    }

    /// The `bits` low bits of `value`.
    fn u(&mut self, bits: u32, value: u32) {
        for i in (0..bits).rev() {
            self.bit(value >> i & 1 != 0);
        }
    }

    /// Exp-Golomb.
    fn ue(&mut self, value: u32) {
        let coded = u64::from(value) + 1;
        let bits = 64 - coded.leading_zeros();
        for _ in 1..bits {
            self.bit(false);
        }
        for i in (0..bits).rev() {
            self.bit(coded >> i & 1 != 0);
        }
    }

    /// Signed Exp-Golomb: 1, -1, 2, -2...
    fn se(&mut self, value: i32) {
        let coded = if value > 0 {
            2 * value.unsigned_abs() - 1
        } else {
            2 * value.unsigned_abs()
        };
        self.ue(coded);
    }

    /// A one, then zeros up to the next byte.
    fn byte_alignment(&mut self) {
        self.bit(true);
        while self.used != 0 {
            self.bit(false);
        }
    }

    fn trailing_bits(&mut self) {
        self.byte_alignment();
    }
}

/// Appends a NAL unit: a start code, its header, and the payload, with a 3 inserted
/// wherever it would otherwise hold something that looks like a start code.
fn nal(out: &mut Vec<u8>, nal_type: u8, payload: &[u8]) {
    out.extend_from_slice(&[0, 0, 0, 1]);
    // forbidden_zero_bit, nal_unit_type, nuh_layer_id 0, nuh_temporal_id_plus1 1.
    out.extend_from_slice(&[nal_type << 1, 1]);
    let mut zeros = 0;
    for &byte in payload {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(write: impl FnOnce(&mut Bits)) -> String {
        let mut w = Bits::default();
        write(&mut w);
        let all: String = w.bytes.iter().map(|b| format!("{b:08b}")).collect();
        let len = all.len() - if w.used == 0 { 0 } else { 8 - w.used as usize };
        all[..len].to_string()
    }

    #[test]
    fn exp_golomb() {
        assert_eq!(bits(|w| w.ue(0)), "1");
        assert_eq!(bits(|w| w.ue(1)), "010");
        assert_eq!(bits(|w| w.ue(2)), "011");
        assert_eq!(bits(|w| w.ue(7)), "0001000");
        assert_eq!(bits(|w| w.se(1)), "010");
        assert_eq!(bits(|w| w.se(-1)), "011");
        assert_eq!(bits(|w| w.se(4)), "0001000");
        assert_eq!(bits(|w| w.ue(u32::MAX)).len(), 65);
        assert_eq!(bits(|w| w.u(3, 5)), "101");
        assert_eq!(bits(|w| w.byte_alignment()), "10000000");
        assert_eq!(bits(|w| (w.u(7, 0), w.byte_alignment()).1), "00000001");
    }

    #[test]
    fn start_codes_cannot_appear() {
        let mut out = Vec::new();
        nal(&mut out, TRAIL_R, &[0, 0, 0, 0, 1, 0, 0, 4, 0, 0]);
        assert_eq!(out[6..], [0, 0, 3, 0, 0, 3, 1, 0, 0, 4, 0, 0]);
        assert_eq!(out[..6], [0, 0, 0, 1, 2, 1]);
    }
}
