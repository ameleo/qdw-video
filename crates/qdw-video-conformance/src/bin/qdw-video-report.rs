// SPDX-License-Identifier: MPL-2.0

//! What this machine's encoders do, in Markdown, for a hardware report: the system, then for
//! each GPU and for the CPU, each codec, chroma and depth: whether it is announced, whether it
//! encodes, keyframes on request, a bitrate change, the stream decoded by every reference
//! decoder and compared with what went in, and the time to encode a 1080p frame.
//!
//! ```text
//! cargo run --release -p qdw-video-conformance --bin qdw-video-report > report.md
//! ```
//!
//! The progress goes to the standard error, the report to the standard output, a row at a
//! time: a run cut short (a driver that crashes) keeps what it measured.

use std::io::Write as _;
use std::process::Command;
use std::time::{Duration, Instant};

use qdw_video::{Codec, Frame, PixelFormat, Settings, VideoEncoder};
use qdw_video_conformance::{Decoded, container, decode, decoders, keyframe, picture, worst_psnr};
use qdw_video_software::CpuEncoder;
use qdw_video_vaapi::{Encoder, Gpu};

/// The frames of the pictures and bitrate checks, at 30 a second, as a screen gives them; the
/// encoders are told that rate, so their rate control does not have to find it.
const SIZE: (u32, u32) = (1280, 720);
const RATE: u32 = 30;

/// The check of the pictures: `FRAMES` frames of the test pattern, a keyframe asked for at
/// `KEYFRAME`, decoded by every reference decoder. A stream conforms from `LOWEST_PSNR` dB in
/// luma and in chroma: every encoder checked codes the pattern well above it at this bitrate.
const FRAMES: u32 = 30;
const KEYFRAME: u32 = 20;
const BITRATE: u32 = 8_000_000;
const LOWEST_PSNR: f64 = 35.0;

/// The check of a bitrate change: noise, which no encoder codes below its bitrate, at `HIGH`
/// then `LOW` bit/s for `PHASE` frames each; the mean frame of the last half of each phase
/// (the rate control settled) must shrink to at most `SHRINK` of the first.
const HIGH: u32 = 8_000_000;
const LOW: u32 = 2_000_000;
const PHASE: u32 = 30;
const SHRINK: f64 = 0.6;

/// The frames timed, at 60 a second, after the first one (which opens the session).
const TIMED_SIZE: (u32, u32) = (1920, 1080);
const TIMED_FRAMES: u32 = 120;
const TIMED_RATE: u32 = 60;
const TIMED_BITRATE: u32 = 10_000_000;

type Open<'a> = &'a dyn Fn(Settings) -> qdw_video::Result<Box<dyn VideoEncoder>>;

/// A codec, its chroma and its depth.
#[derive(Clone, Copy)]
struct Combination {
    codec: Codec,
    full_chroma: bool,
    ten_bits: bool,
}

impl Combination {
    fn all() -> Vec<Self> {
        let mut all = Vec::new();
        for codec in [Codec::Av1, Codec::Hevc, Codec::Vp9] {
            for full_chroma in [false, true] {
                for ten_bits in [false, true] {
                    all.push(Self {
                        codec,
                        full_chroma,
                        ten_bits,
                    });
                }
            }
        }
        all
    }

    fn settings(self, bitrate: u32, framerate: u32) -> Settings {
        Settings {
            full_chroma: self.full_chroma,
            ten_bits: self.ten_bits,
            max_bitrate: bitrate.max(HIGH),
            framerate,
            ..Settings::new(self.codec, bitrate)
        }
    }

    /// The first cells of its row.
    fn row(self) -> String {
        let codec = match self.codec {
            Codec::Av1 => "AV1",
            Codec::Hevc => "HEVC",
            Codec::Vp9 => "VP9",
        };
        let chroma = if self.full_chroma { "4:4:4" } else { "4:2:0" };
        let depth = if self.ten_bits { "10" } else { "8" };
        format!("| {codec} | {chroma} | {depth} ")
    }
}

