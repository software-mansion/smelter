//! Groups parsed HEVC NAL units into Access Units (frames) per ITU-T H.265 §7.4.2.4.4.

use super::nal::{NalUnitHeader, NalUnitType, Pps, SliceHeader, Sps, Vps};

#[derive(Debug, Clone)]
pub enum ParsedNaluH265 {
    Vps(Vps),
    Sps(Sps),
    Pps(Pps),
    Slice(SliceHeader),
    Other(NalUnitHeader),
}

#[derive(Debug, Clone)]
pub struct NaluH265 {
    pub parsed: ParsedNaluH265,
    /// Complete NAL unit bytes prefixed according to `OutputBytestreamFormatH265`
    /// (`0x00000001` for AnnexB, 4-byte big-endian length for Hvcc).
    pub raw_bytes: Box<[u8]>,
    pub pts: Option<u64>,
}

/// All NAL units belonging to a single H.265 Access Unit (picture).
#[derive(Debug, Clone)]
pub struct AccessUnitH265(pub Vec<NaluH265>);

#[derive(Default)]
pub(crate) struct AUSplitterH265 {
    current_au: Vec<NaluH265>,
    has_vcl: bool,
}

impl AUSplitterH265 {
    pub(crate) fn push(&mut self, nalu: NaluH265) -> Option<AccessUnitH265> {
        let starts_new_au = self.has_vcl && Self::can_start_new_au(&nalu.parsed);
        let finished = if starts_new_au {
            self.has_vcl = false;
            Some(AccessUnitH265(std::mem::take(&mut self.current_au)))
        } else {
            None
        };

        if matches!(nalu.parsed, ParsedNaluH265::Slice(_)) {
            self.has_vcl = true;
        }
        self.current_au.push(nalu);
        finished
    }

    pub(crate) fn flush(&mut self) -> Option<AccessUnitH265> {
        if self.current_au.is_empty() {
            return None;
        }
        self.has_vcl = false;
        Some(AccessUnitH265(std::mem::take(&mut self.current_au)))
    }

    fn can_start_new_au(parsed: &ParsedNaluH265) -> bool {
        match parsed {
            ParsedNaluH265::Vps(_) | ParsedNaluH265::Sps(_) | ParsedNaluH265::Pps(_) => true,
            ParsedNaluH265::Slice(header) => header.first_slice_segment_in_pic_flag,
            ParsedNaluH265::Other(header) => matches!(
                header.nal_unit_type,
                NalUnitType::AudNut | NalUnitType::PrefixSeiNut
            ),
        }
    }
}
