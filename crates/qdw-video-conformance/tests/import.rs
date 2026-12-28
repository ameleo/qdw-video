// SPDX-License-Identifier: MPL-2.0

//! A frame in a DMA-BUF, read by the GPU where it is: a picture in a udmabuf (memory a
//! DMA-BUF exports, as QEMU gives a guest's framebuffer with `blob=on`), encoded in HEVC and
//! AV1 and decoded. Skipped without udmabuf or a GPU that encodes.

mod common;

use std::ffi::c_void;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};

use common::{check_quality, decoded, picture};
use qdw_video::{Codec, Frame, PixelFormat, Settings, VideoEncoder};
use qdw_video_vaapi::DmaBuf;
use rustix::ioctl::{Ioctl, IoctlOutput, Opcode, opcode};

/// `struct udmabuf_create` (linux/udmabuf.h).
#[repr(C)]
struct UdmabufCreate {
    memfd: u32,
    flags: u32,
    offset: u64,
    size: u64,
}

/// `UDMABUF_CREATE`, which returns the DMA-BUF.
struct Create(UdmabufCreate);

// SAFETY: the opcode is the one of linux/udmabuf.h, its argument a `struct udmabuf_create`
// read by the kernel, and its result a new descriptor.
unsafe impl Ioctl for Create {
    type Output = OwnedFd;
    const IS_MUTATING: bool = false;

    fn opcode(&self) -> Opcode {
        opcode::write::<UdmabufCreate>(b'u', 0x42)
    }

    fn as_ptr(&mut self) -> *mut c_void {
        std::ptr::from_mut(&mut self.0).cast()
    }

    unsafe fn output_from_ptr(out: IoctlOutput, _: *mut c_void) -> rustix::io::Result<OwnedFd> {
        // SAFETY: the descriptor the kernel just made, ours alone.
        Ok(unsafe { OwnedFd::from_raw_fd(out) })
    }
}

/// A DMA-BUF holding `pixels`, padded to whole pages; `None` without udmabuf.
fn udmabuf(pixels: &[u8]) -> Option<(OwnedFd, u32)> {
    shared(pixels).map(|(buffer, size, _)| (buffer, size))
}

