use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, GenericImageView};

pub const MAX_TEX_DIM: u32 = 8192;

pub struct DecodedPage {
    pub image: image::RgbaImage,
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

pub fn decode_and_downscale(
    bytes: &[u8],
    index: usize,
    target_h: u32,
    resizer: &mut Resizer,
) -> Result<DecodedPage, String> {
    let decoded = image::load_from_memory(bytes)
        .map_err(|e| format!("Failed to decode page {}: {e}", index + 1))?;
    let (src_w, src_h) = decoded.dimensions();
    let (dst_w, dst_h) = target_dims(src_w, src_h, target_h);

    if dst_w == src_w && dst_h == src_h {
        return Ok(DecodedPage {
            image: decoded.into_rgba8(),
            src_width: src_w,
            src_height: src_h,
        });
    }

    let lanczos_no_alpha = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .use_alpha(false);

    let rgba = match decoded {
        DynamicImage::ImageLuma8(gray) => {
            let mut dst = Image::new(dst_w, dst_h, PixelType::U8);
            resizer
                .resize(&gray, &mut dst, &lanczos_no_alpha)
                .map_err(|e| format!("Failed to resize page {}: {e}", index + 1))?;
            let mut out = Vec::with_capacity((dst_w as usize) * (dst_h as usize) * 4);
            for &g in dst.buffer() {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            image::RgbaImage::from_raw(dst_w, dst_h, out)
                .ok_or_else(|| format!("Failed to build RGBA buffer for page {}", index + 1))?
        }
        DynamicImage::ImageRgb8(rgb) => {
            let mut dst = Image::new(dst_w, dst_h, PixelType::U8x3);
            resizer
                .resize(&rgb, &mut dst, &lanczos_no_alpha)
                .map_err(|e| format!("Failed to resize page {}: {e}", index + 1))?;
            let mut out = Vec::with_capacity((dst_w as usize) * (dst_h as usize) * 4);
            for px in dst.buffer().as_chunks::<3>().0 {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            image::RgbaImage::from_raw(dst_w, dst_h, out)
                .ok_or_else(|| format!("Failed to build RGBA buffer for page {}", index + 1))?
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
                .map_err(|e| format!("Failed to resize page {}: {e}", index + 1))?;
            image::RgbaImage::from_raw(dst_w, dst_h, dst.into_vec())
                .ok_or_else(|| format!("Failed to build RGBA buffer for page {}", index + 1))?
        }
    };

    Ok(DecodedPage {
        image: rgba,
        src_width: src_w,
        src_height: src_h,
    })
}