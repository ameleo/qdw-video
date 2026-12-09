// SPDX-License-Identifier: MPL-2.0

//! The H.264 decoder's part that is not the GPU's, as `qdw-video-vaapi` drives it: whatever
//! the stream, reading its parameter sets and slice headers, deriving the reference lists
//! and marking the pictures must not panic.
//!
//! ```
//! cargo +nightly fuzz run h264
//! ```

#![no_main]

use std::collections::HashMap;

use libfuzzer_sys::fuzz_target;
use qdw_video::h264::dpb::Dpb;
use qdw_video::h264::params::{Pps, Sps};
use qdw_video::h264::slice::SliceHeader;
use qdw_video::h264::stream::{NalUnit, nal_type, nal_units};

fuzz_target!(|data: &[u8]| {
    let mut sps_sets: HashMap<u32, Sps> = HashMap::new();
    let mut pps_sets: HashMap<u32, Vec<u8>> = HashMap::new();
    let mut dpb: Dpb<u32> = Dpb::new();
    let mut active: Option<Sps> = None;
    let mut name = 0;
    for bytes in nal_units(data) {
        let Ok(unit) = NalUnit::parse(bytes) else {
            continue;
        };
        let rbsp = unit.rbsp();
        match unit.nal_unit_type {
            nal_type::SPS => {
                if let Ok(sps) = Sps::parse(&rbsp) {
                    sps_sets.insert(sps.seq_parameter_set_id, sps);
                }
            }
            nal_type::PPS => {
                if let Ok((id, _)) = Pps::ids(&rbsp) {
                    pps_sets.insert(id, rbsp);
                }
            }
            nal_type::SLICE | nal_type::IDR_SLICE => {
                let idr = unit.nal_unit_type == nal_type::IDR_SLICE;
                let Ok(pps_id) = SliceHeader::pps_id(&rbsp) else {
                    continue;
                };
                let Some(pps_rbsp) = pps_sets.get(&pps_id) else {
                    continue;
                };
                let Ok((_, sps_id)) = Pps::ids(pps_rbsp) else {
                    continue;
                };
                let Some(sps) = sps_sets.get(&sps_id) else {
                    continue;
                };
                let Ok(pps) = Pps::parse(pps_rbsp, sps) else {
                    continue;
                };
                let Ok(header) = SliceHeader::parse(&unit, &rbsp, sps, &pps) else {
                    continue;
                };
                // As the decoder: an IDR picture activates its SPS, the others keep it.
                if idr {
                    dpb.clear();
                    dpb.configure(sps);
                    active = Some(sps.clone());
                } else if active.as_ref() != Some(sps) {
                    continue;
                }
                if header.field_pic_flag {
                    continue;
                }
                let Ok((current, _)) = dpb.start(sps, &header, unit.nal_ref_idc, idr) else {
                    dpb.clear();
                    continue;
                };
                if dpb.reference_lists(sps, &header, &current).is_err() {
                    dpb.clear();
                    continue;
                }
                let _ = dpb.references().count();
                name += 1;
                if dpb.finish(sps, &header, current, name).is_err() {
                    dpb.clear();
                }
            }
            _ => {}
        }
    }
    let _ = dpb.flush();
});