/// What the decoders made of the pictures check.
struct Decoding {
    /// The decoders that decoded it, and the worst PSNR in luma and chroma over them all.
    decoders: Vec<&'static str>,
    luma: f64,
    chroma: f64,
}

/// What the checks of one combination found. `opened` is an error when the encoder did not
/// open or did not encode a first frame; every other check has its own result, so that one
/// failing leaves the others measured.
struct Outcome {
    opened: Result<(), String>,
    /// The frames that were keyframes, read from the stream, when they were not exactly the
    /// first and the one asked for.
    keyframes: Result<(), String>,
    decoded: Result<Decoding, String>,
    /// The mean frame, in bytes, at the high bitrate then at the low one.
    sizes: Result<(usize, usize), String>,
    /// The time to encode a frame: mean, 95th and 99th percentiles.
    times: Result<(Duration, Duration, Duration), String>,
}

impl Outcome {
    fn bitrate_followed(&self) -> bool {
        self.sizes
            .as_ref()
            .is_ok_and(|&(high, low)| (low as f64) <= (high as f64) * SHRINK)
    }

    /// The level reached (see the README): `implemented` when it does not encode,
    /// `smoke-tested` when it does, `conformance` when every check passes.
    fn level(&self) -> &'static str {
        if self.opened.is_err() {
            return "implemented";
        }
        let quality = self
            .decoded
            .as_ref()
            .is_ok_and(|d| d.luma >= LOWEST_PSNR && d.chroma >= LOWEST_PSNR);
        if quality && self.keyframes.is_ok() && self.bitrate_followed() && self.times.is_ok() {
            "conformance"
        } else {
            "smoke-tested"
        }
    }
}

/// Waits until `start + index / rate`, as frames come from a screen.
fn pace(start: Instant, index: u32, rate: u32) {
    let due = start + Duration::from_secs(u64::from(index)) / rate;
    if let Some(wait) = due.checked_duration_since(Instant::now()) {
        std::thread::sleep(wait);
    }
}

fn frame(pixels: &[u8], (width, height): (u32, u32)) -> Frame<'_> {
    Frame {
        pixels,
        format: PixelFormat::Bgrx,
        width,
        height,
        stride: width as usize * 4,
        bottom_up: false,
    }
}

/// A picture of noise, another for each `seed`.
fn noise((width, height): (u32, u32), seed: u32) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ u64::from(seed).wrapping_mul(0x2545_f491_4f6c_dd1d);
    let mut pixels = vec![0; (width * height * 4) as usize];
    for chunk in pixels.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk.copy_from_slice(&state.to_le_bytes()[..chunk.len()]);
    }
    pixels
}

/// A check that did not run, the encoder having failed before it.
fn not_checked<T>() -> Result<T, String> {
    Err("not checked".into())
}

/// Runs every check of `combination` on encoders that `open` makes.
fn check(combination: Combination, open: Open<'_>) -> Outcome {
    let (opened, keyframes, decoded) = pictures(combination, open);
    let (sizes, times) = match &opened {
        Ok(()) => (bitrate(combination, open), time(combination, open)),
        Err(_) => (not_checked(), not_checked()),
    };
    Outcome {
        opened,
        keyframes,
        decoded,
        sizes,
        times,
    }
}

