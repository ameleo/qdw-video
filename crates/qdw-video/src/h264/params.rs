// SPDX-License-Identifier: MPL-2.0

//! The parameter sets of H.264: the sequence parameter set (7.3.2.1.1, its VUI in E.1.1) and
//! the picture parameter set (7.3.2.2), with the scaling lists each ends up with (7.4.2.1.1,
//! 7.4.2.2, table 7-2).

use super::stream::BitReader;
use crate::{Error, Result};

/// The default scaling lists (tables 7-3 and 7-4), in the order they are sent (zig-zag).
const DEFAULT_4X4_INTRA: [u8; 16] = [
    6, 13, 13, 20, 20, 20, 28, 28, 28, 28, 32, 32, 32, 37, 37, 42,
];
const DEFAULT_4X4_INTER: [u8; 16] = [
    10, 14, 14, 20, 20, 20, 24, 24, 24, 24, 27, 27, 27, 30, 30, 34,
];
const DEFAULT_8X8_INTRA: [u8; 64] = [
    6, 10, 10, 13, 11, 13, 16, 16, 16, 16, 18, 18, 18, 18, 18, 23, 23, 23, 23, 23, 23, 25, 25, 25,
    25, 25, 25, 25, 27, 27, 27, 27, 27, 27, 27, 27, 29, 29, 29, 29, 29, 29, 29, 31, 31, 31, 31, 31,
    31, 33, 33, 33, 33, 33, 36, 36, 36, 36, 38, 38, 38, 40, 40, 42,
];
const DEFAULT_8X8_INTER: [u8; 64] = [
    9, 13, 13, 15, 13, 15, 17, 17, 17, 17, 19, 19, 19, 19, 19, 21, 21, 21, 21, 21, 21, 22, 22, 22,
    22, 22, 22, 22, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 27, 27, 27, 27, 27,
    27, 28, 28, 28, 28, 28, 30, 30, 30, 30, 32, 32, 32, 33, 33, 35,
];

/// The scaling lists of a sequence or a picture, as sent (zig-zag order): six 4x4 lists and
/// six 8x8 lists (Sl_4x4_Intra_Y... and Sl_8x8_Intra_Y, Sl_8x8_Inter_Y, then the chroma ones
/// of 4:4:4), indexed as in table 7-2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalingLists {
    pub list_4x4: [[u8; 16]; 6],
    pub list_8x8: [[u8; 64]; 6],
}

impl ScalingLists {
    /// Flat_4x4_16 and Flat_8x8_16 (7-8, 7-9): what a sequence without lists uses.
    pub fn flat() -> Self {
        Self {
            list_4x4: [[16; 16]; 6],
            list_8x8: [[16; 64]; 6],
        }
    }

    /// Read `count` lists (12 for 4:4:4, 8 otherwise, 6 for a picture without the 8x8
    /// transform), each present or not; one not present follows rule A of table 7-2 when
    /// `fallback` is `None`, rule B on `fallback`'s lists otherwise.
    fn read(reader: &mut BitReader<'_>, count: usize, fallback: Option<&Self>) -> Result<Self> {
        let mut lists = Self::flat();
        for i in 0..12 {
            let present = i < count && reader.flag()?;
            if i < 6 {
                lists.list_4x4[i] = if present {
                    read_list(
                        reader,
                        if i < 3 {
                            &DEFAULT_4X4_INTRA
                        } else {
                            &DEFAULT_4X4_INTER
                        },
                    )?
                } else {
                    match (i, fallback) {
                        // Sl_4x4_Intra_Y and Sl_4x4_Inter_Y: the default list, or the
                        // sequence's.
                        (0, None) => DEFAULT_4X4_INTRA,
                        (3, None) => DEFAULT_4X4_INTER,
                        (0 | 3, Some(sequence)) => sequence.list_4x4[i],
                        // The chroma lists: the list before.
                        _ => lists.list_4x4[i - 1],
                    }
                };
            } else {
                let j = i - 6;
                lists.list_8x8[j] = if present {
                    read_list(
                        reader,
                        if j % 2 == 0 {
                            &DEFAULT_8X8_INTRA
                        } else {
                            &DEFAULT_8X8_INTER
                        },
                    )?
                } else {
                    match (j, fallback) {
                        (0, None) => DEFAULT_8X8_INTRA,
                        (1, None) => DEFAULT_8X8_INTER,
                        (0 | 1, Some(sequence)) => sequence.list_8x8[j],
                        // Cb from Y, Cr from Cb, intra and inter apart.
                        _ => lists.list_8x8[j - 2],
                    }
                };
            }
        }
        Ok(lists)
    }
}

