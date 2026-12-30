use crate::archive::{ComicArchive, ComicInfo};
use crate::decode::{self, DecodedPage, DecodedPixels, MAX_TEX_DIM, TILE_MAX_HEIGHT, TargetSize};
use crate::epub::{self, EpubBook};
use fast_image_resize::Resizer;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageJob {
    pub index: usize,
    pub target: TargetSize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpubImageJob {
    pub path: String,
    pub target_h: u32,
}

pub enum WorkerEvent {
    Opened {
        generation: u64,
        path: PathBuf,
        total_pages: usize,
        comic_info: Option<ComicInfo>,
        #[allow(dead_code)] // Consumed in vertical/webtoon reading mode
        page_dims: Option<Vec<[u32; 2]>>,
    },
    EpubOpened {
        generation: u64,
        path: PathBuf,
        book: Arc<EpubBook>,
    },
    PageReady {
        generation: u64,
        index: usize,
        target: TargetSize,
        src_size: [u32; 2],
        images: Vec<egui::ColorImage>,
    },
    EpubImageReady {
        generation: u64,
        path: String,
        target_h: u32,
        image: egui::ColorImage,
    },
    OpenError {
        generation: u64,
        message: String,
    },
    PageError {
        generation: u64,
        index: usize,
        target: TargetSize,
        message: String,
    },
    EpubImageError {
        generation: u64,
        path: String,
        target_h: u32,
        message: String,
    },
}

impl WorkerEvent {
    pub fn generation(&self) -> u64 {
        match self {
            Self::Opened { generation, .. }
            | Self::EpubOpened { generation, .. }
            | Self::PageReady { generation, .. }
            | Self::EpubImageReady { generation, .. }
            | Self::OpenError { generation, .. }
            | Self::PageError { generation, .. }
            | Self::EpubImageError { generation, .. } => *generation,
        }
    }
}

enum ActiveDoc {
    Comic(Arc<ComicArchive>),
    Epub(Arc<EpubBook>),
}

enum ClaimedWork {
    Comic {
        generation: u64,
        job: PageJob,
        archive: Arc<ComicArchive>,
    },
    EpubImage {
        generation: u64,
        job: EpubImageJob,
        book: Arc<EpubBook>,
    },
}

struct PoolState {
    running: bool,
    workers: usize,
    generation: u64,
    doc: Option<ActiveDoc>,
    jobs: VecDeque<PageJob>,
    wanted: HashMap<usize, TargetSize>,
    inflight: HashSet<(usize, TargetSize)>,
    sent: HashSet<(usize, TargetSize)>,
    epub_jobs: VecDeque<EpubImageJob>,
    epub_wanted: HashMap<String, u32>,
    epub_inflight: HashSet<(String, u32)>,
    epub_sent: HashSet<(String, u32)>,
}

impl PoolState {
    fn clear_queues(&mut self) {
        self.jobs.clear();
        self.wanted.clear();
        self.inflight.clear();
        self.sent.clear();
        self.epub_jobs.clear();
        self.epub_wanted.clear();
        self.epub_inflight.clear();
        self.epub_sent.clear();
    }

    fn claim(&mut self) -> Option<ClaimedWork> {
        match self.doc.as_ref()? {
            ActiveDoc::Comic(archive) => {
                while let Some(job) = self.jobs.pop_front() {
                    let key = (job.index, job.target);
                    if self.wanted.get(&job.index).copied() != Some(job.target)
                        || self.inflight.contains(&key)
                        || self.sent.contains(&key)
                    {
                        continue;
                    }
                    self.inflight.insert(key);
                    return Some(ClaimedWork::Comic {
                        generation: self.generation,
                        job,
                        archive: Arc::clone(archive),
                    });
                }
                None
            }
            ActiveDoc::Epub(book) => {
                while let Some(job) = self.epub_jobs.pop_front() {
                    let key = (job.path.clone(), job.target_h);
                    if self.epub_wanted.get(&job.path).copied() != Some(job.target_h)
                        || self.epub_inflight.contains(&key)
                        || self.epub_sent.contains(&key)
                    {
                        continue;
                    }
                    self.epub_inflight.insert(key);
                    return Some(ClaimedWork::EpubImage {
                        generation: self.generation,
                        job,
                        book: Arc::clone(book),
                    });
                }
                None
            }
        }
    }

    fn is_stale(&mut self, generation: u64, job: PageJob) -> bool {
        if !self.running || self.generation != generation {
            return true;
        }
        let stale = self.wanted.get(&job.index).copied() != Some(job.target);
        if stale {
            self.inflight.remove(&(job.index, job.target));
        }
        stale
    }

    fn is_epub_stale(&mut self, generation: u64, path: &str, target_h: u32) -> bool {
        if !self.running || self.generation != generation {
            return true;
        }
        let stale = self.epub_wanted.get(path).copied() != Some(target_h);
        if stale {
            self.epub_inflight.remove(&(path.to_owned(), target_h));
        }
        stale
    }
}

fn lock_state(mutex: &Mutex<PoolState>) -> MutexGuard<'_, PoolState> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn request_wake(ctx: &egui::Context, wake_pending: &AtomicBool) {
    if !wake_pending.swap(true, Ordering::AcqRel) {
        ctx.request_repaint();
    }
}

