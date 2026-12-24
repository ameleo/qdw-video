// SPDX-License-Identifier: MPL-2.0

//! H.264 decoding on a real GPU: streams made by FFmpeg's encoders (OpenH264, as WebRTC
//! clients send, and x264 with every tool a camera may use), fed one access unit at a time as
//! they come from the network, and compared with what FFmpeg's decoder makes of them, sample
//! for sample. Skipped where no GPU decodes H.264, or without `ffmpeg` and the encoder.

use std::io::Write;
use std::process::{Command, Stdio};

use qdw_video::Error;
use qdw_video::bits::{BitWriter, nal_unit};
use qdw_video::h264::params::Sps;
use qdw_video::h264::stream::{NalUnit, nal_units};
use qdw_video_conformance::h264_access_units;
use qdw_video_vaapi::{DecodedFrame, H264Decoder};

/// A decoder, or `None` when no GPU decodes H.264: the test is then skipped.
fn decoder() -> Option<H264Decoder> {
    match H264Decoder::open(None) {
        Ok(decoder) => Some(decoder),
        Err(Error::Unsupported(what)) => {
            eprintln!("skipped: {what}");
            None
        }
        Err(error) => panic!("{error}"),
    }
}

/// FFmpeg with `args`, fed `input`: its standard output, or `None` when FFmpeg or what the
/// arguments ask of it is missing.
fn ffmpeg(args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
    let mut child = match Command::new("ffmpeg")
        .args(["-hide_banner", "-v", "error"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => panic!("ffmpeg: {error}"),
    };
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output().unwrap();
    let _ = writer.join();
    let errors = String::from_utf8_lossy(&output.stderr);
    // An encoder this FFmpeg lacks, or one whose library is a stub (Fedora's noopenh264).
    if errors.contains("Unknown encoder") || errors.contains("Unable to create encoder") {
        eprintln!("skipped: {}", errors.trim());
        return None;
    }
    assert!(output.status.success(), "ffmpeg {args:?}: {errors}");
    Some(output.stdout)
}

/// `frames` of FFmpeg's moving test pattern of `size`, encoded by `encoder` with `options`,
/// as a byte stream.
fn encode(size: &str, frames: u32, encoder: &[&str]) -> Option<Vec<u8>> {
    let source = format!("testsrc2=size={size}:rate=30");
    let frames = frames.to_string();
    let mut args = vec!["-f", "lavfi", "-i", &source, "-frames:v", &frames];
    args.extend_from_slice(encoder);
    args.extend_from_slice(&["-f", "h264", "-"]);
    ffmpeg(&args, &[])
}

/// Decode `stream` one access unit at a time.
fn decode(decoder: &mut H264Decoder, units: &[Vec<u8>]) -> Vec<DecodedFrame> {
    let mut frames = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        frames.extend(
            decoder
                .decode(unit)
                .unwrap_or_else(|error| panic!("access unit {index}: {error}")),
        );
    }
    frames.extend(decoder.flush().unwrap());
    frames
}

/// The stream decodes as FFmpeg decodes it, sample for sample, each picture out as soon as
/// the stream allows: at once when nothing is reordered.
fn matches_ffmpeg(stream: &[u8], (width, height): (u32, u32), frames: usize, delay: usize) {
    let Some(mut decoder) = decoder() else {
        return;
    };
    let Some(reference) = ffmpeg(
        &[
            "-f", "h264", "-i", "-", "-f", "rawvideo", "-pix_fmt", "nv12", "-",
        ],
        stream,
    ) else {
        return;
    };
    let units = h264_access_units(stream);
    assert_eq!(units.len(), frames, "access units");
    let mut decoded = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        decoded.extend(decoder.decode(unit).unwrap());
        // The pictures come out no later than the reordering the stream says.
        assert!(
            decoded.len() + delay > index,
            "{} pictures out after {} access units",
            decoded.len(),
            index + 1
        );
    }
    decoded.extend(decoder.flush().unwrap());
    assert_eq!(decoded.len(), frames);
    let size = (width * height * 3 / 2) as usize;
    assert_eq!(reference.len(), size * frames);
    for (index, (frame, expected)) in decoded.iter().zip(reference.chunks(size)).enumerate() {
        assert_eq!((frame.width, frame.height), (width, height));
        assert!(
            frame.data == expected,
            "picture {index} differs from FFmpeg's"
        );
    }
}

