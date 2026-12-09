// SPDX-License-Identifier: MPL-2.0

//! What can go wrong.

use std::fmt;

/// An encoding or decoding error.
#[derive(Debug)]
pub enum Error {
    /// The device (a GPU's) could not be opened.
    Device(std::io::Error),
    /// A call to the driver's library (libva, libvpx...) failed.
    Driver {
        call: &'static str,
        status: i32,
        message: String,
    },
    /// The device, or its driver, does not do what the settings ask.
    Unsupported(String),
    /// The frame given is not one that can be encoded.
    Frame(String),
    /// The encoded frame did not fit its buffer and is lost. The next one is a keyframe.
    Overflow,
    /// The stream to decode breaks its standard, or misses a picture it needs: decoding
    /// starts again at the next keyframe.
    Stream(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Device(error) => write!(f, "opening the device: {error}"),
            Self::Driver {
                call,
                status,
                message,
            } => write!(f, "{call}: {message} ({status:#x})"),
            Self::Unsupported(what) => write!(f, "not supported: {what}"),
            Self::Frame(what) => write!(f, "bad frame: {what}"),
            Self::Overflow => f.write_str("the encoded frame outgrew its buffer"),
            Self::Stream(what) => write!(f, "bad stream: {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Device(error) => Some(error),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