/// The same, with the memory it exports, to change the picture.
fn shared(pixels: &[u8]) -> Option<(OwnedFd, u32, OwnedFd)> {
    use rustix::fs::{MemfdFlags, SealFlags};
    let size = pixels.len().next_multiple_of(4096);
    let memfd =
        rustix::fs::memfd_create("frame", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
    rustix::fs::ftruncate(&memfd, size as u64).unwrap();
    rustix::io::write(&memfd, pixels).unwrap();
    // udmabuf takes only memory that cannot shrink.
    rustix::fs::fcntl_add_seals(&memfd, SealFlags::SHRINK).unwrap();
    let device = rustix::fs::open(
        "/dev/udmabuf",
        rustix::fs::OFlags::RDWR | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .ok()?;
    use std::os::fd::AsRawFd;
    let create = Create(UdmabufCreate {
        memfd: memfd.as_raw_fd() as u32,
        flags: 0,
        offset: 0,
        size: size as u64,
    });
    // SAFETY: the ioctl and its argument match, see `Create`.
    let buffer = unsafe { rustix::ioctl::ioctl(&device, create) }.ok()?;
    Some((buffer, size as u32, memfd))
}

fn encode(codec: Codec, width: u32, height: u32) {
    let Some(mut encoder) = common::encoder(Settings::new(codec, 4_000_000)) else {
        return;
    };
    // The bytes of the picture are B, G, R, X: DRM's XRGB8888, "XR24".
    let pixels = picture(width, height, 0);
    let Some((fd, size)) = udmabuf(&pixels) else {
        eprintln!("skipped: no udmabuf");
        return;
    };
    let frame = encoder
        .import(&DmaBuf {
            fd: fd.as_fd(),
            size,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            offset: 0,
            stride: width * 4,
            width,
            height,
            bottom_up: false,
        })
        .unwrap();
    // The same buffer twice: a key frame, then a frame predicted from it.
    let mut stream = Vec::new();
    for keyframe in [true, false] {
        stream.extend(encoder.encode_imported(&frame, keyframe).unwrap().data);
    }
    let (format, decoder, shown) = match codec {
        Codec::Av1 => ("obu", "libdav1d", (width, height)),
        Codec::Hevc => (
            "hevc",
            "hevc",
            (width.next_multiple_of(2), height.next_multiple_of(2)),
        ),
        Codec::Vp9 => unreachable!("VP9 is tested in vp9.rs, in its IVF container"),
    };
    let Some(pictures) = decoded(&stream, format, decoder, shown, false, false) else {
        eprintln!("no ffmpeg: the stream is not decoded");
        return;
    };
    check_quality(
        &[pixels.clone(), pixels],
        &pictures,
        (width, height),
        false,
        40.0,
    );
}

#[test]
fn hevc() {
    encode(Codec::Hevc, 320, 240);
    encode(Codec::Hevc, 1920, 1080);
}

#[test]
fn av1() {
    encode(Codec::Av1, 320, 240);
    encode(Codec::Av1, 1920, 1080);
}

/// Rows as long as their pixels, not of whole 64 bytes (6872, 6880, 5464 and 5472 here), as a
/// Windows guest's come from DXVK.
#[test]
fn unaligned_rows() {
    for codec in [Codec::Hevc, Codec::Av1] {
        for (width, height) in [(1718, 1304), (1720, 1304), (1366, 768), (1368, 768)] {
            encode(codec, width, height);
        }
    }
}

/// With such rows too, each frame is the buffer as it is then, not as it was imported.
#[test]
fn unaligned_rows_follow_the_buffer() {
    let (width, height) = (1366, 768);
    let Some(mut encoder) = common::encoder(Settings::new(Codec::Hevc, 20_000_000)) else {
        return;
    };
    let frames = [picture(width, height, 0), picture(width, height, 40)];
    assert_ne!(frames[0], frames[1]);
    let Some((fd, size, memory)) = shared(&frames[0]) else {
        eprintln!("skipped: no udmabuf");
        return;
    };
    let frame = encoder
        .import(&DmaBuf {
            fd: fd.as_fd(),
            size,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            offset: 0,
            stride: width * 4,
            width,
            height,
            bottom_up: false,
        })
        .unwrap();
    let mut stream = Vec::new();
    for pixels in &frames {
        let written = rustix::io::pwrite(&memory, pixels, 0).unwrap();
        assert_eq!(written, pixels.len());
        stream.extend(encoder.encode_imported(&frame, true).unwrap().data);
    }
    let Some(pictures) = decoded(&stream, "hevc", "hevc", (width, height), false, false) else {
        eprintln!("no ffmpeg: the stream is not decoded");
        return;
    };
    check_quality(&frames, &pictures, (width, height), false, 40.0);
}

/// A picture whose rows go from the bottom, as an OpenGL texture of QEMU's, is encoded the
/// right way up: imported, the GPU's video processing turns it over; in memory, the copy to
/// the GPU does.
#[test]
fn bottom_up_pictures() {
    bottom_up(320, 240);
    // Rows of 5464 bytes, not of whole 64 bytes.
    bottom_up(1366, 768);
}

fn bottom_up(width: u32, height: u32) {
    let pixels = picture(width, height, 0);
    let flipped: Vec<u8> = pixels
        .chunks_exact(width as usize * 4)
        .rev()
        .flatten()
        .copied()
        .collect();
    for imported in [true, false] {
        let Some(mut encoder) = common::encoder(Settings::new(Codec::Hevc, 4_000_000)) else {
            return;
        };
        let mut stream = Vec::new();
        if imported {
            let Some((fd, size)) = udmabuf(&flipped) else {
                eprintln!("skipped: no udmabuf");
                continue;
            };
            let frame = encoder
                .import(&DmaBuf {
                    fd: fd.as_fd(),
                    size,
                    fourcc: u32::from_le_bytes(*b"XR24"),
                    modifier: 0,
                    offset: 0,
                    stride: width * 4,
                    width,
                    height,
                    bottom_up: true,
                })
                .unwrap();
            for keyframe in [true, false] {
                stream.extend(encoder.encode_imported(&frame, keyframe).unwrap().data);
            }
        } else {
            let frame = Frame {
                pixels: &flipped,
                format: PixelFormat::Bgrx,
                width,
                height,
                stride: width as usize * 4,
                bottom_up: true,
            };
            for keyframe in [true, false] {
                stream.extend(encoder.encode(&frame, keyframe).unwrap().data);
            }
        }
        let Some(pictures) = decoded(&stream, "hevc", "hevc", (width, height), false, false) else {
            eprintln!("no ffmpeg: the stream is not decoded");
            return;
        };
        check_quality(
            &[pixels.clone(), pixels.clone()],
            &pictures,
            (width, height),
            false,
            40.0,
        );
    }
}

/// A format the encoder does not take is refused when imported.
#[test]
fn unknown_formats_are_refused() {
    let Some(encoder) = common::encoder(Settings::new(Codec::Av1, 4_000_000)) else {
        return;
    };
    let pixels = picture(64, 64, 0);
    let Some((fd, size)) = udmabuf(&pixels) else {
        return;
    };
    let buffer = DmaBuf {
        fd: fd.as_fd(),
        size,
        fourcc: u32::from_le_bytes(*b"NV12"),
        modifier: 0,
        offset: 0,
        stride: 64,
        width: 64,
        height: 64,
        bottom_up: false,
    };
    assert!(encoder.import(&buffer).is_err());
}

/// A buffer too small for the frame it is said to hold is refused, before the GPU reads it.
#[test]
fn buffers_too_small_are_refused() {
    let Some(encoder) = common::encoder(Settings::new(Codec::Av1, 4_000_000)) else {
        return;
    };
    let pixels = picture(64, 64, 0);
    let Some((fd, size)) = udmabuf(&pixels) else {
        return;
    };
    let buffer = DmaBuf {
        fd: fd.as_fd(),
        size,
        fourcc: u32::from_le_bytes(*b"XR24"),
        modifier: 0,
        offset: 0,
        stride: 64 * 4,
        width: 64,
        height: 64,
        bottom_up: false,
    };
    assert!(encoder.import(&buffer).is_ok());
    // One row more than the buffer holds; rows shorter than their pixels; an offset past
    // the end.
    let tall = DmaBuf {
        height: size / (64 * 4) + 1,
        ..buffer
    };
    assert!(encoder.import(&tall).is_err());
    let narrow = DmaBuf {
        stride: 64 * 4 - 1,
        ..buffer
    };
    assert!(encoder.import(&narrow).is_err());
    let late = DmaBuf {
        offset: size,
        ..buffer
    };
    assert!(encoder.import(&late).is_err());
    // Within the buffer, but longer than any encoder takes.
    let long = DmaBuf {
        width: 16385,
        height: 1,
        stride: 16385 * 4,
        size: 16385 * 4,
        ..buffer
    };
    let Err(error) = encoder.import(&long) else {
        panic!("16385 pixels wide, imported");
    };
    assert!(error.to_string().contains("each side"), "{error}");
}
