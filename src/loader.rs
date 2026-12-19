use crate::archive::{ComicArchive, ComicInfo};
use crate::decode::DecodedPixels;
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
    pub target_h: u32,
}

pub enum WorkerEvent {
    Opened {
        generation: u64,
        path: PathBuf,
        total_pages: usize,
        comic_info: Option<ComicInfo>,
    },
    EpubOpened {
        generation: u64,
        path: PathBuf,
        book: Box<EpubBook>,
    },
    PageReady {
        generation: u64,
        index: usize,
        target_h: u32,
        src_size: [u32; 2],
        image: egui::ColorImage,
    },
    OpenError {
        generation: u64,
        message: String,
    },
    PageError {
        generation: u64,
        index: usize,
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
            | Self::OpenError { generation, .. }
            | Self::PageError { generation, .. } => *generation,
        }
    }
}

struct PoolState {
    running: bool,
    workers: usize,
    generation: u64,
    archive: Option<Arc<ComicArchive>>,
    jobs: VecDeque<PageJob>,
    wanted: HashMap<usize, u32>,
    inflight: HashSet<(usize, u32)>,
    sent: HashSet<(usize, u32)>,
}

impl PoolState {
    fn claim(&mut self) -> Option<(u64, PageJob, Arc<ComicArchive>)> {
        let archive = self.archive.as_ref()?;
        while let Some(job) = self.jobs.pop_front() {
            let key = (job.index, job.target_h);
            if self.wanted.get(&job.index).copied() != Some(job.target_h)
                || self.inflight.contains(&key)
                || self.sent.contains(&key)
            {
                continue;
            }
            self.inflight.insert(key);
            return Some((self.generation, job, Arc::clone(archive)));
        }
        None
    }

