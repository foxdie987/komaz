use crate::decode::{DecodedPage, DecodedPixels, MAX_DECODE_DIM, MAX_TEX_DIM, TargetSize};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

/// Caps a single rendered PDF page at ~256 MiB RGBA (`64M` pixels).
const MAX_PDF_PIXELS: f32 = 64_000_000.0;

struct PdfRenderJob {
    index: usize,
    target: TargetSize,
    reply: Sender<Result<DecodedPage, String>>,
}

/// PDF backend backed by a small pool of worker threads, each owning a warm `!Send`
/// `hayro::RenderCache<'a>` tied to its shared `Arc<Pdf>` so fonts and glyph outlines
/// stay cached across page turns and zoom re-renders.
pub struct PdfDocument {
    page_count: usize,
    page_dims: Vec<[u32; 2]>,
    job_tx: Mutex<Option<Sender<PdfRenderJob>>>,
    cancelled: Arc<AtomicBool>,
}

impl PdfDocument {
    pub fn open(path: &Path) -> Result<Self, String> {
        let bytes = fs::read(path).map_err(|e| format!("Failed to read PDF file: {e}"))?;
        let pdf = Pdf::new(Arc::new(bytes))
            .map_err(|e| format!("Failed to open PDF (encrypted PDFs are not supported): {e:?}"))?;

        let page_count = pdf.pages().len();
        if page_count == 0 {
            return Err("No pages found in this PDF.".into());
        }

        let page_dims = pdf
            .pages()
            .iter()
            .map(|page| {
                let (w_pt, h_pt) = page.render_dimensions();
                [w_pt.max(1.0).round() as u32, h_pt.max(1.0).round() as u32]
            })
            .collect();

        let pdf = Arc::new(pdf);
        let (job_tx, job_rx) = mpsc::channel::<PdfRenderJob>();
        let job_rx = Arc::new(Mutex::new(job_rx));
        let cancelled = Arc::new(AtomicBool::new(false));

        let workers = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 4);

        for _ in 0..workers {
            let pdf = Arc::clone(&pdf);
            let rx = Arc::clone(&job_rx);
            let cancelled = Arc::clone(&cancelled);
            thread::spawn(move || run_pdf_worker(pdf, rx, cancelled));
        }

        Ok(Self {
            page_count,
            page_dims,
            job_tx: Mutex::new(Some(job_tx)),
            cancelled,
        })
    }

    pub fn page_count(&self) -> usize {
        self.page_count
    }

    pub fn page_dimensions(&self) -> Vec<[u32; 2]> {
        self.page_dims.clone()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.job_tx.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    pub fn render_page(
        &self,
        index: usize,
        target: TargetSize,
    ) -> Result<Option<DecodedPage>, String> {
        if self.cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        if index >= self.page_count {
            return Err(format!("Page index {index} out of bounds"));
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        let sent = {
            let guard = self.job_tx.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().is_some_and(|tx| {
                tx.send(PdfRenderJob {
                    index,
                    target,
                    reply: reply_tx,
                })
                .is_ok()
            })
        };
        if !sent {
            return Ok(None);
        }

        match reply_rx.recv() {
            Ok(Ok(page)) => Ok(Some(page)),
            Ok(Err(err)) => Err(err),
            Err(_) => Ok(None),
        }
    }
}

impl Drop for PdfDocument {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn run_pdf_worker(
    pdf: Arc<Pdf>,
    rx: Arc<Mutex<Receiver<PdfRenderJob>>>,
    cancelled: Arc<AtomicBool>,
) {
    let mut cache = RenderCache::new();
    let interp = InterpreterSettings::default();
    let render_settings = RenderSettings::default();

    loop {
        let job = {
            let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
            match guard.recv() {
                Ok(job) => job,
                Err(_) => return,
            }
        };

        if cancelled.load(Ordering::Acquire) {
            return;
        }

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let page = pdf
                .pages()
                .get(job.index)
                .ok_or_else(|| format!("Page index {} out of bounds", job.index))?;

            let (w_pt, h_pt) = page.render_dimensions();
            let w_pt = w_pt.max(1.0);
            let h_pt = h_pt.max(1.0);
            let (scale, max_src_w, max_src_h) = pdf_render_scale(w_pt, h_pt, job.target);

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
        }));

        let result = match outcome {
            Ok(res) => res,
            Err(_) => {
                cache = RenderCache::new();
                Err("PDF renderer panicked".into())
            }
        };

        let _ = job.reply.send(result);
    }
}

fn pdf_render_scale(w_pt: f32, h_pt: f32, target: TargetSize) -> (f32, u32, u32) {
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
    (scale, max_src_w, max_src_h)
}