/// `scaling_list()` (7.3.2.1.1.1) of `N` entries: its default when
/// `useDefaultScalingMatrixFlag` comes out set.
fn read_list<const N: usize>(reader: &mut BitReader<'_>, default: &[u8; N]) -> Result<[u8; N]> {
    let mut list = [0; N];
    let mut last = 8i32;
    let mut next = 8i32;
    for (j, entry) in list.iter_mut().enumerate() {
        if next != 0 {
            // 7.4.2.1.1.1: delta_scale from −128 to 127.
            let delta = reader.se_range(-128, 127, "delta_scale")?;
            next = (last + delta + 256) % 256;
            if j == 0 && next == 0 {
                return Ok(*default);
            }
        }
        *entry = if next == 0 { last } else { next } as u8;
        last = i32::from(*entry);
    }
    Ok(list)
}

/// A sequence parameter set: what the decoding process uses of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    pub profile_idc: u8,
    /// constraint_set0_flag to constraint_set5_flag, from bit 0.
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub seq_parameter_set_id: u32,
    pub chroma_format_idc: u32,
    pub separate_colour_plane_flag: bool,
    pub bit_depth_luma_minus8: u32,
    pub bit_depth_chroma_minus8: u32,
    pub qpprime_y_zero_transform_bypass_flag: bool,
    /// The lists were sent, rather than flat ones inferred: what rule B of table 7-2 depends
    /// on.
    pub seq_scaling_matrix_present_flag: bool,
    pub scaling_lists: ScalingLists,
    pub log2_max_frame_num_minus4: u32,
    pub pic_order_cnt_type: u32,
    pub log2_max_pic_order_cnt_lsb_minus4: u32,
    pub delta_pic_order_always_zero_flag: bool,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: Vec<i32>,
    pub max_num_ref_frames: u32,
    pub gaps_in_frame_num_value_allowed_flag: bool,
    pub pic_width_in_mbs_minus1: u32,
    pub pic_height_in_map_units_minus1: u32,
    pub frame_mbs_only_flag: bool,
    pub mb_adaptive_frame_field_flag: bool,
    pub direct_8x8_inference_flag: bool,
    /// frame_crop_left_offset, right, top and bottom: 0 when frame_cropping_flag is 0.
    pub frame_crop: [u32; 4],
    /// max_num_reorder_frames and max_dec_frame_buffering of the VUI, when it has them
    /// (bitstream_restriction_flag).
    pub bitstream_restriction: Option<(u32, u32)>,
}

/// The profiles whose SPS has the chroma format, depths and scaling lists (7.3.2.1.1).
const HIGH_PROFILES: [u8; 13] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

/// The side of a picture, in macroblocks, past which no size is taken: 16384 pixels.
const MAX_SIDE_MBS: u32 = crate::MAX_SIDE / 16;