/// The test pattern encoded, a keyframe asked for, the stream decoded by every reference
/// decoder and compared: whether it opened and encoded a first frame, the keyframes read from
/// the stream, the decoding.
fn pictures(
    combination: Combination,
    open: Open<'_>,
) -> (
    Result<(), String>,
    Result<(), String>,
    Result<Decoding, String>,
) {
    let mut encoder = match open(combination.settings(BITRATE, RATE)) {
        Ok(encoder) => encoder,
        Err(error) => return (Err(error.to_string()), not_checked(), not_checked()),
    };
    let (mut packets, mut sources, mut keyframes) = (Vec::new(), Vec::new(), Vec::new());
    let start = Instant::now();
    for index in 0..FRAMES {
        pace(start, index, RATE);
        let pixels = picture(SIZE.0, SIZE.1, index);
        let packet = match encoder.encode(&frame(&pixels, SIZE), index == KEYFRAME) {
            Ok(packet) => packet,
            Err(error) if index == 0 => {
                return (
                    Err(format!("frame 0: {error}")),
                    not_checked(),
                    not_checked(),
                );
            }
            Err(error) => {
                let why = format!("frame {index}: {error}");
                return (Ok(()), Err(why.clone()), Err(why));
            }
        };
        match keyframe(combination.codec, &packet.data) {
            Ok(true) => keyframes.push(index),
            Ok(false) => {}
            Err(why) => {
                let why = format!("frame {index}: {why}");
                return (Ok(()), Err(why.clone()), Err(why));
            }
        }
        packets.push(packet.data);
        sources.push(pixels);
    }
    let keyframes = if keyframes == [0, KEYFRAME] {
        Ok(())
    } else {
        Err(format!("keyframes at {keyframes:?}"))
    };
    let (stream, format) = container(combination.codec, &packets, SIZE.0, SIZE.1);
    let mut decoding = Decoding {
        decoders: Vec::new(),
        luma: f64::MAX,
        chroma: f64::MAX,
    };
    // Every decoder this FFmpeg has must decode it, the browsers' (dav1d, libvpx) first.
    for &decoder in decoders(combination.codec) {
        let decoded = decode(
            &stream,
            format,
            decoder,
            SIZE,
            combination.full_chroma,
            combination.ten_bits,
        );
        match decoded {
            Ok(Decoded::NoFfmpeg) => return (Ok(()), keyframes, Err("no FFmpeg".into())),
            Ok(Decoded::NoDecoder) => continue,
            Ok(Decoded::Pictures(pictures)) => {
                match worst_psnr(&sources, &pictures, SIZE, combination.full_chroma) {
                    Some((luma, chroma)) => {
                        decoding.decoders.push(decoder);
                        decoding.luma = decoding.luma.min(luma);
                        decoding.chroma = decoding.chroma.min(chroma);
                    }
                    None => {
                        let why = format!(
                            "{decoder}: {} pictures for {} frames",
                            pictures.len(),
                            sources.len()
                        );
                        return (Ok(()), keyframes, Err(why));
                    }
                }
            }
            Err(why) => return (Ok(()), keyframes, Err(why)),
        }
    }
    let decoded = if decoding.decoders.is_empty() {
        Err("no reference decoder in this FFmpeg".into())
    } else {
        Ok(decoding)
    };
    (Ok(()), keyframes, decoded)
}

/// Noise at the high bitrate then the low one: the mean frame of the last half of each phase.
fn bitrate(combination: Combination, open: Open<'_>) -> Result<(usize, usize), String> {
    let mut encoder = open(combination.settings(HIGH, RATE)).map_err(|e| e.to_string())?;
    let pictures: Vec<Vec<u8>> = (0..8).map(|seed| noise(SIZE, seed)).collect();
    let mut sizes = Vec::new();
    let start = Instant::now();
    for index in 0..2 * PHASE {
        pace(start, index, RATE);
        if index == PHASE {
            encoder
                .set_bitrate(LOW)
                .map_err(|e| format!("set_bitrate: {e}"))?;
        }
        let pixels = &pictures[index as usize % pictures.len()];
        let packet = encoder
            .encode(&frame(pixels, SIZE), false)
            .map_err(|e| format!("frame {index}: {e}"))?;
        sizes.push(packet.data.len());
    }
    let mean = |from: u32, to: u32| {
        sizes[from as usize..to as usize].iter().sum::<usize>() / (to - from) as usize
    };
    Ok((mean(PHASE / 2, PHASE), mean(PHASE + PHASE / 2, 2 * PHASE)))
}

