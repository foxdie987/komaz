use crate::archive::{ComicArchive, ComicInfo};
use fast_image_resize::Resizer;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

enum WorkerCmd {
    Open {
        generation: u64,
        path: PathBuf,
    },
    LoadPage {
        generation: u64,
        index: usize,
        target_h: u32,
    },
}

pub enum WorkerEvent {
    Opened {
        generation: u64,
        path: PathBuf,
        total_pages: usize,
        comic_info: Option<ComicInfo>,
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
        message: String,
    },
}

impl WorkerEvent {
    pub fn generation(&self) -> u64 {
        match self {
            Self::Opened { generation, .. }
            | Self::PageReady { generation, .. }
            | Self::OpenError { generation, .. }
            | Self::PageError { generation, .. } => *generation,
        }
    }
}

pub struct PageLoader {
    cmd_tx: Sender<WorkerCmd>,
    event_rx: Receiver<WorkerEvent>,
}

impl PageLoader {
    pub fn spawn(ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
        let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>();

        thread::spawn(move || {
            let mut archive: Option<ComicArchive> = None;
            let mut current_gen: u64 = 0;
            let mut pending: VecDeque<WorkerCmd> = VecDeque::new();
            let mut resizer = Resizer::new();

            loop {
                if pending.is_empty() {
                    match cmd_rx.recv() {
                        Ok(cmd) => pending.push_back(cmd),
                        Err(_) => break,
                    }
                }

                // Drain any commands that arrived while we were busy decoding.
                while let Ok(cmd) = cmd_rx.try_recv() {
                    if let WorkerCmd::LoadPage {
                        generation,
                        index,
                        ..
                    } = &cmd
                    {
                        // Replace any older queued request for the same page.
                        pending.retain(|existing| {
                            !matches!(
                                existing,
                                WorkerCmd::LoadPage {
                                    generation: g,
                                    index: i,
                                    ..
                                } if g == generation && i == index
                            )
                        });
                    }
                    pending.push_back(cmd);
                }

                // If a newer Open is queued, discard all older commands ahead of it.
                if let Some(last_open) = pending
                    .iter()
                    .rposition(|c| matches!(c, WorkerCmd::Open { .. }))
                {
                    pending.drain(..last_open);
                }

                let Some(cmd) = pending.pop_front() else {
                    continue;
                };

                match cmd {
                    WorkerCmd::Open { generation, path } => {
                        current_gen = generation;
                        match ComicArchive::open(&path) {
                            Ok(opened) => {
                                let total_pages = opened.page_count();
                                let comic_info = opened.comic_info().cloned();
                                archive = Some(opened);
                                let _ = event_tx.send(WorkerEvent::Opened {
                                    generation,
                                    path,
                                    total_pages,
                                    comic_info,
                                });
                            }
                            Err(message) => {
                                archive = None;
                                let _ = event_tx.send(WorkerEvent::OpenError {
                                    generation,
                                    message,
                                });
                            }
                        }
                    }
                    WorkerCmd::LoadPage {
                        generation,
                        index,
                        target_h,
                    } => {
                        if generation != current_gen {
                            continue;
                        }
                        if let Some(cbz) = archive.as_mut() {
                            match cbz.load_page(index, target_h, &mut resizer) {
                                Ok(decoded) => {
                                    let size = [
                                        decoded.image.width() as usize,
                                        decoded.image.height() as usize,
                                    ];
                                    let image = egui::ColorImage::from_rgba_unmultiplied(
                                        size,
                                        decoded.image.as_raw(),
                                    );
                                    let _ = event_tx.send(WorkerEvent::PageReady {
                                        generation,
                                        index,
                                        target_h,
                                        src_size: [decoded.src_width, decoded.src_height],
                                        image,
                                    });
                                }
                                Err(message) => {
                                    let _ = event_tx.send(WorkerEvent::PageError {
                                        generation,
                                        index,
                                        message,
                                    });
                                }
                            }
                        }
                    }
                }

                // Wake the UI thread as soon as work completes.
                ctx.request_repaint();
            }
        });

        Self { cmd_tx, event_rx }
    }

    pub fn open(&self, generation: u64, path: PathBuf) {
        let _ = self.cmd_tx.send(WorkerCmd::Open { generation, path });
    }

    pub fn request_page(&self, generation: u64, index: usize, target_h: u32) {
        let _ = self.cmd_tx.send(WorkerCmd::LoadPage {
            generation,
            index,
            target_h,
        });
    }

    pub fn poll_events(&self) -> Vec<WorkerEvent> {
        self.event_rx.try_iter().collect()
    }
}