fn decoded_to_color_image(decoded: DecodedPage) -> egui::ColorImage {
    let size = [decoded.width as usize, decoded.height as usize];
    match decoded.pixels {
        DecodedPixels::Luma8(buf) => egui::ColorImage::from_gray(size, &buf),
        DecodedPixels::Rgb8(buf) => egui::ColorImage::from_rgb(size, &buf),
        DecodedPixels::Rgba8(buf) => egui::ColorImage::from_rgba_unmultiplied(size, &buf),
    }
}

/// Converts a decoded page into one texture image for normal pages, or seamlessly stacked
/// vertical tiles (`<= TILE_MAX_HEIGHT`) when a tall webtoon strip exceeds `MAX_TEX_DIM`.
fn decoded_to_color_tiles(decoded: DecodedPage) -> Vec<egui::ColorImage> {
    if decoded.height <= MAX_TEX_DIM {
        return vec![decoded_to_color_image(decoded)];
    }

    let w = decoded.width as usize;
    let h = decoded.height as usize;
    let tile_h = TILE_MAX_HEIGHT as usize;
    let mut tiles = Vec::with_capacity(h.div_ceil(tile_h));
    let mut y = 0;

    while y < h {
        let rows = (h - y).min(tile_h);
        let size = [w, rows];
        let img = match &decoded.pixels {
            DecodedPixels::Luma8(buf) => {
                egui::ColorImage::from_gray(size, &buf[y * w..(y + rows) * w])
            }
            DecodedPixels::Rgb8(buf) => {
                let stride = w * 3;
                egui::ColorImage::from_rgb(size, &buf[y * stride..(y + rows) * stride])
            }
            DecodedPixels::Rgba8(buf) => {
                let stride = w * 4;
                egui::ColorImage::from_rgba_unmultiplied(
                    size,
                    &buf[y * stride..(y + rows) * stride],
                )
            }
        };
        tiles.push(img);
        y += rows;
    }

    tiles
}

