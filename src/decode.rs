use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, GenericImageView, ImageReader, Limits};
use std::io::Cursor;

pub const MAX_TEX_DIM: u32 = 8192;
const MAX_DECODE_DIM: u32 = 32_768;
const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;

pub enum DecodedPixels {
    Luma8(Vec<u8>),
    Rgb8(Vec<u8>),
    Rgba8(Vec<u8>),
}

pub struct DecodedPage {
    pub pixels: DecodedPixels,
    pub width: u32,
    pub height: u32,
    pub src_width: u32,
    pub src_height: u32,
}

fn target_dims(src_w: u32, src_h: u32, target_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (src_w.max(1), src_h.max(1));
    }
    let mut th = target_h.clamp(1, src_h);
    let mut tw = (((src_w as f64) * (th as f64) / (src_h as f64)).round() as u32).max(1);

    if tw > MAX_TEX_DIM {
        let scale = MAX_TEX_DIM as f64 / tw as f64;
        tw = MAX_TEX_DIM;
        th = ((th as f64) * scale).round().max(1.0) as u32;
    }
    if th > MAX_TEX_DIM {
        let scale = MAX_TEX_DIM as f64 / th as f64;
        th = MAX_TEX_DIM;
        tw = ((tw as f64) * scale).round().max(1.0) as u32;
    }
    (tw, th)
}

fn decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIM);
    limits.max_image_height = Some(MAX_DECODE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

pub fn decode_and_downscale(
    bytes: &[u8],
    target_h: u32,
    resizer: &mut Resizer,
) -> Result<DecodedPage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("Failed to read image header: {e}"))?;
    reader.limits(decode_limits());
    let decoded = reader
        .decode()
        .map_err(|e| format!("Failed to decode image: {e}"))?;
    let (src_w, src_h) = decoded.dimensions();
    let (dst_w, dst_h) = target_dims(src_w, src_h, target_h);

    if dst_w == src_w && dst_h == src_h {
        let pixels = match decoded {
            DynamicImage::ImageLuma8(gray) => DecodedPixels::Luma8(gray.into_raw()),
            DynamicImage::ImageRgb8(rgb) => DecodedPixels::Rgb8(rgb.into_raw()),
            other => DecodedPixels::Rgba8(other.into_rgba8().into_raw()),
        };
        return Ok(DecodedPage {
            pixels,
            width: src_w,
            height: src_h,
            src_width: src_w,
            src_height: src_h,
        });
    }

    let lanczos_no_alpha = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .use_alpha(false);

    let pixels = match decoded {
        DynamicImage::ImageLuma8(gray) => {
            let mut dst = Image::new(dst_w, dst_h, PixelType::U8);
            resizer
                .resize(&gray, &mut dst, &lanczos_no_alpha)
                .map_err(|e| format!("Failed to resize image: {e}"))?;
            DecodedPixels::Luma8(dst.into_vec())
        }
        DynamicImage::ImageRgb8(rgb) => {
            let mut dst = Image::new(dst_w, dst_h, PixelType::U8x3);
            resizer
                .resize(&rgb, &mut dst, &lanczos_no_alpha)
                .map_err(|e| format!("Failed to resize image: {e}"))?;
            DecodedPixels::Rgb8(dst.into_vec())
        }
        other => {
            let src_rgba = other.into_rgba8();
            let opaque = src_rgba
                .as_raw()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 255);
            let options = ResizeOptions::new()
                .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
                .use_alpha(!opaque);
            let mut dst = Image::new(dst_w, dst_h, PixelType::U8x4);
            resizer
                .resize(&src_rgba, &mut dst, &options)
                .map_err(|e| format!("Failed to resize image: {e}"))?;
            DecodedPixels::Rgba8(dst.into_vec())
        }
    };

    Ok(DecodedPage {
        pixels,
        width: dst_w,
        height: dst_h,
        src_width: src_w,
        src_height: src_h,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_dims_preserves_aspect_and_respects_max_tex_dim() {
        assert_eq!(target_dims(2000, 4000, 1000), (500, 1000));
        assert_eq!(target_dims(800, 1200, 2000), (800, 1200));
        assert_eq!(target_dims(16384, 4096, 4096), (MAX_TEX_DIM, 2048));
        assert_eq!(target_dims(0, 100, 500), (1, 100));
    }

    #[test]
    fn decode_error_uses_generic_image_label() {
        let mut resizer = Resizer::new();
        let err = match decode_and_downscale(b"not an image", 1080, &mut resizer) {
            Ok(_) => panic!("expected decode failure"),
            Err(e) => e,
        };
        assert!(err.starts_with("Failed to decode image:"));
        assert!(!err.contains("page 1"));
    }
}
