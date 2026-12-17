//! The screen's mode, read from its EDID: the shim plays the compositor, and a compositor drives a
//! monitor at its preferred mode - the first detailed timing descriptor of the base block.

use std::ffi::c_int;

use dlbridge_proto::protocol::FORMAT_XRGB8888;
use evdi_abi::EvdiMode;

const HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
/// Offset of the first detailed timing descriptor in the base block.
const DTD: usize = 54;

/// The preferred mode as 32 bpp XRGB8888; `None` if the base block is missing, corrupt (header,
/// checksum) or has no detailed timing first.
pub fn preferred_mode(edid: &[u8]) -> Option<EvdiMode> {
    let base = edid.get(..128)?;
    if base[..8] != HEADER || base.iter().fold(0u8, |s, &b| s.wrapping_add(b)) != 0 {
        return None;
    }
    let d = &base[DTD..DTD + 18];
    let clock_hz = u16::from_le_bytes([d[0], d[1]]) as u64 * 10_000;
    let h_active = d[2] as u32 | (d[4] as u32 >> 4) << 8;
    let h_blank = d[3] as u32 | (d[4] as u32 & 0xf) << 8;
    let v_active = d[5] as u32 | (d[7] as u32 >> 4) << 8;
    let v_blank = d[6] as u32 | (d[7] as u32 & 0xf) << 8;
    let total = (h_active + h_blank) as u64 * (v_active + v_blank) as u64;
    if clock_hz == 0 || h_active == 0 || v_active == 0 {
        return None;
    }
    Some(EvdiMode {
        width: h_active as c_int,
        height: v_active as c_int,
        refresh_rate: ((clock_hz + total / 2) / total) as c_int,
        bits_per_pixel: 32,
        pixel_format: FORMAT_XRGB8888,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1024x768@60 USB display's EDID, as its vendor daemon passes it to `evdi_connect2`.
    const EDID: &str = "00ffffffffffff0048a7190300000000011e0103a51c107802e1e7a14f4c8923274a5400\
        00000101010101010101010101010101010164190040410026300040061200000000001a000000fd000ff00f\
        7f11000a202020202020000000fc005553425f4d6f6e69746f720a20000000ff00310a0a0a0a0a0a0a0a0a0a\
        0a0a00de";

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn parses_preferred_mode() {
        let m = preferred_mode(&bytes(EDID)).unwrap();
        assert_eq!((m.width, m.height, m.refresh_rate, m.bits_per_pixel), (1024, 768, 60, 32));
        assert_eq!(m.pixel_format, FORMAT_XRGB8888);
    }

    #[test]
    fn rejects_corrupt() {
        let mut e = bytes(EDID);
        assert!(preferred_mode(&e[..127]).is_none());
        e[60] ^= 1;
        assert!(preferred_mode(&e).is_none());
    }
}