impl Sps {
    /// Read the RBSP of an SPS NAL unit.
    pub fn parse(rbsp: &[u8]) -> Result<Self> {
        let mut r = BitReader::new(rbsp);
        let profile_idc = r.bits(8)? as u8;
        // constraint_set0_flag first, then two reserved bits.
        let flags = r.bits(8)?;
        let constraint_flags = (0..6).fold(0, |set, n| set | ((flags >> (7 - n) & 1) as u8) << n);
        let level_idc = r.bits(8)? as u8;
        let seq_parameter_set_id = r.ue_max(31, "seq_parameter_set_id")?;
        let mut sps = Self {
            profile_idc,
            constraint_flags,
            level_idc,
            seq_parameter_set_id,
            // 7.4.2.1.1: the values inferred when the profile does not send them.
            chroma_format_idc: 1,
            separate_colour_plane_flag: false,
            bit_depth_luma_minus8: 0,
            bit_depth_chroma_minus8: 0,
            qpprime_y_zero_transform_bypass_flag: false,
            seq_scaling_matrix_present_flag: false,
            scaling_lists: ScalingLists::flat(),
            log2_max_frame_num_minus4: 0,
            pic_order_cnt_type: 0,
            log2_max_pic_order_cnt_lsb_minus4: 0,
            delta_pic_order_always_zero_flag: false,
            offset_for_non_ref_pic: 0,
            offset_for_top_to_bottom_field: 0,
            offset_for_ref_frame: Vec::new(),
            max_num_ref_frames: 0,
            gaps_in_frame_num_value_allowed_flag: false,
            pic_width_in_mbs_minus1: 0,
            pic_height_in_map_units_minus1: 0,
            frame_mbs_only_flag: true,
            mb_adaptive_frame_field_flag: false,
            direct_8x8_inference_flag: false,
            frame_crop: [0; 4],
            bitstream_restriction: None,
        };
        if HIGH_PROFILES.contains(&profile_idc) {
            sps.chroma_format_idc = r.ue_max(3, "chroma_format_idc")?;
            if sps.chroma_format_idc == 3 {
                sps.separate_colour_plane_flag = r.flag()?;
            }
            sps.bit_depth_luma_minus8 = r.ue_max(6, "bit_depth_luma_minus8")?;
            sps.bit_depth_chroma_minus8 = r.ue_max(6, "bit_depth_chroma_minus8")?;
            sps.qpprime_y_zero_transform_bypass_flag = r.flag()?;
            sps.seq_scaling_matrix_present_flag = r.flag()?;
            if sps.seq_scaling_matrix_present_flag {
                let count = if sps.chroma_format_idc == 3 { 12 } else { 8 };
                sps.scaling_lists = ScalingLists::read(&mut r, count, None)?;
            }
        }
        sps.log2_max_frame_num_minus4 = r.ue_max(12, "log2_max_frame_num_minus4")?;
        sps.pic_order_cnt_type = r.ue_max(2, "pic_order_cnt_type")?;
        match sps.pic_order_cnt_type {
            0 => {
                sps.log2_max_pic_order_cnt_lsb_minus4 =
                    r.ue_max(12, "log2_max_pic_order_cnt_lsb_minus4")?;
            }
            1 => {
                const RANGE: i32 = i32::MAX;
                sps.delta_pic_order_always_zero_flag = r.flag()?;
                sps.offset_for_non_ref_pic = r.se_range(-RANGE, RANGE, "offset_for_non_ref_pic")?;
                sps.offset_for_top_to_bottom_field =
                    r.se_range(-RANGE, RANGE, "offset_for_top_to_bottom_field")?;
                let cycle = r.ue_max(255, "num_ref_frames_in_pic_order_cnt_cycle")?;
                for _ in 0..cycle {
                    let offset = r.se_range(-RANGE, RANGE, "offset_for_ref_frame")?;
                    sps.offset_for_ref_frame.push(offset);
                }
            }
            _ => {}
        }
        // At most MaxDpbFrames (7.4.2.1.1), itself at most 16 (A.3.1 h).
        sps.max_num_ref_frames = r.ue_max(16, "max_num_ref_frames")?;
        sps.gaps_in_frame_num_value_allowed_flag = r.flag()?;
        sps.pic_width_in_mbs_minus1 = r.ue_max(MAX_SIDE_MBS - 1, "pic_width_in_mbs_minus1")?;
        sps.pic_height_in_map_units_minus1 =
            r.ue_max(MAX_SIDE_MBS - 1, "pic_height_in_map_units_minus1")?;
        sps.frame_mbs_only_flag = r.flag()?;
        if !sps.frame_mbs_only_flag {
            sps.mb_adaptive_frame_field_flag = r.flag()?;
        }
        sps.direct_8x8_inference_flag = r.flag()?;
        if r.flag()? {
            for offset in &mut sps.frame_crop {
                *offset = r.ue()?;
            }
            sps.check_crop()?;
        }
        if r.flag()? {
            sps.bitstream_restriction = read_vui(&mut r)?;
        }
        Ok(sps)
    }

