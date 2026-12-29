use std::io::Cursor;

use image::{DynamicImage, ImageDecoder, ImageReader};
use jxl::api::{
    AlphaMode, Event, JxlColorType, JxlDataFormat, JxlDecoder, JxlDecoderOptions, JxlOutputBuffer,
    JxlPixelFormat, JxlSignature, check_signature,
};
use zune_core::{colorspace::ColorSpace as ZuneColorSpace, options::DecoderOptions};
use zune_jpeg::JpegDecoder;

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

fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8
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

fn expand<T>(src: &[T], convert: impl Fn(&T) -> [u8; 4]) -> Vec<u8> {
    let mut out = vec![0; src.len() * 4];
    for (dst, pixel) in out.as_chunks_mut::<4>().0.iter_mut().zip(src) {
        *dst = convert(pixel);
    }
    out
}

fn rgb_to_bgra(raw: &[u8]) -> Vec<u8> {
    expand(raw.as_chunks::<3>().0, |&[r, g, b]| [b, g, r, 255])
}

fn swap_red_blue(mut raw: Vec<u8>) -> Vec<u8> {
    for pixel in raw.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    raw
}

// Keep native pixels until the caller requests a BGRA buffer.
enum NativeImage {
    Standard(DynamicImage),
    WebP(webp::WebPImage),
    Avif(avif_decode::Image, u32, u32),
    Bgra(DecodedImage, bool),
}

const JPEG_MAX_DIMENSION: usize = u16::MAX as usize;

fn jpeg_probe_options(strict: bool) -> DecoderOptions {
    DecoderOptions::default()
        .set_strict_mode(strict)
        .set_max_width(JPEG_MAX_DIMENSION)
        .set_max_height(JPEG_MAX_DIMENSION)
}

fn decode_jpeg_direct(bytes: &[u8]) -> ImagingResult<Option<NativeImage>> {
    let mut probe = JpegDecoder::new_with_options(Cursor::new(bytes), jpeg_probe_options(false));
    if probe.decode_headers().is_err() {
        return Ok(None);
    }
    let Some((width, height)) = probe.dimensions() else {
        return Ok(None);
    };
    let width = u32::try_from(width).map_err(|_| ImagingError::InvalidDimensions(0, 0))?;
    let height = u32::try_from(height).map_err(|_| ImagingError::InvalidDimensions(0, 0))?;
    let pixels = pixel_count(width, height)?;
    let Some(input_cs) = probe.input_colorspace() else {
        return Ok(None);
    };
    let (out_cs, post_swap, expand_rgb) = match input_cs {
        ZuneColorSpace::YCbCr => (ZuneColorSpace::BGRA, false, false),
        ZuneColorSpace::Luma => (ZuneColorSpace::RGBA, false, false),
        ZuneColorSpace::CMYK | ZuneColorSpace::YCCK => (ZuneColorSpace::RGBA, true, false),
        ZuneColorSpace::RGB => (ZuneColorSpace::RGB, false, true),
        _ => return Ok(None),
    };
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(out_cs)
        .set_strict_mode(true)
        .set_max_width(width as usize)
        .set_max_height(height as usize);
    let mut decoder = JpegDecoder::new_with_options(Cursor::new(bytes), options);
    let Ok(raw) = decoder.decode() else {
        return Ok(None);
    };
    let expected = pixels * if expand_rgb { 3 } else { 4 };
    if raw.len() != expected {
        return Ok(None);
    }
    let bgra8 = if expand_rgb {
        rgb_to_bgra(&raw)
    } else if post_swap {
        swap_red_blue(raw)
    } else {
        raw
    };
    Ok(Some(NativeImage::Bgra(
        DecodedImage {
            width,
            height,
            bgra8,
        },
        true,
    )))
}

fn decode_webp_static(bytes: &[u8]) -> ImagingResult<Option<NativeImage>> {
    let features = webp::BitstreamFeatures::new(bytes)
        .ok_or_else(|| ImagingError::DecodeFailed("invalid WebP header".into()))?;
    let pixels = pixel_count(features.width(), features.height())?;
    if features.has_animation() {
        return Ok(None);
    }
    let decoded = webp::Decoder::new(bytes)
        .decode()
        .ok_or_else(|| ImagingError::DecodeFailed("libwebp decode failed".into()))?;
    let channels = if decoded.is_alpha() { 4 } else { 3 };
    if decoded.width() != features.width()
        || decoded.height() != features.height()
        || decoded.len() != pixels * channels
    {
        return Err(ImagingError::DecodeFailed(
            "unexpected WebP decoded buffer length".into(),
        ));
    }
    Ok(Some(NativeImage::WebP(decoded)))
}

