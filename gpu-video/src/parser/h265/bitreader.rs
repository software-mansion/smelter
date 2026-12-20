//! Safe bit-level reader for ITU-T H.265 (HEVC) RBSP payloads.

/// Removes emulation prevention bytes (`0x00 0x00 0x03` -> `0x00 0x00`) from a
/// NAL unit payload (after the 2-byte NAL header) to produce the RBSP byte stream.
pub(crate) fn nal_to_rbsp(nal_payload: &[u8]) -> Vec<u8> {
    nal_to_rbsp_prefix(nal_payload, usize::MAX)
}

/// Like [`nal_to_rbsp`], but stops after `max_rbsp_bytes` output bytes.
///
/// Slice headers only need the first few hundred bytes of a slice NAL unit, so
/// unescaping the whole (possibly multi-megabyte) slice data would be wasted work.
pub(crate) fn nal_to_rbsp_prefix(nal_payload: &[u8], max_rbsp_bytes: usize) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(nal_payload.len().min(max_rbsp_bytes));
    let mut zeros = 0u32;
    for &b in nal_payload {
        if rbsp.len() >= max_rbsp_bytes {
            break;
        }
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        if b == 0x00 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    rbsp
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BitReaderError {
    #[error("unexpected end of bitstream")]
    UnexpectedEof,
    #[error("Exp-Golomb code exceeds 32-bit range")]
    ExpGolombOverflow,
}

/// Bounds-checked big-endian bitstream reader operating on RBSP bytes.
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    /// Total number of RBSP bits consumed so far.
    #[inline]
    pub(crate) fn bits_read(&self) -> usize {
        self.bit_pos
    }

    #[inline]
    pub(crate) fn bits_remaining(&self) -> usize {
        self.data
            .len()
            .saturating_mul(8)
            .saturating_sub(self.bit_pos)
    }

    #[inline]
    pub(crate) fn read_bit(&mut self) -> Result<bool, BitReaderError> {
        let byte_idx = self.bit_pos >> 3;
        if byte_idx >= self.data.len() {
            return Err(BitReaderError::UnexpectedEof);
        }
        let shift = 7 - (self.bit_pos & 7);
        self.bit_pos += 1;
        Ok(((self.data[byte_idx] >> shift) & 1) != 0)
    }

    pub(crate) fn read_bits(&mut self, count: u8) -> Result<u32, BitReaderError> {
        debug_assert!(count <= 32);
        if count == 0 {
            return Ok(0);
        }
        if self.bits_remaining() < usize::from(count) {
            return Err(BitReaderError::UnexpectedEof);
        }
        let mut value = 0u32;
        let mut rem = count;
        while rem > 0 {
            let byte_idx = self.bit_pos >> 3;
            let bit_in_byte = (self.bit_pos & 7) as u8;
            let avail = 8 - bit_in_byte;
            let take = rem.min(avail);
            let shift = avail - take;
            let mask = if take == 8 { 0xff } else { (1u8 << take) - 1 };
            let bits = (self.data[byte_idx] >> shift) & mask;
            value = (value << take) | u32::from(bits);
            self.bit_pos += usize::from(take);
            rem -= take;
        }
        Ok(value)
    }

    pub(crate) fn skip_bits(&mut self, count: usize) -> Result<(), BitReaderError> {
        if self.bits_remaining() < count {
            return Err(BitReaderError::UnexpectedEof);
        }
        self.bit_pos += count;
        Ok(())
    }

    /// Reads an unsigned Exp-Golomb coded integer `ue(v)`.
    pub(crate) fn read_ue(&mut self) -> Result<u32, BitReaderError> {
        let mut leading_zeros = 0u8;
        while !self.read_bit()? {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return Err(BitReaderError::ExpGolombOverflow);
            }
        }
        if leading_zeros == 0 {
            return Ok(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        ((1u32 << leading_zeros) - 1)
            .checked_add(suffix)
            .ok_or(BitReaderError::ExpGolombOverflow)
    }

    /// Reads a signed Exp-Golomb coded integer `se(v)`.
    pub(crate) fn read_se(&mut self) -> Result<i32, BitReaderError> {
        let code = self.read_ue()?;
        if code == 0 {
            return Ok(0);
        }
        let mag = (code >> 1) + (code & 1);
        if code & 1 != 0 {
            i32::try_from(mag).map_err(|_| BitReaderError::ExpGolombOverflow)
        } else {
            i32::try_from(mag)
                .ok()
                .and_then(i32::checked_neg)
                .ok_or(BitReaderError::ExpGolombOverflow)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rbsp_removes_emulation_prevention_bytes() {
        let raw = [
            0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x03,
        ];
        assert_eq!(
            nal_to_rbsp(&raw),
            [0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x03]
        );
    }

    #[test]
    fn rbsp_prefix_stops_after_limit_and_still_unescapes() {
        let raw = [0x00, 0x00, 0x03, 0x01, 0x02, 0x03, 0x04];
        assert_eq!(nal_to_rbsp_prefix(&raw, 3), [0x00, 0x00, 0x01]);
        assert_eq!(nal_to_rbsp_prefix(&raw, 100), nal_to_rbsp(&raw));
    }

    #[test]
    fn exp_golomb_ue_and_se_roundtrip() {
        // 1 -> 0, 010 -> 1, 011 -> 2, 00100 -> 3, 00101 -> 4
        // bits: 1 010 011 00100 00101 00 (17 bits + 7 pad)
        // byte0: 1010_0110 = 0xA6
        // byte1: 0100_0010 = 0x42
        // byte2: 1000_0000 = 0x80
        let data = [0xA6, 0x42, 0x80];
        let mut r = BitReader::new(&data);
        assert_eq!(r.read_ue().unwrap(), 0);
        assert_eq!(r.read_ue().unwrap(), 1);
        assert_eq!(r.read_ue().unwrap(), 2);
        assert_eq!(r.read_ue().unwrap(), 3);
        assert_eq!(r.read_ue().unwrap(), 4);
        assert_eq!(r.bits_read(), 17);

        let mut r2 = BitReader::new(&data);
        assert_eq!(r2.read_se().unwrap(), 0);
        assert_eq!(r2.read_se().unwrap(), 1);
        assert_eq!(r2.read_se().unwrap(), -1);
        assert_eq!(r2.read_se().unwrap(), 2);
        assert_eq!(r2.read_se().unwrap(), -2);
    }
}
