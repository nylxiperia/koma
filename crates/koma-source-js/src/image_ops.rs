use crate::{SourceJsError, SourceJsResult};
use image::{
    ImageReader, RgbaImage,
    codecs::png::{CompressionType, FilterType, PngEncoder},
    imageops,
};
use serde_json::{Value, json};
use std::io::Cursor;

const MAX_BYTES: u64 = 256 * 1024 * 1024;
#[derive(Default)]
pub struct Images {
    images: Vec<RgbaImage>,
    used: u64,
}

fn invalid() -> SourceJsError {
    SourceJsError::Invalid("invalid image operation, dimensions or handle".into())
}

fn number(message: &Value, key: &str) -> SourceJsResult<u32> {
    message[key]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(invalid)
}

fn check_region(src: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> SourceJsResult<()> {
    if w == 0
        || h == 0
        || u64::from(x) + u64::from(w) > u64::from(src.width())
        || u64::from(y) + u64::from(h) > u64::from(src.height())
    {
        return Err(invalid());
    }
    Ok(())
}

fn blit(
    src: &RgbaImage,
    dst: &mut RgbaImage,
    (sx, sy): (u32, u32),
    (x, y): (u32, u32),
    (w, h): (u32, u32),
) {
    let width = w.min(dst.width().saturating_sub(x));
    let height = h.min(dst.height().saturating_sub(y));
    if width == 0 || height == 0 {
        return;
    }
    let bytes = width as usize * 4;
    let stride = dst.width();
    for row in 0..height {
        let from = ((sy + row) * src.width() + sx) as usize * 4;
        let to = ((y + row) * stride + x) as usize * 4;
        dst.as_mut()[to..to + bytes].copy_from_slice(&src.as_raw()[from..from + bytes]);
    }
}

impl Images {
    pub fn nested(&self) -> Self {
        Self {
            used: self.used,
            ..Self::default()
        }
    }

    fn check_size(&self, w: u32, h: u32) -> SourceJsResult<()> {
        let pixels = u64::from(w) * u64::from(h);
        if pixels == 0 || pixels > (MAX_BYTES - self.used) / 4 || self.images.len() >= 65536 {
            return Err(invalid());
        }
        Ok(())
    }

    fn insert(&mut self, image: RgbaImage) -> SourceJsResult<usize> {
        self.check_size(image.width(), image.height())?;
        self.used += image.as_raw().len() as u64;
        self.images.push(image);
        Ok(self.images.len() - 1)
    }

    pub fn decode(&mut self, bytes: &[u8]) -> SourceJsResult<usize> {
        let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
        let format = reader.format().ok_or_else(invalid)?;
        let (w, h) = reader.into_dimensions()?;
        self.check_size(w, h)?;
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(MAX_BYTES - self.used);
        reader.limits(limits);
        self.insert(reader.decode()?.into_rgba8())
    }

    pub fn png(&self, key: usize) -> SourceJsResult<Vec<u8>> {
        let mut out = Vec::new();
        let encoder =
            PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Sub);
        self.images
            .get(key)
            .ok_or_else(invalid)?
            .write_with_encoder(encoder)?;
        Ok(out)
    }

    pub fn call(&mut self, message: &Value) -> SourceJsResult<Value> {
        let op = message["function"].as_str().ok_or_else(invalid)?;
        let size =
            || -> SourceJsResult<_> { Ok((number(message, "width")?, number(message, "height")?)) };
        if op == "emptyImage" {
            let (w, h) = size()?;
            self.check_size(w, h)?;
            return Ok(json!(self.insert(RgbaImage::new(w, h))?));
        }
        let key = number(message, "key")? as usize;
        let image = self.images.get(key).ok_or_else(invalid)?;
        let position =
            || -> SourceJsResult<_> { Ok((number(message, "x")?, number(message, "y")?)) };
        Ok(match op {
            "getWidth" => json!(image.width()),
            "getHeight" => json!(image.height()),
            "copyAndRotate90" => {
                self.check_size(image.height(), image.width())?;
                json!(self.insert(imageops::rotate90(image))?)
            }
            "copyRange" => {
                let (w, h) = size()?;
                let (x, y) = position()?;
                check_region(image, x, y, w, h)?;
                self.check_size(w, h)?;
                json!(self.insert(imageops::crop_imm(image, x, y, w, h).to_image())?)
            }
            "fillImageAt" | "fillImageRangeAt" => {
                let (x, y) = position()?;
                let src_key = number(message, "image")? as usize;
                let src = self.images.get(src_key).ok_or_else(invalid)?;
                let (sx, sy, w, h) = if op == "fillImageAt" {
                    (0, 0, src.width(), src.height())
                } else {
                    let (w, h) = size()?;
                    let sx = number(message, "srcX")?;
                    let sy = number(message, "srcY")?;
                    check_region(src, sx, sy, w, h)?;
                    (sx, sy, w, h)
                };
                if src_key == key {
                    // Snapshot the rectangle before writing overlapping scanlines.
                    let pixels = imageops::crop_imm(src, sx, sy, w, h).to_image();
                    blit(&pixels, &mut self.images[key], (0, 0), (x, y), (w, h));
                } else {
                    let (src, dst) = if src_key < key {
                        let (left, right) = self.images.split_at_mut(key);
                        (&left[src_key], &mut right[0])
                    } else {
                        let (left, right) = self.images.split_at_mut(src_key);
                        (&right[0], &mut left[key])
                    };
                    blit(src, dst, (sx, sy), (x, y), (w, h));
                }
                Value::Null
            }
            _ => return Err(invalid()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_oversized_one_bit_png_before_decoding_pixels() {
        // 8193 x 8192, 1-bit grayscale. An empty IDAT would fail during decode.
        let png = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 32, 1, 0, 0, 32, 0,
            1, 0, 0, 0, 0, 181, 19, 156, 202, 0, 0, 0, 0, 73, 68, 65, 84, 53, 175, 6, 30, 0, 0, 0,
            0, 73, 69, 78, 68, 174, 66, 96, 130,
        ];
        assert!(matches!(
            Images::default().decode(&png),
            Err(SourceJsError::Invalid(_))
        ));
    }

    #[test]
    fn copy_and_rotate_respect_remaining_rgba_budget() -> SourceJsResult<()> {
        let mut images = Images::default();
        let key = images.insert(RgbaImage::new(2, 2))?;
        images.used = MAX_BYTES - 4;
        assert!(
            images
                .call(&json!({"function":"copyAndRotate90","key":key}))
                .is_err()
        );
        assert!(
            images
                .call(&json!({"function":"copyRange","key":key,"x":0,"y":0,"width":1,"height":2}))
                .is_err()
        );
        images.call(&json!({"function":"copyRange","key":key,"x":0,"y":0,"width":1,"height":1}))?;
        assert_eq!(images.used, MAX_BYTES);
        Ok(())
    }

    #[test]
    fn overlapping_self_blit_reads_original_pixels() -> SourceJsResult<()> {
        let mut images = Images::default();
        let key = images.insert(RgbaImage::from_fn(1, 4, |_, y| image::Rgba([y as u8; 4])))?;
        images.call(&json!({"function":"fillImageRangeAt","key":key,"image":key,
            "x":0,"y":1,"srcX":0,"srcY":0,"width":1,"height":3}))?;
        assert_eq!(
            images.images[key]
                .pixels()
                .map(|p| p[0])
                .collect::<Vec<_>>(),
            [0, 0, 1, 2]
        );
        Ok(())
    }

    #[test]
    fn blits_clip_destination_and_reject_bad_source_ranges() -> SourceJsResult<()> {
        let mut images = Images::default();
        let dst = images.insert(RgbaImage::new(2, 2))?;
        let src = images.insert(RgbaImage::from_fn(3, 3, |x, y| {
            image::Rgba([(1 + x + 3 * y) as u8; 4])
        }))?;
        images.call(&json!({"function":"fillImageRangeAt","key":dst,"image":src,
            "x":1,"y":0,"srcX":1,"srcY":1,"width":2,"height":2}))?;
        images.call(&json!({"function":"fillImageAt","key":dst,"image":src,"x":u32::MAX,"y":1}))?;
        assert_eq!(
            images.images[dst]
                .pixels()
                .map(|p| p[0])
                .collect::<Vec<_>>(),
            [0, 5, 0, 8]
        );
        images.call(&json!({"function":"fillImageAt","key":dst,"image":src,"x":0,"y":1}))?;
        assert_eq!(
            images.images[dst]
                .pixels()
                .map(|p| p[0])
                .collect::<Vec<_>>(),
            [0, 5, 1, 2]
        );
        assert!(
            images
                .call(&json!({"function":"fillImageRangeAt","key":dst,"image":src,
            "x":0,"y":0,"srcX":2,"srcY":0,"width":2,"height":1}))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn descramble() -> SourceJsResult<()> {
        let mut a = Images::default();
        let original = RgbaImage::from_fn(2, 1, |x, _| image::Rgba([x as u8, 0, 0, 255]));
        let id = a.insert(original.clone())?;
        let out = a.call(&json!({"function":"emptyImage","width":2,"height":1}))?;
        let part =
            a.call(&json!({"function":"copyRange","key":id,"x":1,"y":0,"width":1,"height":1}))?;
        a.call(&json!({"function":"fillImageAt","key":out,"image":part,"x":0,"y":0}))?;
        a.call(&json!({"function":"fillImageRangeAt","key":out,"image":id,"x":1,"y":0,"srcX":0,"srcY":0,"width":1,"height":1}))?;
        let mut rotated = out;
        for _ in 0..2 {
            rotated = a.call(&json!({"function":"copyAndRotate90","key":rotated}))?;
        }
        let encoded = a.png(rotated.as_u64().ok_or_else(invalid)? as usize)?;
        let decoded = a.decode(&encoded)?;
        assert_eq!(a.images[decoded], original);
        Ok(())
    }
}
