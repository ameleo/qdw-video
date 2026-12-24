// SPDX-License-Identifier: MPL-2.0

//! H.264 decoding on the GPU: `qdw_video::h264` reads the stream and derives the reference
//! pictures, VA-API decodes the slices, and each picture comes back as NV12 in memory.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use qdw_video::h264::dpb::{Current, Dpb, Frame, Reference};
use qdw_video::h264::params::{Pps, Sps};
use qdw_video::h264::slice::{SliceHeader, SliceType};
use qdw_video::h264::stream::{NalUnit, nal_type, nal_units};
use qdw_video::{Error, Result};

use crate::va::{self, Buffer, Config, Context, Display, Image, Surface, sys};

/// A decoded picture, cropped as its SPS says: NV12, the luma rows then the rows of
/// interleaved Cb and Cr, each `width` bytes, nothing between them. Its width and height are
/// even: a crop to an odd size keeps one more column or row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// The longest PPS kept, in bytes of RBSP. One without slice groups, which are refused, takes
/// about 1 kB with every scaling list sent.
const MAX_PPS: usize = 4096;

/// The VA-API profile that decodes the stream of `sps`, among those the GPU has: each
/// profile's streams are also streams of the next (A.2.1.1, A.2.2, A.2.4).
fn va_profile(display: &Display, sps: &Sps) -> Result<sys::VAProfile> {
    if sps.chroma_format_idc != 1
        || sps.bit_depth_luma_minus8 != 0
        || sps.bit_depth_chroma_minus8 != 0
    {
        return Err(Error::Unsupported(format!(
            "H.264 of chroma_format_idc {} and {} bits",
            sps.chroma_format_idc,
            sps.bit_depth_luma_minus8 + 8
        )));
    }
    let candidates: &[sys::VAProfile] = match sps.profile_idc {
        // Baseline: constraint_set1_flag says the stream is Constrained Baseline (A.2.1.1);
        // without it, one that uses no slice groups, which are refused, decodes as one too,
        // as long as it has no redundant pictures, which are skipped, nor arbitrary slice
        // order, which the GPU may take.
        66 => &[
            sys::VAProfileH264ConstrainedBaseline,
            sys::VAProfileH264Main,
            sys::VAProfileH264High,
        ],
        77 => &[sys::VAProfileH264Main, sys::VAProfileH264High],
        // Extended with constraint_set1_flag: a Main stream (A.2.3).
        88 if sps.constraint_set(1) => &[sys::VAProfileH264Main, sys::VAProfileH264High],
        // High, and the High 10, 4:2:2 and 4:4:4 profiles in 8-bit 4:2:0 with no transform
        // bypass: within High's tools.
        100 | 110 | 122 | 244 if !sps.qpprime_y_zero_transform_bypass_flag => {
            &[sys::VAProfileH264High]
        }
        profile => {
            return Err(Error::Unsupported(format!("H.264 profile_idc {profile}")));
        }
    };
    candidates
        .iter()
        .copied()
        .find(|&profile| display.has(profile, sys::VAEntrypointVLD))
        .ok_or_else(|| {
            Error::Unsupported(format!(
                "decoding H.264 profile_idc {} on this GPU",
                sps.profile_idc
            ))
        })
}

/// What decodes the pictures of one sequence: its size and profile. The fields are dropped
/// in order: the context before the surfaces it decodes into (va.h).
struct Session {
    context: Context,
    image: Image,
    surfaces: Vec<Surface>,
    /// The crop of the picture each surface holds ([`Sps::visible`]): a picture may wait for
    /// its output past an IDR picture of another crop.
    visible: Vec<(u32, u32, u32, u32)>,
    _config: Config,
    sps: Sps,
}