    /// Whether constraint_set`n`_flag is set.
    pub fn constraint_set(&self, n: u32) -> bool {
        self.constraint_flags >> n & 1 == 1
    }

    /// ChromaArrayType (7.4.2.1.1).
    pub fn chroma_array_type(&self) -> u32 {
        if self.separate_colour_plane_flag {
            0
        } else {
            self.chroma_format_idc
        }
    }

    /// MaxFrameNum (7-10).
    pub fn max_frame_num(&self) -> u32 {
        1 << (self.log2_max_frame_num_minus4 + 4)
    }

    /// MaxPicOrderCntLsb (7-11).
    pub fn max_pic_order_cnt_lsb(&self) -> u32 {
        1 << (self.log2_max_pic_order_cnt_lsb_minus4 + 4)
    }

    pub fn width_in_mbs(&self) -> u32 {
        self.pic_width_in_mbs_minus1 + 1
    }

    /// FrameHeightInMbs (7-18).
    pub fn frame_height_in_mbs(&self) -> u32 {
        (2 - u32::from(self.frame_mbs_only_flag)) * (self.pic_height_in_map_units_minus1 + 1)
    }

    /// The width and height of the decoded frames, in luma samples.
    pub fn coded_size(&self) -> (u32, u32) {
        (self.width_in_mbs() * 16, self.frame_height_in_mbs() * 16)
    }

    /// CropUnitX and CropUnitY (7-19 to 7-22).
    fn crop_units(&self) -> (u32, u32) {
        let frame = 2 - u32::from(self.frame_mbs_only_flag);
        match self.chroma_array_type() {
            0 => (1, frame),
            // SubWidthC and SubHeightC, table 6-1.
            1 => (2, 2 * frame),
            2 => (2, frame),
            _ => (1, frame),
        }
    }

    /// The cropping rectangle (7.4.2.1.1): left, top, width, height, in luma samples.
    pub fn visible(&self) -> (u32, u32, u32, u32) {
        let (unit_x, unit_y) = self.crop_units();
        let [left, right, top, bottom] = self.frame_crop;
        let (width, height) = self.coded_size();
        (
            unit_x * left,
            unit_y * top,
            width - unit_x * (left + right),
            height - unit_y * (top + bottom),
        )
    }

    /// 7.4.2.1.1: the cropped picture keeps at least a sample each way.
    fn check_crop(&self) -> Result<()> {
        let (unit_x, unit_y) = self.crop_units();
        let [left, right, top, bottom] = self.frame_crop.map(u64::from);
        let (width, height) = self.coded_size();
        if u64::from(unit_x) * (left + right) >= u64::from(width)
            || u64::from(unit_y) * (top + bottom) >= u64::from(height)
        {
            return Err(Error::Stream(format!(
                "a cropping of {:?} on {width}x{height}",
                self.frame_crop
            )));
        }
        Ok(())
    }

