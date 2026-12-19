use crate::decode::{DecodedPage, DecodedPixels, MAX_TEX_DIM};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use std::fs;
use std::path::Path;
use std::sync::Arc;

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

    pub fn render_page(&self, index: usize, target_h: u32) -> Result<DecodedPage, String> {
        let page = self
            .pdf
            .pages()
            .get(index)
            .ok_or_else(|| format!("Page index {index} out of bounds"))?;

        let (w_pt, h_pt) = page.render_dimensions();
        let w_pt = w_pt.max(1.0);
        let h_pt = h_pt.max(1.0);

        let mut scale = (target_h as f32 / h_pt).clamp(0.1, 16.0);
        if w_pt * scale > MAX_TEX_DIM as f32 {
            scale = MAX_TEX_DIM as f32 / w_pt;
        }
        if h_pt * scale > MAX_TEX_DIM as f32 {
            scale = MAX_TEX_DIM as f32 / h_pt;
        }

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
            // Report MAX_TEX_DIM so zooming in triggers a crisp vector re-render after ZOOM_SETTLE.
            src_width: MAX_TEX_DIM,
            src_height: MAX_TEX_DIM,
        })
    }
}
