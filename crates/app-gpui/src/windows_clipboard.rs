use std::io::Cursor;

use image::{codecs::bmp::BmpDecoder, DynamicImage, ImageDecoder, ImageFormat};

fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    // Supply an explicit pixel offset for DIBV4/V5, which have masks inside the header.
    let header_size = u32::from_le_bytes(dib.get(..4)?.try_into().ok()?);
    let decoder = if header_size >= 40 {
        let depth = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?);
        let compression = u32::from_le_bytes(dib.get(16..20)?.try_into().ok()?);
        let colors = u32::from_le_bytes(dib.get(32..36)?.try_into().ok()?);
        let colors = if colors == 0 && matches!(depth, 1..=8) {
            1 << depth
        } else {
            colors
        };
        let masks = if header_size == 40 && compression == 3 {
            12
        } else {
            0
        };
        let offset = header_size
            .checked_add(masks)?
            .checked_add(colors.checked_mul(4)?)?
            .checked_add(14)?;
        let size = u32::try_from(dib.len()).ok()?.checked_add(14)?;
        if offset > size {
            return None;
        }
        let mut bmp = Vec::with_capacity(size as usize);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&size.to_le_bytes());
        bmp.extend_from_slice(&[0; 4]);
        bmp.extend_from_slice(&offset.to_le_bytes());
        bmp.extend_from_slice(dib);
        BmpDecoder::new(Cursor::new(bmp))
    } else {
        BmpDecoder::new_without_file_header(Cursor::new(dib.to_vec()))
    }
    .ok()?;
    if decoder.total_bytes() > 128 * 1024 * 1024 {
        return None;
    }
    let image = DynamicImage::from_decoder(decoder).ok()?;
    let mut png = Cursor::new(Vec::new());
    image.write_to(&mut png, ImageFormat::Png).ok()?;
    Some(png.into_inner())
}

#[cfg(windows)]
pub(crate) enum RawImage {
    Png(Vec<u8>),
    Dib(Vec<Vec<u8>>),
}

#[cfg(windows)]
impl RawImage {
    pub(crate) fn into_png(self) -> Option<Vec<u8>> {
        let _span = hisyocode_core::dlog::slow("composer.clipboard.convert");
        match self {
            Self::Png(bytes) => Some(bytes),
            Self::Dib(candidates) => candidates.into_iter().find_map(|bytes| dib_to_png(&bytes)),
        }
    }
}

#[cfg(windows)]
pub(crate) fn capture_image() -> Option<RawImage> {
    use windows_sys::Win32::System::{
        DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW},
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{CF_DIB, CF_DIBV5},
    };

    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let png = RegisterClipboardFormatW(windows_sys::w!("PNG"));
        let mut dibs = Vec::new();
        let data = [png, u32::from(CF_DIBV5), u32::from(CF_DIB)]
            .into_iter()
            .filter(|format| *format != 0)
            .filter_map(|format| {
                // Windows can also synthesize a DIB from CF_BITMAP.
                let handle = GetClipboardData(format);
                if handle.is_null() {
                    return None;
                }
                let size = GlobalSize(handle);
                if size == 0 || size > 128 * 1024 * 1024 {
                    return None;
                }
                let ptr = GlobalLock(handle);
                if ptr.is_null() {
                    return None;
                }
                let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), size);
                let image = if format == png {
                    bytes
                        .starts_with(b"\x89PNG\r\n\x1a\n")
                        .then(|| RawImage::Png(bytes.to_vec()))
                } else {
                    dibs.push(bytes.to_vec());
                    None
                };
                GlobalUnlock(handle);
                image
            })
            .next();
        CloseClipboard();
        data.or_else(|| (!dibs.is_empty()).then_some(RawImage::Dib(dibs)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_rgb_with_padded_bottom_up_rows_becomes_png() {
        let mut dib = vec![0; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&[255, 0, 0, 0, 0, 0, 255, 0]);
        let png = dib_to_png(&dib).unwrap();
        let rgb = image::load_from_memory_with_format(&png, ImageFormat::Png)
            .unwrap()
            .into_rgb8();
        assert_eq!(rgb.dimensions(), (1, 2));
        assert_eq!(rgb.into_raw(), [255, 0, 0, 0, 0, 255]);
        assert!(dib_to_png(&dib[..42]).is_none());
    }

    #[test]
    fn dibv5_with_embedded_bitfields_keeps_alpha() {
        let mut dib = vec![0; 124];
        dib[0..4].copy_from_slice(&124u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&(-1i32).to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&3u32.to_le_bytes());
        dib[40..44].copy_from_slice(&0x00ff0000u32.to_le_bytes());
        dib[44..48].copy_from_slice(&0x0000ff00u32.to_le_bytes());
        dib[48..52].copy_from_slice(&0x000000ffu32.to_le_bytes());
        dib[52..56].copy_from_slice(&0xff000000u32.to_le_bytes());
        dib.extend_from_slice(&[12, 34, 56, 78]);
        let png = dib_to_png(&dib).unwrap();
        let rgba = image::load_from_memory_with_format(&png, ImageFormat::Png)
            .unwrap()
            .into_rgba8();
        assert_eq!(rgba.into_raw(), [56, 34, 12, 78]);
    }
}