    /// The level the SPS indicates, in tenths: 9 for level 1b (A.3.1 a, A.3.2 a).
    fn level(&self) -> u8 {
        let baseline_or_main = matches!(self.profile_idc, 66 | 77 | 88);
        match self.level_idc {
            11 if baseline_or_main && self.constraint_set(3) => 9,
            level => level,
        }
    }

    /// MaxDpbFrames: Min(MaxDpbMbs / (PicWidthInMbs * FrameHeightInMbs), 16) (A.3.1 h),
    /// MaxDpbMbs of table A-1. A level the table does not have is taken as the highest.
    pub fn max_dpb_frames(&self) -> u32 {
        let max_dpb_mbs = match self.level() {
            9 | 10 => 396,
            11 => 900,
            12 | 13 | 20 => 2376,
            21 => 4752,
            22 | 30 => 8100,
            31 => 18000,
            32 => 20480,
            40 | 41 => 32768,
            42 => 34816,
            50 => 110_400,
            51 | 52 => 184_320,
            _ => 696_320,
        };
        let frame_mbs = self.width_in_mbs() * self.frame_height_in_mbs();
        (max_dpb_mbs / frame_mbs).min(16)
    }

    /// Whether the stream is of an intra profile, whose VUI values default to 0 (E.2.1).
    fn intra_only(&self) -> bool {
        matches!(self.profile_idc, 44 | 86 | 100 | 110 | 122 | 244) && self.constraint_set(3)
    }

    /// max_num_reorder_frames, or what E.2.1 infers when it is not sent; 0 for a picture order
    /// count of type 2, whose output order is the decoding order (8.2.1.3, note 3).
    pub fn max_num_reorder_frames(&self) -> u32 {
        match self.bitstream_restriction {
            _ if self.pic_order_cnt_type == 2 => 0,
            Some((reorder, _)) => reorder,
            None if self.intra_only() => 0,
            None => self.max_dpb_frames(),
        }
    }

    /// The frames the decoded picture buffer holds: Max(1, max_dec_frame_buffering) (E.2.1),
    /// max_dec_frame_buffering inferred when not sent. Never fewer than the reference frames
    /// (max_dec_frame_buffering >= max_num_ref_frames, E.2.1), nor than the reordered ones.
    pub fn dpb_size(&self) -> u32 {
        let buffering = match self.bitstream_restriction {
            Some((_, buffering)) => buffering,
            None if self.intra_only() => 0,
            None => self.max_dpb_frames(),
        };
        buffering
            .max(1)
            .max(self.max_num_ref_frames)
            .max(self.max_num_reorder_frames())
            .min(16)
    }
}

/// `vui_parameters()` (E.1.1): max_num_reorder_frames and max_dec_frame_buffering, when sent.
fn read_vui(r: &mut BitReader<'_>) -> Result<Option<(u32, u32)>> {
    const EXTENDED_SAR: u32 = 255;
    if r.flag()? && r.bits(8)? == EXTENDED_SAR {
        r.bits(16)?;
        r.bits(16)?;
    }
    if r.flag()? {
        r.flag()?;
    }
    if r.flag()? {
        r.bits(4)?;
        if r.flag()? {
            r.bits(24)?;
        }
    }
    if r.flag()? {
        r.ue()?;
        r.ue()?;
    }
    if r.flag()? {
        r.bits(32)?;
        r.bits(32)?;
        r.flag()?;
    }
    let nal_hrd = r.flag()?;
    if nal_hrd {
        read_hrd(r)?;
    }
    let vcl_hrd = r.flag()?;
    if vcl_hrd {
        read_hrd(r)?;
    }
    if nal_hrd || vcl_hrd {
        r.flag()?;
    }
    r.flag()?;
    if !r.flag()? {
        return Ok(None);
    }
    r.flag()?;
    r.ue()?;
    r.ue()?;
    r.ue()?;
    r.ue()?;
    // E.2.1: max_dec_frame_buffering bounded by MaxDpbFrames, at most 16; the reordered
    // frames by it.
    let reorder = r.ue_max(16, "max_num_reorder_frames")?;
    let buffering = r.ue_max(16, "max_dec_frame_buffering")?;
    if reorder > buffering {
        return Err(Error::Stream(format!(
            "max_num_reorder_frames of {reorder} past max_dec_frame_buffering of {buffering}"
        )));
    }
    Ok(Some((reorder, buffering)))
}

