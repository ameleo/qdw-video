// SPDX-License-Identifier: MPL-2.0

//! The byte stream of H.264 (annex B), its NAL units (7.3.1) and the bits of their payloads
//! (7.2): what every syntax structure is read from.

use crate::{Error, Result};

/// NAL unit types (table 7-1).
pub mod nal_type {
    pub const SLICE: u8 = 1;
    pub const SLICE_DATA_PARTITION_A: u8 = 2;
    pub const SLICE_DATA_PARTITION_C: u8 = 4;
    pub const IDR_SLICE: u8 = 5;
    pub const SPS: u8 = 7;
    pub const PPS: u8 = 8;
    pub const END_OF_SEQUENCE: u8 = 10;
    pub const END_OF_STREAM: u8 = 11;
}

/// The NAL units of a byte stream (B.1): what follows each three-byte start code, up to the
/// next one. The zero bytes before a start code are the stream's (`zero_byte`,
/// `trailing_zero_8bits`), not the unit's: B.2 has the unit end at the last byte that is not
/// zero, as every NAL unit ends with its RBSP's stop bit or a `cabac_zero_word` (7.4.2.10).
pub fn nal_units(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = start_code(stream).map_or(&[][..], |at| &stream[at + 3..]);
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (unit, next) = match start_code(rest) {
            Some(at) => (&rest[..at], &rest[at + 3..]),
            None => (rest, &[][..]),
        };
        rest = next;
        let end = unit
            .iter()
            .rposition(|&byte| byte != 0)
            .map_or(0, |last| last + 1);
        Some(&unit[..end])
    })
    .filter(|unit| !unit.is_empty())
}

/// Where the first `00 00 01` of `bytes` starts.
fn start_code(bytes: &[u8]) -> Option<usize> {
    bytes.windows(3).position(|window| window == [0, 0, 1])
}

/// A NAL unit: its header (7.3.1) and its payload as raw bytes, emulation prevention bytes
/// still in.
#[derive(Debug, Clone, Copy)]
pub struct NalUnit<'a> {
    pub nal_ref_idc: u8,
    pub nal_unit_type: u8,
    /// The whole unit, header byte included: what VA-API takes as slice data.
    pub bytes: &'a [u8],
}

impl<'a> NalUnit<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let &header = bytes
            .first()
            .ok_or_else(|| Error::Stream("an empty NAL unit".into()))?;
        if header & 0x80 != 0 {
            return Err(Error::Stream("forbidden_zero_bit is set".into()));
        }
        Ok(Self {
            nal_ref_idc: header >> 5 & 3,
            nal_unit_type: header & 0x1f,
            bytes,
        })
    }

    /// The RBSP (7.3.1): the bytes after the one-byte header, emulation prevention bytes (a
    /// 0x03 after two zero bytes) taken out. Not for the unit types with a longer header
    /// (14, 20, 21), which nothing here reads.
    pub fn rbsp(&self) -> Vec<u8> {
        let payload = &self.bytes[1..];
        let mut rbsp = Vec::with_capacity(payload.len());
        let mut zeros = 0;
        for &byte in payload {
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            rbsp.push(byte);
        }
        rbsp
    }
}