struct Av1BitReader<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> Av1BitReader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> ImagingResult<bool> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let &byte = self
            .bytes
            .get(byte_idx)
            .ok_or_else(|| ImagingError::DecodeFailed("truncated AV1 sequence header".into()))?;
        self.bit_pos += 1;
        Ok(((byte >> bit_idx) & 1) != 0)
    }

    fn read_bits(&mut self, count: u8) -> ImagingResult<u32> {
        let mut value = 0_u32;
        for _ in 0..count {
            value = (value << 1) | u32::from(self.read_bit()?);
        }
        Ok(value)
    }

    fn skip_bits(&mut self, count: usize) -> ImagingResult<()> {
        let end = self
            .bit_pos
            .checked_add(count)
            .ok_or_else(|| ImagingError::DecodeFailed("AV1 bit offset overflow".into()))?;
        let total_bits = self
            .bytes
            .len()
            .checked_mul(8)
            .ok_or_else(|| ImagingError::DecodeFailed("AV1 buffer too large".into()))?;
        if end > total_bits {
            return Err(ImagingError::DecodeFailed(
                "truncated AV1 sequence header".into(),
            ));
        }
        self.bit_pos = end;
        Ok(())
    }

    /// AV1 §4.10.3 `uvlc()`.
    fn read_uvlc(&mut self) -> ImagingResult<u32> {
        let mut leading_zeros = 0_u8;
        while !self.read_bit()? {
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return Ok(u32::MAX);
            }
        }
        if leading_zeros == 0 {
            return Ok(0);
        }
        let value = self.read_bits(leading_zeros)?;
        Ok(((1_u32 << leading_zeros) - 1).wrapping_add(value))
    }
}

/// AV1 §4.10.5 `leb128()` (up to 8 bytes, value < 2^32).
fn read_av1_uleb128(data: &mut &[u8]) -> ImagingResult<usize> {
    let mut value = 0_u64;
    for i in 0..8_u32 {
        let (&byte, rest) = data
            .split_first()
            .ok_or_else(|| ImagingError::DecodeFailed("truncated AV1 OBU size".into()))?;
        *data = rest;
        value |= u64::from(byte & 0x7F) << (i * 7);
        if (byte & 0x80) == 0 {
            if value > u64::from(u32::MAX) {
                return Err(ImagingError::DecodeFailed("AV1 OBU size overflow".into()));
            }
            return usize::try_from(value)
                .map_err(|_| ImagingError::DecodeFailed("AV1 OBU size overflow".into()));
        }
    }
    Err(ImagingError::DecodeFailed("invalid AV1 LEB128 size".into()))
}

/// Parse `max_frame_width` and `max_frame_height` from an AV1 Sequence Header OBU
/// payload per AV1 §5.5.1 (including non-reduced headers with `timing_info` and
/// `decoder_model_info` that `avif-parse` rejects).
fn parse_av1_sequence_header_dimensions(payload: &[u8]) -> ImagingResult<(u32, u32)> {
    let mut bits = Av1BitReader::new(payload);
    let seq_profile = bits.read_bits(3)?;
    if seq_profile > 2 {
        return Err(ImagingError::DecodeFailed(
            "invalid AV1 sequence profile".into(),
        ));
    }
    let still_picture = bits.read_bit()?;
    let reduced_still_picture_header = bits.read_bit()?;
    if reduced_still_picture_header && !still_picture {
        return Err(ImagingError::DecodeFailed(
            "invalid AV1 still picture flags".into(),
        ));
    }

    if reduced_still_picture_header {
        bits.skip_bits(5)?; // seq_level_idx[0]
    } else {
        let timing_info_present = bits.read_bit()?;
        let mut decoder_model_info_present = false;
        let mut buffer_delay_length = 0_usize;
        if timing_info_present {
            bits.skip_bits(64)?; // num_units_in_display_tick + time_scale
            let equal_picture_interval = bits.read_bit()?;
            if equal_picture_interval && bits.read_uvlc()? == u32::MAX {
                return Err(ImagingError::DecodeFailed("invalid AV1 timing info".into()));
            }
            decoder_model_info_present = bits.read_bit()?;
            if decoder_model_info_present {
                buffer_delay_length = (bits.read_bits(5)? as usize) + 1;
                // num_units_in_decoding_tick (32) + buffer_removal_time_length_minus_1 (5)
                // + frame_presentation_time_length_minus_1 (5)
                bits.skip_bits(42)?;
            }
        }
        let initial_display_delay_present = bits.read_bit()?;
        let operating_points_cnt = bits.read_bits(5)? + 1;
        for _ in 0..operating_points_cnt {
            bits.skip_bits(12)?; // operating_point_idc[i]
            let seq_level_idx = bits.read_bits(5)?;
            if seq_level_idx > 7 {
                bits.skip_bits(1)?; // seq_tier[i]
            }
            if decoder_model_info_present && bits.read_bit()? {
                // decoder_buffer_delay + encoder_buffer_delay + low_delay_mode_flag
                bits.skip_bits(buffer_delay_length * 2 + 1)?;
            }
            if initial_display_delay_present && bits.read_bit()? {
                bits.skip_bits(4)?; // initial_display_delay_minus_1[i]
            }
        }
    }

    let frame_width_bits = (bits.read_bits(4)? as u8) + 1;
    let frame_height_bits = (bits.read_bits(4)? as u8) + 1;
    let max_frame_width = bits.read_bits(frame_width_bits)? + 1;
    let max_frame_height = bits.read_bits(frame_height_bits)? + 1;
    Ok((max_frame_width, max_frame_height))
}