/// The time to encode a 1080p frame, frames coming at 60 a second from the first one on:
/// mean, 95th and 99th percentiles (nearest rank).
fn time(
    combination: Combination,
    open: Open<'_>,
) -> Result<(Duration, Duration, Duration), String> {
    let mut encoder =
        open(combination.settings(TIMED_BITRATE, TIMED_RATE)).map_err(|e| format!("1080p: {e}"))?;
    let pictures: Vec<Vec<u8>> = (0..8)
        .map(|index| picture(TIMED_SIZE.0, TIMED_SIZE.1, index))
        .collect();
    let mut encode = |index: u32| {
        let pixels = &pictures[index as usize % pictures.len()];
        encoder
            .encode(&frame(pixels, TIMED_SIZE), false)
            .map_err(|e| format!("1080p, frame {index}: {e}"))
    };
    // The first frame opens the session and is not timed; the pace starts after it, so that
    // the frames after it do not come in a burst.
    encode(0)?;
    let mut times = Vec::new();
    let start = Instant::now();
    for index in 1..=TIMED_FRAMES {
        pace(start, index - 1, TIMED_RATE);
        let before = Instant::now();
        encode(index)?;
        times.push(before.elapsed());
    }
    times.sort();
    let percentile = |p: usize| times[(times.len() * p).div_ceil(100).saturating_sub(1)];
    let mean = times.iter().sum::<Duration>() / times.len() as u32;
    Ok((mean, percentile(95), percentile(99)))
}

/// The cells of a combination's row after the first three.
fn cells(announced: bool, outcome: Option<&Outcome>) -> String {
    let Some(outcome) = outcome else {
        let announced = if announced { "yes" } else { "no" };
        return format!("| {announced} | | | | | | |");
    };
    let failed = |why: &str| format!("**no**: {}", escape(why));
    if let Err(why) = &outcome.opened {
        return format!("| yes | {} | | | | | {} |", failed(why), outcome.level());
    }
    let keyframes = match &outcome.keyframes {
        Ok(()) => "yes".to_owned(),
        Err(why) => failed(why),
    };
    let bitrate = match &outcome.sizes {
        Ok((high, low)) => format!(
            "{}: {:.1} → {:.1} kB",
            if outcome.bitrate_followed() {
                "yes"
            } else {
                "**no**"
            },
            *high as f64 / 1000.0,
            *low as f64 / 1000.0
        ),
        Err(why) => failed(why),
    };
    let decoded = match &outcome.decoded {
        Ok(d) => format!(
            "{}: {:.1} / {:.1} dB",
            d.decoders.join(", "),
            d.luma,
            d.chroma
        ),
        Err(why) => failed(why),
    };
    let ms = |d: &Duration| format!("{:.1}", d.as_secs_f64() * 1000.0);
    let times = match &outcome.times {
        Ok((mean, p95, p99)) => format!("{} / {} / {}", ms(mean), ms(p95), ms(p99)),
        Err(why) => failed(why),
    };
    format!(
        "| yes | yes | {keyframes} | {bitrate} | {decoded} | {times} | **{}** |",
        outcome.level()
    )
}

/// Text for a table cell: one line, no column separator.
fn escape(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

fn header() -> String {
    format!(
        "| Codec | Chroma | Depth | Announced | Encodes | Keyframe on request | \
         Bitrate {} → {} Mbit/s: mean frame | Decoded: worst PSNR Y / C | \
         1080p encode, ms: mean / p95 / p99 | Level |\n\
         |---|---|---|---|---|---|---|---|---|---|",
        HIGH / 1_000_000,
        LOW / 1_000_000
    )
}

/// The version FFmpeg gives, or why there is none.
fn ffmpeg_version() -> String {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .ok()
        .and_then(|output| {
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            let line = text.lines().next()?.to_owned();
            Some(
                line.strip_prefix("ffmpeg version ")
                    .and_then(|rest| rest.split_whitespace().next())
                    .map_or(line.clone(), str::to_owned),
            )
        })
        .unwrap_or_else(|| "not found: nothing decoded".into())
}

/// The PCI vendor and device of a render node, `8086:56a5`: what names the GPU's model
/// (VA-API names only its driver).
fn pci_id(node: &std::path::Path) -> String {
    let name = node.file_name().unwrap_or_default().to_string_lossy();
    let read = |file: &str| {
        std::fs::read_to_string(format!("/sys/class/drm/{name}/device/{file}"))
            .ok()
            .map(|id| id.trim().trim_start_matches("0x").to_owned())
    };
    match (read("vendor"), read("device")) {
        (Some(vendor), Some(device)) => format!("{vendor}:{device}"),
        _ => "unknown".into(),
    }
}

/// A field of a `key=value` or `key : value` file.
fn field(path: &str, key: &str, separator: char) -> String {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let (name, value) = line.split_once(separator)?;
                (name.trim() == key).then(|| value.trim().trim_matches('"').to_owned())
            })
        })
        .unwrap_or_else(|| "unknown".into())
}

