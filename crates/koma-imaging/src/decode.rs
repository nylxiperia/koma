use std::io::Cursor;

use jxl::api::{
    AlphaMode, Event, JxlColorType, JxlDataFormat, JxlDecoder, JxlDecoderOptions, JxlOutputBuffer,
    JxlPixelFormat, JxlSignature, check_signature,
};

use crate::{ImagingError, ImagingResult};

const MAX_PIXELS: u64 = 200_000_000;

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
    if !(1..=MAX_PIXELS).contains(&count) {
        return Err(ImagingError::InvalidDimensions(width, height));
    }
    usize::try_from(count).map_err(|_| ImagingError::InvalidDimensions(width, height))
}

fn is_webp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
}

fn is_avif(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let box_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let header_end = if box_len >= 12 {
        box_len.min(bytes.len())
    } else {
        bytes.len().min(64)
    };
    let major = &bytes[8..12];
    if matches!(major, b"avif" | b"avis") {
        return true;
    }
    if matches!(major, b"mif1" | b"msf1" | b"miaf") && header_end >= 16 {
        return bytes[16..header_end]
            .as_chunks::<4>()
            .0
            .iter()
            .any(|brand| matches!(brand, b"avif" | b"avis"));
    }
    false
}

fn is_jxl(bytes: &[u8]) -> bool {
    matches!(
        check_signature(bytes),
        JxlSignature::Codestream | JxlSignature::Container
    )
}

fn decode_webp_static(bytes: &[u8]) -> ImagingResult<Option<DecodedImage>> {
    let features = webp::BitstreamFeatures::new(bytes)
        .ok_or_else(|| ImagingError::DecodeFailed("invalid WebP header".into()))?;
    let width = features.width();
    let height = features.height();
    let pixels = pixel_count(width, height)?;
    if features.has_animation() {
        // Fall back to `image` (`image-webp`) for animated WebP streams.
        return Ok(None);
    }

    let decoded = webp::Decoder::new(bytes)
        .decode()
        .ok_or_else(|| ImagingError::DecodeFailed("libwebp decode failed".into()))?;
    let raw: &[u8] = &decoded;
    let mut bgra8 = Vec::with_capacity(pixels * 4);
    if decoded.is_alpha() {
        for &[r, g, b, a] in raw.as_chunks::<4>().0 {
            bgra8.extend_from_slice(&[b, g, r, a]);
        }
    } else {
        for &[r, g, b] in raw.as_chunks::<3>().0 {
            bgra8.extend_from_slice(&[b, g, r, 255]);
        }
    }
    if bgra8.len() != pixels * 4 {
        return Err(ImagingError::DecodeFailed(
            "unexpected WebP decoded buffer length".into(),
        ));
    }
    Ok(Some(DecodedImage {
        width,
        height,
        bgra8,
    }))
}