fn preflight_av1_item_dimensions(mut data: &[u8]) -> ImagingResult<()> {
    const OBU_SEQUENCE_HEADER: u8 = 1;

    let mut saw_sequence_header = false;
    while !data.is_empty() {
        let (&header, rest) = data
            .split_first()
            .ok_or_else(|| ImagingError::DecodeFailed("empty AV1 OBU".into()))?;
        data = rest;
        if (header & 0x80) != 0 {
            return Err(ImagingError::DecodeFailed(
                "invalid AV1 OBU forbidden bit".into(),
            ));
        }
        let obu_type = (header >> 3) & 0x0F;
        let has_extension = (header & 0x04) != 0;
        let has_size_field = (header & 0x02) != 0;
        if has_extension {
            let (_, rest) = data
                .split_first()
                .ok_or_else(|| ImagingError::DecodeFailed("truncated AV1 OBU extension".into()))?;
            data = rest;
        }
        let payload = if has_size_field {
            let size = read_av1_uleb128(&mut data)?;
            let payload = data
                .get(..size)
                .ok_or_else(|| ImagingError::DecodeFailed("truncated AV1 OBU payload".into()))?;
            data = data
                .get(size..)
                .ok_or_else(|| ImagingError::DecodeFailed("truncated AV1 OBU payload".into()))?;
            payload
        } else {
            let payload = data;
            data = &[];
            payload
        };

        if obu_type == OBU_SEQUENCE_HEADER {
            let (width, height) = parse_av1_sequence_header_dimensions(payload)?;
            pixel_count(width, height)?;
            saw_sequence_header = true;
        }
    }

    if !saw_sequence_header {
        return Err(ImagingError::DecodeFailed(
            "AVIF item missing AV1 sequence header".into(),
        ));
    }
    Ok(())
}

fn preflight_avif_dimensions(bytes: &[u8]) -> ImagingResult<()> {
    let avif = avif_parse::read_avif(&mut Cursor::new(bytes))
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;
    preflight_av1_item_dimensions(&avif.primary_item)?;
    if let Some(alpha_item) = avif.alpha_item.as_deref() {
        preflight_av1_item_dimensions(alpha_item)?;
    }
    Ok(())
}

fn decode_avif(bytes: &[u8]) -> ImagingResult<NativeImage> {
    preflight_avif_dimensions(bytes)?;
    let decoder = avif_decode::Decoder::from_avif(bytes)
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;
    let image = decoder
        .to_image()
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;
    let (w, h, len) = match &image {
        avif_decode::Image::Rgba8(i) => (i.width(), i.height(), i.buf().len()),
        avif_decode::Image::Rgb8(i) => (i.width(), i.height(), i.buf().len()),
        avif_decode::Image::Rgba16(i) => (i.width(), i.height(), i.buf().len()),
        avif_decode::Image::Rgb16(i) => (i.width(), i.height(), i.buf().len()),
        avif_decode::Image::Gray8(i) => (i.width(), i.height(), i.buf().len()),
        avif_decode::Image::Gray16(i) => (i.width(), i.height(), i.buf().len()),
    };
    let width = u32::try_from(w).map_err(|_| ImagingError::InvalidDimensions(0, 0))?;
    let height = u32::try_from(h).map_err(|_| ImagingError::InvalidDimensions(0, 0))?;
    if pixel_count(width, height)? != len {
        return Err(ImagingError::DecodeFailed(
            "unexpected AVIF decoded buffer length".into(),
        ));
    }
    Ok(NativeImage::Avif(image, width, height))
}

fn avif_to_bgra(image: avif_decode::Image) -> (Vec<u8>, bool) {
    use avif_decode::Image;
    let opaque = !matches!(image, Image::Rgba8(_) | Image::Rgba16(_));
    let bgra = match image {
        Image::Rgba8(i) => expand(i.buf(), |p| [p.b, p.g, p.r, p.a]),
        Image::Rgb8(i) => expand(i.buf(), |p| [p.b, p.g, p.r, 255]),
        Image::Rgba16(i) => expand(i.buf(), |p| [p.b, p.g, p.r, p.a].map(|c| (c >> 8) as u8)),
        Image::Rgb16(i) => expand(i.buf(), |p| {
            [p.b, p.g, p.r, u16::MAX].map(|c| (c >> 8) as u8)
        }),
        Image::Gray8(i) => expand(i.buf(), |p| {
            let v = p.value();
            [v, v, v, 255]
        }),
        Image::Gray16(i) => expand(i.buf(), |p| {
            let v = (p.value() >> 8) as u8;
            [v, v, v, 255]
        }),
    };
    (bgra, opaque)
}

fn decode_jxl(bytes: &[u8]) -> ImagingResult<NativeImage> {
    let mut options = JxlDecoderOptions::default();
    options.alpha_mode = AlphaMode::Unpremultiplied;
    options.sample_limit = usize::try_from(MAX_PIXELS.saturating_mul(4)).ok();
    let mut decoder = JxlDecoder::new(options);
    let mut input = bytes;

    let mut dimensions: Option<(u32, u32)> = None;
    let mut opaque = false;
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
                opaque = info.extra_channels.is_empty();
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
                return Ok(NativeImage::Bgra(
                    DecodedImage {
                        width,
                        height,
                        bgra8,
                    },
                    opaque,
                ));
            }
            Event::NeedMoreInput { .. } => {
                return Err(ImagingError::DecodeFailed("truncated JXL stream".into()));
            }
        }
    }
}

