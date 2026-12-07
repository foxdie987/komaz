use crate::archive::CbzArchive;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

enum WorkerCmd {
    Open(PathBuf),
    LoadPage(usize),
}

pub enum WorkerEvent {
    Opened { path: PathBuf, total_pages: usize },
    PageReady { index: usize, image: egui::ColorImage },
    Error(String),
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
            let mut archive: Option<CbzArchive> = None;

            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    WorkerCmd::Open(path) => match CbzArchive::open(&path) {
                        Ok(cbz) => {
                            let total_pages = cbz.page_count();
                            archive = Some(cbz);
                            let _ = event_tx.send(WorkerEvent::Opened { path, total_pages });
                        }
                        Err(err) => {
                            archive = None;
                            let _ = event_tx.send(WorkerEvent::Error(err));
                        }
                    },
                    WorkerCmd::LoadPage(index) => {
                        if let Some(cbz) = archive.as_mut() {
                            match cbz.load_page(index) {
                                Ok(image) => {
                                    let _ = event_tx.send(WorkerEvent::PageReady { index, image });
                                }
                                Err(err) => {
                                    let _ = event_tx.send(WorkerEvent::Error(err));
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

    pub fn open(&self, path: PathBuf) {
        let _ = self.cmd_tx.send(WorkerCmd::Open(path));
    }

    pub fn request_page(&self, index: usize) {
        let _ = self.cmd_tx.send(WorkerCmd::LoadPage(index));
    }

    pub fn poll_events(&self) -> Vec<WorkerEvent> {
        self.event_rx.try_iter().collect()
    }
}