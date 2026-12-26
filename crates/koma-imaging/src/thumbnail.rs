use std::cell::RefCell;

use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};

use crate::{
    DecodedImage, ImagingError, ImagingResult,
    decode::{decode_bgra8_with_opacity, pixel_count},
};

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

    /// Fits inside the box without upscaling. An empty box or source gives (0, 0).
    pub fn fit_dimensions(self, src_width: u32, src_height: u32) -> (u32, u32) {
        if src_width == 0 || src_height == 0 || self.max_width == 0 || self.max_height == 0 {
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

pub fn resize_bgra8(src: &DecodedImage, spec: ThumbnailSpec) -> ImagingResult<DecodedImage> {
    resize_bgra8_impl(src, spec, false)
}

fn resize_bgra8_impl(
    src: &DecodedImage,
    spec: ThumbnailSpec,
    is_opaque: bool,
) -> ImagingResult<DecodedImage> {
    thread_local! {
        static RESIZER: RefCell<Resizer> = RefCell::new(Resizer::new());
    }
    if pixel_count(src.width, src.height)? * 4 != src.byte_len() {
        return Err(ImagingError::ResizeFailed(
            "invalid BGRA buffer length".into(),
        ));
    }
    let (width, height) = spec.fit_dimensions(src.width, src.height);
    pixel_count(width, height)?;
    if (width, height) == (src.width, src.height) {
        return Ok(src.clone());
    }

    let input = ImageRef::new(src.width, src.height, &src.bgra8, PixelType::U8x4)
        .map_err(|err| ImagingError::ResizeFailed(err.to_string()))?;
    let mut output = Image::new(width, height, PixelType::U8x4);
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom))
        .use_alpha(!is_opaque);
    RESIZER
        .with_borrow_mut(|resizer| {
            let result = resizer.resize(&input, &mut output, &options);
            if resizer.size_of_internal_buffers() > 16 * 1024 * 1024 {
                resizer.reset_internal_buffers();
            }
            result
        })
        .map_err(|err| ImagingError::ResizeFailed(err.to_string()))?;
    Ok(DecodedImage {
        width,
        height,
        bgra8: output.into_vec(),
    })
}

pub fn decode_thumbnail_bgra8(bytes: &[u8], spec: ThumbnailSpec) -> ImagingResult<DecodedImage> {
    let (image, is_opaque) = decode_bgra8_with_opacity(bytes)?;
    if image.width <= spec.max_width && image.height <= spec.max_height {
        return Ok(image);
    }
    resize_bgra8_impl(&image, spec, is_opaque)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::png;

    #[test]
    fn thumbnail_fit_preserves_aspect_without_upscaling() {
        assert_eq!(
            ThumbnailSpec::COVER_GRID.fit_dimensions(200, 300),
            (200, 300)
        );
        assert_eq!(
            ThumbnailSpec::COVER_GRID.fit_dimensions(1000, 2000),
            (260, 520)
        );
        assert_eq!(
            ThumbnailSpec::COVER_GRID.fit_dimensions(2000, 1000),
            (360, 180)
        );
    }

    #[test]
    fn resizes_in_bgra() -> Result<(), Box<dyn std::error::Error>> {
        let bytes = png(400, 800, [255, 0, 0, 255])?;
        let spec = ThumbnailSpec {
            max_width: 100,
            max_height: 200,
        };
        let thumb = decode_thumbnail_bgra8(&bytes, spec)?;
        assert_eq!((thumb.width, thumb.height), (100, 200));
        assert_eq!(thumb.bgra8, [0, 0, 255, 255].repeat(100 * 200));
        assert_eq!(resize_bgra8(&thumb, ThumbnailSpec::COVER_GRID)?, thumb);
        assert!(
            resize_bgra8(
                &thumb,
                ThumbnailSpec {
                    max_width: 0,
                    ..spec
                }
            )
            .is_err()
        );
        let invalid = DecodedImage {
            bgra8: vec![],
            ..thumb
        };
        assert!(resize_bgra8(&invalid, spec).is_err());

        // Straight-alpha resizing must not bleed RGB from fully transparent pixels.
        let fringe_src = DecodedImage {
            width: 2,
            height: 1,
            // Opaque red [0, 0, 255, 255] next to fully transparent blue [255, 0, 0, 0]
            bgra8: vec![0, 0, 255, 255, 255, 0, 0, 0],
        };
        let fringe_dst = resize_bgra8(
            &fringe_src,
            ThumbnailSpec {
                max_width: 1,
                max_height: 1,
            },
        )?;
        assert_eq!(fringe_dst.bgra8[0], 0);
        assert_eq!(fringe_dst.bgra8[2], 255);
        Ok(())
    }
}