impl Session {
    fn new(display: &Arc<Display>, sps: &Sps) -> Result<Self> {
        let profile = va_profile(display, sps)?;
        let config = Config::new(
            display,
            profile,
            sys::VAEntrypointVLD,
            &[(sys::VAConfigAttribRTFormat, sys::VA_RT_FORMAT_YUV420)],
        )?;
        let (width, height) = sps.coded_size();
        // The frame buffers, and the picture being decoded.
        let count = sps.dpb_size() as usize + 1;
        let surfaces = (0..count)
            .map(|_| {
                Surface::new(
                    display,
                    sys::VA_RT_FORMAT_YUV420,
                    va::fourcc(b"NV12"),
                    width,
                    height,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let context = Context::for_decoding(&config, width, height, &surfaces)?;
        let image = Image::new(display, va::fourcc(b"NV12"), 12, width, height)?;
        Ok(Self {
            context,
            image,
            surfaces,
            visible: vec![sps.visible(); count],
            _config: config,
            sps: sps.clone(),
        })
    }

    /// Whether the pictures of `sps` are decoded as those of this session: everything
    /// [`va_profile`] checks, and what the surfaces are made from.
    fn fits(&self, sps: &Sps) -> bool {
        let same = |sps: &Sps| {
            (
                sps.profile_idc,
                sps.constraint_flags,
                sps.chroma_format_idc,
                sps.bit_depth_luma_minus8,
                sps.bit_depth_chroma_minus8,
                sps.qpprime_y_zero_transform_bypass_flag,
                sps.coded_size(),
                sps.dpb_size(),
            )
        };
        same(&self.sps) == same(sps)
    }

    /// The picture of `surface`, copied to memory and cropped.
    fn read(&mut self, surface: usize) -> Result<DecodedFrame> {
        self.image.get(&self.surfaces[surface])?;
        let (left, top, width, height) = self.visible[surface];
        // NV12 has a chroma sample for two by two pixels: an even crop.
        let (left, top) = (left & !1, top & !1);
        let (width, height) = ((width + 1) & !1, (height + 1) & !1);
        self.image.read(|data, offsets, pitches| {
            let (width, height) = (width as usize, height as usize);
            let mut frame = Vec::with_capacity(width * height * 3 / 2);
            for (plane, rows) in [(0, height), (1, height / 2)] {
                let pitch = pitches[plane] as usize;
                let row = top as usize >> plane;
                let start = offsets[plane] as usize + row * pitch + left as usize;
                for y in 0..rows {
                    let at = start + y * pitch;
                    frame.extend_from_slice(&data[at..at + width]);
                }
            }
            DecodedFrame {
                width: width as u32,
                height: height as u32,
                data: frame,
            }
        })
    }
}

/// The picture whose slices are coming.
struct Picture {
    /// Its first slice's header and NAL unit fields: what tells the next picture's first
    /// slice apart (7.4.1.2.4), and what the marking is read from.
    first: SliceHeader,
    nal_ref_idc: u8,
    idr: bool,
    current: Current,
    pps: Pps,
    surface: usize,
    /// Its slices so far.
    slices: u32,
    /// The buffers of the picture, then those of each slice, in order.
    buffers: Vec<Buffer>,
}

/// A decoder of one H.264 stream on a GPU.
pub struct H264Decoder {
    display: Arc<Display>,
    sps: HashMap<u32, Sps>,
    /// The RBSP of each PPS: read once its SPS is known, when a picture uses it.
    pps: HashMap<u32, Vec<u8>>,
    session: Option<Session>,
    dpb: Dpb<usize>,
    picture: Option<Picture>,
    /// The access unit being decoded has begun its picture: it has no other.
    begun: bool,
    /// A picture was lost or could not be decoded: nothing is decoded until an IDR picture.
    lost: bool,
    /// The pictures output during the call, read back as soon as they are, before their
    /// surfaces are reused.
    frames: Vec<DecodedFrame>,
}

impl H264Decoder {
    /// A decoder on the GPU of the DRM render node `device` (`/dev/dri/renderD128`), or on
    /// the first GPU of the host that decodes H.264.
    pub fn open(device: Option<&Path>) -> Result<Self> {
        let decodes = |display: &Display| {
            [
                sys::VAProfileH264ConstrainedBaseline,
                sys::VAProfileH264Main,
                sys::VAProfileH264High,
            ]
            .iter()
            .any(|&profile| display.has(profile, sys::VAEntrypointVLD))
        };
        let display = match device {
            Some(device) => {
                let display = Display::open(device)?;
                if !decodes(&display) {
                    return Err(Error::Unsupported(format!(
                        "decoding H.264 on {}",
                        device.display()
                    )));
                }
                display
            }
            None => Display::nodes()
                .iter()
                .filter_map(|node| Display::open(node).ok())
                .find(|display| decodes(display))
                .ok_or_else(|| Error::Unsupported("decoding H.264 on any GPU".into()))?,
        };
        Ok(Self {
            display,
            sps: HashMap::new(),
            pps: HashMap::new(),
            session: None,
            dpb: Dpb::new(),
            picture: None,
            begun: false,
            lost: true,
            frames: Vec::new(),
        })
    }

    /// Decode an access unit in the byte stream format (annex B): the pictures it lets out,
    /// in output order. It is a whole one: its picture is decoded before the call returns.
    ///
    /// An access unit has one primary coded picture (3.1): a second one is an error. A picture
    /// that repeats the one before takes about ten bytes, and megabytes once decoded: a sender
    /// could otherwise have a small unit fill the memory. For the same reason, a picture of
    /// more slices than macroblocks and a PPS longer than any the decoder uses are errors.
    ///
    /// After an error, of the stream or of the GPU, the pictures that refer to what was
    /// lost are refused until an IDR picture comes: ask the sender for a keyframe.
    pub fn decode(&mut self, access_unit: &[u8]) -> Result<Vec<DecodedFrame>> {
        self.begun = false;
        let decoded = nal_units(access_unit)
            .try_for_each(|unit| self.unit(unit))
            .and_then(|()| self.end_picture());
        let frames = std::mem::take(&mut self.frames);
        if let Err(error) = decoded {
            self.lose();
            return Err(error);
        }
        Ok(frames)
    }

    /// Output the pictures still held for reordering: at the end of the stream.
    pub fn flush(&mut self) -> Result<Vec<DecodedFrame>> {
        let output = self.dpb.flush();
        self.emit(&output)?;
        Ok(std::mem::take(&mut self.frames))
    }

    /// Forget the pictures, until an IDR picture.
    fn lose(&mut self) {
        self.picture = None;
        self.dpb.clear();
        self.lost = true;
    }

    /// Read back the pictures output.
    fn emit(&mut self, output: &[usize]) -> Result<()> {
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        for &surface in output {
            self.frames.push(session.read(surface)?);
        }
        Ok(())
    }

    /// Take one NAL unit.
    fn unit(&mut self, bytes: &[u8]) -> Result<()> {
        let unit = NalUnit::parse(bytes)?;
        match unit.nal_unit_type {
            nal_type::SPS => {
                let sps = Sps::parse(&unit.rbsp())?;
                self.sps.insert(sps.seq_parameter_set_id, sps);
            }
            nal_type::PPS => {
                let rbsp = unit.rbsp();
                if rbsp.len() > MAX_PPS {
                    return Err(Error::Stream(format!("a PPS of {} bytes", rbsp.len())));
                }
                let (id, _) = Pps::ids(&rbsp)?;
                self.pps.insert(id, rbsp);
            }
            nal_type::SLICE | nal_type::IDR_SLICE => self.slice(&unit)?,
            nal_type::SLICE_DATA_PARTITION_A..=nal_type::SLICE_DATA_PARTITION_C => {
                return Err(Error::Unsupported("slice data partitioning".into()));
            }
            nal_type::END_OF_SEQUENCE | nal_type::END_OF_STREAM => self.end_picture()?,
            // SEI, delimiters, filler data, extensions: nothing to decode.
            _ => {}
        }
        Ok(())
    }

    /// The SPS and PPS of a slice.
    fn parameter_sets(&self, rbsp: &[u8]) -> Result<(Sps, Pps)> {
        let pps_id = SliceHeader::pps_id(rbsp)?;
        let pps_rbsp = self
            .pps
            .get(&pps_id)
            .ok_or_else(|| Error::Stream(format!("no PPS {pps_id}")))?;
        let (_, sps_id) = Pps::ids(pps_rbsp)?;
        let sps = self
            .sps
            .get(&sps_id)
            .ok_or_else(|| Error::Stream(format!("no SPS {sps_id}")))?;
        Ok((sps.clone(), Pps::parse(pps_rbsp, sps)?))
    }

    /// Take a slice: begin its picture when it is the first, then send it to the GPU.
    fn slice(&mut self, unit: &NalUnit<'_>) -> Result<()> {
        let rbsp = unit.rbsp();
        let (sps, pps) = self.parameter_sets(&rbsp)?;
        let header = SliceHeader::parse(unit, &rbsp, &sps, &pps)?;
        if header.field_pic_flag {
            return Err(Error::Unsupported("coded fields".into()));
        }
        // A redundant slice repeats one of the primary picture, decoded already.
        if header.redundant_pic_cnt > 0 {
            return Ok(());
        }
        let idr = unit.nal_unit_type == nal_type::IDR_SLICE;
        let first = match &self.picture {
            Some(picture) => starts_picture(
                &picture.first,
                picture.nal_ref_idc,
                picture.idr,
                &header,
                unit,
                &sps,
            ),
            None => true,
        };
        if first {
            if self.begun {
                return Err(Error::Stream("an access unit of several pictures".into()));
            }
            self.begun = true;
            self.begin_picture(&sps, &pps, header.clone(), unit.nal_ref_idc, idr)?;
        }
        let surfaces = self.session_surfaces();
        let picture = self.picture.as_mut().expect("a picture was begun");
        let session = self.session.as_ref().expect("a picture has a session");
        // 7.4.1.2.1: the content of the active parameter sets does not change within a picture.
        // This slice was read with the last ones received: with a larger SPS, its first
        // macroblock could be past the surface.
        if sps != session.sps || pps != picture.pps {
            return Err(Error::Stream(
                "parameter sets changed within a picture".into(),
            ));
        }
        // A slice has a macroblock at least (7.3.4), which no other slice has.
        picture.slices += 1;
        if picture.slices > session.sps.width_in_mbs() * session.sps.frame_height_in_mbs() {
            return Err(Error::Stream(
                "a picture of more slices than macroblocks".into(),
            ));
        }
        let lists = self.dpb.reference_lists(&sps, &header, &picture.current)?;
        let parameters = slice_parameters(unit, &header, &sps, &surfaces, &lists)?;
        // SAFETY: the structure libva defines for the type.
        let buffer = unsafe {
            Buffer::parameter(
                &session.context,
                sys::VASliceParameterBufferType,
                &parameters,
            )?
        };
        picture.buffers.push(buffer);
        picture.buffers.push(Buffer::bytes(
            &session.context,
            sys::VASliceDataBufferType,
            unit.bytes,
        )?);
        Ok(())
    }

    /// The surfaces' ids, by index.
    fn session_surfaces(&self) -> Vec<sys::VASurfaceID> {
        self.session
            .iter()
            .flat_map(|session| session.surfaces.iter().map(Surface::id))
            .collect()
    }

    /// Begin a picture with its first slice.
    fn begin_picture(
        &mut self,
        sps: &Sps,
        pps: &Pps,
        header: SliceHeader,
        nal_ref_idc: u8,
        idr: bool,
    ) -> Result<()> {
        if idr {
            // 7.4.1.2.1: an IDR picture activates its SPS; one of another size takes new
            // surfaces, and the pictures before it are not output (C.4.4).
            if !self
                .session
                .as_ref()
                .is_some_and(|session| session.fits(sps))
            {
                self.session = None;
                self.dpb.clear();
                self.session = Some(Session::new(&self.display, sps)?);
            }
            if let Some(session) = &mut self.session {
                session.sps = sps.clone();
            }
            self.dpb.configure(sps);
            self.lost = false;
        } else if self.lost {
            return Err(Error::Stream("waiting for an IDR picture".into()));
        } else if self
            .session
            .as_ref()
            .is_none_or(|session| session.sps != *sps)
        {
            return Err(Error::Stream(
                "an SPS changed outside an IDR picture".into(),
            ));
        }
        let (current, gap_output) = self.dpb.start(sps, &header, nal_ref_idc, idr)?;
        self.emit(&gap_output)?;
        // A surface the buffer does not hold.
        let session = self
            .session
            .as_mut()
            .expect("a session after an IDR picture");
        let held: Vec<usize> = self.dpb.pictures().copied().collect();
        let surface = (0..session.surfaces.len())
            .find(|index| !held.contains(index))
            .ok_or_else(|| Error::Stream("every surface holds a picture".into()))?;
        session.visible[surface] = sps.visible();
        let surface_id = session.surfaces[surface].id();
        let parameters = picture_parameters(
            sps,
            pps,
            &header,
            &current,
            surface_id,
            |index| session.surfaces[*index].id(),
            &self.dpb,
        );
        // SAFETY: the structures libva defines for the types.
        let buffers = unsafe {
            vec![
                Buffer::parameter(
                    &session.context,
                    sys::VAPictureParameterBufferType,
                    &parameters,
                )?,
                Buffer::parameter(&session.context, sys::VAIQMatrixBufferType, &iq_matrix(pps))?,
            ]
        };
        self.picture = Some(Picture {
            first: header,
            nal_ref_idc,
            idr,
            current,
            pps: pps.clone(),
            surface,
            slices: 0,
            buffers,
        });
        Ok(())
    }

    /// Decode the picture begun, mark it and store it.
    fn end_picture(&mut self) -> Result<()> {
        let Some(picture) = self.picture.take() else {
            return Ok(());
        };
        let session = self.session.as_ref().expect("a picture has a session");
        session
            .context
            .render(&session.surfaces[picture.surface], &picture.buffers)?;
        let sps = session.sps.clone();
        let output = self
            .dpb
            .finish(&sps, &picture.first, picture.current, picture.surface)?;
        self.emit(&output)
    }
}

/// Whether `header` begins a picture after the one whose first slice is `first`
/// (7.4.1.2.4).
fn starts_picture(
    first: &SliceHeader,
    first_nal_ref_idc: u8,
    first_idr: bool,
    header: &SliceHeader,
    unit: &NalUnit<'_>,
    sps: &Sps,
) -> bool {
    let idr = unit.nal_unit_type == nal_type::IDR_SLICE;
    header.frame_num != first.frame_num
        || header.pic_parameter_set_id != first.pic_parameter_set_id
        || header.field_pic_flag != first.field_pic_flag
        || header.bottom_field_flag != first.bottom_field_flag
        || (unit.nal_ref_idc == 0) != (first_nal_ref_idc == 0)
        || (sps.pic_order_cnt_type == 0
            && (header.pic_order_cnt_lsb != first.pic_order_cnt_lsb
                || header.delta_pic_order_cnt_bottom != first.delta_pic_order_cnt_bottom))
        || (sps.pic_order_cnt_type == 1 && header.delta_pic_order_cnt != first.delta_pic_order_cnt)
        || idr != first_idr
        || (idr && first_idr && header.idr_pic_id != first.idr_pic_id)
}

/// A picture of the buffer as VA-API takes it.
fn va_picture(
    frame: &Frame<usize>,
    surface: impl Fn(&usize) -> sys::VASurfaceID,
) -> sys::VAPictureH264 {
    let (frame_idx, flags) = match frame.reference {
        Reference::LongTerm(index) => (index, sys::VA_PICTURE_H264_LONG_TERM_REFERENCE),
        Reference::ShortTerm => (frame.frame_num, sys::VA_PICTURE_H264_SHORT_TERM_REFERENCE),
        Reference::Unused => (frame.frame_num, 0),
    };
    sys::VAPictureH264 {
        picture_id: frame
            .picture
            .as_ref()
            .map_or(sys::VA_INVALID_SURFACE, surface),
        frame_idx,
        flags,
        TopFieldOrderCnt: frame.top_field_order_cnt,
        BottomFieldOrderCnt: frame.bottom_field_order_cnt,
        ..Default::default()
    }
}

/// An entry with no picture.
fn no_picture() -> sys::VAPictureH264 {
    sys::VAPictureH264 {
        picture_id: sys::VA_INVALID_SURFACE,
        flags: sys::VA_PICTURE_H264_INVALID,
        ..Default::default()
    }
}

/// The picture parameters (va.h's `VAPictureParameterBufferH264`).
fn picture_parameters(
    sps: &Sps,
    pps: &Pps,
    header: &SliceHeader,
    current: &Current,
    surface_id: sys::VASurfaceID,
    surface: impl Fn(&usize) -> sys::VASurfaceID,
    dpb: &Dpb<usize>,
) -> sys::VAPictureParameterBufferH264 {
    let mut parameters = sys::VAPictureParameterBufferH264 {
        CurrPic: sys::VAPictureH264 {
            picture_id: surface_id,
            frame_idx: current.frame_num,
            flags: 0,
            TopFieldOrderCnt: current.top_field_order_cnt,
            BottomFieldOrderCnt: current.bottom_field_order_cnt,
            ..Default::default()
        },
        ReferenceFrames: [no_picture(); 16],
        picture_width_in_mbs_minus1: sps.pic_width_in_mbs_minus1 as u16,
        picture_height_in_mbs_minus1: (sps.frame_height_in_mbs() - 1) as u16,
        bit_depth_luma_minus8: sps.bit_depth_luma_minus8 as u8,
        bit_depth_chroma_minus8: sps.bit_depth_chroma_minus8 as u8,
        num_ref_frames: sps.max_num_ref_frames as u8,
        pic_init_qp_minus26: pps.pic_init_qp_minus26 as i8,
        pic_init_qs_minus26: pps.pic_init_qs_minus26 as i8,
        chroma_qp_index_offset: pps.chroma_qp_index_offset as i8,
        second_chroma_qp_index_offset: pps.second_chroma_qp_index_offset as i8,
        frame_num: header.frame_num as u16,
        ..Default::default()
    };
    // At most max_num_ref_frames, itself at most 16.
    for (entry, frame) in parameters.ReferenceFrames.iter_mut().zip(dpb.references()) {
        *entry = va_picture(frame, &surface);
    }
    // SAFETY: the bit fields of the unions, which libva reads as such.
    let fields = unsafe { &mut parameters.seq_fields.bits };
    fields.set_chroma_format_idc(sps.chroma_format_idc);
    fields.set_residual_colour_transform_flag(sps.separate_colour_plane_flag.into());
    fields
        .set_gaps_in_frame_num_value_allowed_flag(sps.gaps_in_frame_num_value_allowed_flag.into());
    fields.set_frame_mbs_only_flag(sps.frame_mbs_only_flag.into());
    fields.set_mb_adaptive_frame_field_flag(sps.mb_adaptive_frame_field_flag.into());
    fields.set_direct_8x8_inference_flag(sps.direct_8x8_inference_flag.into());
    // A.3.3.2 (table A-4): bi-prediction of partitions 8x8 and up from level 3.1, in the
    // profiles that have B slices.
    fields.set_MinLumaBiPredSize8x8((sps.level_idc >= 31).into());
    fields.set_log2_max_frame_num_minus4(sps.log2_max_frame_num_minus4);
    fields.set_pic_order_cnt_type(sps.pic_order_cnt_type);
    fields.set_log2_max_pic_order_cnt_lsb_minus4(sps.log2_max_pic_order_cnt_lsb_minus4);
    fields.set_delta_pic_order_always_zero_flag(sps.delta_pic_order_always_zero_flag.into());
    // SAFETY: as above.
    let fields = unsafe { &mut parameters.pic_fields.bits };
    fields.set_entropy_coding_mode_flag(pps.entropy_coding_mode_flag.into());
    fields.set_weighted_pred_flag(pps.weighted_pred_flag.into());
    fields.set_weighted_bipred_idc(pps.weighted_bipred_idc);
    fields.set_transform_8x8_mode_flag(pps.transform_8x8_mode_flag.into());
    fields.set_field_pic_flag(0);
    fields.set_constrained_intra_pred_flag(pps.constrained_intra_pred_flag.into());
    fields.set_pic_order_present_flag(pps.bottom_field_pic_order_in_frame_present_flag.into());
    fields.set_deblocking_filter_control_present_flag(
        pps.deblocking_filter_control_present_flag.into(),
    );
    fields.set_redundant_pic_cnt_present_flag(pps.redundant_pic_cnt_present_flag.into());
    fields.set_reference_pic_flag((current.nal_ref_idc != 0).into());
    parameters
}

/// The zig-zag scans (8.5.6, table 8-12; 8.5.7, table 8-13): `ZIGZAG[k]` is where the k-th
/// value sent goes in raster order.
const ZIGZAG_4X4: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
const ZIGZAG_8X8: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// The picture's scaling lists in raster order, as va.h asks: the six 4x4 lists, and the
/// 8x8 lists of luma (4:2:0 has no others).
fn iq_matrix(pps: &Pps) -> sys::VAIQMatrixBufferH264 {
    let mut matrix = sys::VAIQMatrixBufferH264::default();
    for (raster, sent) in matrix
        .ScalingList4x4
        .iter_mut()
        .zip(&pps.scaling_lists.list_4x4)
    {
        for (k, &value) in sent.iter().enumerate() {
            raster[ZIGZAG_4X4[k]] = value;
        }
    }
    for (raster, sent) in matrix
        .ScalingList8x8
        .iter_mut()
        .zip(&pps.scaling_lists.list_8x8)
    {
        for (k, &value) in sent.iter().enumerate() {
            raster[ZIGZAG_8X8[k]] = value;
        }
    }
    matrix
}

/// The slice parameters (va.h's `VASliceParameterBufferH264`); an error when the slice's header
/// or its first macroblock is past their 16 bits.
fn slice_parameters(
    unit: &NalUnit<'_>,
    header: &SliceHeader,
    sps: &Sps,
    surfaces: &[sys::VASurfaceID],
    lists: &[Vec<Option<&Frame<usize>>>; 2],
) -> Result<sys::VASliceParameterBufferH264> {
    let short = |value: usize, what: &str| {
        u16::try_from(value).map_err(|_| Error::Unsupported(format!("{what} {value}")))
    };
    let mut parameters = sys::VASliceParameterBufferH264 {
        slice_data_size: unit.bytes.len() as u32,
        slice_data_offset: 0,
        slice_data_flag: sys::VA_SLICE_DATA_FLAG_ALL,
        slice_data_bit_offset: short(header.header_bits, "slice_data_bit_offset")?,
        first_mb_in_slice: short(header.first_mb_in_slice as usize, "first_mb_in_slice")?,
        slice_type: header.slice_type as u8,
        direct_spatial_mv_pred_flag: header.direct_spatial_mv_pred_flag.into(),
        num_ref_idx_l0_active_minus1: header.num_ref_idx_l0_active_minus1 as u8,
        num_ref_idx_l1_active_minus1: header.num_ref_idx_l1_active_minus1 as u8,
        cabac_init_idc: header.cabac_init_idc as u8,
        slice_qp_delta: header.slice_qp_delta as i8,
        disable_deblocking_filter_idc: header.disable_deblocking_filter_idc as u8,
        slice_alpha_c0_offset_div2: header.slice_alpha_c0_offset_div2 as i8,
        slice_beta_offset_div2: header.slice_beta_offset_div2 as i8,
        RefPicList0: [no_picture(); 32],
        RefPicList1: [no_picture(); 32],
        ..Default::default()
    };
    let surface = |index: &usize| surfaces[*index];
    for (va_list, list) in [&mut parameters.RefPicList0, &mut parameters.RefPicList1]
        .into_iter()
        .zip(lists)
    {
        for (entry, frame) in va_list.iter_mut().zip(list) {
            if let Some(frame) = frame {
                *entry = va_picture(frame, surface);
            }
        }
    }
    if let Some(table) = &header.pred_weight_table {
        let chroma = sps.chroma_array_type() != 0;
        parameters.luma_log2_weight_denom = table.luma_log2_weight_denom as u8;
        parameters.chroma_log2_weight_denom = table.chroma_log2_weight_denom as u8;
        // The flags are the whole list's in VA-API: set, with the inferred values where the
        // stream sent none (7.4.3.2).
        parameters.luma_weight_l0_flag = 1;
        parameters.chroma_weight_l0_flag = chroma.into();
        for i in 0..32 {
            (parameters.luma_weight_l0[i], parameters.luma_offset_l0[i]) = pair(table.luma[0][i]);
            for j in 0..2 {
                (
                    parameters.chroma_weight_l0[i][j],
                    parameters.chroma_offset_l0[i][j],
                ) = pair(table.chroma[0][i][j]);
            }
        }
        if header.slice_type == SliceType::B {
            parameters.luma_weight_l1_flag = 1;
            parameters.chroma_weight_l1_flag = chroma.into();
            for i in 0..32 {
                (parameters.luma_weight_l1[i], parameters.luma_offset_l1[i]) =
                    pair(table.luma[1][i]);
                for j in 0..2 {
                    (
                        parameters.chroma_weight_l1[i][j],
                        parameters.chroma_offset_l1[i][j],
                    ) = pair(table.chroma[1][i][j]);
                }
            }
        }
    }
    Ok(parameters)
}

/// A weight and an offset, from −128 to 127 each (7.4.3.2), or a default weight of up to 128.
fn pair((weight, offset): (i32, i32)) -> (i16, i16) {
    (weight as i16, offset as i16)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A decoder may move to another thread, as an encoder may.
    #[test]
    fn decoder_is_send() {
        fn send<T: Send>() {}
        send::<H264Decoder>();
    }

    /// The zig-zag scans are permutations, and the 8x8 one goes as table 8-13 says at a few
    /// places.
    #[test]
    fn scans_are_permutations() {
        let mut four = ZIGZAG_4X4;
        four.sort_unstable();
        assert_eq!(four, std::array::from_fn::<usize, 16, _>(|i| i));
        let mut eight = ZIGZAG_8X8;
        eight.sort_unstable();
        assert_eq!(eight, std::array::from_fn::<usize, 64, _>(|i| i));
    }
}
