// SPDX-License-Identifier: MPL-2.0

//! The slice header of H.264 (7.3.3), with its reference picture list modification
//! (7.3.3.1), prediction weight table (7.3.3.2) and decoded reference picture marking
//! (7.3.3.3).

use super::params::{Pps, Sps};
use super::stream::{BitReader, NalUnit, nal_type};
use crate::{Error, Result};

/// slice_type modulo 5 (table 7-6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceType {
    P = 0,
    B = 1,
    I = 2,
    Sp = 3,
    Si = 4,
}

/// A command of `ref_pic_list_modification()` (table 7-7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modification {
    /// modification_of_pic_nums_idc 0: abs_diff_pic_num_minus1 + 1 below the prediction.
    Subtract(u32),
    /// modification_of_pic_nums_idc 1: abs_diff_pic_num_minus1 + 1 above the prediction.
    Add(u32),
    /// modification_of_pic_nums_idc 2: long_term_pic_num.
    LongTerm(u32),
}

/// A memory management control operation (table 7-9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mmco {
    /// 1: a short-term picture, difference_of_pic_nums_minus1 + 1 below, unused.
    ForgetShortTerm { difference_of_pic_nums_minus1: u32 },
    /// 2: the long-term picture long_term_pic_num unused.
    ForgetLongTerm { long_term_pic_num: u32 },
    /// 3: a short-term picture to long-term, as long_term_frame_idx.
    ShortToLongTerm {
        difference_of_pic_nums_minus1: u32,
        long_term_frame_idx: u32,
    },
    /// 4: the long-term indices from max_long_term_frame_idx_plus1 up dropped.
    MaxLongTermFrameIdx { max_long_term_frame_idx_plus1: u32 },
    /// 5: every reference picture unused.
    ForgetAll,
    /// 6: the current picture long-term, as long_term_frame_idx.
    CurrentToLongTerm { long_term_frame_idx: u32 },
}

/// `dec_ref_pic_marking()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Marking {
    Idr {
        no_output_of_prior_pics_flag: bool,
        long_term_reference_flag: bool,
    },
    /// adaptive_ref_pic_marking_mode_flag 0.
    SlidingWindow,
    Adaptive(Vec<Mmco>),
}

/// `pred_weight_table()`, with the values 7.4.3.2 infers for what is not sent: a weight of
/// 2^denominator and an offset of 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredWeightTable {
    pub luma_log2_weight_denom: u32,
    pub chroma_log2_weight_denom: u32,
    /// Per list, per reference index: the luma weight and offset.
    pub luma: [[(i32, i32); 32]; 2],
    /// Per list, per reference index, for Cb then Cr: the weight and offset.
    pub chroma: [[[(i32, i32); 2]; 32]; 2],
}

/// A slice header: what the decoding process uses of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceHeader {
    pub first_mb_in_slice: u32,
    pub slice_type: SliceType,
    pub pic_parameter_set_id: u32,
    pub frame_num: u32,
    pub field_pic_flag: bool,
    pub bottom_field_flag: bool,
    pub idr_pic_id: u32,
    pub pic_order_cnt_lsb: u32,
    pub delta_pic_order_cnt_bottom: i32,
    pub delta_pic_order_cnt: [i32; 2],
    pub redundant_pic_cnt: u32,
    pub direct_spatial_mv_pred_flag: bool,
    pub num_ref_idx_l0_active_minus1: u32,
    pub num_ref_idx_l1_active_minus1: u32,
    /// The commands for RefPicList0 and RefPicList1: none when the list is not modified.
    pub modifications: [Vec<Modification>; 2],
    /// Sent when explicit weighted prediction is on for the slice.
    pub pred_weight_table: Option<PredWeightTable>,
    /// Sent for a reference picture (nal_ref_idc not 0).
    pub marking: Option<Marking>,
    pub cabac_init_idc: u32,
    pub slice_qp_delta: i32,
    pub disable_deblocking_filter_idc: u32,
    pub slice_alpha_c0_offset_div2: i32,
    pub slice_beta_offset_div2: i32,
    /// The bits of the NAL unit before `slice_data()`, its header byte included, emulation
    /// prevention bytes left out: VA-API's `slice_data_bit_offset`.
    pub header_bits: usize,
}

