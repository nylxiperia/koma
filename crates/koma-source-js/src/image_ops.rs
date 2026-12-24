use crate::{SourceJsError, SourceJsResult};
use image::{ImageFormat, ImageReader, RgbaImage, imageops};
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

fn region(src: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> SourceJsResult<RgbaImage> {
    if w == 0
        || h == 0
        || u64::from(x) + u64::from(w) > u64::from(src.width())
        || u64::from(y) + u64::from(h) > u64::from(src.height())
    {
        return Err(invalid());
    }
    Ok(imageops::crop_imm(src, x, y, w, h).to_image())
}

impl Images {
    fn insert(&mut self, image: RgbaImage) -> SourceJsResult<usize> {
        let bytes = image.as_raw().len() as u64;
        if bytes == 0 || bytes > MAX_BYTES - self.used || self.images.len() >= 65536 {
            return Err(invalid());
        }
        self.used += bytes;
        self.images.push(image);
        Ok(self.images.len() - 1)
    }

    pub fn decode(&mut self, bytes: &[u8]) -> SourceJsResult<usize> {
        let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(MAX_BYTES);
        reader.limits(limits);
        self.insert(reader.decode()?.into_rgba8())
    }

    pub fn png(&self, key: usize) -> SourceJsResult<Vec<u8>> {
        let mut out = Cursor::new(Vec::new());
        self.images
            .get(key)
            .ok_or_else(invalid)?
            .write_to(&mut out, ImageFormat::Png)?;
        Ok(out.into_inner())
    }

    pub fn call(&mut self, message: &Value) -> SourceJsResult<Value> {
        let op = message["function"].as_str().ok_or_else(invalid)?;
        let size =
            || -> SourceJsResult<_> { Ok((number(message, "width")?, number(message, "height")?)) };
        if op == "emptyImage" {
            let (w, h) = size()?;
            if w == 0 || h == 0 || u64::from(w) * u64::from(h) > (MAX_BYTES - self.used) / 4 {
                return Err(invalid());
            }
            return Ok(json!(self.insert(RgbaImage::new(w, h))?));
        }
        let key = number(message, "key")? as usize;
        let image = self.images.get(key).ok_or_else(invalid)?;
        let position =
            || -> SourceJsResult<_> { Ok((number(message, "x")?, number(message, "y")?)) };
        Ok(match op {
            "getWidth" => json!(image.width()),
            "getHeight" => json!(image.height()),
            "copyAndRotate90" => json!(self.insert(imageops::rotate90(image))?),
            "copyRange" => {
                let (w, h) = size()?;
                let (x, y) = position()?;
                json!(self.insert(region(image, x, y, w, h)?)?)
            }
            "fillImageAt" | "fillImageRangeAt" => {
                let (x, y) = position()?;
                let src = self
                    .images
                    .get(number(message, "image")? as usize)
                    .ok_or_else(invalid)?;
                // Copy before mutating so overlapping moves also work on a single image.
                let pixels = if op == "fillImageAt" {
                    src.clone()
                } else {
                    let (w, h) = size()?;
                    region(
                        src,
                        number(message, "srcX")?,
                        number(message, "srcY")?,
                        w,
                        h,
                    )?
                };
                imageops::replace(&mut self.images[key], &pixels, i64::from(x), i64::from(y));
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