/// What a WebRTC client sends: OpenH264's Constrained Baseline, cropped from 368 rows.
#[test]
fn openh264_constrained_baseline() {
    let Some(stream) = encode(
        "640x360",
        40,
        &[
            "-c:v",
            "libopenh264",
            "-profile:v",
            "constrained_baseline",
            "-g",
            "15",
            "-b:v",
            "1M",
        ],
    ) else {
        return;
    };
    matches_ffmpeg(&stream, (640, 360), 40, 0);
}

/// The same with x264, where OpenH264 is not installed: Constrained Baseline, without
/// lookahead, as for real time.
#[test]
fn x264_constrained_baseline() {
    let Some(stream) = encode(
        "640x360",
        40,
        &[
            "-c:v",
            "libx264",
            "-profile:v",
            "baseline",
            "-tune",
            "zerolatency",
            "-g",
            "15",
            "-b:v",
            "1M",
        ],
    ) else {
        return;
    };
    matches_ffmpeg(&stream, (640, 360), 40, 0);
}

/// High profile with all a hardware camera may use: B pictures as references, weighted
/// prediction, the 8x8 transform with scaling lists, CABAC, several reference frames.
#[test]
fn x264_high_with_b_pictures() {
    let Some(stream) = encode(
        "352x288",
        30,
        &[
            "-c:v",
            "libx264",
            "-profile:v",
            "high",
            "-bf",
            "3",
            "-x264-params",
            "b-pyramid=normal:weightp=2:weightb=1:ref=4:8x8dct=1:cqm=jvt:keyint=12",
        ],
    ) else {
        return;
    };
    // x264 says how many pictures it reorders in the VUI.
    matches_ffmpeg(&stream, (352, 288), 30, 3);
}

/// Pictures waiting for their output when an IDR picture of another crop comes keep their own:
/// 320x240 then 312x240, both coded in 20x15 macroblocks.
#[test]
fn a_new_crop_leaves_the_pictures_before() {
    let options = [
        "-c:v",
        "libx264",
        "-profile:v",
        "main",
        "-bf",
        "2",
        "-threads",
        "1",
    ];
    let (Some(mut decoder), Some(wide), Some(narrow)) = (
        decoder(),
        encode("320x240", 10, &options),
        encode("312x240", 10, &options),
    ) else {
        return;
    };
    let units = h264_access_units(&[wide, narrow].concat());
    let widths: Vec<u32> = decode(&mut decoder, &units)
        .iter()
        .map(|frame| frame.width)
        .collect();
    assert_eq!(widths, [[320; 10], [312; 10]].concat());
}

/// A lost picture is an error, as is every picture after it, until a keyframe; the decoder
/// then goes on.
#[test]
fn a_lost_picture_waits_for_a_keyframe() {
    let Some(mut decoder) = decoder() else {
        return;
    };
    let Some(stream) = encode(
        "320x240",
        20,
        &[
            "-c:v",
            "libx264",
            "-profile:v",
            "baseline",
            "-tune",
            "zerolatency",
            "-g",
            "10",
        ],
    ) else {
        return;
    };
    let units = h264_access_units(&stream);
    assert_eq!(units.len(), 20);
    // Nothing before the first keyframe.
    assert!(decoder.decode(&units[1]).is_err());
    assert_eq!(decode(&mut decoder, &units[..3]).len(), 3);
    // The fourth lost: the fifth refers to it.
    assert!(matches!(decoder.decode(&units[4]), Err(Error::Stream(_))));
    assert!(decoder.decode(&units[5]).is_err());
    // The keyframe at 10 starts again.
    assert_eq!(decode(&mut decoder, &units[10..]).len(), 10);
}

/// Ten pictures of 320x240 (300 macroblocks), of which the first is an IDR picture.
fn ten_pictures() -> Option<Vec<Vec<u8>>> {
    let options = [
        "-c:v",
        "libx264",
        "-profile:v",
        "baseline",
        "-tune",
        "zerolatency",
        "-threads",
        "1",
    ];
    let units = h264_access_units(&encode("320x240", 10, &options)?);
    assert_eq!(units.len(), 10);
    Some(units)
}