/// `hrd_parameters()` (E.1.2), skipped.
fn read_hrd(r: &mut BitReader<'_>) -> Result<()> {
    let count = r.ue_max(31, "cpb_cnt_minus1")? + 1;
    r.bits(8)?;
    for _ in 0..count {
        r.ue()?;
        r.ue()?;
        r.flag()?;
    }
    r.bits(20)?;
    Ok(())
}

/// A picture parameter set: what the decoding process uses of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pps {
    pub pic_parameter_set_id: u32,
    pub seq_parameter_set_id: u32,
    pub entropy_coding_mode_flag: bool,
    pub bottom_field_pic_order_in_frame_present_flag: bool,
    pub num_slice_groups_minus1: u32,
    pub num_ref_idx_l0_default_active_minus1: u32,
    pub num_ref_idx_l1_default_active_minus1: u32,
    pub weighted_pred_flag: bool,
    pub weighted_bipred_idc: u32,
    pub pic_init_qp_minus26: i32,
    pub pic_init_qs_minus26: i32,
    pub chroma_qp_index_offset: i32,
    pub deblocking_filter_control_present_flag: bool,
    pub constrained_intra_pred_flag: bool,
    pub redundant_pic_cnt_present_flag: bool,
    pub transform_8x8_mode_flag: bool,
    /// The picture's lists: the sequence's when the PPS sends none.
    pub scaling_lists: ScalingLists,
    pub second_chroma_qp_index_offset: i32,
}

impl Pps {
    /// `pic_parameter_set_id` and `seq_parameter_set_id` of a PPS's RBSP, which say which
    /// SPS the rest is read with.
    pub fn ids(rbsp: &[u8]) -> Result<(u32, u32)> {
        let mut r = BitReader::new(rbsp);
        Ok((
            r.ue_max(255, "pic_parameter_set_id")?,
            r.ue_max(31, "seq_parameter_set_id")?,
        ))
    }