fn decode_avif(bytes: &[u8]) -> ImagingResult<DecodedImage> {
    let decoder = avif_decode::Decoder::from_avif(bytes)
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;
    let image = decoder
        .to_image()
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;

    let (width, height, bgra8) = match image {
        avif_decode::Image::Rgba8(img) => {
            let (w, h) = (
                u32::try_from(img.width()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
                u32::try_from(img.height()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
            );
            let pixels = pixel_count(w, h)?;
            let mut out = Vec::with_capacity(pixels * 4);
            for px in img.buf() {
                out.extend_from_slice(&[px.b, px.g, px.r, px.a]);
            }
            (w, h, out)
        }
        avif_decode::Image::Rgb8(img) => {
            let (w, h) = (
                u32::try_from(img.width()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
                u32::try_from(img.height()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
            );
            let pixels = pixel_count(w, h)?;
            let mut out = Vec::with_capacity(pixels * 4);
            for px in img.buf() {
                out.extend_from_slice(&[px.b, px.g, px.r, 255]);
            }
            (w, h, out)
        }
        avif_decode::Image::Rgba16(img) => {
            let (w, h) = (
                u32::try_from(img.width()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
                u32::try_from(img.height()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
            );
            let pixels = pixel_count(w, h)?;
            let mut out = Vec::with_capacity(pixels * 4);
            for px in img.buf() {
                out.extend_from_slice(&[
                    (px.b >> 8) as u8,
                    (px.g >> 8) as u8,
                    (px.r >> 8) as u8,
                    (px.a >> 8) as u8,
                ]);
            }
            (w, h, out)
        }
        avif_decode::Image::Rgb16(img) => {
            let (w, h) = (
                u32::try_from(img.width()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
                u32::try_from(img.height()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
            );
            let pixels = pixel_count(w, h)?;
            let mut out = Vec::with_capacity(pixels * 4);
            for px in img.buf() {
                out.extend_from_slice(&[
                    (px.b >> 8) as u8,
                    (px.g >> 8) as u8,
                    (px.r >> 8) as u8,
                    255,
                ]);
            }
            (w, h, out)
        }
        avif_decode::Image::Gray8(img) => {
            let (w, h) = (
                u32::try_from(img.width()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
                u32::try_from(img.height()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
            );
            let pixels = pixel_count(w, h)?;
            let mut out = Vec::with_capacity(pixels * 4);
            for px in img.buf() {
                let g = px.value();
                out.extend_from_slice(&[g, g, g, 255]);
            }
            (w, h, out)
        }
        avif_decode::Image::Gray16(img) => {
            let (w, h) = (
                u32::try_from(img.width()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
                u32::try_from(img.height()).map_err(|_| ImagingError::InvalidDimensions(0, 0))?,
            );
            let pixels = pixel_count(w, h)?;
            let mut out = Vec::with_capacity(pixels * 4);
            for px in img.buf() {
                let g = (px.value() >> 8) as u8;
                out.extend_from_slice(&[g, g, g, 255]);
            }
            (w, h, out)
        }
    };

    Ok(DecodedImage {
        width,
        height,
        bgra8,
    })
}

fn decode_jxl(bytes: &[u8]) -> ImagingResult<DecodedImage> {
    let mut options = JxlDecoderOptions::default();
    options.alpha_mode = AlphaMode::Unpremultiplied;
    options.sample_limit = usize::try_from(MAX_PIXELS.saturating_mul(4)).ok();
    let mut decoder = JxlDecoder::new(options);
    let mut input = bytes;

    let mut dimensions: Option<(u32, u32)> = None;
    let mut bgra8: Vec<u8> = Vec::new();

    loop {
        let event = if let Some((width, height)) = dimensions {
            let stride = (width as usize) * 4;
            let mut out = [JxlOutputBuffer::new(&mut bgra8, height as usize, stride)];
            decoder.process(&mut input, Some(&mut out), None)
        } else {
            decoder.process(&mut input, None, None)
        }
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;

        match event {
            Event::BasicInfo => {
                let info = decoder
                    .basic_info()
                    .ok_or_else(|| ImagingError::DecodeFailed("missing JXL basic info".into()))?;
                let width = u32::try_from(info.size.0)
                    .map_err(|_| ImagingError::InvalidDimensions(0, 0))?;
                let height = u32::try_from(info.size.1)
                    .map_err(|_| ImagingError::InvalidDimensions(0, 0))?;
                let pixels = pixel_count(width, height)?;
                let format = JxlPixelFormat {
                    color_type: JxlColorType::Bgra,
                    color_data_format: Some(JxlDataFormat::U8 { bit_depth: 8 }),
                    extra_channel_format: vec![None; info.extra_channels.len()],
                };
                decoder
                    .set_pixel_format(format)
                    .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;
                bgra8 = vec![0; pixels * 4];
                dimensions = Some((width, height));
            }
            Event::FrameHeader => {}
            Event::FrameComplete { .. } | Event::Complete => {
                let (width, height) = dimensions
                    .ok_or_else(|| ImagingError::DecodeFailed("JXL contained no image".into()))?;
                return Ok(DecodedImage {
                    width,
                    height,
                    bgra8,
                });
            }
            Event::NeedMoreInput { .. } => {
                return Err(ImagingError::DecodeFailed("truncated JXL stream".into()));
            }
        }
    }
}

fn decode_with_image(bytes: &[u8]) -> ImagingResult<DecodedImage> {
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

pub fn decode_bgra8(bytes: &[u8]) -> ImagingResult<DecodedImage> {
    if is_webp(bytes)
        && let Some(decoded) = decode_webp_static(bytes)?
    {
        return Ok(decoded);
    }
    if is_avif(bytes) {
        return decode_avif(bytes);
    }
    if is_jxl(bytes) {
        return decode_jxl(bytes);
    }
    decode_with_image(bytes)
}

#[cfg(test)]
mod tests {
    use image::{
        ExtendedColorType, ImageEncoder, Rgb, RgbImage, Rgba, RgbaImage,
        codecs::{avif::AvifEncoder, jpeg::JpegEncoder},
    };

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
    fn webp_static_uses_libwebp_and_preserves_straight_alpha()
    -> Result<(), Box<dyn std::error::Error>> {
        let opaque = webp::Encoder::from_rgb(&[255, 0, 0, 0, 255, 0], 2, 1).encode_lossless();
        let decoded = decode_bgra8(&opaque)?;
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.bgra8, [0, 0, 255, 255, 0, 255, 0, 255]);

        let alpha = webp::Encoder::from_rgba(&[12, 34, 56, 78, 90, 12, 34, 200], 2, 1)
            .encode_lossless();
        let decoded_alpha = decode_bgra8(&alpha)?;
        assert_eq!((decoded_alpha.width, decoded_alpha.height), (2, 1));
        assert_eq!(decoded_alpha.bgra8, [56, 34, 12, 78, 34, 12, 90, 200]);
        Ok(())
    }

    #[test]
    fn avif_decodes_to_bgra() -> Result<(), Box<dyn std::error::Error>> {
        let img = RgbaImage::from_pixel(16, 16, Rgba([255, 0, 0, 255]));
        let mut avif = Vec::new();
        AvifEncoder::new_with_speed_quality(&mut avif, 10, 90).write_image(
            img.as_raw(),
            16,
            16,
            ExtendedColorType::Rgba8,
        )?;
        assert!(is_avif(&avif));
        let decoded = decode_bgra8(&avif)?;
        assert_eq!((decoded.width, decoded.height), (16, 16));
        assert_eq!(decoded.byte_len(), 16 * 16 * 4);
        // Red pixel in BGRA8: B small, G small, R high, A opaque.
        let [b, g, r, a] = [
            decoded.bgra8[0],
            decoded.bgra8[1],
            decoded.bgra8[2],
            decoded.bgra8[3],
        ];
        assert!(r >= 240 && g <= 15 && b <= 15 && a == 255);
        Ok(())
    }

    #[test]
    fn jxl_decodes_to_bgra_and_rejects_truncated() -> ImagingResult<()> {
        // Minimal valid 31-byte JPEG XL codestream.
        const VALID_JXL: &[u8] = &[
            0xff, 0x0a, 0x01, 0xc0, 0x08, 0x81, 0x04, 0x58, 0x00, 0x89, 0x1c, 0x28, 0x17, 0x2a,
            0x02, 0xce, 0x0f, 0x91, 0x33, 0x54, 0x00, 0xce, 0x51, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00,
        ];
        assert!(is_jxl(VALID_JXL));
        let decoded = decode_bgra8(VALID_JXL)?;
        assert!(decoded.width > 0 && decoded.height > 0);
        assert_eq!(
            decoded.byte_len(),
            (decoded.width as usize) * (decoded.height as usize) * 4
        );
        assert!(decode_bgra8(&[0xff, 0x0a]).is_err());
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