    fn is_stale(&mut self, generation: u64, job: PageJob) -> bool {
        let stale = !self.running
            || self.generation != generation
            || self.wanted.get(&job.index).copied() != Some(job.target_h);
        if stale {
            self.inflight.remove(&(job.index, job.target_h));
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
                archive: None,
                jobs: VecDeque::new(),
                wanted: HashMap::new(),
                inflight: HashSet::new(),
                sent: HashSet::new(),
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
                            let mut st = lock_state(&shared.0);
                            if !st.running || st.generation != generation {
                                false
                            } else {
                                st.archive = None;
                                match result {
                                    Ok(book) => {
                                        let _ = event_tx.send(WorkerEvent::EpubOpened {
                                            generation,
                                            path,
                                            book: Box::new(book),
                                        });
                                        true
                                    }
                                    Err(message) => {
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
                                    st.archive = Some(Arc::new(opened));
                                    let _ = event_tx.send(WorkerEvent::Opened {
                                        generation,
                                        path,
                                        total_pages,
                                        comic_info,
                                    });
                                    cv.notify_all();
                                    true
                                }
                                Err(message) => {
                                    st.archive = None;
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

        // Parallel decode + SIMD downscale worker pool.
        for _ in 0..workers {
            let shared = Arc::clone(&shared);
            let event_tx = event_tx.clone();
            let wake_pending = Arc::clone(&wake_pending);
            let ctx = ctx.clone();

            thread::spawn(move || {
                let mut resizer = Resizer::new();

                loop {
                    let (generation, job, archive) = {
                        let (mutex, cv) = &*shared;
                        let mut st = lock_state(mutex);
                        loop {
                            if !st.running {
                                return;
                            }
                            if let Some(claimed) = st.claim() {
                                break claimed;
                            }
                            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                    };

                    let check_stale = || lock_state(&shared.0).is_stale(generation, job);

                    let work = std::panic::AssertUnwindSafe(|| -> Option<WorkerEvent> {
                        // Checkpoint 1: before reading/rendering page.
                        if check_stale() {
                            return None;
                        }

                        let decoded = match archive.render_page(
                            job.index,
                            job.target_h,
                            &mut resizer,
                            &check_stale,
                        ) {
                            Ok(Some(decoded)) => decoded,
                            Ok(None) => return None,
                            Err(message) => {
                                return Some(WorkerEvent::PageError {
                                    generation,
                                    index: job.index,
                                    target_h: job.target_h,
                                    message,
                                });
                            }
                        };

                        // Checkpoint 2: before ColorImage copy & delivery.
                        if check_stale() {
                            return None;
                        }

                        let decoded = match decode::decode_and_downscale(
                            &bytes,
                            job.index,
                            job.target_h,
                            &mut resizer,
                        ) {
                            Ok(decoded) => decoded,
                            Err(message) => {
                                return Some(WorkerEvent::PageError {
                                    generation,
                                    index: job.index,
                                    target_h: job.target_h,
                                    message,
                                });
                            }
                        };

                        // Checkpoint 3: before ColorImage copy & delivery.
                        if check_stale() {
                            return None;
                        }

                        let size = [decoded.width as usize, decoded.height as usize];
                        let image = match decoded.pixels {
                            DecodedPixels::Luma8(buf) => egui::ColorImage::from_gray(size, &buf),
                            DecodedPixels::Rgb8(buf) => egui::ColorImage::from_rgb(size, &buf),
                            DecodedPixels::Rgba8(buf) => {
                                egui::ColorImage::from_rgba_unmultiplied(size, &buf)
                            }
                        };

                        Some(WorkerEvent::PageReady {
                            generation,
                            index: job.index,
                            target_h: job.target_h,
                            src_size: [decoded.src_width, decoded.src_height],
                            image,
                        })
                    });

                    let event = match std::panic::catch_unwind(work) {
                        Ok(Some(ev)) => ev,
                        Ok(None) => continue,
                        Err(panic) => {
                            resizer = Resizer::new();
                            let what = panic
                                .downcast_ref::<&str>()
                                .map(|s| (*s).to_string())
                                .or_else(|| panic.downcast_ref::<String>().cloned())
                                .unwrap_or_else(|| "unknown panic".to_string());
                            WorkerEvent::PageError {
                                generation,
                                index: job.index,
                                target_h: job.target_h,
                                message: format!("Decode panicked: {what}"),
                            }
                        }
                    };

                    let delivered = {
                        let mut st = lock_state(&shared.0);
                        if st.is_stale(generation, job) {
                            false
                        } else {
                            let key = (job.index, job.target_h);
                            st.inflight.remove(&key);
                            st.sent.insert(key);
                            event_tx.send(event).is_ok()
                        }
                    };

                    if delivered {
                        request_wake(&ctx, &wake_pending);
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
        let old_archive = {
            let mut st = lock_state(&self.shared.0);
            st.generation = generation;
            st.jobs.clear();
            st.wanted.clear();
            st.inflight.clear();
            st.sent.clear();
            st.archive.take()
        };
        if let Some(old) = old_archive {
            old.cancel();
        }
        let _ = self.open_tx.send((generation, path));
    }

    /// Replaces the entire pending decode queue with `desired` in priority order.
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
                st.wanted.insert(job.index, job.target_h);
                let key = (job.index, job.target_h);
                if !st.inflight.contains(&key) && !st.sent.contains(&key) {
                    st.jobs.push_back(job);
                }
            }
            (st.jobs.len().min(st.workers), st.archive.clone())
        };
        if let Some(archive) = archive {
            archive.set_focus(focus);
            archive.wake_waiters();
        }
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
                    target_h,
                    ..
                }
                | WorkerEvent::PageError {
                    generation,
                    index,
                    target_h,
                    ..
                } if *generation == st.generation => {
                    st.sent.remove(&(*index, *target_h));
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
        let old_archive = {
            let mut st = lock_state(mutex);
            st.running = false;
            st.jobs.clear();
            st.wanted.clear();
            st.inflight.clear();
            st.sent.clear();
            st.archive.take()
        };
        if let Some(old) = old_archive {
            old.cancel();
        }
        cv.notify_all();
    }
}