fn refused(result: qdw_video::Result<Vec<DecodedFrame>>, why: &str) {
    match result {
        Err(Error::Stream(what) | Error::Unsupported(what)) if what.contains(why) => {}
        Err(error) => panic!("{error}, not {why}"),
        Ok(frames) => panic!("{} pictures out, not {why}", frames.len()),
    }
}

/// Pictures take a few bytes and give megabytes: one in an access unit, no more. The decoder
/// goes on at the next keyframe.
#[test]
fn an_access_unit_has_one_picture() {
    let (Some(mut decoder), Some(units)) = (decoder(), ten_pictures()) else {
        return;
    };
    refused(decoder.decode(&units.concat()), "several pictures");
    // Nor behind an end of sequence (type 10), which ends the picture before.
    let ended = [&units[0][..], &[0, 0, 1, 10], &units[0]].concat();
    refused(decoder.decode(&ended), "several pictures");
    assert_eq!(decode(&mut decoder, &units).len(), 10);
}

/// The same slice again and again: refused past one for each macroblock.
#[test]
fn slices_are_no_more_than_macroblocks() {
    let (Some(mut decoder), Some(units)) = (decoder(), ten_pictures()) else {
        return;
    };
    decoder.decode(&units[0]).unwrap();
    refused(
        decoder.decode(&[units[1].repeat(301), partition()].concat()),
        "more slices than macroblocks",
    );
    // One for each macroblock is taken.
    decoder.decode(&units[0]).unwrap();
    refused(
        decoder.decode(&[units[1].repeat(300), partition()].concat()),
        "data partitioning",
    );
    assert_eq!(decode(&mut decoder, &units).len(), 10);
}

/// The parameter sets sent again within a picture are the same (7.4.1.2.1): a slice read with a
/// larger SPS could begin past the surface of its picture.
#[test]
fn parameter_sets_do_not_change_within_a_picture() {
    let options = |params: &'static str| {
        [
            "-c:v",
            "libx264",
            "-profile:v",
            "baseline",
            "-tune",
            "zerolatency",
            "-threads",
            "1",
            "-x264-params",
            params,
        ]
    };
    let (Some(mut decoder), Some(stream), Some(larger), Some(offset)) = (
        decoder(),
        encode("320x240", 1, &options("chroma-qp-offset=0")),
        encode("640x480", 1, &options("chroma-qp-offset=0")),
        encode("320x240", 1, &options("chroma-qp-offset=4")),
    ) else {
        return;
    };
    // The NAL unit of a type, with its start code: 7 an SPS, 8 a PPS, 5 an IDR slice.
    let unit = |stream: &[u8], nal_type: u8| {
        let unit = nal_units(stream)
            .find(|unit| unit[0] & 0x1f == nal_type)
            .unwrap();
        [&[0, 0, 1], unit].concat()
    };
    let slice = unit(&stream, 5);
    for (set, why) in [
        (unit(&stream, 7), "data partitioning"),
        (unit(&stream, 8), "data partitioning"),
        (unit(&larger, 7), "parameter sets changed"),
        (unit(&offset, 8), "parameter sets changed"),
    ] {
        refused(
            decoder.decode(&[&stream[..], &set, &slice, &partition()].concat()),
            why,
        );
    }
    assert_eq!(decode(&mut decoder, &[stream]).len(), 1);
}

/// VA-API takes the length of a slice's header in 16 bits: a longer one, of thousands of marking
/// commands, is refused rather than cut.
#[test]
fn a_long_slice_header_is_refused() {
    let (Some(mut decoder), Some(units)) = (decoder(), ten_pictures()) else {
        return;
    };
    let sps = nal_units(&units[0])
        .find(|unit| unit[0] & 0x1f == 7)
        .map(|unit| Sps::parse(&NalUnit::parse(unit).unwrap().rbsp()).unwrap())
        .unwrap();
    assert_eq!(sps.pic_order_cnt_type, 2);
    let slice = |commands: u32| {
        let mut slice = BitWriter::new();
        slice.ue(0); // first_mb_in_slice
        slice.ue(5); // slice_type: P
        slice.ue(0);
        slice.bits(1, sps.max_frame_num().ilog2()); // frame_num
        slice.flag(false); // num_ref_idx_active_override_flag
        slice.flag(false); // ref_pic_list_modification_flag_l0
        slice.flag(true); // adaptive_ref_pic_marking_mode_flag
        for _ in 0..commands {
            slice.ue(1); // memory_management_control_operation
            slice.ue(0); // difference_of_pic_nums_minus1
        }
        slice.ue(0);
        slice.se(0); // slice_qp_delta
        slice.ue(1); // disable_deblocking_filter_idc
        slice.trailing_bits();
        [nal_unit(&[0x61], &slice.into_bytes()), partition()].concat()
    };
    // Four bits a command.
    for (commands, why) in [(16_000, "data partitioning"), (17_000, "bit_offset")] {
        decoder.decode(&units[0]).unwrap();
        refused(decoder.decode(&slice(commands)), why);
    }
}

