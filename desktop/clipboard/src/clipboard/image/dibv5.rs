//! PixPin can put pixels immediately after the V5 header. The masks are already
//! inside it; reading another 12 bytes loses three pixels. Revisit this fallback
//! when arboard ships fixes for 1Password/arboard#245 and 1Password/arboard#263.
use arboard::ImageData;

const HEADER: usize = 124;

#[cfg(windows)]
pub(super) fn read() -> Result<ImageData<'static>, arboard::Error> {
    use arboard::Error;
    use clipboard_win::{Clipboard, formats::CF_DIBV5, raw};

    let bytes = {
        let _guard = Clipboard::new().map_err(|_| Error::ClipboardOccupied)?;
        let size = raw::size(CF_DIBV5).ok_or(Error::ContentNotAvailable)?.get();
        if !(HEADER + 4..=HEADER + super::MAX_RGBA).contains(&size) {
            return Err(Error::ConversionFailure);
        }
        let mut bytes = vec![0; size];
        if raw::get(CF_DIBV5, &mut bytes).ok() != Some(size) {
            return Err(Error::ConversionFailure);
        }
        bytes
    };
    decode(bytes).ok_or(Error::ConversionFailure)
}

// Only packed 32-bit BGRA/BGRX, never infer an offset past a palette,
// a color profile or a second set of masks. Reuse the bounded copy in place.
fn decode(mut bytes: Vec<u8>) -> Option<ImageData<'static>> {
    let header = bytes.first_chunk::<HEADER>()?;
    let field = |i: usize| u32::from_le_bytes(header[i..i + 4].try_into().unwrap());
    let width = field(4) as usize;
    let signed_height = field(8) as i32;
    let height = signed_height.unsigned_abs() as usize;
    let len = super::rgba_len(width, height)?;
    if field(0) != HEADER as u32
        || header[12..16] != [1, 0, 32, 0]
        || (field(20) != 0 && field(20) as usize != len)
        || field(32) != 0
        || field(112) != 0
        || field(116) != 0
        || bytes.len() != HEADER + len
    {
        return None;
    }
    match (field(16), field(40), field(44), field(48)) {
        (0, 0, 0, 0) | (0 | 3, 0xff0000, 0xff00, 0xff) => {}
        _ => return None,
    }
    let opaque = match field(52) {
        0xff000000 => false,
        0 => true,
        _ => return None,
    };
    bytes.drain(..HEADER);
    if signed_height > 0 {
        let mut rows = bytes.chunks_exact_mut(width * 4);
        while let (Some(top), Some(bottom)) = (rows.next(), rows.next_back()) {
            top.swap_with_slice(bottom);
        }
    }
    for pixel in bytes.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        if opaque {
            pixel[3] = 255;
        }
    }
    Some(ImageData {
        width,
        height,
        bytes: bytes.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screenshot() -> Vec<u8> {
        let mut dib = vec![0; HEADER];
        dib[0] = HEADER as u8;
        dib[4] = 1;
        dib[8] = 2;
        dib[12] = 1;
        dib[14] = 32;
        dib[55] = 255;
        dib.extend_from_slice(&[3, 2, 1, 80, 6, 5, 4, 255]);
        dib
    }

    #[test]
    fn packed_rgb_preserves_orientation_and_alpha_through_png() {
        let image = decode(screenshot()).unwrap();
        let super::super::Clip::Image { png, .. } = super::super::encode(&image).unwrap() else {
            panic!("expected PNG");
        };
        let result = super::super::decode(&png).unwrap();
        assert_eq!((result.width, result.height), (1, 2));
        assert_eq!(&*result.bytes, &[4, 5, 6, 255, 1, 2, 3, 80]);
    }

    #[test]
    fn top_down_bitfields_without_alpha_are_opaque() {
        let mut dib = screenshot();
        dib[8..12].copy_from_slice(&(-2i32).to_le_bytes());
        dib[16] = 3;
        dib[42] = 255;
        dib[45] = 255;
        dib[48] = 255;
        dib[55] = 0;
        assert_eq!(&*decode(dib).unwrap().bytes, &[1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn malformed_or_ambiguous_layout_is_not_a_picture() {
        for (offset, value) in [
            (0, 40),
            (4, 0),
            (14, 24),
            (16, 1),
            (20, 4),
            (32, 1),
            (40, 1),
            (52, 1),
            (112, 8),
            (116, 4),
            (11, 128),
        ] {
            let mut dib = screenshot();
            dib[offset] = value;
            assert!(decode(dib).is_none(), "field at {offset}");
        }
        let mut dib = screenshot();
        dib.pop();
        assert!(decode(dib).is_none());
        let mut dib = screenshot();
        dib.extend_from_slice(&[0; 12]);
        assert!(decode(dib).is_none());
        assert!(decode(vec![0; HEADER - 1]).is_none());
    }
}