/// Writes a line of the report, at once.
fn out(line: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

/// One table: a row for each combination `announced` says, checked with `open`.
fn table(
    name: &str,
    combinations: &[Combination],
    announced: &dyn Fn(Combination) -> bool,
    open: Open<'_>,
) {
    out(&header());
    for &combination in combinations {
        let announced = announced(combination);
        let outcome = announced.then(|| check(combination, open));
        let row = format!(
            "{}{}",
            combination.row(),
            cells(announced, outcome.as_ref())
        );
        eprintln!("{name} {row}");
        out(&row);
    }
}

fn main() {
    let libvpx = qdw_video_software::libvpx_version();
    out(&format!(
        "## qdw-video-report {}\n",
        env!("CARGO_PKG_VERSION")
    ));
    out("| | |\n|---|---|");
    let os = field("/etc/os-release", "PRETTY_NAME", '=');
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let cpu = field("/proc/cpuinfo", "model name", ':');
    out(&format!("| OS | {} |", escape(&os)));
    out(&format!("| Kernel | {} |", escape(kernel.trim())));
    out(&format!("| CPU | {} |", escape(&cpu)));
    out(&format!("| libvpx | {libvpx} |"));
    out(&format!(
        "| FFmpeg (reference decoders) | {} |",
        escape(&ffmpeg_version())
    ));
    out(&format!(
        "\nFrames of {}x{} at {RATE} a second. Pictures: {FRAMES} frames of a test pattern at \
         {} Mbit/s, a keyframe asked for at frame {KEYFRAME}, keyframes read from the stream; \
         the stream's chroma and depth checked, then decoded by every reference decoder this \
         FFmpeg has; conformance from {LOWEST_PSNR} dB. Bitrate: noise, {PHASE} frames at each \
         bitrate (constant bitrate); the mean frame of the last {} of each, the second at most \
         {:.0} % of the first. Timing: {}x{}, {TIMED_FRAMES} frames at {TIMED_RATE} a second, \
         {} Mbit/s.",
        SIZE.0,
        SIZE.1,
        BITRATE / 1_000_000,
        PHASE / 2,
        SHRINK * 100.0,
        TIMED_SIZE.0,
        TIMED_SIZE.1,
        TIMED_BITRATE / 1_000_000,
    ));

    let gpus = Gpu::all();
    if gpus.is_empty() {
        out("\nNo GPU that VA-API drives.");
    }
    for gpu in &gpus {
        let (major, minor) = gpu.va_version();
        out(&format!(
            "\n### VA-API on {}, PCI {}: {} (VA-API {major}.{minor})\n",
            gpu.device.display(),
            pci_id(&gpu.device),
            escape(&gpu.driver)
        ));
        table(
            &gpu.device.display().to_string(),
            &Combination::all(),
            &|c| gpu.encodes(c.codec, c.full_chroma, c.ten_bits),
            &|settings| {
                Encoder::open(Some(&gpu.device), settings)
                    .map(|encoder| Box::new(encoder) as Box<dyn VideoEncoder>)
            },
        );
    }

    out(&format!("\n### CPU: libvpx {libvpx}\n"));
    let vp9: Vec<Combination> = Combination::all()
        .into_iter()
        .filter(|c| c.codec == Codec::Vp9)
        .collect();
    table("cpu", &vp9, &|c| !c.ten_bits, &|settings| {
        CpuEncoder::new(settings).map(|encoder| Box::new(encoder) as Box<dyn VideoEncoder>)
    });
}
