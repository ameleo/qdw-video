// SPDX-License-Identifier: MPL-2.0

//! H.264 decoding, as Rec. ITU-T H.264 (V16, 06/2026) specifies it, for the part that is not
//! the GPU's: the parameter sets and slice headers ([`params`], [`mod@slice`]), and the reference
//! pictures and output order ([`dpb`]). A backend gives the GPU what these derive; the GPU
//! decodes the macroblocks. Clause numbers are those of the Recommendation.
//!
//! Progressive pictures alone, in the profiles a GPU decodes (Constrained Baseline, Main,
//! High): a coded field, slice groups and data partitioning are refused.
//!
//! The split between what is parsed and what is derived, and many of the checks, follow the
//! H.264 decoder of cros-codecs, by The ChromiumOS Authors, under this licence:
//!
//! ```text
//! Copyright 2022 The ChromiumOS Authors
//!
//! Redistribution and use in source and binary forms, with or without modification,
//! are permitted provided that the following conditions are met:
//!
//! 1. Redistributions of source code must retain the above copyright notice, this
//!    list of conditions and the following disclaimer.
//!
//! 2. Redistributions in binary form must reproduce the above copyright notice,
//!    this list of conditions and the following disclaimer in the documentation
//!    and/or other materials provided with the distribution.
//!
//! 3. Neither the name of the copyright holder nor the names of its contributors
//!    may be used to endorse or promote products derived from this software without
//!    specific prior written permission.
//!
//! THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND
//! ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED
//! WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
//! DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR
//! ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
//! (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES;
//! LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON
//! ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
//! (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
//! SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
//! ```

pub mod dpb;
pub mod params;
pub mod slice;
pub mod stream;