/// Bits read one after the other from an RBSP, the first from the most significant bit of
/// the first byte (7.2).
pub struct BitReader<'a> {
    bytes: &'a [u8],
    /// Bits read so far.
    position: usize,
    /// Where the RBSP's stop bit is (7.3.2.11): the last bit set. The syntax ends before it.
    end: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        let end = bytes.iter().rposition(|&byte| byte != 0).map_or(0, |last| {
            last * 8 + 7 - bytes[last].trailing_zeros() as usize
        });
        Self {
            bytes,
            position: 0,
            end,
        }
    }

    /// Bits read so far.
    pub fn position(&self) -> usize {
        self.position
    }

    fn bit(&mut self) -> Result<u32> {
        let byte = self
            .bytes
            .get(self.position / 8)
            .ok_or_else(|| Error::Stream("a syntax structure runs past its NAL unit".into()))?;
        let bit = byte >> (7 - self.position % 8) & 1;
        self.position += 1;
        Ok(u32::from(bit))
    }

    /// `u(n)`, n up to 32.
    pub fn bits(&mut self, count: u32) -> Result<u32> {
        debug_assert!(count <= 32);
        let mut value = 0u64;
        for _ in 0..count {
            value = value << 1 | u64::from(self.bit()?);
        }
        Ok(value as u32)
    }

    /// `u(1)`.
    pub fn flag(&mut self) -> Result<bool> {
        Ok(self.bit()? == 1)
    }

    /// `ue(v)` (9.1): as many zeros as there are bits after them, a one, then those bits.
    /// Every syntax element read here fits in 32 bits, as codes of up to 31 leading zeros
    /// do (2^32 − 2 at most); a longer code is an error.
    pub fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(Error::Stream(
                    "an Exp-Golomb code longer than 32 bits".into(),
                ));
            }
        }
        let suffix = u64::from(self.bits(zeros)?);
        Ok(((1u64 << zeros) - 1 + suffix) as u32)
    }

    /// `ue(v)`, which the semantics bound to `max`.
    pub fn ue_max(&mut self, max: u32, what: &str) -> Result<u32> {
        let value = self.ue()?;
        if value > max {
            return Err(Error::Stream(format!("{what} of {value}: at most {max}")));
        }
        Ok(value)
    }

    /// `se(v)` (9.1.1, table 9-3): the codes 1, 2, 3, 4... are 1, −1, 2, −2...
    pub fn se(&mut self) -> Result<i32> {
        let code = i64::from(self.ue()?);
        let value = if code % 2 == 1 {
            (code + 1) / 2
        } else {
            -(code / 2)
        };
        Ok(value as i32)
    }

    /// `se(v)`, which the semantics bound to `min..=max`.
    pub fn se_range(&mut self, min: i32, max: i32, what: &str) -> Result<i32> {
        let value = self.se()?;
        if !(min..=max).contains(&value) {
            return Err(Error::Stream(format!(
                "{what} of {value}: from {min} to {max}"
            )));
        }
        Ok(value)
    }

    /// `more_rbsp_data()` (7.2): whether there is syntax left before the stop bit.
    pub fn more_rbsp_data(&self) -> bool {
        self.position < self.end
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits::BitWriter;

    #[test]
    fn units_are_split_at_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 0, 1, 0x65, 0, 0, 3, 1, 0,
        ];
        let units: Vec<&[u8]> = nal_units(&stream).collect();
        assert_eq!(
            units,
            [&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 0, 0, 3, 1][..]]
        );
        assert_eq!(nal_units(&[1, 2, 3]).count(), 0);
        assert_eq!(nal_units(&[0, 0, 1, 0, 0, 1]).count(), 0);
    }

    #[test]
    fn emulation_prevention_is_removed() {
        let unit = NalUnit::parse(&[0x65, 0, 0, 3, 1, 0, 0, 3, 0, 3]).unwrap();
        assert_eq!(unit.nal_ref_idc, 3);
        assert_eq!(unit.nal_unit_type, 5);
        assert_eq!(unit.rbsp(), [0, 0, 1, 0, 0, 0, 3]);
        assert!(NalUnit::parse(&[0x80]).is_err());
        assert!(NalUnit::parse(&[]).is_err());
    }

    #[test]
    fn exp_golomb_codes_read_back() {
        let values = [0, 1, 2, 3, 7, 255, 65_535, u32::MAX - 1];
        let signed = [0, 1, -1, 2, -2, 1000, -1000, i32::MAX];
        let mut writer = BitWriter::new();
        for value in values {
            writer.ue(value);
        }
        for value in signed {
            writer.se(value);
        }
        writer.bits(0b101, 3);
        writer.trailing_bits();
        let bytes = writer.into_bytes();
        let mut reader = BitReader::new(&bytes);
        for value in values {
            assert_eq!(reader.ue().unwrap(), value);
        }
        for value in signed {
            assert_eq!(reader.se().unwrap(), value);
        }
        assert!(reader.more_rbsp_data());
        assert_eq!(reader.bits(3).unwrap(), 0b101);
        assert!(!reader.more_rbsp_data());
    }

    #[test]
    fn overlong_codes_are_refused() {
        let bytes = [0, 0, 0, 0, 0x80];
        assert!(BitReader::new(&bytes).ue().is_err());
        assert!(BitReader::new(&[0]).flag().is_ok());
        let mut reader = BitReader::new(&[0xff]);
        assert!(reader.bits(8).is_ok());
        assert!(reader.flag().is_err());
    }
}