impl SliceHeader {
    /// The `pic_parameter_set_id` of a slice's RBSP: which parameter sets it is read with.
    pub fn pps_id(rbsp: &[u8]) -> Result<u32> {
        let mut r = BitReader::new(rbsp);
        r.ue()?;
        r.ue()?;
        r.ue_max(255, "pic_parameter_set_id")
    }

    /// Read the header of a slice NAL unit (type 1 or 5), from its RBSP.
    pub fn parse(nal: &NalUnit<'_>, rbsp: &[u8], sps: &Sps, pps: &Pps) -> Result<Self> {
        let idr = nal.nal_unit_type == nal_type::IDR_SLICE;
        let mut r = BitReader::new(rbsp);
        let pic_size_in_mbs = sps.width_in_mbs() * sps.frame_height_in_mbs();
        let first_mb_in_slice = r.ue_max(pic_size_in_mbs - 1, "first_mb_in_slice")?;
        let slice_type = match r.ue_max(9, "slice_type")? % 5 {
            0 => SliceType::P,
            1 => SliceType::B,
            2 => SliceType::I,
            3 => SliceType::Sp,
            _ => SliceType::Si,
        };
        // 7.4.3: an IDR picture has I or SI slices alone.
        if idr && !matches!(slice_type, SliceType::I | SliceType::Si) {
            return Err(Error::Stream(format!(
                "an IDR slice of type {slice_type:?}"
            )));
        }
        let pic_parameter_set_id = r.ue_max(255, "pic_parameter_set_id")?;
        if sps.separate_colour_plane_flag {
            r.bits(2)?;
        }
        let frame_num = r.bits(sps.log2_max_frame_num_minus4 + 4)?;
        let (mut field_pic_flag, mut bottom_field_flag) = (false, false);
        if !sps.frame_mbs_only_flag {
            field_pic_flag = r.flag()?;
            if field_pic_flag {
                bottom_field_flag = r.flag()?;
            }
        }
        let idr_pic_id = if idr {
            r.ue_max(65535, "idr_pic_id")?
        } else {
            0
        };
        let (mut pic_order_cnt_lsb, mut delta_pic_order_cnt_bottom) = (0, 0);
        let mut delta_pic_order_cnt = [0; 2];
        let bottom_present = pps.bottom_field_pic_order_in_frame_present_flag && !field_pic_flag;
        // 7.4.3: the deltas within −2^31 + 1 and 2^31 − 1.
        const DELTA: i32 = i32::MAX;
        if sps.pic_order_cnt_type == 0 {
            pic_order_cnt_lsb = r.bits(sps.log2_max_pic_order_cnt_lsb_minus4 + 4)?;
            if bottom_present {
                delta_pic_order_cnt_bottom =
                    r.se_range(-DELTA, DELTA, "delta_pic_order_cnt_bottom")?;
            }
        }
        if sps.pic_order_cnt_type == 1 && !sps.delta_pic_order_always_zero_flag {
            delta_pic_order_cnt[0] = r.se_range(-DELTA, DELTA, "delta_pic_order_cnt")?;
            if bottom_present {
                delta_pic_order_cnt[1] = r.se_range(-DELTA, DELTA, "delta_pic_order_cnt")?;
            }
        }
        let redundant_pic_cnt = if pps.redundant_pic_cnt_present_flag {
            r.ue_max(127, "redundant_pic_cnt")?
        } else {
            0
        };
        let direct_spatial_mv_pred_flag = slice_type == SliceType::B && r.flag()?;
        let mut num_ref_idx_l0_active_minus1 = pps.num_ref_idx_l0_default_active_minus1;
        let mut num_ref_idx_l1_active_minus1 = pps.num_ref_idx_l1_default_active_minus1;
        if matches!(slice_type, SliceType::P | SliceType::Sp | SliceType::B) && r.flag()? {
            // 7.4.3: up to 15 in a frame, 31 in a field.
            let max = if field_pic_flag { 31 } else { 15 };
            num_ref_idx_l0_active_minus1 = r.ue_max(max, "num_ref_idx_l0_active_minus1")?;
            if slice_type == SliceType::B {
                num_ref_idx_l1_active_minus1 = r.ue_max(max, "num_ref_idx_l1_active_minus1")?;
            }
        }
        // The defaults of the PPS (up to 31) apply to a field; a frame takes 16 at most.
        let max = if field_pic_flag { 31 } else { 15 };
        if num_ref_idx_l0_active_minus1 > max || num_ref_idx_l1_active_minus1 > max {
            return Err(Error::Stream(format!(
                "{} and {} references in a frame",
                num_ref_idx_l0_active_minus1 + 1,
                num_ref_idx_l1_active_minus1 + 1
            )));
        }
        let mut modifications = [Vec::new(), Vec::new()];
        if !matches!(slice_type, SliceType::I | SliceType::Si) {
            modifications[0] = read_modifications(&mut r, num_ref_idx_l0_active_minus1)?;
        }
        if slice_type == SliceType::B {
            modifications[1] = read_modifications(&mut r, num_ref_idx_l1_active_minus1)?;
        }
        let explicit = (pps.weighted_pred_flag
            && matches!(slice_type, SliceType::P | SliceType::Sp))
            || (pps.weighted_bipred_idc == 1 && slice_type == SliceType::B);
        let pred_weight_table = if explicit {
            Some(read_pred_weight_table(
                &mut r,
                sps.chroma_array_type() != 0,
                [
                    num_ref_idx_l0_active_minus1,
                    if slice_type == SliceType::B {
                        num_ref_idx_l1_active_minus1
                    } else {
                        0
                    },
                ],
                slice_type == SliceType::B,
            )?)
        } else {
            None
        };
        let marking = if nal.nal_ref_idc != 0 {
            Some(read_marking(&mut r, idr)?)
        } else {
            None
        };
        let cabac_init_idc = if pps.entropy_coding_mode_flag
            && !matches!(slice_type, SliceType::I | SliceType::Si)
        {
            r.ue_max(2, "cabac_init_idc")?
        } else {
            0
        };
        // 7.4.3: SliceQPY from −QpBdOffsetY to +51.
        let qp_bd_offset = 6 * sps.bit_depth_luma_minus8 as i32;
        let pic_init_qp = 26 + pps.pic_init_qp_minus26;
        let slice_qp_delta = r.se_range(
            -qp_bd_offset - pic_init_qp,
            51 - pic_init_qp,
            "slice_qp_delta",
        )?;
        if matches!(slice_type, SliceType::Sp | SliceType::Si) {
            if slice_type == SliceType::Sp {
                r.flag()?;
            }
            r.se()?;
        }
        let (mut disable_deblocking_filter_idc, mut alpha, mut beta) = (0, 0, 0);
        if pps.deblocking_filter_control_present_flag {
            disable_deblocking_filter_idc = r.ue_max(2, "disable_deblocking_filter_idc")?;
            if disable_deblocking_filter_idc != 1 {
                alpha = r.se_range(-6, 6, "slice_alpha_c0_offset_div2")?;
                beta = r.se_range(-6, 6, "slice_beta_offset_div2")?;
            }
        }
        // Slice groups are refused with the PPS: no slice_group_change_cycle.
        Ok(Self {
            first_mb_in_slice,
            slice_type,
            pic_parameter_set_id,
            frame_num,
            field_pic_flag,
            bottom_field_flag,
            idr_pic_id,
            pic_order_cnt_lsb,
            delta_pic_order_cnt_bottom,
            delta_pic_order_cnt,
            redundant_pic_cnt,
            direct_spatial_mv_pred_flag,
            num_ref_idx_l0_active_minus1,
            num_ref_idx_l1_active_minus1,
            modifications,
            pred_weight_table,
            marking,
            cabac_init_idc,
            slice_qp_delta,
            disable_deblocking_filter_idc,
            slice_alpha_c0_offset_div2: alpha,
            slice_beta_offset_div2: beta,
            header_bits: 8 + r.position(),
        })
    }

