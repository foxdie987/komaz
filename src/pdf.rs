use crate::decode::{DecodedPage, DecodedPixels, MAX_DECODE_DIM, MAX_TEX_DIM, TargetSize};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use std::fs;
use std::path::Path;
use std::sync::Arc;

/// Caps a single rendered PDF page at ~256 MiB RGBA (`64M` pixels).
const MAX_PDF_PIXELS: f32 = 64_000_000.0;

pub struct PdfDocument {
    pdf: Pdf,
}

impl PdfDocument {
    pub fn open(path: &Path) -> Result<Self, String> {
        let bytes = fs::read(path).map_err(|e| format!("Failed to read PDF file: {e}"))?;
        let pdf = Pdf::new(Arc::new(bytes))
            .map_err(|e| format!("Failed to open PDF (encrypted PDFs are not supported): {e:?}"))?;

        if pdf.pages().is_empty() {
            return Err("No pages found in this PDF.".into());
        }

        Ok(Self { pdf })
    }

    pub fn page_count(&self) -> usize {
        self.pdf.pages().len()
    }

    pub fn page_dimensions(&self) -> Vec<[u32; 2]> {
        self.pdf
            .pages()
            .iter()
            .map(|page| {
                let (w_pt, h_pt) = page.render_dimensions();
                [
                    w_pt.max(1.0).round() as u32,
                    h_pt.max(1.0).round() as u32,
                ]
            })
            .collect()
    }

    pub fn render_page(&self, index: usize, target: TargetSize) -> Result<DecodedPage, String> {
        let page = self
            .pdf
            .pages()
            .get(index)
            .ok_or_else(|| format!("Page index {index} out of bounds"))?;

        let (w_pt, h_pt) = page.render_dimensions();
        let w_pt = w_pt.max(1.0);
        let h_pt = h_pt.max(1.0);

        let (max_scale, desired_scale, max_h_dim) = match target {
            TargetSize::FitHeight(target_h) => {
                let max_scale = 16.0_f32
                    .min(MAX_TEX_DIM as f32 / w_pt)
                    .min(MAX_TEX_DIM as f32 / h_pt);
                (max_scale, target_h as f32 / h_pt, MAX_TEX_DIM as f32)
            }
            TargetSize::FitWidth(target_w) => {
                let pixel_scale = (MAX_PDF_PIXELS / (w_pt * h_pt)).sqrt();
                let max_scale = 16.0_f32
                    .min(MAX_TEX_DIM as f32 / w_pt)
                    .min(MAX_DECODE_DIM as f32 / h_pt)
                    .min(pixel_scale);
                (max_scale, target_w as f32 / w_pt, MAX_DECODE_DIM as f32)
            }
        };
        let scale = desired_scale.max(0.1).min(max_scale);
        let max_src_w = (w_pt * max_scale).round().clamp(1.0, MAX_TEX_DIM as f32) as u32;
        let max_src_h = (h_pt * max_scale).round().clamp(1.0, max_h_dim) as u32;

        let cache = RenderCache::new();
        let interp = InterpreterSettings::default();
        let render_settings = RenderSettings::default();
        let pixmap_settings = PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        };

        let pixmap = render(page, &cache, &interp, &render_settings, &pixmap_settings);
        let width = pixmap.width() as u32;
        let height = pixmap.height() as u32;

        // Opaque WHITE background means alpha is 255 everywhere, so RGBA bytes are already unpremultiplied.
        let rgba = pixmap.data_as_u8_slice().to_vec();

        Ok(DecodedPage {
            pixels: DecodedPixels::Rgba8(rgba),
            width,
            height,
            src_width: max_src_w,
            src_height: max_src_h,
        })
    }
}
