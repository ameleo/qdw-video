// SPDX-License-Identifier: MPL-2.0

//! The decoding process of H.264 that is not the GPU's: the picture order count (8.2.1), the
//! reference picture lists (8.2.4), the marking of reference pictures (8.2.5) and the
//! decoded picture buffer, which says when each picture is output (C.4).
//!
//! Frames alone: a coded field is refused before it gets here. Each picture is the
//! application's `T` (a surface, say), which the buffer holds for as long as the picture is
//! a reference or waits to be output.
//!
//! The output order is that of C.4, with one more rule, as decoders for real time have: a
//! picture is output as soon as more pictures wait than `max_num_reorder_frames` (E.2.1) lets
//! come before it in output order. A stream that says no picture is reordered has each one
//! output as it is decoded, instead of when the buffer fills.

use super::params::Sps;
use super::slice::{Marking, Mmco, Modification, SliceHeader, SliceType};
use crate::{Error, Result};

/// How a picture is marked (8.2.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reference {
    Unused,
    ShortTerm,
    /// With its LongTermFrameIdx.
    LongTerm(u32),
}

/// A frame in the decoded picture buffer.
#[derive(Debug, Clone)]
pub struct Frame<T> {
    /// None for a "non-existing" frame, which the decoding process for gaps in frame_num
    /// infers (8.2.5.2).
    pub picture: Option<T>,
    /// FrameNum: the frame_num of its slices, 0 after a memory_management_control_operation 5.
    pub frame_num: u32,
    pub top_field_order_cnt: i32,
    pub bottom_field_order_cnt: i32,
    pub reference: Reference,
    pub needed_for_output: bool,
}

impl<T> Frame<T> {
    /// PicOrderCnt() of a frame (8-1).
    pub fn pic_order_cnt(&self) -> i32 {
        self.top_field_order_cnt.min(self.bottom_field_order_cnt)
    }

    fn short_term(&self) -> bool {
        self.reference == Reference::ShortTerm
    }

    fn long_term_frame_idx(&self) -> Option<u32> {
        match self.reference {
            Reference::LongTerm(index) => Some(index),
            _ => None,
        }
    }
}

/// The picture being decoded, once its first slice is in.
#[derive(Debug, Clone)]
pub struct Current {
    pub frame_num: u32,
    pub idr: bool,
    pub nal_ref_idc: u8,
    pub top_field_order_cnt: i32,
    pub bottom_field_order_cnt: i32,
    /// FrameNumOffset (8-6, 8-11), for the next picture's count.
    frame_num_offset: i64,
    /// PicOrderCntMsb (8-3), for the next picture's count.
    pic_order_cnt_msb: i64,
    pic_order_cnt_lsb: u32,
}

impl Current {
    pub fn pic_order_cnt(&self) -> i32 {
        self.top_field_order_cnt.min(self.bottom_field_order_cnt)
    }
}

/// What the picture order count of the next picture is derived from (8.2.1).
#[derive(Debug, Clone, Default)]
struct OrderState {
    /// prevPicOrderCntMsb and prevPicOrderCntLsb, from the previous reference picture
    /// (8.2.1.1).
    prev_msb: i64,
    prev_lsb: i64,
    /// prevFrameNumOffset and prevFrameNum, from the previous picture (8.2.1.2, 8.2.1.3).
    prev_frame_num_offset: i64,
    prev_frame_num: u32,
}

/// The decoded picture buffer, and the state the decoding process keeps from one picture to
/// the next.
#[derive(Debug)]
pub struct Dpb<T> {
    frames: Vec<Frame<T>>,
    /// The frame buffers: Max(1, max_dec_frame_buffering).
    size: usize,
    /// max_num_reorder_frames.
    reorder: usize,
    /// MaxLongTermFrameIdx: None for "no long-term frame indices".
    max_long_term_frame_idx: Option<u32>,
    order: OrderState,
    /// PrevRefFrameNum (7.4.3).
    prev_ref_frame_num: u32,
}

impl<T: Clone> Default for Dpb<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Clone> Dpb<T> {
    pub fn new() -> Self {
        Self {
            frames: Vec::new(),
            size: 1,
            reorder: 0,
            max_long_term_frame_idx: None,
            order: OrderState::default(),
            prev_ref_frame_num: 0,
        }
    }

    /// Take the sizes of the sequence that an IDR picture activates.
    pub fn configure(&mut self, sps: &Sps) {
        self.size = sps.dpb_size() as usize;
        self.reorder = sps.max_num_reorder_frames() as usize;
    }

    /// Forget every picture, output or not: after an error, or before a sequence whose
    /// pictures are of another size.
    pub fn clear(&mut self) {
        self.frames.clear();
        self.max_long_term_frame_idx = None;
    }

    /// The pictures the buffer holds: those the application may not reuse yet.
    pub fn pictures(&self) -> impl Iterator<Item = &T> {
        self.frames
            .iter()
            .filter_map(|frame| frame.picture.as_ref())
    }

    /// The frames marked "used for reference", "non-existing" ones aside: VA-API's
    /// `ReferenceFrames`.
    pub fn references(&self) -> impl Iterator<Item = &Frame<T>> {
        self.frames
            .iter()
            .filter(|frame| frame.reference != Reference::Unused && frame.picture.is_some())
    }