    /// The marking includes memory_management_control_operation 5.
    pub fn forgets_all(&self) -> bool {
        matches!(&self.marking, Some(Marking::Adaptive(mmcos)) if mmcos.contains(&Mmco::ForgetAll))
    }
}

/// One list's part of `ref_pic_list_modification()`. 7.4.3.1: no more commands than the list
/// has entries, the ending 3 aside.
fn read_modifications(
    r: &mut BitReader<'_>,
    num_ref_idx_active_minus1: u32,
) -> Result<Vec<Modification>> {
    let mut commands = Vec::new();
    if !r.flag()? {
        return Ok(commands);
    }
    loop {
        let command = match r.ue_max(5, "modification_of_pic_nums_idc")? {
            0 => Modification::Subtract(r.ue()?),
            1 => Modification::Add(r.ue()?),
            2 => Modification::LongTerm(r.ue()?),
            3 => return Ok(commands),
            // 4 and 5 are of MVC (annex G).
            idc => {
                return Err(Error::Stream(format!(
                    "modification_of_pic_nums_idc {idc} outside MVC"
                )));
            }
        };
        if commands.len() > num_ref_idx_active_minus1 as usize {
            return Err(Error::Stream(
                "more list modifications than references".into(),
            ));
        }
        commands.push(command);
    }
}

