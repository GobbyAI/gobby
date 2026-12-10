//! Body bytes decoded to text as `json.loads` decodes bytes: the encoding `json.detect_encoding`
//! picks, decoded with the `surrogatepass` error handler, so a lone surrogate survives as a
//! code point. The text is a sequence of code points because Python's string indices, which
//! the decode error positions count, are code point indices.

const BOM_UTF32_BE: &[u8] = &[0, 0, 0xfe, 0xff];
const BOM_UTF32_LE: &[u8] = &[0xff, 0xfe, 0, 0];
const BOM_UTF16_BE: &[u8] = &[0xfe, 0xff];
const BOM_UTF16_LE: &[u8] = &[0xff, 0xfe];
const BOM_UTF8: &[u8] = &[0xef, 0xbb, 0xbf];

/// The code points of `body`, or `None` where Python's decode raises.
pub(super) fn code_points(body: &[u8]) -> Option<Vec<u32>> {
    // `json.detect_encoding`: a byte order mark first, then the pattern of zero bytes.
    if body.starts_with(BOM_UTF32_BE) || body.starts_with(BOM_UTF32_LE) {
        let big = body.starts_with(BOM_UTF32_BE);
        return utf32(&body[4..], big);
    }
    if body.starts_with(BOM_UTF16_BE) || body.starts_with(BOM_UTF16_LE) {
        let big = body.starts_with(BOM_UTF16_BE);
        return utf16(&body[2..], big);
    }
    if let Some(rest) = body.strip_prefix(BOM_UTF8) {
        return utf8(rest);
    }
    match *body {
        [0, second, _, _, ..] => {
            if second != 0 {
                utf16(body, true)
            } else {
                utf32(body, true)
            }
        }
        [_, 0, third, fourth, ..] => {
            if third != 0 || fourth != 0 {
                utf16(body, false)
            } else {
                utf32(body, false)
            }
        }
        [0, _] => utf16(body, true),
        [_, 0] => utf16(body, false),
        _ => utf8(body),
    }
}

/// UTF-8 as Python decodes it with `surrogatepass`: strict, except that an encoded
/// surrogate (`ED A0..BF xx`) decodes to that surrogate.
fn utf8(bytes: &[u8]) -> Option<Vec<u32>> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let continuation = |at: usize| -> Option<u32> {
        let byte = *bytes.get(at)?;
        (0x80..=0xbf)
            .contains(&byte)
            .then_some(u32::from(byte & 0x3f))
    };
    while index < bytes.len() {
        let lead = bytes[index];
        let (width, low, high) = match lead {
            0x00..=0x7f => {
                out.push(u32::from(lead));
                index += 1;
                continue;
            }
            0xc2..=0xdf => (2, 0x80, 0xbf),
            0xe0 => (3, 0xa0, 0xbf),
            0xe1..=0xef => (3, 0x80, 0xbf),
            0xf0 => (4, 0x90, 0xbf),
            0xf1..=0xf3 => (4, 0x80, 0xbf),
            0xf4 => (4, 0x80, 0x8f),
            _ => return None,
        };
        let second = *bytes.get(index + 1)?;
        if !(low..=high).contains(&second) {
            return None;
        }
        let mut code = u32::from(lead) & (0x7f >> width);
        code = (code << 6) | u32::from(second & 0x3f);
        for offset in 2..width {
            code = (code << 6) | continuation(index + offset)?;
        }
        out.push(code);
        index += width;
    }
    Some(out)
}

/// UTF-16 with `surrogatepass`: a high surrogate followed by a low one is one code point,
/// and any other surrogate stands alone. An odd byte left over is an error.
fn utf16(bytes: &[u8], big_endian: bool) -> Option<Vec<u32>> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            let pair = [pair[0], pair[1]];
            if big_endian {
                u16::from_be_bytes(pair)
            } else {
                u16::from_le_bytes(pair)
            }
        })
        .collect();
    Some(
        char::decode_utf16(units)
            .map(|unit| match unit {
                Ok(c) => u32::from(c),
                Err(lone) => u32::from(lone.unpaired_surrogate()),
            })
            .collect(),
    )
}

/// UTF-32 with `surrogatepass`: every unit above U+10FFFF, or a length that is not a whole
/// number of units, is an error.
fn utf32(bytes: &[u8], big_endian: bool) -> Option<Vec<u32>> {
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    bytes
        .chunks_exact(4)
        .map(|unit| {
            let unit = [unit[0], unit[1], unit[2], unit[3]];
            let code = if big_endian {
                u32::from_be_bytes(unit)
            } else {
                u32::from_le_bytes(unit)
            };
            (code <= 0x10_ffff).then_some(code)
        })
        .collect()
}