    /// Begin a picture with its first slice: infer the frames a gap in frame_num leaves out
    /// (8.2.5.2, which C.4.2 may have output pictures for, returned), then derive the
    /// picture order count (8.2.1).
    pub fn start(
        &mut self,
        sps: &Sps,
        header: &SliceHeader,
        nal_ref_idc: u8,
        idr: bool,
    ) -> Result<(Current, Vec<T>)> {
        let mut output = Vec::new();
        let max_frame_num = sps.max_frame_num();
        if idr {
            self.prev_ref_frame_num = 0;
            self.order = OrderState::default();
        } else if header.frame_num != self.prev_ref_frame_num
            && header.frame_num != (self.prev_ref_frame_num + 1) % max_frame_num
        {
            if !sps.gaps_in_frame_num_value_allowed_flag {
                // 7.4.3, note 2 of 8.2.5.2: "an unintentional loss of pictures".
                return Err(Error::Stream(format!(
                    "frame_num {} after {}: a picture is missing",
                    header.frame_num, self.prev_ref_frame_num
                )));
            }
            self.fill_gap(sps, header.frame_num, &mut output)?;
        }
        let current = self.order_count(sps, header, nal_ref_idc, idr)?;
        Ok((current, output))
    }

    /// The decoding process for gaps in frame_num (8.2.5.2), with the storage of C.4.2.
    ///
    /// A gap may leave out up to MaxFrameNum - 2 frames, 65534, for a slice of a few bytes.
    /// Only the first and the last max_num_ref_frames of them are gone through: the first
    /// slide out every short-term frame before the gap, and the last every other inferred
    /// frame. Those between change nothing that lasts; a picture order count of theirs past 32
    /// bits, which no valid stream has, goes unseen.
    fn fill_gap(&mut self, sps: &Sps, frame_num: u32, output: &mut Vec<T>) -> Result<()> {
        let max_frame_num = sps.max_frame_num();
        let first = (self.prev_ref_frame_num + 1) % max_frame_num;
        let missing = (frame_num + max_frame_num - first) % max_frame_num;
        let window = sps.max_num_ref_frames.max(1);
        let head = missing.min(window);
        let tail = missing.saturating_sub(window).max(head);
        for n in (0..head).chain(tail..missing) {
            self.infer_frame(sps, (first + n) % max_frame_num, output)?;
        }
        Ok(())
    }

    /// Infer the "non-existing" frame numbered `unused` (8.2.5.2).
    fn infer_frame(&mut self, sps: &Sps, unused: u32, output: &mut Vec<T>) -> Result<()> {
        // The count as for a reference frame with zero deltas.
        let header = SliceHeader {
            frame_num: unused,
            ..gap_header()
        };
        let inferred = self.order_count(sps, &header, 1, false)?;
        self.sliding_window(sps, unused)?;
        self.remove_unneeded();
        while self.frames.len() >= self.size {
            self.bump(output)?;
        }
        self.frames.push(Frame {
            picture: None,
            frame_num: unused,
            top_field_order_cnt: inferred.top_field_order_cnt,
            bottom_field_order_cnt: inferred.bottom_field_order_cnt,
            reference: Reference::ShortTerm,
            needed_for_output: false,
        });
        self.prev_ref_frame_num = unused;
        self.order.prev_frame_num = unused;
        self.order.prev_frame_num_offset = inferred.frame_num_offset;
        Ok(())
    }

    /// TopFieldOrderCnt and BottomFieldOrderCnt of a frame (8.2.1.1 to 8.2.1.3).
    fn order_count(
        &self,
        sps: &Sps,
        header: &SliceHeader,
        nal_ref_idc: u8,
        idr: bool,
    ) -> Result<Current> {
        let max_frame_num = i64::from(sps.max_frame_num());
        let frame_num = i64::from(header.frame_num);
        let state = &self.order;
        // FrameNumOffset (8-6, 8-11): 0 for an IDR picture.
        let frame_num_offset = if idr {
            0
        } else if i64::from(state.prev_frame_num) > frame_num {
            state.prev_frame_num_offset + max_frame_num
        } else {
            state.prev_frame_num_offset
        };
        let (top, bottom, msb) = match sps.pic_order_cnt_type {
            0 => {
                let max_lsb = i64::from(sps.max_pic_order_cnt_lsb());
                let lsb = i64::from(header.pic_order_cnt_lsb);
                let (prev_msb, prev_lsb) = (state.prev_msb, state.prev_lsb);
                // 8-3.
                let msb = if lsb < prev_lsb && prev_lsb - lsb >= max_lsb / 2 {
                    prev_msb + max_lsb
                } else if lsb > prev_lsb && lsb - prev_lsb > max_lsb / 2 {
                    prev_msb - max_lsb
                } else {
                    prev_msb
                };
                let top = msb + lsb;
                (top, top + i64::from(header.delta_pic_order_cnt_bottom), msb)
            }
            1 => {
                let cycle = &sps.offset_for_ref_frame;
                // 8-7.
                let mut abs_frame_num = if cycle.is_empty() {
                    0
                } else {
                    frame_num_offset + frame_num
                };
                if nal_ref_idc == 0 && abs_frame_num > 0 {
                    abs_frame_num -= 1;
                }
                // 8-8, 8-9.
                let mut expected = 0i64;
                if abs_frame_num > 0 {
                    let length = cycle.len() as i64;
                    let delta_per_cycle: i64 = cycle.iter().map(|&o| i64::from(o)).sum();
                    let cycle_count = (abs_frame_num - 1) / length;
                    let in_cycle = ((abs_frame_num - 1) % length) as usize;
                    // Saturated rather than wrapped: a count past 32 bits is refused below.
                    expected = cycle_count.saturating_mul(delta_per_cycle).saturating_add(
                        cycle[..=in_cycle]
                            .iter()
                            .map(|&o| i64::from(o))
                            .sum::<i64>(),
                    );
                }
                if nal_ref_idc == 0 {
                    expected = expected.saturating_add(i64::from(sps.offset_for_non_ref_pic));
                }
                // 8-10.
                let top = expected.saturating_add(i64::from(header.delta_pic_order_cnt[0]));
                let bottom = top
                    .saturating_add(i64::from(sps.offset_for_top_to_bottom_field))
                    .saturating_add(i64::from(header.delta_pic_order_cnt[1]));
                (top, bottom, 0)
            }
            _ => {
                // 8-12, 8-13.
                let count = if idr {
                    0
                } else if nal_ref_idc == 0 {
                    2 * (frame_num_offset + frame_num) - 1
                } else {
                    2 * (frame_num_offset + frame_num)
                };
                (count, count, 0)
            }
        };
        // 8.2.1: every count within 32 bits.
        let fits = |value: i64| i32::try_from(value).ok();
        let (Some(top), Some(bottom)) = (fits(top), fits(bottom)) else {
            return Err(Error::Stream("a picture order count past 32 bits".into()));
        };
        if fits(frame_num_offset).is_none() || fits(msb).is_none() {
            return Err(Error::Stream("a picture order count past 32 bits".into()));
        }
        Ok(Current {
            frame_num: header.frame_num,
            idr,
            nal_ref_idc,
            top_field_order_cnt: top,
            bottom_field_order_cnt: bottom,
            frame_num_offset,
            pic_order_cnt_msb: msb,
            pic_order_cnt_lsb: header.pic_order_cnt_lsb,
        })
    }

