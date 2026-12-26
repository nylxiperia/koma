//! In-memory BGRA decoding, SIMD thumbnails and byte-bounded image caching.

mod cache;
mod decode;
mod thumbnail;

pub use cache::ImageCache;
pub use decode::{DecodedImage, decode_bgra8, validate_image_bytes};
pub use thumbnail::{ThumbnailSpec, decode_thumbnail_bgra8, resize_bgra8};

#[derive(Debug, Clone, thiserror::Error)]
pub enum ImagingError {
    #[error("unsupported or corrupted image data: {0}")]
    DecodeFailed(String),

    #[error("image resize failed: {0}")]
    ResizeFailed(String),

    #[error("invalid image dimensions: {0} × {1}")]
    InvalidDimensions(u32, u32),
}

pub type ImagingResult<T> = Result<T, ImagingError>;

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageFormat, Rgba, RgbaImage};

    pub fn png(width: u32, height: u32, color: [u8; 4]) -> image::ImageResult<Vec<u8>> {
        let mut output = Cursor::new(Vec::new());
        RgbaImage::from_pixel(width, height, Rgba(color))
            .write_to(&mut output, ImageFormat::Png)?;
        Ok(output.into_inner())
    }
}
