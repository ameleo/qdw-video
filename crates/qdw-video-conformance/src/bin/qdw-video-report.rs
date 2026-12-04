// SPDX-License-Identifier: MPL-2.0

//! What this machine's encoders do, in Markdown, for a hardware report: the system, then for
//! each GPU and for the CPU, each codec, chroma and depth: whether it is announced, whether it
//! encodes, keyframes on request, a bitrate change, the stream decoded by a reference decoder
//! and compared with what went in, and the time to encode a 1080p frame.
//!
//! ```text
//! cargo run --release -p qdw-video-conformance --bin qdw-video-report > report.md
//! ```
//!
//! The progress goes to the standard error, the report to the standard output.

use std::fmt::Write as _;
use std::process::Command;
use std::time::{Duration, Instant};

use qdw_video::{Codec, Frame, PixelFormat, Settings, VideoEncoder};
use qdw_video_conformance::{container, decode, decoders, picture, worst_psnr};
use qdw_video_software::CpuEncoder;
use qdw_video_vaapi::{Encoder, Gpu};

/// The frames of every check, at 30 a second, as a screen gives them.
const SIZE: (u32, u32) = (1280, 720);
const RATE: u32 = 30;

/// The check of the pictures: `FRAMES` frames of the test pattern, a keyframe asked for at
/// `KEYFRAME`, decoded by a reference decoder. A stream conforms from `LOWEST_PSNR` dB in luma
/// and in chroma: every encoder checked codes the pattern well above it at this bitrate.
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

    fn settings(self, bitrate: u32) -> Settings {
        Settings {
            full_chroma: self.full_chroma,
            ten_bits: self.ten_bits,
            max_bitrate: bitrate.max(HIGH),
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

/// What the checks of one combination found.
struct Outcome {
    /// Why it did not encode, when it did not.
    failure: Option<String>,
    /// The frames that were keyframes, when they were not exactly the first and the one
    /// asked for.
    wrong_keyframes: Option<Vec<u32>>,
    /// The decoder, and the worst PSNR in luma and chroma; or why it is missing.
    decoded: Result<(&'static str, f64, f64), String>,
    /// The mean frame, in bytes, at the high bitrate then at the low one.
    sizes: Option<(usize, usize)>,
    /// The time to encode a frame: mean, 95th and 99th percentiles.
    times: Option<(Duration, Duration, Duration)>,
}

impl Outcome {
    fn failed(why: String) -> Self {
        Self {
            failure: Some(why),
            wrong_keyframes: None,
            decoded: Err("not decoded".into()),
            sizes: None,
            times: None,
        }
    }

    fn bitrate_followed(&self) -> bool {
        self.sizes
            .is_some_and(|(high, low)| (low as f64) <= (high as f64) * SHRINK)
    }

    /// The level reached (see the README): `smoke-tested` when it encodes, `conformance`
    /// when every check passes.
    fn level(&self) -> &'static str {
        if self.failure.is_some() {
            return "implemented";
        }
        let quality = matches!(
            self.decoded,
            Ok((_, luma, chroma)) if luma >= LOWEST_PSNR && chroma >= LOWEST_PSNR
        );
        if quality && self.wrong_keyframes.is_none() && self.bitrate_followed() {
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

/// Runs every check of `combination` on encoders that `open` makes.
fn check(combination: Combination, open: Open<'_>) -> Outcome {
    let mut outcome = match pictures(combination, open) {
        Ok(outcome) => outcome,
        Err(why) => return Outcome::failed(why),
    };
    match bitrate(combination, open) {
        Ok(sizes) => outcome.sizes = Some(sizes),
        Err(why) => return Outcome::failed(why),
    }
    outcome.times = time(combination, open);
    outcome
}

/// The test pattern encoded, a keyframe asked for, the stream decoded and compared.
fn pictures(combination: Combination, open: Open<'_>) -> Result<Outcome, String> {
    let mut encoder = open(combination.settings(BITRATE)).map_err(|e| e.to_string())?;
    let (mut packets, mut sources, mut keyframes) = (Vec::new(), Vec::new(), Vec::new());
    let start = Instant::now();
    for index in 0..FRAMES {
        pace(start, index, RATE);
        let pixels = picture(SIZE.0, SIZE.1, index);
        let packet = encoder
            .encode(&frame(&pixels, SIZE), index == KEYFRAME)
            .map_err(|e| format!("frame {index}: {e}"))?;
        if packet.keyframe {
            keyframes.push(index);
        }
        packets.push(packet.data);
        sources.push(pixels);
    }
    let (stream, format) = container(combination.codec, &packets, SIZE.0, SIZE.1);
    let mut decoded = Err("no FFmpeg".into());
    for &decoder in decoders(combination.codec) {
        match decode(
            &stream,
            format,
            decoder,
            SIZE,
            combination.full_chroma,
            combination.ten_bits,
        ) {
            Ok(Some(pictures)) if pictures.len() == sources.len() => {
                let (luma, chroma) = worst_psnr(&sources, &pictures, SIZE, combination.full_chroma);
                decoded = Ok((decoder, luma, chroma));
                break;
            }
            Ok(Some(pictures)) => {
                decoded = Err(format!(
                    "{decoder}: {} pictures for {} frames",
                    pictures.len(),
                    sources.len()
                ));
            }
            Ok(None) => break,
            // Not built into this FFmpeg, or a stream it refuses: the next decoder, if any.
            Err(error) => decoded = Err(error),
        }
    }
    Ok(Outcome {
        failure: None,
        wrong_keyframes: (keyframes != [0, KEYFRAME]).then_some(keyframes),
        decoded,
        sizes: None,
        times: None,
    })
}

/// Noise at the high bitrate then the low one: the mean frame of the last half of each phase.
fn bitrate(combination: Combination, open: Open<'_>) -> Result<(usize, usize), String> {
    let mut encoder = open(combination.settings(HIGH)).map_err(|e| e.to_string())?;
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
            .map_err(|e| format!("noise, frame {index}: {e}"))?;
        sizes.push(packet.data.len());
    }
    let mean = |from: u32, to: u32| {
        sizes[from as usize..to as usize].iter().sum::<usize>() / (to - from) as usize
    };
    Ok((mean(PHASE / 2, PHASE), mean(PHASE + PHASE / 2, 2 * PHASE)))
}

/// The time to encode a 1080p frame, frames coming at 60 a second: mean, 95th and 99th
/// percentiles.
fn time(combination: Combination, open: Open<'_>) -> Option<(Duration, Duration, Duration)> {
    let mut encoder = open(combination.settings(10_000_000)).ok()?;
    let pictures: Vec<Vec<u8>> = (0..8)
        .map(|index| picture(TIMED_SIZE.0, TIMED_SIZE.1, index))
        .collect();
    let mut times = Vec::new();
    let start = Instant::now();
    for index in 0..=TIMED_FRAMES {
        pace(start, index, TIMED_RATE);
        let pixels = &pictures[index as usize % pictures.len()];
        let before = Instant::now();
        encoder.encode(&frame(pixels, TIMED_SIZE), false).ok()?;
        if index > 0 {
            times.push(before.elapsed());
        }
    }
    times.sort();
    let percentile = |p: usize| times[(times.len() * p / 100).min(times.len() - 1)];
    let mean = times.iter().sum::<Duration>() / times.len() as u32;
    Some((mean, percentile(95), percentile(99)))
}

/// The cells of a combination's row after the first three.
fn cells(announced: bool, outcome: Option<&Outcome>) -> String {
    let Some(outcome) = outcome else {
        let announced = if announced { "yes" } else { "no" };
        return format!("| {announced} | | | | | | |");
    };
    if let Some(failure) = &outcome.failure {
        return format!(
            "| yes | **no**: {} | | | | | {} |",
            escape(failure),
            outcome.level()
        );
    }
    let keyframes = match &outcome.wrong_keyframes {
        None => "yes".to_owned(),
        Some(frames) => format!("**no**: {frames:?}"),
    };
    let bitrate = outcome.sizes.map_or(String::new(), |(high, low)| {
        let verdict = if outcome.bitrate_followed() {
            "yes"
        } else {
            "**no**"
        };
        format!(
            "{verdict}: {:.1} → {:.1} kB",
            high as f64 / 1000.0,
            low as f64 / 1000.0
        )
    });
    let decoded = match &outcome.decoded {
        Ok((decoder, luma, chroma)) => format!("{decoder}: {luma:.1} / {chroma:.1} dB"),
        Err(why) => format!("**no**: {}", escape(why)),
    };
    let ms = |d: Duration| format!("{:.1}", d.as_secs_f64() * 1000.0);
    let times = outcome.times.map_or(String::new(), |(mean, p95, p99)| {
        format!("{} / {} / {}", ms(mean), ms(p95), ms(p99))
    });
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
         |---|---|---|---|---|---|---|---|---|---|\n",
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

/// One table: a row for each combination `announced` says, checked with `open`.
fn table(
    report: &mut String,
    name: &str,
    combinations: &[Combination],
    announced: &dyn Fn(Combination) -> bool,
    open: Open<'_>,
) {
    report.push_str(&header());
    for &combination in combinations {
        let announced = announced(combination);
        let outcome = announced.then(|| check(combination, open));
        let row = format!(
            "{}{}",
            combination.row(),
            cells(announced, outcome.as_ref())
        );
        eprintln!("{name} {row}");
        let _ = writeln!(report, "{row}");
    }
}

fn main() {
    let libvpx = qdw_video_software::libvpx_version();
    let mut report = String::new();
    let _ = writeln!(
        report,
        "## qdw-video-report {}\n",
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(report, "| | |\n|---|---|");
    let os = field("/etc/os-release", "PRETTY_NAME", '=');
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let cpu = field("/proc/cpuinfo", "model name", ':');
    let _ = writeln!(report, "| OS | {} |", escape(&os));
    let _ = writeln!(report, "| Kernel | {} |", escape(kernel.trim()));
    let _ = writeln!(report, "| CPU | {} |", escape(&cpu));
    let _ = writeln!(report, "| libvpx | {libvpx} |");
    let _ = writeln!(
        report,
        "| FFmpeg (reference decoders) | {} |",
        escape(&ffmpeg_version())
    );
    let _ = writeln!(
        report,
        "\nFrames of {}x{} at {RATE} a second. Pictures: {FRAMES} frames of a test pattern at \
         {} Mbit/s, a keyframe asked for at frame {KEYFRAME}; conformance from {LOWEST_PSNR} dB. \
         Bitrate: noise, {PHASE} frames at each bitrate (constant bitrate); the mean frame of \
         the last {} of each, the second at most {:.0} % of the first. Timing: {}x{}, \
         {TIMED_FRAMES} frames at {TIMED_RATE} a second, 10 Mbit/s.",
        SIZE.0,
        SIZE.1,
        BITRATE / 1_000_000,
        PHASE / 2,
        SHRINK * 100.0,
        TIMED_SIZE.0,
        TIMED_SIZE.1,
    );

    let gpus = Gpu::all();
    if gpus.is_empty() {
        let _ = writeln!(report, "\nNo GPU that VA-API drives.");
    }
    for gpu in &gpus {
        let (major, minor) = gpu.va_version();
        let _ = writeln!(
            report,
            "\n### VA-API on {}, PCI {}: {} (VA-API {major}.{minor})\n",
            gpu.device.display(),
            pci_id(&gpu.device),
            escape(&gpu.driver)
        );
        table(
            &mut report,
            &gpu.device.display().to_string(),
            &Combination::all(),
            &|c| gpu.encodes(c.codec, c.full_chroma, c.ten_bits),
            &|settings| {
                Encoder::open(Some(&gpu.device), settings)
                    .map(|encoder| Box::new(encoder) as Box<dyn VideoEncoder>)
            },
        );
    }

    let _ = writeln!(report, "\n### CPU: libvpx {libvpx}\n");
    let vp9: Vec<Combination> = Combination::all()
        .into_iter()
        .filter(|c| c.codec == Codec::Vp9)
        .collect();
    table(&mut report, "cpu", &vp9, &|c| !c.ten_bits, &|settings| {
        CpuEncoder::new(settings).map(|encoder| Box::new(encoder) as Box<dyn VideoEncoder>)
    });
    print!("{report}");
}
