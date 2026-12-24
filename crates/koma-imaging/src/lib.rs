//! High-speed image decoding, SIMD thumbnailing, and byte-bounded memory caching.
//!
//! - M1: Core image descriptors, byte-budget helpers, and error contract.
//! - M2: `zune-image` + `fast_image_resize` + `moka` background prefetch pipeline.

use thiserror::Error;

/// RGBA8 decoded bitmap ready for GPU texture upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba8: Vec<u8>,
}

impl DecodedImage {
    /// Approximate heap memory footprint in bytes (`width * height * 4`).
    pub const fn byte_len(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4)
    }
}

/// Target bounding box for thumbnail generation while preserving aspect ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailSpec {
    pub max_width: u32,
    pub max_height: u32,
}

impl ThumbnailSpec {
    pub const COVER_GRID: Self = Self {
        max_width: 360,
        max_height: 520,
    };

    /// Computes aspect-preserving target dimensions that fit within this box
    /// without upscaling smaller images.
    pub fn fit_dimensions(self, src_width: u32, src_height: u32) -> (u32, u32) {
        if src_width == 0 || src_height == 0 {
            return (0, 0);
        }
        if src_width <= self.max_width && src_height <= self.max_height {
            return (src_width, src_height);
        }
        let scale_w = f64::from(self.max_width) / f64::from(src_width);
        let scale_h = f64::from(self.max_height) / f64::from(src_height);
        let scale = scale_w.min(scale_h);
        let dst_w = (f64::from(src_width) * scale).round().max(1.0) as u32;
        let dst_h = (f64::from(src_height) * scale).round().max(1.0) as u32;
        (dst_w, dst_h)
    }
}

#[derive(Debug, Error)]
pub enum ImagingError {
    #[error("unsupported or corrupted image data: {0}")]
    DecodeFailed(String),

    #[error("image resize failed: {0}")]
    ResizeFailed(String),
}

pub type ImagingResult<T> = Result<T, ImagingError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_fit_preserves_aspect_without_upscaling() {
        assert_eq!(ThumbnailSpec::COVER_GRID.fit_dimensions(200, 300), (200, 300));
        assert_eq!(
            ThumbnailSpec::COVER_GRID.fit_dimensions(1000, 2000),
            (260, 520)
        );
        assert_eq!(
            ThumbnailSpec::COVER_GRID.fit_dimensions(2000, 1000),
            (360, 180)
        );
    }
}
