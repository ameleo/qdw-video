// SPDX-License-Identifier: MPL-2.0

//! Decode an H.264 byte stream on the GPU to raw NV12: `h264-decode in.h264 out.nv12`.

use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, input, output] = &args[..] else {
        eprintln!("usage: h264-decode in.h264 out.nv12");
        std::process::exit(2);
    };
    let stream = std::fs::read(input).expect("the stream");
    let mut decoder = qdw_video_vaapi::H264Decoder::open(None).expect("a decoder");
    let started = std::time::Instant::now();
    let mut frames = Vec::new();
    for unit in qdw_video_conformance::h264_access_units(&stream) {
        match decoder.decode(&unit) {
            Ok(pictures) => frames.extend(pictures),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    frames.extend(decoder.flush().expect("the last pictures"));
    let elapsed = started.elapsed();
    let mut file = std::io::BufWriter::new(std::fs::File::create(output).expect("the output"));
    for frame in &frames {
        file.write_all(&frame.data).unwrap();
    }
    if let Some(first) = frames.first() {
        eprintln!(
            "{} frames of {}x{} in {elapsed:.2?}",
            frames.len(),
            first.width,
            first.height
        );
    }
}