fn decode_with_image(bytes: &[u8]) -> ImagingResult<NativeImage> {
    let mut decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?
        .into_decoder()
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;
    let (width, height) = decoder.dimensions();
    pixel_count(width, height)?;
    // Preserve ImageReader::decode's allocation budget for high bit depths.
    let mut limits = image::Limits::default();
    limits
        .reserve(decoder.total_bytes())
        .and_then(|()| decoder.set_limits(limits))
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;
    DynamicImage::from_decoder(decoder)
        .map(NativeImage::Standard)
        .map_err(|err| ImagingError::DecodeFailed(err.to_string()))
}

fn decode_native(bytes: &[u8]) -> ImagingResult<NativeImage> {
    if is_jpeg(bytes)
        && let Some(decoded) = decode_jpeg_direct(bytes)?
    {
        return Ok(decoded);
    }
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

fn ends_with_jpeg_eoi(bytes: &[u8]) -> bool {
    let Some(end) = bytes.iter().rposition(|&b| !matches!(b, 0x00 | 0xFF)) else {
        return false;
    };
    bytes
        .get(..=end)
        .is_some_and(|trimmed| trimmed.ends_with(&[0xFF, 0xD9]))
}

/// Check dimensions and decode the image without unnecessary BGRA conversion.
/// Rejects truncated JPEG entropy streams while still accepting tall webtoon
/// dimensions (up to `MAX_PIXELS`) and recoverable header padding.
pub fn validate_image_bytes(bytes: &[u8]) -> ImagingResult<()> {
    if is_jpeg(bytes) {
        let mut lenient_probe =
            JpegDecoder::new_with_options(Cursor::new(bytes), jpeg_probe_options(false));
        lenient_probe
            .decode_headers()
            .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;
        let (width, height) = lenient_probe
            .dimensions()
            .ok_or_else(|| ImagingError::DecodeFailed("missing JPEG dimensions".into()))?;
        let width = u32::try_from(width).map_err(|_| ImagingError::InvalidDimensions(0, 0))?;
        let height = u32::try_from(height).map_err(|_| ImagingError::InvalidDimensions(0, 0))?;
        pixel_count(width, height)?;

        let strict_headers_ok =
            JpegDecoder::new_with_options(Cursor::new(bytes), jpeg_probe_options(true))
                .decode_headers()
                .is_ok();
        let strict_options = DecoderOptions::default()
            .set_strict_mode(true)
            .set_max_width(width as usize)
            .set_max_height(height as usize);
        if JpegDecoder::new_with_options(Cursor::new(bytes), strict_options)
            .decode()
            .is_ok()
        {
            return Ok(());
        }
        // If strict header parsing itself failed (e.g. extra padding bytes between
        // markers), allow lenient decode only when the stream actually ends with
        // an EOI marker (ignoring trailing 0x00/0xFF padding), not an embedded
        // EXIF thumbnail EOI.
        if !strict_headers_ok && ends_with_jpeg_eoi(bytes) {
            let lenient_options = DecoderOptions::default()
                .set_strict_mode(false)
                .set_max_width(width as usize)
                .set_max_height(height as usize);
            JpegDecoder::new_with_options(Cursor::new(bytes), lenient_options)
                .decode()
                .map_err(|err| ImagingError::DecodeFailed(err.to_string()))?;
            return Ok(());
        }
        return Err(ImagingError::DecodeFailed(
            "invalid or truncated JPEG stream".into(),
        ));
    }
    decode_native(bytes).map(drop)
}

pub fn decode_bgra8(bytes: &[u8]) -> ImagingResult<DecodedImage> {
    decode_bgra8_with_opacity(bytes).map(|(image, _)| image)
}

pub(crate) fn decode_bgra8_with_opacity(bytes: &[u8]) -> ImagingResult<(DecodedImage, bool)> {
    let (width, height, bgra8, opaque) = match decode_native(bytes)? {
        NativeImage::Standard(image) => {
            let (width, height) = (image.width(), image.height());
            let opaque = !image.color().has_alpha();
            let bgra = match image {
                DynamicImage::ImageRgb8(i) => rgb_to_bgra(i.as_raw()),
                DynamicImage::ImageRgba8(i) => swap_red_blue(i.into_raw()),
                DynamicImage::ImageLuma8(i) => expand(i.as_raw(), |&v| [v, v, v, 255]),
                DynamicImage::ImageLumaA8(i) => {
                    expand(i.as_raw().as_chunks::<2>().0, |&[v, a]| [v, v, v, a])
                }
                other => swap_red_blue(other.into_rgba8().into_raw()),
            };
            (width, height, bgra, opaque)
        }
        NativeImage::WebP(i) => {
            let bgra = if i.is_alpha() {
                expand(i.as_chunks::<4>().0, |&[r, g, b, a]| [b, g, r, a])
            } else {
                rgb_to_bgra(&i)
            };
            (i.width(), i.height(), bgra, !i.is_alpha())
        }
        NativeImage::Avif(i, w, h) => {
            let (bgra, opaque) = avif_to_bgra(i);
            (w, h, bgra, opaque)
        }
        NativeImage::Bgra(image, opaque) => return Ok((image, opaque)),
    };
    Ok((
        DecodedImage {
            width,
            height,
            bgra8,
        },
        opaque,
    ))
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
    fn grayscale_and_high_depth_png() -> Result<(), Box<dyn std::error::Error>> {
        for (image, expected, opaque) in [
            (
                DynamicImage::ImageLuma8(image::GrayImage::from_pixel(2, 1, image::Luma([37]))),
                [37, 37, 37, 255],
                true,
            ),
            (
                DynamicImage::ImageLumaA8(image::GrayAlphaImage::from_pixel(
                    2,
                    1,
                    image::LumaA([56, 78]),
                )),
                [56, 56, 56, 78],
                false,
            ),
            (
                DynamicImage::ImageRgba16(image::ImageBuffer::from_pixel(
                    2,
                    1,
                    Rgba([0x1212, 0x3434, 0x5656, 0x7878]),
                )),
                [0x56, 0x34, 0x12, 0x78],
                false,
            ),
        ] {
            let mut out = Cursor::new(Vec::new());
            image.write_to(&mut out, image::ImageFormat::Png)?;
            let (decoded, flag) = decode_bgra8_with_opacity(out.get_ref())?;
            assert_eq!(decoded.bgra8, expected.repeat(2));
            assert_eq!(flag, opaque);
        }
        Ok(())
    }

    #[test]
    fn validation_requires_decodable_pixels() -> Result<(), Box<dyn std::error::Error>> {
        let bytes = png(8, 8, [1, 2, 3, 4])?;
        validate_image_bytes(&bytes)?;
        assert!(validate_image_bytes(&bytes[..33]).is_err());
        assert!(validate_image_bytes(b"broken").is_err());
        Ok(())
    }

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
        validate_image_bytes(&opaque)?;
        let (decoded, is_opaque) = decode_bgra8_with_opacity(&opaque)?;
        assert!(is_opaque);
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.bgra8, [0, 0, 255, 255, 0, 255, 0, 255]);

        let alpha =
            webp::Encoder::from_rgba(&[12, 34, 56, 78, 90, 12, 34, 200], 2, 1).encode_lossless();
        let (decoded_alpha, is_opaque) = decode_bgra8_with_opacity(&alpha)?;
        assert!(!is_opaque);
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
        validate_image_bytes(&avif)?;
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
        validate_image_bytes(VALID_JXL)?;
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
            validate_image_bytes(&bytes),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));
        assert!(matches!(
            decode_bgra8(&bytes),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));
        Ok(())
    }

    #[test]
    fn direct_jpeg_matches_image_for_ycbcr_and_grayscale() -> Result<(), Box<dyn std::error::Error>>
    {
        let rgb = RgbImage::from_fn(16, 8, |x, y| {
            Rgb([(x * 16) as u8, (y * 32) as u8, ((x + y) * 10) as u8])
        });
        let mut rgb_jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut rgb_jpeg, 90).encode(
            rgb.as_raw(),
            16,
            8,
            ExtendedColorType::Rgb8,
        )?;
        let (direct_rgb, opaque_rgb) = decode_bgra8_with_opacity(&rgb_jpeg)?;
        assert!(opaque_rgb);
        let fallback_rgb = match decode_with_image(&rgb_jpeg)? {
            NativeImage::Standard(DynamicImage::ImageRgb8(i)) => rgb_to_bgra(i.as_raw()),
            _ => return Err("expected RGB8 fallback".into()),
        };
        assert_eq!(direct_rgb.bgra8, fallback_rgb);

        let gray = image::GrayImage::from_fn(16, 8, |x, y| {
            image::Luma([((x * 11 + y * 19) & 0xff) as u8])
        });
        let mut gray_jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut gray_jpeg, 90).encode(
            gray.as_raw(),
            16,
            8,
            ExtendedColorType::L8,
        )?;
        let (direct_gray, opaque_gray) = decode_bgra8_with_opacity(&gray_jpeg)?;
        assert!(opaque_gray);
        let fallback_gray = match decode_with_image(&gray_jpeg)? {
            NativeImage::Standard(DynamicImage::ImageLuma8(i)) => {
                expand(i.as_raw(), |&v| [v, v, v, 255])
            }
            _ => return Err("expected Luma8 fallback".into()),
        };
        assert_eq!(direct_gray.bgra8, fallback_gray);

        // Truncated JPEG must be rejected by strict validation and never emit translucent pixels.
        let truncated = &rgb_jpeg[..rgb_jpeg.len() - 8];
        assert!(validate_image_bytes(truncated).is_err());
        if let Ok(decoded) = decode_bgra8(truncated) {
            assert!(
                decoded
                    .bgra8
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel[3] == 255)
            );
        }

        // Tall webtoon-style JPEG (>16,384 px tall, well under MAX_PIXELS) must pass both decode and validation.
        let tall = RgbImage::from_pixel(8, 17_000, Rgb([12, 34, 56]));
        let mut tall_jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut tall_jpeg, 80).encode(
            tall.as_raw(),
            8,
            17_000,
            ExtendedColorType::Rgb8,
        )?;
        validate_image_bytes(&tall_jpeg)?;
        let tall_decoded = decode_bgra8(&tall_jpeg)?;
        assert_eq!((tall_decoded.width, tall_decoded.height), (8, 17_000));

        // Recoverable extra padding bytes between APP0 and next marker should still validate and decode.
        if rgb_jpeg.len() > 20 && rgb_jpeg[2..4] == [0xFF, 0xE0] {
            let app0_len = u16::from_be_bytes([rgb_jpeg[4], rgb_jpeg[5]]) as usize;
            let split = 4 + app0_len;
            let mut padded = Vec::with_capacity(rgb_jpeg.len() + 2);
            padded.extend_from_slice(&rgb_jpeg[..split]);
            padded.extend_from_slice(&[0x00, 0x00]);
            padded.extend_from_slice(&rgb_jpeg[split..]);
            validate_image_bytes(&padded)?;
            assert_eq!(decode_bgra8(&padded)?.width, 16);
        }
        Ok(())
    }

    fn iso_box(kind: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(8 + payload.len()).unwrap_or(u32::MAX);
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(payload);
        out
    }

    fn iso_fullbox(kind: [u8; 4], version: u8, flags: [u8; 3], payload: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(4 + payload.len());
        body.push(version);
        body.extend_from_slice(&flags);
        body.extend_from_slice(payload);
        iso_box(kind, &body)
    }

    /// Minimal AV1 Sequence Header OBU (reduced still picture header, profile 0)
    /// advertising the requested `width` and `height` (both in `1..=65536`).
    fn av1_sequence_header_obu(width: u32, height: u32) -> Vec<u8> {
        let mut bits: u64 = 0;
        let mut bit_len: u32 = 0;
        let mut push = |value: u64, count: u32| {
            bits = (bits << count) | (value & ((1_u64 << count) - 1));
            bit_len += count;
        };
        push(0, 3); // seq_profile = 0
        push(1, 1); // still_picture = true
        push(1, 1); // reduced_still_picture_header = true
        push(0, 5); // seq_level_idx = 0
        push(15, 4); // frame_width_bits_minus_1 = 15 (16 bits)
        push(15, 4); // frame_height_bits_minus_1 = 15 (16 bits)
        push(u64::from(width - 1), 16);
        push(u64::from(height - 1), 16);
        push(0, 6); // superblock, filter_intra, intra_edge_filter, superres, cdef, restoration
        push(0, 7); // color_config: 8-bit, non-mono, no desc, range=0, chroma_pos=0, sep_uv=0
        push(0, 1); // film_grain_params_present = false
        assert_eq!(bit_len, 64);

        let mut obu = Vec::with_capacity(10);
        obu.push(0x0A); // OBU_SEQUENCE_HEADER with size field
        obu.push(8); // leb128 payload size
        obu.extend_from_slice(&bits.to_be_bytes());
        obu
    }

    fn minimal_avif(primary_obu: &[u8], alpha_obu: Option<&[u8]>) -> Vec<u8> {
        let ftyp = iso_box(*b"ftyp", b"avif\0\0\0\0avif");
        let pitm = iso_fullbox(*b"pitm", 0, [0; 3], &1_u16.to_be_bytes());

        let mut infe_items = Vec::new();
        let mut infe1 = Vec::new();
        infe1.extend_from_slice(&1_u16.to_be_bytes());
        infe1.extend_from_slice(&0_u16.to_be_bytes());
        infe1.extend_from_slice(b"av01");
        infe_items.extend_from_slice(&iso_fullbox(*b"infe", 2, [0; 3], &infe1));
        if alpha_obu.is_some() {
            let mut infe2 = Vec::new();
            infe2.extend_from_slice(&2_u16.to_be_bytes());
            infe2.extend_from_slice(&0_u16.to_be_bytes());
            infe2.extend_from_slice(b"av01");
            infe_items.extend_from_slice(&iso_fullbox(*b"infe", 2, [0; 3], &infe2));
        }
        let item_count: u16 = if alpha_obu.is_some() { 2 } else { 1 };
        let mut iinf_body = Vec::new();
        iinf_body.extend_from_slice(&item_count.to_be_bytes());
        iinf_body.extend_from_slice(&infe_items);
        let iinf = iso_fullbox(*b"iinf", 0, [0; 3], &iinf_body);

        let mut extra_meta = Vec::new();
        if alpha_obu.is_some() {
            let mut auxl_body = Vec::new();
            auxl_body.extend_from_slice(&2_u16.to_be_bytes()); // from_item_id = 2
            auxl_body.extend_from_slice(&1_u16.to_be_bytes()); // reference_count = 1
            auxl_body.extend_from_slice(&1_u16.to_be_bytes()); // to_item_id = 1
            let iref = iso_fullbox(*b"iref", 0, [0; 3], &iso_box(*b"auxl", &auxl_body));

            let auxc = iso_fullbox(
                *b"auxC",
                0,
                [0; 3],
                b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha\0",
            );
            let ipco = iso_box(*b"ipco", &auxc);
            let mut ipma_body = Vec::new();
            ipma_body.extend_from_slice(&1_u32.to_be_bytes()); // entry_count = 1
            ipma_body.extend_from_slice(&2_u16.to_be_bytes()); // item_id = 2
            ipma_body.push(1); // association_count = 1
            ipma_body.push(0x81); // essential=1, property_index=1
            let ipma = iso_fullbox(*b"ipma", 0, [0; 3], &ipma_body);
            let mut iprp_body = Vec::new();
            iprp_body.extend_from_slice(&ipco);
            iprp_body.extend_from_slice(&ipma);
            let iprp = iso_box(*b"iprp", &iprp_body);

            extra_meta.extend_from_slice(&iref);
            extra_meta.extend_from_slice(&iprp);
        }

        let build_meta = |primary_offset: u32, alpha_offset: u32| {
            let mut iloc_body = vec![0x44, 0x00]; // offset_size=4, length_size=4, base=0
            iloc_body.extend_from_slice(&item_count.to_be_bytes());
            // Item 1 (primary)
            iloc_body.extend_from_slice(&1_u16.to_be_bytes());
            iloc_body.extend_from_slice(&0_u16.to_be_bytes()); // data_reference_index
            iloc_body.extend_from_slice(&1_u16.to_be_bytes()); // extent_count
            iloc_body.extend_from_slice(&primary_offset.to_be_bytes());
            iloc_body.extend_from_slice(&(primary_obu.len() as u32).to_be_bytes());
            if let Some(alpha) = alpha_obu {
                iloc_body.extend_from_slice(&2_u16.to_be_bytes());
                iloc_body.extend_from_slice(&0_u16.to_be_bytes());
                iloc_body.extend_from_slice(&1_u16.to_be_bytes());
                iloc_body.extend_from_slice(&alpha_offset.to_be_bytes());
                iloc_body.extend_from_slice(&(alpha.len() as u32).to_be_bytes());
            }
            let iloc = iso_fullbox(*b"iloc", 0, [0; 3], &iloc_body);

            let mut meta_body = Vec::new();
            meta_body.extend_from_slice(&pitm);
            meta_body.extend_from_slice(&iinf);
            meta_body.extend_from_slice(&iloc);
            meta_body.extend_from_slice(&extra_meta);
            iso_fullbox(*b"meta", 0, [0; 3], &meta_body)
        };

        let placeholder_meta = build_meta(0, 0);
        let mdat_payload_offset = (ftyp.len() + placeholder_meta.len() + 8) as u32;
        let meta = build_meta(
            mdat_payload_offset,
            mdat_payload_offset + primary_obu.len() as u32,
        );
        let mut mdat_payload = primary_obu.to_vec();
        if let Some(alpha) = alpha_obu {
            mdat_payload.extend_from_slice(alpha);
        }
        let mdat = iso_box(*b"mdat", &mdat_payload);

        let mut avif = Vec::with_capacity(ftyp.len() + meta.len() + mdat.len());
        avif.extend_from_slice(&ftyp);
        avif.extend_from_slice(&meta);
        avif.extend_from_slice(&mdat);
        avif
    }

    /// Non-reduced AV1 Sequence Header OBU with `timing_info_present_flag == 1`,
    /// `equal_picture_interval == 1`, `decoder_model_info_present_flag == 1`,
    /// `initial_display_delay_present_flag == 1`, and multiple operating points.
    fn av1_timing_sequence_header_obu(width: u32, height: u32) -> Vec<u8> {
        let mut payload = Vec::new();
        let mut cur_byte = 0_u8;
        let mut cur_bits = 0_u8;
        let mut push = |value: u32, count: u8| {
            for shift in (0..count).rev() {
                cur_byte = (cur_byte << 1) | (((value >> shift) & 1) as u8);
                cur_bits += 1;
                if cur_bits == 8 {
                    payload.push(cur_byte);
                    cur_byte = 0;
                    cur_bits = 0;
                }
            }
        };

        push(0, 3); // seq_profile = 0
        push(1, 1); // still_picture = true
        push(0, 1); // reduced_still_picture_header = false
        push(1, 1); // timing_info_present_flag = true
        push(1, 32); // num_units_in_display_tick = 1
        push(24, 32); // time_scale = 24
        push(1, 1); // equal_picture_interval = true
        push(0b010, 3); // num_ticks_per_picture_minus_1 = uvlc(1) -> "01" + "0"
        push(1, 1); // decoder_model_info_present_flag = true
        push(7, 5); // buffer_delay_length_minus_1 = 7 (8 bits)
        push(1, 32); // num_units_in_decoding_tick = 1
        push(3, 5); // buffer_removal_time_length_minus_1 = 3
        push(3, 5); // frame_presentation_time_length_minus_1 = 3
        push(1, 1); // initial_display_delay_present_flag = true
        push(1, 5); // operating_points_cnt_minus_1 = 1 (2 operating points)

        // Operating point 0: seq_level_idx = 4 (<= 7, no tier), decoder_model present, display delay absent
        push(0, 12); // operating_point_idc
        push(4, 5); // seq_level_idx <= 7
        push(1, 1); // decoder_model_present_for_this_op = true
        push(10, 8); // decoder_buffer_delay
        push(20, 8); // encoder_buffer_delay
        push(0, 1); // low_delay_mode_flag
        push(0, 1); // initial_display_delay_present_for_this_op = false

        // Operating point 1: seq_level_idx = 12 (> 7, tier present), decoder_model absent, display delay present
        push(0, 12); // operating_point_idc
        push(12, 5); // seq_level_idx > 7
        push(1, 1); // seq_tier = 1
        push(0, 1); // decoder_model_present_for_this_op = false
        push(1, 1); // initial_display_delay_present_for_this_op = true
        push(5, 4); // initial_display_delay_minus_1 = 5

        // Frame dimensions
        push(15, 4); // frame_width_bits_minus_1 = 15 (16 bits)
        push(15, 4); // frame_height_bits_minus_1 = 15 (16 bits)
        push(width - 1, 16);
        push(height - 1, 16);

        if cur_bits > 0 {
            payload.push(cur_byte << (8 - cur_bits));
        }

        let mut obu = Vec::with_capacity(2 + payload.len());
        obu.push(0x0A); // OBU_SEQUENCE_HEADER with size field
        obu.push(payload.len() as u8);
        obu.extend_from_slice(&payload);
        obu
    }

    #[test]
    fn avif_rejects_oversized_sequence_header_before_decoding() {
        let oversized_primary = minimal_avif(&av1_sequence_header_obu(20_000, 15_000), None);
        assert!(is_avif(&oversized_primary));
        assert!(matches!(
            validate_image_bytes(&oversized_primary),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));
        assert!(matches!(
            decode_bgra8(&oversized_primary),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));

        let oversized_alpha = minimal_avif(
            &av1_sequence_header_obu(16, 16),
            Some(&av1_sequence_header_obu(20_000, 15_000)),
        );
        assert!(matches!(
            validate_image_bytes(&oversized_alpha),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));
        assert!(matches!(
            decode_bgra8(&oversized_alpha),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));
    }

    #[test]
    fn avif_preflight_scans_all_sequence_headers_and_handles_timing_info() -> ImagingResult<()> {
        // 16×16 decoy Sequence Header + Temporal Delimiter + 20000×15000 real Sequence Header
        let mut multi_seq = av1_sequence_header_obu(16, 16);
        multi_seq.extend_from_slice(&[0x12, 0x00]); // OBU_TEMPORAL_DELIMITER (size = 0)
        multi_seq.extend_from_slice(&av1_sequence_header_obu(20_000, 15_000));
        let multi_seq_avif = minimal_avif(&multi_seq, None);
        assert!(matches!(
            validate_image_bytes(&multi_seq_avif),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));
        assert!(matches!(
            decode_bgra8(&multi_seq_avif),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));

        // Non-reduced Sequence Header with timing_info_present_flag == 1 and valid dimensions
        // must pass preflight (not falsely rejected as Unsupported).
        let valid_timing = minimal_avif(&av1_timing_sequence_header_obu(640, 480), None);
        preflight_avif_dimensions(&valid_timing)?;

        // Same timing_info header with oversized dimensions must be rejected as InvalidDimensions.
        let oversized_timing = minimal_avif(&av1_timing_sequence_header_obu(20_000, 15_000), None);
        assert!(matches!(
            preflight_avif_dimensions(&oversized_timing),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));
        assert!(matches!(
            validate_image_bytes(&oversized_timing),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));
        assert!(matches!(
            decode_bgra8(&oversized_timing),
            Err(ImagingError::InvalidDimensions(20_000, 15_000))
        ));
        Ok(())
    }

    #[test]
    fn jpeg_lenient_validation_rejects_truncated_scan_with_exif_thumbnail_eoi()
    -> Result<(), Box<dyn std::error::Error>> {
        let img = RgbImage::from_fn(64, 64, |x, y| {
            Rgb([
                ((x * 17 + y * 5) & 0xff) as u8,
                ((x * 3 + y * 29) & 0xff) as u8,
                ((x * 13 + y * 11) & 0xff) as u8,
            ])
        });
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 90).encode(
            img.as_raw(),
            64,
            64,
            ExtendedColorType::Rgb8,
        )?;

        // Build an APP1 EXIF segment containing an embedded thumbnail with its own SOI/EOI,
        // followed by extra 0x00 header padding that forces strict header parsing to fail.
        let mut app1_payload = b"Exif\0\0".to_vec();
        app1_payload.extend_from_slice(&[0xFF, 0xD8, 0x01, 0x02, 0xFF, 0xD9]);
        let app1_len = u16::try_from(app1_payload.len() + 2)?;

        let mut with_exif_and_padding = Vec::with_capacity(jpeg.len() + app1_payload.len() + 6);
        with_exif_and_padding.extend_from_slice(&jpeg[..2]); // SOI
        with_exif_and_padding.extend_from_slice(&[0xFF, 0xE1]);
        with_exif_and_padding.extend_from_slice(&app1_len.to_be_bytes());
        with_exif_and_padding.extend_from_slice(&app1_payload);
        with_exif_and_padding.extend_from_slice(&[0x00, 0x00]); // triggers lenient path
        with_exif_and_padding.extend_from_slice(&jpeg[2..]);

        // Sanity check: strict header parsing fails while complete stream still validates.
        assert!(
            JpegDecoder::new_with_options(
                Cursor::new(&with_exif_and_padding),
                jpeg_probe_options(true),
            )
            .decode_headers()
            .is_err()
        );
        validate_image_bytes(&with_exif_and_padding)?;

        let mut trailing_padded = with_exif_and_padding.clone();
        trailing_padded.extend_from_slice(&[0x00, 0xFF, 0x00]);
        validate_image_bytes(&trailing_padded)?;

        // Truncate the main scan so the real EOI is missing, leaving only the EXIF thumbnail's EOI.
        let truncated = &with_exif_and_padding[..with_exif_and_padding.len() - 16];
        assert!(truncated.windows(2).any(|m| m == [0xFF, 0xD9]));
        assert!(matches!(
            validate_image_bytes(truncated),
            Err(ImagingError::DecodeFailed(_))
        ));

        let mut truncated_with_trailing_padding = truncated.to_vec();
        truncated_with_trailing_padding.extend_from_slice(&[0x00, 0xFF, 0x00]);
        assert!(matches!(
            validate_image_bytes(&truncated_with_trailing_padding),
            Err(ImagingError::DecodeFailed(_))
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
