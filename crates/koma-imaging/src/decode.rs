use std::io::Cursor;

use crate::{ImagingError, ImagingResult};

/// Tightly packed, straight-alpha BGRA8 pixels in row-major order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub bgra8: Vec<u8>,
}

impl DecodedImage {
    pub const fn byte_len(&self) -> usize {
        self.bgra8.len()
    }
}

pub(crate) fn pixel_count(width: u32, height: u32) -> ImagingResult<usize> {
    let count = u64::from(width) * u64::from(height);
    if !(1..=200_000_000).contains(&count) {
        return Err(ImagingError::InvalidDimensions(width, height));
    }
    Ok(count as usize)
}

pub fn decode_bgra8(bytes: &[u8]) -> ImagingResult<DecodedImage> {
    // Check the header before allowing the decoder to allocate the full bitmap.
    let (width, height) = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?
        .into_dimensions()
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;
    pixel_count(width, height)?;

    let mut bgra8 = image::load_from_memory(bytes)
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?
        .into_rgba8()
        .into_raw();
    for pixel in bgra8.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(DecodedImage {
        width,
        height,
        bgra8,
    })
}

#[cfg(test)]
mod tests {
    use image::{Rgb, RgbImage, codecs::jpeg::JpegEncoder};

    use super::*;
    use crate::tests::png;

    #[test]
    fn png_is_bgra_with_straight_alpha() -> Result<(), Box<dyn std::error::Error>> {
        let red = decode_bgra8(&png(1, 1, [255, 0, 0, 255])?)?;
        assert_eq!(red.bgra8, [0, 0, 255, 255]);
        let translucent = decode_bgra8(&png(2, 1, [12, 34, 56, 78])?)?;
        assert_eq!(translucent.bgra8, [56, 34, 12, 78].repeat(2));
        Ok(())
    }

    #[test]
    fn jpeg_is_opaque_bgra() -> Result<(), Box<dyn std::error::Error>> {
        let red = RgbImage::from_pixel(8, 8, Rgb([255, 0, 0]));
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, 100).encode_image(&red)?;
        // YCbCr conversion can round 255 down to 254.
        let rgb = image::load_from_memory(&bytes)?.into_rgb8();
        let [r, g, b] = rgb.get_pixel(0, 0).0;
        assert!(r >= 254 && g == 0 && b == 0);
        assert_eq!(decode_bgra8(&bytes)?.bgra8[..4], [b, g, r, 255]);
        Ok(())
    }

    #[test]
    fn native_rgb_jpeg_preserves_exact_red() -> ImagingResult<()> {
        // One 8x8 RGB block with constant channels. A quantizer of 8 makes
        // the three DC coefficients equal to the channel values minus 128.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
        jpeg.extend([8; 64]);
        jpeg.extend([0xff, 0xc0, 0, 17, 8, 0, 8, 0, 8, 3]);
        for component in *b"RGB" {
            jpeg.extend([component, 0x11, 0]);
        }
        // DC Huffman codes 00/01 for 7/8-bit values, AC code 0 for end of block.
        jpeg.extend([0xff, 0xc4, 0, 39, 0, 0, 2]);
        jpeg.extend([0; 14]);
        jpeg.extend([7, 8, 0x10, 1]);
        jpeg.extend([0; 16]);
        jpeg.extend([0xff, 0xda, 0, 12, 3, b'R', 0, b'G', 0, b'B', 0, 0, 63, 0]);
        // Encode +127, -128, -128 and terminate the scan.
        jpeg.extend([0x3f, 0x97, 0xf2, 0xfe, 0xff, 0xd9]);
        assert_eq!(decode_bgra8(&jpeg)?.bgra8, [0, 0, 255, 255].repeat(64));
        Ok(())
    }

    #[test]
    fn rejects_oversized_header_before_decoding_pixels() -> image::ImageResult<()> {
        let mut bmp = Cursor::new(Vec::new());
        RgbImage::new(1, 1).write_to(&mut bmp, image::ImageFormat::Bmp)?;
        let mut bytes = bmp.into_inner();
        // The BMP header advertises 300 million pixels, with only one pixel of data.
        bytes[18..22].copy_from_slice(&20_000_u32.to_le_bytes());
        bytes[22..26].copy_from_slice(&15_000_u32.to_le_bytes());
        assert!(matches!(
            decode_bgra8(&bytes),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));
        Ok(())
    }

    #[test]
    fn guards_dimensions_and_rejects_corruption() {
        assert!(pixel_count(0, 1).is_err());
        assert!(pixel_count(u32::MAX, u32::MAX).is_err());
        assert!(pixel_count(20_000, 10_000).is_ok());
        assert!(pixel_count(20_000, 10_001).is_err());
        assert!(decode_bgra8(b"broken").is_err());
    }
}