    /// Read the RBSP of a PPS NAL unit, whose SPS is `sps`.
    pub fn parse(rbsp: &[u8], sps: &Sps) -> Result<Self> {
        let mut r = BitReader::new(rbsp);
        let pic_parameter_set_id = r.ue_max(255, "pic_parameter_set_id")?;
        let seq_parameter_set_id = r.ue_max(31, "seq_parameter_set_id")?;
        let entropy_coding_mode_flag = r.flag()?;
        let bottom_field_pic_order_in_frame_present_flag = r.flag()?;
        // A.2: at most 8 slice groups.
        let num_slice_groups_minus1 = r.ue_max(7, "num_slice_groups_minus1")?;
        if num_slice_groups_minus1 > 0 {
            // Slice groups (FMO) are of the Baseline and Extended profiles alone, and
            // VA-API has no way to pass them.
            return Err(Error::Unsupported("slice groups".into()));
        }
        let num_ref_idx_l0_default_active_minus1 =
            r.ue_max(31, "num_ref_idx_l0_default_active_minus1")?;
        let num_ref_idx_l1_default_active_minus1 =
            r.ue_max(31, "num_ref_idx_l1_default_active_minus1")?;
        let weighted_pred_flag = r.flag()?;
        let weighted_bipred_idc = r.bits(2)?;
        if weighted_bipred_idc == 3 {
            return Err(Error::Stream("weighted_bipred_idc of 3".into()));
        }
        // 7.4.2.2: from −(26 + QpBdOffsetY) to +25.
        let qp_bd_offset = 6 * sps.bit_depth_luma_minus8 as i32;
        let pic_init_qp_minus26 = r.se_range(-26 - qp_bd_offset, 25, "pic_init_qp_minus26")?;
        let pic_init_qs_minus26 = r.se_range(-26, 25, "pic_init_qs_minus26")?;
        let chroma_qp_index_offset = r.se_range(-12, 12, "chroma_qp_index_offset")?;
        let deblocking_filter_control_present_flag = r.flag()?;
        let constrained_intra_pred_flag = r.flag()?;
        let redundant_pic_cnt_present_flag = r.flag()?;
        let mut pps = Self {
            pic_parameter_set_id,
            seq_parameter_set_id,
            entropy_coding_mode_flag,
            bottom_field_pic_order_in_frame_present_flag,
            num_slice_groups_minus1,
            num_ref_idx_l0_default_active_minus1,
            num_ref_idx_l1_default_active_minus1,
            weighted_pred_flag,
            weighted_bipred_idc,
            pic_init_qp_minus26,
            pic_init_qs_minus26,
            chroma_qp_index_offset,
            deblocking_filter_control_present_flag,
            constrained_intra_pred_flag,
            redundant_pic_cnt_present_flag,
            transform_8x8_mode_flag: false,
            scaling_lists: sps.scaling_lists.clone(),
            second_chroma_qp_index_offset: chroma_qp_index_offset,
        };
        if r.more_rbsp_data() {
            pps.transform_8x8_mode_flag = r.flag()?;
            if r.flag()? {
                let per_8x8 = if sps.chroma_format_idc == 3 { 6 } else { 2 };
                let count = 6 + per_8x8 * usize::from(pps.transform_8x8_mode_flag);
                let fallback = sps
                    .seq_scaling_matrix_present_flag
                    .then_some(&sps.scaling_lists);
                pps.scaling_lists = ScalingLists::read(&mut r, count, fallback)?;
            }
            pps.second_chroma_qp_index_offset =
                r.se_range(-12, 12, "second_chroma_qp_index_offset")?;
        }
        Ok(pps)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::bits::BitWriter;

    /// The SPS of [`camera_sps_bytes`].
    pub(crate) fn camera_sps() -> Sps {
        Sps::parse(&camera_sps_bytes()).unwrap()
    }

    /// A 1920x1080 Constrained Baseline SPS at level 4, as a camera's encoder sends it:
    /// cropped from 1088 rows, with the VUI restrictions WebRTC adds.
    fn camera_sps_bytes() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.bits(66, 8);
        w.bits(0b1100_0000, 8);
        w.bits(40, 8);
        w.ue(0); // seq_parameter_set_id
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(2); // pic_order_cnt_type
        w.ue(1); // max_num_ref_frames
        w.flag(false);
        w.ue(119);
        w.ue(67);
        w.flag(true); // frame_mbs_only_flag
        w.flag(true); // direct_8x8_inference_flag
        w.flag(true); // frame_cropping_flag
        for offset in [0, 0, 0, 4] {
            w.ue(offset);
        }
        w.flag(true); // vui_parameters_present_flag
        w.flag(false);
        w.flag(false);
        w.flag(true); // video_signal_type_present_flag
        w.bits(5, 3);
        w.flag(false);
        w.flag(true);
        w.bits(0x01_01_01, 24);
        w.flag(false);
        w.flag(false);
        w.flag(false);
        w.flag(false);
        w.flag(false);
        w.flag(true); // bitstream_restriction_flag
        w.flag(true);
        for _ in 0..4 {
            w.ue(0);
        }
        w.ue(0); // max_num_reorder_frames
        w.ue(1); // max_dec_frame_buffering
        w.trailing_bits();
        w.into_bytes()
    }