    /// FrameNumWrap of a short-term frame (8-27), which is its PicNum in a frame (8-28).
    fn pic_num(frame: &Frame<T>, current_frame_num: u32, max_frame_num: u32) -> i64 {
        let frame_num = i64::from(frame.frame_num);
        if frame.frame_num > current_frame_num {
            frame_num - i64::from(max_frame_num)
        } else {
            frame_num
        }
    }

    /// RefPicList0 and RefPicList1 of a slice (8.2.4): `num_ref_idx_lX_active_minus1 + 1`
    /// entries each (none for a list the slice does not use), None for "no reference
    /// picture".
    pub fn reference_lists(
        &self,
        sps: &Sps,
        header: &SliceHeader,
        current: &Current,
    ) -> Result<[Vec<Option<&Frame<T>>>; 2]> {
        let lists = match header.slice_type {
            SliceType::I | SliceType::Si => return Ok([Vec::new(), Vec::new()]),
            SliceType::P | SliceType::Sp => [self.initial_p_list(sps, current), Vec::new()],
            SliceType::B => self.initial_b_lists(sps, current),
        };
        let counts = [
            header.num_ref_idx_l0_active_minus1 as usize + 1,
            if header.slice_type == SliceType::B {
                header.num_ref_idx_l1_active_minus1 as usize + 1
            } else {
                0
            },
        ];
        let mut result = [Vec::new(), Vec::new()];
        for (x, mut list) in lists.into_iter().enumerate() {
            // 8.2.4.2: cut to the active entries, or completed with "no reference picture".
            list.resize(counts[x], None);
            self.modify(sps, current, &header.modifications[x], &mut list)?;
            result[x] = list;
        }
        Ok(result)
    }

    /// 8.2.4.2.1: the short-term frames from the highest PicNum, then the long-term ones
    /// from the lowest LongTermPicNum.
    fn initial_p_list(&self, sps: &Sps, current: &Current) -> Vec<Option<&Frame<T>>> {
        let max_frame_num = sps.max_frame_num();
        let mut short: Vec<&Frame<T>> = self.frames.iter().filter(|f| f.short_term()).collect();
        short
            .sort_by_key(|f| std::cmp::Reverse(Self::pic_num(f, current.frame_num, max_frame_num)));
        short
            .into_iter()
            .chain(self.long_terms())
            .map(Some)
            .collect()
    }

    /// The long-term frames from the lowest LongTermPicNum, which is LongTermFrameIdx in a
    /// frame (8-29).
    fn long_terms(&self) -> Vec<&Frame<T>> {
        let mut long: Vec<&Frame<T>> = self
            .frames
            .iter()
            .filter(|f| f.long_term_frame_idx().is_some())
            .collect();
        long.sort_by_key(|f| f.long_term_frame_idx());
        long
    }

    /// 8.2.4.2.3: the short-term frames by output order around the current picture, then
    /// the long-term ones.
    fn initial_b_lists(&self, sps: &Sps, current: &Current) -> [Vec<Option<&Frame<T>>>; 2] {
        let poc = current.pic_order_cnt();
        // A "non-existing" frame has no count of its own with pic_order_cnt_type 0.
        let short = self
            .frames
            .iter()
            .filter(|f| f.short_term() && (sps.pic_order_cnt_type != 0 || f.picture.is_some()));
        let (mut before, mut after): (Vec<&Frame<T>>, Vec<&Frame<T>>) =
            short.partition(|f| f.pic_order_cnt() < poc);
        before.sort_by_key(|f| std::cmp::Reverse(f.pic_order_cnt()));
        after.sort_by_key(|f| f.pic_order_cnt());
        let long = self.long_terms();
        let list0: Vec<_> = before
            .iter()
            .chain(&after)
            .chain(&long)
            .map(|&f| Some(f))
            .collect();
        let mut list1: Vec<_> = after
            .iter()
            .chain(&before)
            .chain(&long)
            .map(|&f| Some(f))
            .collect();
        let same = list1.len() > 1
            && list0
                .iter()
                .zip(&list1)
                .all(|(a, b)| std::ptr::eq(a.unwrap(), b.unwrap()));
        if same {
            list1.swap(0, 1);
        }
        [list0, list1]
    }