fn panic_message(panic: Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

pub struct PageLoader {
    open_tx: Sender<(u64, PathBuf)>,
    shared: Arc<(Mutex<PoolState>, Condvar)>,
    event_rx: Receiver<WorkerEvent>,
    wake_pending: Arc<AtomicBool>,
}

impl PageLoader {
    pub fn spawn(ctx: egui::Context) -> Self {
        let workers = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 6);

        let shared = Arc::new((
            Mutex::new(PoolState {
                running: true,
                workers,
                generation: 0,
                doc: None,
                jobs: VecDeque::new(),
                wanted: HashMap::new(),
                inflight: HashSet::new(),
                sent: HashSet::new(),
                epub_jobs: VecDeque::new(),
                epub_wanted: HashMap::new(),
                epub_inflight: HashSet::new(),
                epub_sent: HashSet::new(),
            }),
            Condvar::new(),
        ));

        let (open_tx, open_rx) = mpsc::channel::<(u64, PathBuf)>();
        let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>();
        let wake_pending = Arc::new(AtomicBool::new(false));

        // Dedicated archive opener thread so rapid file switches skip superseded opens.
        {
            let shared = Arc::clone(&shared);
            let event_tx = event_tx.clone();
            let wake_pending = Arc::clone(&wake_pending);
            let ctx = ctx.clone();

            thread::spawn(move || {
                while let Ok((mut generation, mut path)) = open_rx.recv() {
                    while let Ok(newer) = open_rx.try_recv() {
                        generation = newer.0;
                        path = newer.1;
                    }

                    if epub::is_epub(&path) {
                        let result = EpubBook::open(&path);
                        let should_wake = {
                            let (mutex, cv) = &*shared;
                            let mut st = lock_state(mutex);
                            if !st.running || st.generation != generation {
                                false
                            } else {
                                match result {
                                    Ok(book) => {
                                        let book = Arc::new(book);
                                        st.doc = Some(ActiveDoc::Epub(Arc::clone(&book)));
                                        let _ = event_tx.send(WorkerEvent::EpubOpened {
                                            generation,
                                            path,
                                            book,
                                        });
                                        cv.notify_all();
                                        true
                                    }
                                    Err(message) => {
                                        st.doc = None;
                                        let _ = event_tx.send(WorkerEvent::OpenError {
                                            generation,
                                            message,
                                        });
                                        true
                                    }
                                }
                            }
                        };
                        if should_wake {
                            request_wake(&ctx, &wake_pending);
                        }
                        continue;
                    }

                    let result = ComicArchive::open(&path);

                    let should_wake = {
                        let (mutex, cv) = &*shared;
                        let mut st = lock_state(mutex);
                        if !st.running || st.generation != generation {
                            if let Ok(opened) = result {
                                opened.cancel();
                            }
                            false
                        } else {
                            match result {
                                Ok(opened) => {
                                    let total_pages = opened.page_count();
                                    let comic_info = opened.comic_info().cloned();
                                    let page_dims = opened.page_dimensions();
                                    st.doc = Some(ActiveDoc::Comic(Arc::new(opened)));
                                    let _ = event_tx.send(WorkerEvent::Opened {
                                        generation,
                                        path,
                                        total_pages,
                                        comic_info,
                                        page_dims,
                                    });
                                    cv.notify_all();
                                    true
                                }
                                Err(message) => {
                                    st.doc = None;
                                    let _ = event_tx.send(WorkerEvent::OpenError {
                                        generation,
                                        message,
                                    });
                                    true
                                }
                            }
                        }
                    };

                    if should_wake {
                        request_wake(&ctx, &wake_pending);
                    }
                }
            });
        }

        // Parallel decode + SIMD downscale worker pool (comics, PDFs, and EPUB illustrations).
        for _ in 0..workers {
            let shared = Arc::clone(&shared);
            let event_tx = event_tx.clone();
            let wake_pending = Arc::clone(&wake_pending);
            let ctx = ctx.clone();

            thread::spawn(move || {
                let mut resizer = Resizer::new();

                loop {
                    let claimed = {
                        let (mutex, cv) = &*shared;
                        let mut st = lock_state(mutex);
                        loop {
                            if !st.running {
                                return;
                            }
                            if let Some(work) = st.claim() {
                                break work;
                            }
                            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                    };

                    match claimed {
                        ClaimedWork::Comic {
                            generation,
                            job,
                            archive,
                        } => {
                            let check_stale = || lock_state(&shared.0).is_stale(generation, job);

                            let work = std::panic::AssertUnwindSafe(|| -> Option<WorkerEvent> {
                                if check_stale() {
                                    return None;
                                }

                                let decoded = match archive.render_page(
                                    job.index,
                                    job.target,
                                    &mut resizer,
                                    &check_stale,
                                ) {
                                    Ok(Some(decoded)) => decoded,
                                    Ok(None) => return None,
                                    Err(message) => {
                                        return Some(WorkerEvent::PageError {
                                            generation,
                                            index: job.index,
                                            target: job.target,
                                            message,
                                        });
                                    }
                                };

                                let src_size = [decoded.src_width, decoded.src_height];
                                let images = decoded_to_color_tiles(decoded);

                                Some(WorkerEvent::PageReady {
                                    generation,
                                    index: job.index,
                                    target: job.target,
                                    src_size,
                                    images,
                                })
                            });

                            let event = match std::panic::catch_unwind(work) {
                                Ok(Some(ev)) => ev,
                                Ok(None) => continue,
                                Err(panic) => {
                                    resizer = Resizer::new();
                                    let what = panic_message(panic);
                                    WorkerEvent::PageError {
                                        generation,
                                        index: job.index,
                                        target: job.target,
                                        message: format!("Decode panicked: {what}"),
                                    }
                                }
                            };

                            let delivered = {
                                let mut st = lock_state(&shared.0);
                                if st.is_stale(generation, job) {
                                    false
                                } else {
                                    let key = (job.index, job.target);
                                    st.inflight.remove(&key);
                                    st.sent.insert(key);
                                    event_tx.send(event).is_ok()
                                }
                            };

                            if delivered {
                                request_wake(&ctx, &wake_pending);
                            }
                        }
                        ClaimedWork::EpubImage {
                            generation,
                            job,
                            book,
                        } => {
                            let check_stale = || {
                                lock_state(&shared.0).is_epub_stale(
                                    generation,
                                    &job.path,
                                    job.target_h,
                                )
                            };

                            let work = std::panic::AssertUnwindSafe(|| -> Option<WorkerEvent> {
                                if check_stale() {
                                    return None;
                                }

                                let bytes = match book.read_resource(&job.path) {
                                    Ok(b) => b,
                                    Err(message) => {
                                        return Some(WorkerEvent::EpubImageError {
                                            generation,
                                            path: job.path.clone(),
                                            target_h: job.target_h,
                                            message,
                                        });
                                    }
                                };

                                if check_stale() {
                                    return None;
                                }

                                let decoded = match decode::decode_and_downscale(
                                    &bytes,
                                    TargetSize::FitHeight(job.target_h),
                                    &mut resizer,
                                ) {
                                    Ok(d) => d,
                                    Err(message) => {
                                        return Some(WorkerEvent::EpubImageError {
                                            generation,
                                            path: job.path.clone(),
                                            target_h: job.target_h,
                                            message,
                                        });
                                    }
                                };

                                if check_stale() {
                                    return None;
                                }

                                let image = decoded_to_color_image(decoded);

                                Some(WorkerEvent::EpubImageReady {
                                    generation,
                                    path: job.path.clone(),
                                    target_h: job.target_h,
                                    image,
                                })
                            });

                            let event = match std::panic::catch_unwind(work) {
                                Ok(Some(ev)) => ev,
                                Ok(None) => continue,
                                Err(panic) => {
                                    resizer = Resizer::new();
                                    let what = panic_message(panic);
                                    WorkerEvent::EpubImageError {
                                        generation,
                                        path: job.path.clone(),
                                        target_h: job.target_h,
                                        message: format!("Decode panicked: {what}"),
                                    }
                                }
                            };

                            let delivered = {
                                let mut st = lock_state(&shared.0);
                                if st.is_epub_stale(generation, &job.path, job.target_h) {
                                    false
                                } else {
                                    let key = (job.path, job.target_h);
                                    st.epub_inflight.remove(&key);
                                    st.epub_sent.insert(key);
                                    event_tx.send(event).is_ok()
                                }
                            };

                            if delivered {
                                request_wake(&ctx, &wake_pending);
                            }
                        }
                    }
                }
            });
        }

        Self {
            open_tx,
            shared,
            event_rx,
            wake_pending,
        }
    }

    pub fn open(&self, generation: u64, path: PathBuf) {
        let old_doc = {
            let mut st = lock_state(&self.shared.0);
            st.generation = generation;
            st.clear_queues();
            st.doc.take()
        };
        if let Some(ActiveDoc::Comic(old)) = old_doc {
            old.cancel();
        }
        let _ = self.open_tx.send((generation, path));
    }

    /// Replaces the entire pending comic/PDF decode queue with `desired` in priority order.
    pub fn set_jobs(&self, generation: u64, focus: usize, desired: Vec<PageJob>) {
        let (mutex, cv) = &*self.shared;
        let (wake, archive) = {
            let mut st = lock_state(mutex);
            if st.generation != generation {
                return;
            }
            st.wanted.clear();
            st.jobs.clear();
            for job in desired {
                st.wanted.insert(job.index, job.target);
                let key = (job.index, job.target);
                if !st.inflight.contains(&key) && !st.sent.contains(&key) {
                    st.jobs.push_back(job);
                }
            }
            let archive = match st.doc.as_ref() {
                Some(ActiveDoc::Comic(a)) => Some(Arc::clone(a)),
                _ => None,
            };
            (st.jobs.len().min(st.workers), archive)
        };
        if let Some(archive) = archive {
            archive.set_focus(focus);
            archive.wake_waiters();
        }
        for _ in 0..wake {
            cv.notify_one();
        }
    }

    /// Replaces the entire pending EPUB image decode queue with `desired` in priority order.
    pub fn set_epub_jobs(&self, generation: u64, desired: Vec<EpubImageJob>) {
        let (mutex, cv) = &*self.shared;
        let wake = {
            let mut st = lock_state(mutex);
            if st.generation != generation {
                return;
            }
            st.epub_wanted.clear();
            st.epub_jobs.clear();
            for job in desired {
                if st.epub_wanted.contains_key(&job.path) {
                    continue;
                }
                st.epub_wanted.insert(job.path.clone(), job.target_h);
                let key = (job.path.clone(), job.target_h);
                if !st.epub_inflight.contains(&key) && !st.epub_sent.contains(&key) {
                    st.epub_jobs.push_back(job);
                }
            }
            st.epub_jobs.len().min(st.workers)
        };
        for _ in 0..wake {
            cv.notify_one();
        }
    }

    pub fn poll_events(&self) -> Vec<WorkerEvent> {
        // Clear wake flag before draining so concurrent worker completions never miss a wakeup.
        self.wake_pending.store(false, Ordering::Release);
        let events: Vec<WorkerEvent> = self.event_rx.try_iter().collect();
        if events.is_empty() {
            return events;
        }

        let mut st = lock_state(&self.shared.0);
        for event in &events {
            match event {
                WorkerEvent::PageReady {
                    generation,
                    index,
                    target,
                    ..
                }
                | WorkerEvent::PageError {
                    generation,
                    index,
                    target,
                    ..
                } if *generation == st.generation => {
                    st.sent.remove(&(*index, *target));
                }
                WorkerEvent::EpubImageReady {
                    generation,
                    path,
                    target_h,
                    ..
                }
                | WorkerEvent::EpubImageError {
                    generation,
                    path,
                    target_h,
                    ..
                } if *generation == st.generation => {
                    st.epub_sent.remove(&(path.clone(), *target_h));
                }
                _ => {}
            }
        }
        events
    }
}

impl Drop for PageLoader {
    fn drop(&mut self) {
        let (mutex, cv) = &*self.shared;
        let old_doc = {
            let mut st = lock_state(mutex);
            st.running = false;
            st.clear_queues();
            st.doc.take()
        };
        if let Some(ActiveDoc::Comic(old)) = old_doc {
            old.cancel();
        }
        cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_page_stays_single_tile() {
        let page = DecodedPage {
            pixels: DecodedPixels::Rgb8(vec![10, 20, 30, 40, 50, 60]),
            width: 2,
            height: 1,
            src_width: 2,
            src_height: 1,
        };
        let tiles = decoded_to_color_tiles(page);
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].size, [2, 1]);
        assert_eq!(tiles[0].pixels[0], egui::Color32::from_rgb(10, 20, 30));
        assert_eq!(tiles[0].pixels[1], egui::Color32::from_rgb(40, 50, 60));
    }

    #[test]
    fn tall_webtoon_strip_slices_into_seamless_tiles() {
        let w = 2u32;
        let h = 9000u32;
        let mut rgb = vec![0u8; (w as usize) * (h as usize) * 3];
        // Mark row 0 (tile 0), row 4096 (tile 1 start), and row 8192 (tile 2 start).
        for &(row, color) in &[
            (0usize, [1u8, 2, 3]),
            (4096usize, [40, 50, 60]),
            (8192usize, [200, 210, 220]),
        ] {
            let off = row * (w as usize) * 3;
            rgb[off..off + 3].copy_from_slice(&color);
        }

        let page = DecodedPage {
            pixels: DecodedPixels::Rgb8(rgb),
            width: w,
            height: h,
            src_width: w,
            src_height: h,
        };
        let tiles = decoded_to_color_tiles(page);
        assert_eq!(tiles.len(), 3);
        assert_eq!(tiles[0].size, [2, 4096]);
        assert_eq!(tiles[1].size, [2, 4096]);
        assert_eq!(tiles[2].size, [2, 808]);
        assert_eq!(tiles[0].pixels[0], egui::Color32::from_rgb(1, 2, 3));
        assert_eq!(tiles[1].pixels[0], egui::Color32::from_rgb(40, 50, 60));
        assert_eq!(tiles[2].pixels[0], egui::Color32::from_rgb(200, 210, 220));
    }

    #[test]
    fn tall_luma_and_rgba_strips_slice_cleanly() {
        let h = 8200usize;
        let mut luma = vec![0u8; h];
        luma[4096] = 180;
        let luma_tiles = decoded_to_color_tiles(DecodedPage {
            pixels: DecodedPixels::Luma8(luma),
            width: 1,
            height: h as u32,
            src_width: 1,
            src_height: h as u32,
        });
        assert_eq!(luma_tiles.len(), 3);
        assert_eq!(luma_tiles[1].pixels[0], egui::Color32::from_gray(180));

        let mut rgba = vec![0u8; h * 4];
        rgba[8192 * 4..8192 * 4 + 4].copy_from_slice(&[12, 34, 56, 255]);
        let rgba_tiles = decoded_to_color_tiles(DecodedPage {
            pixels: DecodedPixels::Rgba8(rgba),
            width: 1,
            height: h as u32,
            src_width: 1,
            src_height: h as u32,
        });
        assert_eq!(rgba_tiles.len(), 3);
        assert_eq!(rgba_tiles[2].size, [1, 8]);
        assert_eq!(
            rgba_tiles[2].pixels[0],
            egui::Color32::from_rgba_unmultiplied(12, 34, 56, 255)
        );
    }
}