/// `pred_weight_table()`: `counts` are num_ref_idx_l0_active_minus1 and, for a B slice,
/// num_ref_idx_l1_active_minus1.
fn read_pred_weight_table(
    r: &mut BitReader<'_>,
    chroma: bool,
    counts: [u32; 2],
    bipredictive: bool,
) -> Result<PredWeightTable> {
    let luma_log2_weight_denom = r.ue_max(7, "luma_log2_weight_denom")?;
    let chroma_log2_weight_denom = if chroma {
        r.ue_max(7, "chroma_log2_weight_denom")?
    } else {
        0
    };
    let luma_default = (1 << luma_log2_weight_denom, 0);
    let chroma_default = (1 << chroma_log2_weight_denom, 0);
    let mut table = PredWeightTable {
        luma_log2_weight_denom,
        chroma_log2_weight_denom,
        luma: [[luma_default; 32]; 2],
        chroma: [[[chroma_default; 2]; 32]; 2],
    };
    let lists = if bipredictive { 2 } else { 1 };
    for (list, &count) in counts.iter().enumerate().take(lists) {
        for i in 0..=count as usize {
            if r.flag()? {
                table.luma[list][i] = (
                    r.se_range(-128, 127, "luma_weight")?,
                    r.se_range(-128, 127, "luma_offset")?,
                );
            }
            if chroma && r.flag()? {
                for entry in &mut table.chroma[list][i] {
                    *entry = (
                        r.se_range(-128, 127, "chroma_weight")?,
                        r.se_range(-128, 127, "chroma_offset")?,
                    );
                }
            }
        }
    }
    Ok(table)
}

/// `dec_ref_pic_marking()`.
fn read_marking(r: &mut BitReader<'_>, idr: bool) -> Result<Marking> {
    if idr {
        return Ok(Marking::Idr {
            no_output_of_prior_pics_flag: r.flag()?,
            long_term_reference_flag: r.flag()?,
        });
    }
    if !r.flag()? {
        return Ok(Marking::SlidingWindow);
    }
    let mut mmcos = Vec::new();
    loop {
        let mmco = match r.ue_max(6, "memory_management_control_operation")? {
            0 => break,
            1 => Mmco::ForgetShortTerm {
                difference_of_pic_nums_minus1: r.ue()?,
            },
            2 => Mmco::ForgetLongTerm {
                long_term_pic_num: r.ue()?,
            },
            3 => Mmco::ShortToLongTerm {
                difference_of_pic_nums_minus1: r.ue()?,
                long_term_frame_idx: r.ue()?,
            },
            4 => Mmco::MaxLongTermFrameIdx {
                max_long_term_frame_idx_plus1: r.ue()?,
            },
            5 => Mmco::ForgetAll,
            _ => Mmco::CurrentToLongTerm {
                long_term_frame_idx: r.ue()?,
            },
        };
        mmcos.push(mmco);
    }
    Ok(Marking::Adaptive(mmcos))
}