    /// The modification process for reference picture lists (8.2.4.3).
    fn modify<'a>(
        &'a self,
        sps: &Sps,
        current: &Current,
        commands: &[Modification],
        list: &mut Vec<Option<&'a Frame<T>>>,
    ) -> Result<()> {
        let max_frame_num = sps.max_frame_num();
        let max_pic_num = i64::from(max_frame_num);
        let curr_pic_num = i64::from(current.frame_num);
        let length = list.len();
        let mut pred = curr_pic_num;
        // refIdxLX: where the next picture goes.
        for (index, command) in commands.iter().enumerate() {
            // The picture to place: a short-term one by PicNum, or a long-term one by
            // LongTermPicNum.
            let target = match *command {
                Modification::Subtract(diff) | Modification::Add(diff) => {
                    let diff = i64::from(diff) + 1;
                    // 7.4.3.1: abs_diff_pic_num_minus1 from 0 to MaxPicNum − 1.
                    if diff > max_pic_num {
                        return Err(Error::Stream("abs_diff_pic_num_minus1 too large".into()));
                    }
                    // 8-34, 8-35.
                    let no_wrap = if matches!(command, Modification::Subtract(_)) {
                        let value = pred - diff;
                        if value < 0 {
                            value + max_pic_num
                        } else {
                            value
                        }
                    } else {
                        let value = pred + diff;
                        if value >= max_pic_num {
                            value - max_pic_num
                        } else {
                            value
                        }
                    };
                    pred = no_wrap;
                    // 8-36.
                    Ok(if no_wrap > curr_pic_num {
                        no_wrap - max_pic_num
                    } else {
                        no_wrap
                    })
                }
                Modification::LongTerm(long_term_pic_num) => Err(long_term_pic_num),
            };
            // PicNumF and LongTermPicNumF equal to the target.
            let is = |f: &Frame<T>| match target {
                Ok(pic_num) => {
                    f.short_term() && Self::pic_num(f, current.frame_num, max_frame_num) == pic_num
                }
                Err(long_term_pic_num) => f.long_term_frame_idx() == Some(long_term_pic_num),
            };
            // A "non-existing" frame may not be listed (8.2.5.2 c).
            let picture = self
                .frames
                .iter()
                .find(|f| is(f) && f.picture.is_some())
                .ok_or_else(|| Error::Stream(format!("no reference picture {target:?} to list")))?;
            // 8-37, 8-38: the list one entry longer while it is rearranged; the picture is
            // in it once at most after `index`, so the shift leaves `length` entries at least.
            list.insert(index, Some(picture));
            let mut kept = index + 1;
            for c in index + 1..list.len() {
                let entry = list[c];
                if !entry.is_some_and(is) {
                    list[kept] = entry;
                    kept += 1;
                }
            }
            list.truncate(length);
        }
        Ok(())
    }

    /// The sliding window (8.2.5.3), before a frame numbered `frame_num` is marked: the
    /// short-term frame with the lowest FrameNumWrap made unused when the reference frames
    /// are as many as max_num_ref_frames.
    fn sliding_window(&mut self, sps: &Sps, frame_num: u32) -> Result<()> {
        let max = sps.max_num_ref_frames.max(1) as usize;
        let max_frame_num = sps.max_frame_num();
        loop {
            let references = self
                .frames
                .iter()
                .filter(|f| f.reference != Reference::Unused)
                .count();
            if references < max {
                return Ok(());
            }
            let oldest = self
                .frames
                .iter_mut()
                .filter(|f| f.short_term())
                .min_by_key(|f| Self::pic_num(f, frame_num, max_frame_num))
                .ok_or_else(|| {
                    Error::Stream("every reference frame is long-term, none to slide out".into())
                })?;
            oldest.reference = Reference::Unused;
        }
    }

    /// The adaptive marking (8.2.5.4): whether it marked the current picture long-term.
    fn adaptive(&mut self, sps: &Sps, current: &Current, mmcos: &[Mmco]) -> Result<Option<u32>> {
        let max_frame_num = sps.max_frame_num();
        let curr_pic_num = i64::from(current.frame_num);
        let mut current_long_term = None;
        // picNumX (8-39), and the short-term frame it names.
        let short_term = |frames: &mut Vec<Frame<T>>, diff: u32| {
            let pic_num_x = curr_pic_num - (i64::from(diff) + 1);
            frames
                .iter()
                .position(|f| {
                    f.short_term()
                        && Self::pic_num(f, current.frame_num, max_frame_num) == pic_num_x
                })
                .ok_or_else(|| Error::Stream(format!("no short-term picture {pic_num_x} to mark")))
        };
        for &mmco in mmcos {
            match mmco {
                Mmco::ForgetShortTerm {
                    difference_of_pic_nums_minus1,
                } => {
                    let at = short_term(&mut self.frames, difference_of_pic_nums_minus1)?;
                    self.frames[at].reference = Reference::Unused;
                }
                Mmco::ForgetLongTerm { long_term_pic_num } => {
                    let frame = self
                        .frames
                        .iter_mut()
                        .find(|f| f.long_term_frame_idx() == Some(long_term_pic_num))
                        .ok_or_else(|| {
                            Error::Stream(format!("no long-term picture {long_term_pic_num}"))
                        })?;
                    frame.reference = Reference::Unused;
                }
                Mmco::ShortToLongTerm {
                    difference_of_pic_nums_minus1,
                    long_term_frame_idx,
                } => {
                    self.check_long_term_index(long_term_frame_idx)?;
                    let at = short_term(&mut self.frames, difference_of_pic_nums_minus1)?;
                    if self.frames[at].picture.is_none() {
                        return Err(Error::Stream(
                            "a \"non-existing\" frame made long-term".into(),
                        ));
                    }
                    self.forget_long_term(long_term_frame_idx);
                    self.frames[at].reference = Reference::LongTerm(long_term_frame_idx);
                }
                Mmco::MaxLongTermFrameIdx {
                    max_long_term_frame_idx_plus1,
                } => {
                    for frame in &mut self.frames {
                        if frame
                            .long_term_frame_idx()
                            .is_some_and(|index| index >= max_long_term_frame_idx_plus1)
                        {
                            frame.reference = Reference::Unused;
                        }
                    }
                    self.max_long_term_frame_idx = max_long_term_frame_idx_plus1.checked_sub(1);
                }
                Mmco::ForgetAll => {
                    for frame in &mut self.frames {
                        frame.reference = Reference::Unused;
                    }
                    self.max_long_term_frame_idx = None;
                    // A long-term index given before is lost with the others.
                    current_long_term = None;
                }
                Mmco::CurrentToLongTerm {
                    long_term_frame_idx,
                } => {
                    self.check_long_term_index(long_term_frame_idx)?;
                    self.forget_long_term(long_term_frame_idx);
                    current_long_term = Some(long_term_frame_idx);
                }
            }
        }
        Ok(current_long_term)
    }

    /// 7.4.3.3: a long_term_frame_idx at most MaxLongTermFrameIdx.
    fn check_long_term_index(&self, index: u32) -> Result<()> {
        match self.max_long_term_frame_idx {
            Some(max) if index <= max => Ok(()),
            _ => Err(Error::Stream(format!(
                "long_term_frame_idx {index} past MaxLongTermFrameIdx"
            ))),
        }
    }

    /// The frame that has LongTermFrameIdx `index` marked unused (8.2.5.4.3, 8.2.5.4.6).
    fn forget_long_term(&mut self, index: u32) {
        for frame in &mut self.frames {
            if frame.long_term_frame_idx() == Some(index) {
                frame.reference = Reference::Unused;
            }
        }
    }

    /// Empty the frame buffers of the frames neither waiting for output nor references.
    fn remove_unneeded(&mut self) {
        self.frames
            .retain(|f| f.needed_for_output || f.reference != Reference::Unused);
    }

    /// The "bumping" process (C.4.5.3): output the waiting frame first in output order, and
    /// empty its buffer when it is not a reference.
    fn bump(&mut self, output: &mut Vec<T>) -> Result<()> {
        let at = self
            .frames
            .iter()
            .enumerate()
            .filter(|(_, f)| f.needed_for_output)
            .min_by_key(|(_, f)| f.pic_order_cnt())
            .map(|(at, _)| at)
            .ok_or_else(|| {
                Error::Stream("the decoded picture buffer is full of references".into())
            })?;
        let frame = &mut self.frames[at];
        frame.needed_for_output = false;
        if let Some(picture) = &frame.picture {
            output.push(picture.clone());
        }
        if frame.reference == Reference::Unused {
            self.frames.remove(at);
        }
        Ok(())
    }

    /// End a picture once its slices are decoded into `picture`: mark it (8.2.5), then store
    /// it in the buffer or output it (C.4.4, C.4.5). Returns the pictures to output, in
    /// order; `picture` may be one of them.
    pub fn finish(
        &mut self,
        sps: &Sps,
        header: &SliceHeader,
        mut current: Current,
        picture: T,
    ) -> Result<Vec<T>> {
        let mut output = Vec::new();
        let mut reference = Reference::Unused;
        let mut forgets_all = false;
        match &header.marking {
            Some(Marking::Idr {
                no_output_of_prior_pics_flag,
                long_term_reference_flag,
            }) => {
                // C.4.4, 8.2.5.1.
                for frame in &mut self.frames {
                    frame.reference = Reference::Unused;
                }
                if *no_output_of_prior_pics_flag {
                    self.frames.clear();
                } else {
                    self.remove_unneeded();
                    while !self.frames.is_empty() {
                        self.bump(&mut output)?;
                    }
                }
                if *long_term_reference_flag {
                    reference = Reference::LongTerm(0);
                    self.max_long_term_frame_idx = Some(0);
                } else {
                    reference = Reference::ShortTerm;
                    self.max_long_term_frame_idx = None;
                }
            }
            Some(Marking::SlidingWindow) => {
                self.sliding_window(sps, current.frame_num)?;
                reference = Reference::ShortTerm;
            }
            Some(Marking::Adaptive(mmcos)) => {
                forgets_all = mmcos.contains(&Mmco::ForgetAll);
                reference = match self.adaptive(sps, &current, mmcos)? {
                    Some(index) => Reference::LongTerm(index),
                    None => Reference::ShortTerm,
                };
            }
            None if current.idr => {
                return Err(Error::Stream(
                    "an IDR picture that is not a reference".into(),
                ));
            }
            None => {}
        }
        if !current.idr {
            self.remove_unneeded();
        }
        if forgets_all {
            // C.4.4: the pictures before are output first.
            while !self.frames.is_empty() {
                self.bump(&mut output)?;
            }
            // 8.2.1: the counts start again from this picture; 7.4.3: its frame_num is 0.
            let poc = i64::from(current.pic_order_cnt());
            let rebase = |count: i32| {
                i32::try_from(i64::from(count) - poc)
                    .map_err(|_| Error::Stream("a picture order count past 32 bits".into()))
            };
            current.top_field_order_cnt = rebase(current.top_field_order_cnt)?;
            current.bottom_field_order_cnt = rebase(current.bottom_field_order_cnt)?;
            current.frame_num = 0;
        }

        // The state the next picture's count and frame_num are derived from.
        if current.nal_ref_idc != 0 {
            self.prev_ref_frame_num = current.frame_num;
            if forgets_all {
                // 8.2.1.1: the previous reference picture had an operation 5.
                self.order.prev_msb = 0;
                self.order.prev_lsb = i64::from(current.top_field_order_cnt);
            } else {
                self.order.prev_msb = current.pic_order_cnt_msb;
                self.order.prev_lsb = i64::from(current.pic_order_cnt_lsb);
            }
        }
        self.order.prev_frame_num = current.frame_num;
        self.order.prev_frame_num_offset = if forgets_all {
            0
        } else {
            current.frame_num_offset
        };

        let frame = Frame {
            picture: Some(picture),
            frame_num: current.frame_num,
            top_field_order_cnt: current.top_field_order_cnt,
            bottom_field_order_cnt: current.bottom_field_order_cnt,
            reference,
            needed_for_output: true,
        };
        if reference != Reference::Unused {
            // C.4.5.1.
            while self.frames.len() >= self.size {
                self.bump(&mut output)?;
            }
            self.frames.push(frame);
        } else {
            // C.4.5.2: output at once when it comes first and there is no room.
            loop {
                if self.frames.len() < self.size {
                    self.frames.push(frame);
                    break;
                }
                let first = self
                    .frames
                    .iter()
                    .filter(|f| f.needed_for_output)
                    .all(|f| frame.pic_order_cnt() < f.pic_order_cnt());
                if first {
                    output.extend(frame.picture);
                    break;
                }
                self.bump(&mut output)?;
            }
        }
        // No more pictures wait than may be reordered (E.2.1).
        while self.frames.iter().filter(|f| f.needed_for_output).count() > self.reorder {
            self.bump(&mut output)?;
        }
        Ok(output)
    }

    /// Output every waiting picture: at the end of the stream.
    pub fn flush(&mut self) -> Vec<T> {
        let mut output = Vec::new();
        while self.frames.iter().any(|f| f.needed_for_output) {
            // Never fails: a frame waits.
            let _ = self.bump(&mut output);
        }
        self.remove_unneeded();
        output
    }
}