#[test]
fn a_long_pps_is_refused() {
    let Some(mut decoder) = decoder() else {
        return;
    };
    let pps = |bytes: usize| nal_unit(&[0x68], &vec![0xff; bytes]);
    assert!(decoder.decode(&pps(4096)).unwrap().is_empty());
    refused(decoder.decode(&pps(4097)), "a PPS of 4097 bytes");
}

/// A data partition: refused, so that nothing of the access unit it ends reaches the GPU,
/// whatever the decoder makes of what comes before.
fn partition() -> Vec<u8> {
    nal_unit(&[0x62], &[0x80])
}

/// An IDR picture of 320x240 in the High 10 profile, of this chroma format and depth, up to its
/// slice header, then a data partition.
fn high_10(chroma_format_idc: u32, bit_depth: u32, transform_bypass: bool) -> Vec<u8> {
    let mut sps = BitWriter::new();
    sps.bits(110, 8); // profile_idc
    sps.bits(0, 8);
    sps.bits(40, 8); // level_idc
    sps.ue(0);
    sps.ue(chroma_format_idc);
    if chroma_format_idc == 3 {
        sps.flag(false); // separate_colour_plane_flag
    }
    sps.ue(bit_depth - 8);
    sps.ue(bit_depth - 8);
    sps.flag(transform_bypass);
    sps.flag(false); // seq_scaling_matrix_present_flag
    sps.ue(0); // log2_max_frame_num_minus4
    sps.ue(2); // pic_order_cnt_type
    sps.ue(1); // max_num_ref_frames
    sps.flag(false);
    sps.ue(19);
    sps.ue(14);
    sps.flag(true); // frame_mbs_only_flag
    sps.flag(true); // direct_8x8_inference_flag
    sps.flag(false); // frame_cropping_flag
    sps.flag(false); // vui_parameters_present_flag
    sps.trailing_bits();
    let mut pps = BitWriter::new();
    pps.ue(0);
    pps.ue(0);
    pps.bits(0, 2); // entropy_coding_mode_flag, bottom_field_pic_order_in_frame_present_flag
    pps.ue(0); // num_slice_groups_minus1
    pps.ue(0);
    pps.ue(0);
    pps.bits(0, 3); // weighted_pred_flag, weighted_bipred_idc
    pps.se(0);
    pps.se(0);
    pps.se(0);
    pps.bits(0, 3);
    pps.trailing_bits();
    let mut slice = BitWriter::new();
    slice.ue(0); // first_mb_in_slice
    slice.ue(7); // slice_type: I
    slice.ue(0);
    slice.bits(0, 4); // frame_num
    slice.ue(0); // idr_pic_id
    slice.bits(0, 2); // dec_ref_pic_marking()
    slice.se(0); // slice_qp_delta
    slice.trailing_bits();
    [
        nal_unit(&[0x67], &sps.into_bytes()),
        nal_unit(&[0x68], &pps.into_bytes()),
        nal_unit(&[0x65], &slice.into_bytes()),
        partition(),
    ]
    .concat()
}

/// The chroma, the depth and the transform bypass are checked at every IDR picture, not only
/// at the first: after one the GPU decodes, another of the same profile and size.
#[test]
fn a_change_of_format_is_refused() {
    let Some(mut decoder) = decoder() else {
        return;
    };
    for (chroma, depth, bypass, why) in [
        (1, 10, false, "10 bits"),
        (3, 8, false, "chroma_format_idc 3"),
        (0, 8, false, "chroma_format_idc 0"),
        (1, 8, true, "profile_idc 110"),
    ] {
        refused(decoder.decode(&high_10(1, 8, false)), "data partitioning");
        refused(decoder.decode(&high_10(chroma, depth, bypass)), why);
    }
}