    #[test]
    fn a_camera_sps_reads() {
        let sps = camera_sps();
        assert_eq!(sps.profile_idc, 66);
        assert!(sps.constraint_set(0) && sps.constraint_set(1) && !sps.constraint_set(2));
        assert_eq!(sps.coded_size(), (1920, 1088));
        assert_eq!(sps.visible(), (0, 0, 1920, 1080));
        assert_eq!(sps.bitstream_restriction, Some((0, 1)));
        assert_eq!(sps.max_num_reorder_frames(), 0);
        assert_eq!(sps.dpb_size(), 1);
        assert_eq!(sps.max_frame_num(), 16);
        // Level 4: 32768 / 8160 macroblocks.
        assert_eq!(sps.max_dpb_frames(), 4);
        assert_eq!(sps.scaling_lists, ScalingLists::flat());
    }

    #[test]
    fn inferred_buffering_is_the_levels() {
        let mut sps = camera_sps();
        sps.bitstream_restriction = None;
        // Type 2: nothing is reordered, whatever the buffer.
        assert_eq!(sps.max_num_reorder_frames(), 0);
        assert_eq!(sps.dpb_size(), 4);
        sps.pic_order_cnt_type = 0;
        assert_eq!(sps.max_num_reorder_frames(), 4);
        assert_eq!(sps.dpb_size(), 4);
        // Level 1b, as level_idc 11 with constraint_set3_flag says in Baseline.
        sps.level_idc = 11;
        sps.constraint_flags |= 1 << 3;
        sps.pic_width_in_mbs_minus1 = 10;
        sps.pic_height_in_map_units_minus1 = 8;
        assert_eq!(sps.max_dpb_frames(), 4);
        sps.constraint_flags &= !(1 << 3);
        assert_eq!(sps.max_dpb_frames(), 9);
    }

    #[test]
    fn truncated_sps_is_refused() {
        let sps = camera_sps_bytes();
        for end in 0..sps.len() - 3 {
            assert!(Sps::parse(&sps[..end]).is_err(), "{end} bytes");
        }
    }

    fn write_list(w: &mut BitWriter, list: &[u8]) {
        let mut last = 8i32;
        for &entry in list {
            let delta = (i32::from(entry) - last + 128).rem_euclid(256) - 128;
            w.se(delta);
            last = i32::from(entry);
        }
    }

    /// Rules A and B of table 7-2, and a list sent as "use the default".
    #[test]
    fn scaling_lists_fall_back() {
        let mut w = BitWriter::new();
        let custom: [u8; 16] = std::array::from_fn(|k| 20 + k as u8);
        // Sl_4x4_Intra_Y sent; Inter_Y sent as the default (delta to 0 at once); the rest not.
        w.flag(true);
        write_list(&mut w, &custom);
        w.flag(false);
        w.flag(false);
        w.flag(true);
        w.se(-8);
        for _ in 4..8 {
            w.flag(false);
        }
        w.trailing_bits();
        let bytes = w.into_bytes();
        let mut r = BitReader::new(&bytes);
        let sequence = ScalingLists::read(&mut r, 8, None).unwrap();
        assert_eq!(sequence.list_4x4[0], custom);
        assert_eq!(sequence.list_4x4[1], custom);
        assert_eq!(sequence.list_4x4[2], custom);
        assert_eq!(sequence.list_4x4[3], DEFAULT_4X4_INTER);
        assert_eq!(sequence.list_4x4[5], DEFAULT_4X4_INTER);
        assert_eq!(sequence.list_8x8[0], DEFAULT_8X8_INTRA);
        assert_eq!(sequence.list_8x8[1], DEFAULT_8X8_INTER);
        assert_eq!(sequence.list_8x8[4], DEFAULT_8X8_INTRA);

        // A picture's lists, none sent: rule B takes the sequence's.
        let bytes = [0x00, 0x80];
        let mut r = BitReader::new(&bytes);
        let picture = ScalingLists::read(&mut r, 8, Some(&sequence)).unwrap();
        assert_eq!(picture, sequence);
    }
}