/// The header 8.2.5.2 infers for a "non-existing" frame: a P frame with zero deltas.
fn gap_header() -> SliceHeader {
    SliceHeader {
        first_mb_in_slice: 0,
        slice_type: SliceType::P,
        pic_parameter_set_id: 0,
        frame_num: 0,
        field_pic_flag: false,
        bottom_field_flag: false,
        idr_pic_id: 0,
        pic_order_cnt_lsb: 0,
        delta_pic_order_cnt_bottom: 0,
        delta_pic_order_cnt: [0; 2],
        redundant_pic_cnt: 0,
        direct_spatial_mv_pred_flag: false,
        num_ref_idx_l0_active_minus1: 0,
        num_ref_idx_l1_active_minus1: 0,
        modifications: [Vec::new(), Vec::new()],
        pred_weight_table: None,
        marking: Some(Marking::SlidingWindow),
        cabac_init_idc: 0,
        slice_qp_delta: 0,
        disable_deblocking_filter_idc: 0,
        slice_alpha_c0_offset_div2: 0,
        slice_beta_offset_div2: 0,
        header_bits: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sps(poc_type: u32, max_num_ref_frames: u32, reorder: u32) -> Sps {
        let mut sps = super::super::params::tests::camera_sps();
        sps.pic_order_cnt_type = poc_type;
        sps.log2_max_pic_order_cnt_lsb_minus4 = 4;
        sps.max_num_ref_frames = max_num_ref_frames;
        sps.pic_width_in_mbs_minus1 = 19;
        sps.pic_height_in_map_units_minus1 = 14;
        sps.bitstream_restriction = Some((reorder, max_num_ref_frames.max(reorder)));
        sps
    }

    fn header(
        slice_type: SliceType,
        frame_num: u32,
        poc_lsb: u32,
        marking: Option<Marking>,
    ) -> SliceHeader {
        SliceHeader {
            slice_type,
            frame_num,
            pic_order_cnt_lsb: poc_lsb,
            marking,
            num_ref_idx_l0_active_minus1: 3,
            num_ref_idx_l1_active_minus1: 3,
            ..gap_header()
        }
    }

    fn idr() -> Option<Marking> {
        Some(Marking::Idr {
            no_output_of_prior_pics_flag: false,
            long_term_reference_flag: false,
        })
    }

    /// Decode a picture: its number as the picture, the pictures output.
    fn decode(dpb: &mut Dpb<u32>, sps: &Sps, header: &SliceHeader, name: u32) -> Vec<u32> {
        let idr = matches!(header.marking, Some(Marking::Idr { .. }));
        let nal_ref_idc = u8::from(header.marking.is_some());
        let (current, mut output) = dpb.start(sps, header, nal_ref_idc, idr).unwrap();
        output.extend(dpb.finish(sps, header, current, name).unwrap());
        output
    }

    #[test]
    fn frames_without_reordering_come_out_at_once() {
        let sps = sps(2, 1, 0);
        let mut dpb = Dpb::new();
        dpb.configure(&sps);
        assert_eq!(
            decode(&mut dpb, &sps, &header(SliceType::I, 0, 0, idr()), 0),
            [0]
        );
        for n in 1..40 {
            let marking = Some(Marking::SlidingWindow);
            let h = header(SliceType::P, n % 16, 0, marking);
            assert_eq!(decode(&mut dpb, &sps, &h, n), [n]);
            assert_eq!(dpb.references().count(), 1);
        }
        // A lost frame.
        let h = header(SliceType::P, 9, 0, Some(Marking::SlidingWindow));
        assert!(dpb.start(&sps, &h, 1, false).is_err());
    }

    /// The output order of a picture order count of type 2 is the decoding order: the pictures
    /// come out at once, without a VUI or with one that allows more.
    #[test]
    fn frames_of_order_type_2_come_out_at_once() {
        for restriction in [None, Some((4, 4))] {
            let mut sps = sps(2, 1, 0);
            sps.bitstream_restriction = restriction;
            let mut dpb = Dpb::new();
            dpb.configure(&sps);
            for n in 0..20 {
                let h = if n % 10 == 0 {
                    header(SliceType::I, 0, 0, idr())
                } else {
                    header(SliceType::P, n % 10, 0, Some(Marking::SlidingWindow))
                };
                assert_eq!(decode(&mut dpb, &sps, &h, n), [n], "{restriction:?}");
            }
        }
    }

    /// I0 P4 B2 b1 b3 (by picture order count), B2 a reference.
    #[test]
    fn b_frames_are_reordered() {
        let sps = sps(0, 3, 2);
        let mut dpb = Dpb::new();
        dpb.configure(&sps);
        let window = || Some(Marking::SlidingWindow);
        let mut out = Vec::new();
        out.extend(decode(
            &mut dpb,
            &sps,
            &header(SliceType::I, 0, 0, idr()),
            0,
        ));
        out.extend(decode(
            &mut dpb,
            &sps,
            &header(SliceType::P, 1, 8, window()),
            4,
        ));
        let h = header(SliceType::B, 2, 4, window());
        {
            let (current, _) = dpb.start(&sps, &h, 1, false).unwrap();
            let [l0, l1] = dpb.reference_lists(&sps, &h, &current).unwrap();
            let pocs = |list: &[Option<&Frame<u32>>]| -> Vec<Option<i32>> {
                list.iter().map(|f| f.map(Frame::pic_order_cnt)).collect()
            };
            assert_eq!(pocs(&l0), [Some(0), Some(8), None, None]);
            assert_eq!(pocs(&l1), [Some(8), Some(0), None, None]);
        }
        out.extend(decode(&mut dpb, &sps, &h, 2));
        out.extend(decode(&mut dpb, &sps, &header(SliceType::B, 3, 2, None), 1));
        out.extend(decode(&mut dpb, &sps, &header(SliceType::B, 3, 6, None), 3));
        out.extend(dpb.flush());
        assert_eq!(out, [0, 1, 2, 3, 4]);
    }

    /// The example of 8.2.4.2.1: PicNum 300, 302 and 303, LongTermPicNum 0 and 3.
    #[test]
    fn p_list_is_ordered_as_the_standard_says() {
        let mut sps = sps(2, 5, 0);
        sps.log2_max_frame_num_minus4 = 6;
        let mut dpb: Dpb<u32> = Dpb::new();
        let frame = |frame_num, reference| Frame {
            picture: Some(frame_num),
            frame_num,
            top_field_order_cnt: 0,
            bottom_field_order_cnt: 0,
            reference,
            needed_for_output: false,
        };
        dpb.frames = vec![
            frame(302, Reference::ShortTerm),
            frame(3, Reference::LongTerm(3)),
            frame(300, Reference::ShortTerm),
            frame(0, Reference::LongTerm(0)),
            frame(303, Reference::ShortTerm),
        ];
        let mut h = header(SliceType::P, 304, 0, None);
        h.num_ref_idx_l0_active_minus1 = 5;
        let current = dpb.order_count(&sps, &h, 0, false).unwrap();
        let [l0, _] = dpb.reference_lists(&sps, &h, &current).unwrap();
        let names: Vec<_> = l0.iter().map(|f| f.and_then(|f| f.picture)).collect();
        assert_eq!(
            names,
            [Some(303), Some(302), Some(300), Some(0), Some(3), None]
        );

        // Move 300 to the front (304 − 4), then long-term 3 after it.
        h.modifications[0] = vec![Modification::Subtract(3), Modification::LongTerm(3)];
        let [l0, _] = dpb.reference_lists(&sps, &h, &current).unwrap();
        let names: Vec<_> = l0.iter().map(|f| f.and_then(|f| f.picture)).collect();
        assert_eq!(
            names,
            [Some(300), Some(3), Some(303), Some(302), Some(0), None]
        );
        h.modifications[0] = vec![Modification::Subtract(10)];
        assert!(dpb.reference_lists(&sps, &h, &current).is_err());
    }

    #[test]
    fn picture_order_count_wraps() {
        let sps = sps(0, 1, 0);
        let mut dpb = Dpb::new();
        dpb.configure(&sps);
        decode(&mut dpb, &sps, &header(SliceType::I, 0, 0, idr()), 0);
        // MaxPicOrderCntLsb is 256: after 200, 40 is 296 (8-3); 130 is 386.
        let mut last = 0;
        for (n, lsb) in [(1, 100), (2, 200), (3, 40), (4, 130)] {
            let h = header(SliceType::P, n, lsb, Some(Marking::SlidingWindow));
            let (current, _) = dpb.start(&sps, &h, 1, false).unwrap();
            assert!(current.pic_order_cnt() > last);
            last = current.pic_order_cnt();
            dpb.finish(&sps, &h, current, n).unwrap();
        }
        assert_eq!(last, 256 + 130);
    }

    #[test]
    fn operation_5_starts_the_counts_again() {
        let sps = sps(0, 2, 0);
        let mut dpb = Dpb::new();
        dpb.configure(&sps);
        decode(&mut dpb, &sps, &header(SliceType::I, 0, 0, idr()), 0);
        decode(
            &mut dpb,
            &sps,
            &header(SliceType::P, 1, 10, Some(Marking::SlidingWindow)),
            1,
        );
        let h = header(
            SliceType::P,
            2,
            20,
            Some(Marking::Adaptive(vec![Mmco::ForgetAll])),
        );
        assert_eq!(decode(&mut dpb, &sps, &h, 2), [2]);
        assert_eq!(dpb.references().count(), 1);
        assert_eq!(dpb.frames[0].frame_num, 0);
        assert_eq!(dpb.frames[0].pic_order_cnt(), 0);
        // frame_num follows 0, the count 20 − 20.
        let h = header(SliceType::P, 1, 4, Some(Marking::SlidingWindow));
        let (current, _) = dpb.start(&sps, &h, 1, false).unwrap();
        assert_eq!(current.pic_order_cnt(), 4);
    }

    #[test]
    fn long_term_marking() {
        let sps = sps(2, 3, 0);
        let mut dpb = Dpb::new();
        dpb.configure(&sps);
        decode(&mut dpb, &sps, &header(SliceType::I, 0, 0, idr()), 0);
        // Allow index 0, make frame 0 long-term, then this one short-term.
        let h = header(
            SliceType::P,
            1,
            0,
            Some(Marking::Adaptive(vec![
                Mmco::MaxLongTermFrameIdx {
                    max_long_term_frame_idx_plus1: 1,
                },
                Mmco::ShortToLongTerm {
                    difference_of_pic_nums_minus1: 0,
                    long_term_frame_idx: 0,
                },
            ])),
        );
        decode(&mut dpb, &sps, &h, 1);
        let marks: Vec<_> = dpb
            .frames
            .iter()
            .map(|f| (f.picture, f.reference))
            .collect();
        assert_eq!(
            marks,
            [
                (Some(0), Reference::LongTerm(0)),
                (Some(1), Reference::ShortTerm)
            ]
        );
        // Index 1 is past MaxLongTermFrameIdx.
        let h = header(
            SliceType::P,
            2,
            0,
            Some(Marking::Adaptive(vec![Mmco::CurrentToLongTerm {
                long_term_frame_idx: 1,
            }])),
        );
        let (current, _) = dpb.start(&sps, &h, 1, false).unwrap();
        assert!(dpb.finish(&sps, &h, current, 2).is_err());
    }

    #[test]
    fn gaps_are_filled_when_allowed() {
        let mut sps = sps(2, 2, 0);
        sps.gaps_in_frame_num_value_allowed_flag = true;
        let mut dpb = Dpb::new();
        dpb.configure(&sps);
        decode(&mut dpb, &sps, &header(SliceType::I, 0, 0, idr()), 0);
        let h = header(SliceType::P, 4, 0, Some(Marking::SlidingWindow));
        assert_eq!(decode(&mut dpb, &sps, &h, 4), [4]);
        // Frames 1 to 3 inferred, slid out but for the last; 4 the other reference.
        let frames: Vec<_> = dpb
            .frames
            .iter()
            .map(|f| (f.frame_num, f.picture))
            .collect();
        assert_eq!(frames, [(3, None), (4, Some(4))]);
        assert_eq!(dpb.references().count(), 1);
    }

    /// A gap gone through by its ends leaves the buffer as every missing frame does: the same
    /// frames, counts and pictures output, whatever the references before it.
    #[test]
    fn long_gaps_end_as_if_every_frame_were_inferred() {
        for poc_type in [0, 1, 2] {
            for refs in [1, 2, 4] {
                for (long_term, sparse) in [(false, false), (true, false), (false, true)] {
                    let mut sps = sps(poc_type, refs, refs.min(2));
                    sps.gaps_in_frame_num_value_allowed_flag = true;
                    // MaxFrameNum 64.
                    sps.log2_max_frame_num_minus4 = 2;
                    sps.offset_for_ref_frame = vec![2, 4, 6];
                    for before in 1..6 {
                        for frame_num in 0..64 {
                            let mut dpb = Dpb::new();
                            dpb.configure(&sps);
                            decode(&mut dpb, &sps, &header(SliceType::I, 0, 0, idr()), 0);
                            if long_term && refs > 1 {
                                dpb.frames[0].reference = Reference::LongTerm(0);
                            }
                            for n in 1..=before {
                                let h =
                                    header(SliceType::P, n, 2 * n, Some(Marking::SlidingWindow));
                                decode(&mut dpb, &sps, &h, n);
                            }
                            if sparse {
                                // Only the IDR picture and the last one, as operation 1 leaves
                                // them: an old number the gap may come round to.
                                for frame in &mut dpb.frames {
                                    if frame.frame_num != 0 && frame.frame_num != before {
                                        frame.reference = Reference::Unused;
                                    }
                                }
                                dpb.remove_unneeded();
                            }
                            if frame_num == before {
                                continue;
                            }
                            let mut whole = Dpb {
                                frames: dpb.frames.clone(),
                                order: dpb.order.clone(),
                                ..dpb
                            };
                            let (mut out, mut whole_out) = (Vec::new(), Vec::new());
                            dpb.fill_gap(&sps, frame_num, &mut out).unwrap();
                            let mut unused = (before + 1) % 64;
                            while unused != frame_num {
                                whole.infer_frame(&sps, unused, &mut whole_out).unwrap();
                                unused = (unused + 1) % 64;
                            }
                            let case = (poc_type, refs, long_term, sparse, before, frame_num);
                            assert_eq!(out, whole_out, "{case:?}");
                            assert_eq!(format!("{dpb:?}"), format!("{whole:?}"), "{case:?}");
                        }
                    }
                }
            }
        }
    }
}
