use crate::decode::{self, DecodedPage};
use crate::pdf::PdfDocument;
use fast_image_resize::Resizer;
use quick_xml::Reader;
use quick_xml::events::Event;
use sevenz_rust2::{Archive as SevenZMeta, ArchiveReader as SevenZReader, EntryDecision, Password};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use zip::ZipArchive;

const MAX_PREALLOC_BYTES: u64 = 64 * 1024 * 1024;
const MAX_7Z_RAM_CACHE: u64 = 256 * 1024 * 1024;
const RAW_CACHE_BUDGET: usize = 256 * 1024 * 1024;
const MAX_READER_POOL: usize = 8;
const STREAM_READAHEAD_PAGES: usize = 12;
const STREAM_KEEP_BEHIND: usize = 4;

#[derive(Debug, Clone, Default)]
pub struct ComicInfo {
    pub series: Option<String>,
    pub number: Option<String>,
    pub title: Option<String>,
}

impl ComicInfo {
    /// Formats a concise header label: "Series #Number", "Series — Title", "Series", or "Title".
    pub fn header_label(&self) -> Option<String> {
        match (&self.series, &self.number, &self.title) {
            (Some(series), Some(num), _) => Some(format!("{series} #{num}")),
            (Some(series), None, Some(title)) if title != series => {
                Some(format!("{series} — {title}"))
            }
            (Some(series), None, _) => Some(series.clone()),
            (None, _, Some(title)) => Some(title.clone()),
            _ => None,
        }
    }
}

enum ArchiveFormat {
    Zip,
    SevenZ,
    Rar,
    Pdf,
}

/// Bounded compressed-byte cache that evicts pages furthest from `focus`.
struct RawByteCache {
    entries: HashMap<usize, Arc<Vec<u8>>>,
    total_bytes: usize,
    budget: usize,
}

impl RawByteCache {
    fn new(budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            budget,
        }
    }

    fn get(&self, index: usize) -> Option<Arc<Vec<u8>>> {
        self.entries.get(&index).cloned()
    }

    fn contains(&self, index: usize) -> bool {
        self.entries.contains_key(&index)
    }

    fn insert(
        &mut self,
        index: usize,
        bytes: Arc<Vec<u8>>,
        focus: usize,
        is_pinned: impl Fn(usize) -> bool,
    ) {
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        if let Some(old) = self.entries.insert(index, bytes) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        }
        self.evict_over_budget(index, focus, is_pinned);
    }

    fn evict_over_budget(
        &mut self,
        just_inserted: usize,
        focus: usize,
        is_pinned: impl Fn(usize) -> bool,
    ) {
        while self.total_bytes > self.budget && self.entries.len() > 1 {
            let victim = self
                .entries
                .keys()
                .copied()
                .filter(|&k| k != just_inserted && k != focus && !is_pinned(k))
                .max_by_key(|&k| k.abs_diff(focus));
            let Some(victim) = victim else {
                break;
            };
            if let Some(old) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(old.len());
            }
        }
    }
}

struct ZipParallel {
    path: PathBuf,
    zip_indices: Vec<usize>,
    readers: Mutex<Vec<ZipArchive<BufReader<File>>>>,
    raw_cache: Mutex<RawByteCache>,
    focus: Mutex<usize>,
}

struct SevenZParallel {
    path: PathBuf,
    parsed: SevenZMeta,
    names: Vec<String>,
    readers: Mutex<Vec<SevenZReader<BufReader<File>>>>,
    raw_cache: Mutex<RawByteCache>,
    focus: Mutex<usize>,
}

struct StreamWaiter {
    id: u64,
    page: usize,
    start_error_seq: u64,
}

struct StreamState {
    closed: bool,
    started: bool,
    focus: usize,
    cache: RawByteCache,
    waiters: Vec<StreamWaiter>,
    next_waiter_id: u64,
    full_passes: u64,
    error_seq: u64,
    last_stream_error: Option<(u64, String)>,
    page_errors: HashMap<usize, (u64, String)>,
}

impl StreamState {
    fn is_waiter_pending(&self, w: &StreamWaiter) -> bool {
        if self.cache.contains(w.page) {
            return false;
        }
        if self
            .last_stream_error
            .as_ref()
            .is_some_and(|(seq, _)| *seq > w.start_error_seq)
        {
            return false;
        }
        if self
            .page_errors
            .get(&w.page)
            .is_some_and(|(seq, _)| *seq > w.start_error_seq)
        {
            return false;
        }
        true
    }

    fn has_pending_waiter(&self, page: usize) -> bool {
        self.waiters
            .iter()
            .any(|w| w.page == page && self.is_waiter_pending(w))
    }

    fn any_pending_waiter(&self) -> bool {
        self.waiters.iter().any(|w| self.is_waiter_pending(w))
    }
}

struct StreamShared {
    page_count: usize,
    state: Mutex<StreamState>,
    cv: Condvar,
}

enum StreamAction {
    Stop,
    Skip,
    Read(usize),
}

impl StreamShared {
    fn new(page_count: usize) -> Arc<Self> {
        Arc::new(Self {
            page_count,
            state: Mutex::new(StreamState {
                closed: false,
                started: false,
                focus: 0,
                cache: RawByteCache::new(RAW_CACHE_BUDGET),
                waiters: Vec::new(),
                next_waiter_id: 0,
                full_passes: 0,
                error_seq: 0,
                last_stream_error: None,
                page_errors: HashMap::new(),
            }),
            cv: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, StreamState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_focus(&self, page: usize) {
        let mut st = self.lock();
        let clamped = page.min(self.page_count.saturating_sub(1));
        let changed = !st.started || st.focus != clamped;
        st.started = true;
        st.focus = clamped;
        drop(st);
        if changed {
            self.cv.notify_all();
        }
    }

    fn wake_waiters(&self) {
        self.cv.notify_all();
    }

    fn close(&self) {
        let mut st = self.lock();
        st.closed = true;
        drop(st);
        self.cv.notify_all();
    }

    fn record_page_error(&self, index: usize, message: String) {
        let mut st = self.lock();
        st.error_seq = st.error_seq.wrapping_add(1);
        let seq = st.error_seq;
        st.page_errors.insert(index, (seq, message));
        drop(st);
        self.cv.notify_all();
    }

    fn record_stream_error(&self, message: String) {
        let mut st = self.lock();
        st.error_seq = st.error_seq.wrapping_add(1);
        let seq = st.error_seq;
        st.last_stream_error = Some((seq, message));
        drop(st);
        self.cv.notify_all();
    }

    fn store_page(&self, index: usize, bytes: Arc<Vec<u8>>) {
        let mut st = self.lock();
        st.page_errors.remove(&index);
        let StreamState {
            focus,
            cache,
            waiters,
            ..
        } = &mut *st;
        cache.insert(index, bytes, *focus, |k| {
            waiters.iter().any(|w| w.page == k)
        });
        drop(st);
        self.cv.notify_all();
    }

    fn wait_for_start(&self) -> bool {
        let mut st = self.lock();
        while !st.closed && !st.started && !st.any_pending_waiter() {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        !st.closed
    }

    fn before_entry(&self, page_idx: Option<usize>, seen_this_pass: &[bool]) -> StreamAction {
        let mut st = self.lock();
        loop {
            if st.closed {
                return StreamAction::Stop;
            }

            // Rewind immediately if the active focus page is waited on, uncached, and already passed.
            if st.has_pending_waiter(st.focus)
                && seen_this_pass.get(st.focus).copied().unwrap_or(false)
            {
                return StreamAction::Stop;
            }

            let mut any_waiter_ahead = false;
            let mut any_waiter_passed = false;
            for w in &st.waiters {
                if st.is_waiter_pending(w) {
                    if seen_this_pass.get(w.page).copied().unwrap_or(false) {
                        any_waiter_passed = true;
                    } else {
                        any_waiter_ahead = true;
                    }
                }
            }
            if !any_waiter_ahead && any_waiter_passed {
                return StreamAction::Stop;
            }

            let lookahead_hi =
                (st.focus + STREAM_READAHEAD_PAGES).min(self.page_count.saturating_sub(1));
            let any_lookahead_ahead = st.started
                && (st.focus..=lookahead_hi).any(|i| {
                    !st.cache.contains(i) && !st.page_errors.contains_key(&i) && !seen_this_pass[i]
                });

            if any_waiter_ahead || any_lookahead_ahead {
                if let Some(p) = page_idx
                    && !st.cache.contains(p)
                    && (st.has_pending_waiter(p)
                        || (!st.page_errors.contains_key(&p)
                            && p >= st.focus.saturating_sub(STREAM_KEEP_BEHIND)
                            && p <= lookahead_hi))
                {
                    return StreamAction::Read(p);
                }
                return StreamAction::Skip;
            }

            // All waiters and forward lookahead pages are satisfied; pause with decoder state intact.
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn wait_for_next_pass(&self, stopped_early: bool) -> bool {
        let mut st = self.lock();
        if !stopped_early {
            st.full_passes = st.full_passes.wrapping_add(1);
            self.cv.notify_all();
        }
        loop {
            if st.closed {
                return false;
            }
            if st.any_pending_waiter() {
                return true;
            }
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn read_page(
        &self,
        index: usize,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Arc<Vec<u8>>>, String> {
        if index >= self.page_count {
            return Err(format!("Page index {index} out of bounds"));
        }

        let (waiter_id, start_full_passes, start_error_seq) = {
            let mut st = self.lock();
            if let Some(bytes) = st.cache.get(index) {
                return Ok(Some(bytes));
            }
            if st.closed || is_cancelled() {
                return Ok(None);
            }
            st.next_waiter_id = st.next_waiter_id.wrapping_add(1);
            let id = st.next_waiter_id;
            let passes = st.full_passes;
            let err_seq = st.error_seq;
            st.waiters.push(StreamWaiter {
                id,
                page: index,
                start_error_seq: err_seq,
            });
            drop(st);
            self.cv.notify_all();
            (id, passes, err_seq)
        };

        struct WaiterGuard<'a> {
            shared: &'a StreamShared,
            id: u64,
        }
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                let mut st = self.shared.lock();
                st.waiters.retain(|w| w.id != self.id);
            }
        }
        let _guard = WaiterGuard {
            shared: self,
            id: waiter_id,
        };

        let mut st = self.lock();
        loop {
            if let Some(bytes) = st.cache.get(index) {
                return Ok(Some(bytes));
            }
            if st.closed || is_cancelled() {
                return Ok(None);
            }
            if let Some((seq, err)) = st.page_errors.get(&index)
                && *seq > start_error_seq
            {
                return Err(err.clone());
            }
            if let Some((seq, err)) = st.last_stream_error.as_ref()
                && *seq > start_error_seq
            {
                return Err(err.clone());
            }
            if st.full_passes.wrapping_sub(start_full_passes) >= 2 {
                return Err(format!(
                    "Page {} was not found in archive stream",
                    index + 1
                ));
            }
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct StreamHandle {
    shared: Arc<StreamShared>,
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        self.shared.close();
    }
}

enum ArchiveBackend {
    ZipParallel(Box<ZipParallel>),
    SevenZParallel(Box<SevenZParallel>),
    SevenZCached { pages: Vec<Arc<Vec<u8>>> },
    Streamed(StreamHandle),
    Pdf(Box<PdfDocument>),
}

pub struct ComicArchive {
    backend: ArchiveBackend,
    comic_info: Option<ComicInfo>,
}

impl ComicArchive {
    pub fn open(path: &Path) -> Result<Self, String> {
        match detect_format(path)? {
            ArchiveFormat::Zip => Self::open_zip(path),
            ArchiveFormat::SevenZ => Self::open_7z(path),
            ArchiveFormat::Rar => Self::open_rar(path),
            ArchiveFormat::Pdf => Ok(Self {
                backend: ArchiveBackend::Pdf(Box::new(PdfDocument::open(path)?)),
                comic_info: None,
            }),
        }
    }

    fn open_zip(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("Failed to open file: {e}"))?;
        let mut archive = ZipArchive::new(BufReader::new(file))
            .map_err(|e| format!("Failed to read ZIP/CBZ archive: {e}"))?;

        let mut entries: Vec<(usize, String)> = Vec::new();
        let mut comic_info_idx: Option<usize> = None;

        for i in 0..archive.len() {
            let name = match archive.name_for_index(i) {
                Some(Ok(n)) => n.into_owned(),
                Some(Err(_)) => {
                    let entry = archive
                        .by_index_raw(i)
                        .map_err(|e| format!("Failed to inspect archive entry {i}: {e}"))?;
                    String::from_utf8_lossy(entry.name_raw()).into_owned()
                }
                None => continue,
            };

            if name.ends_with('/') || name.ends_with('\\') || is_ignored_path(&name) {
                continue;
            }
            if comic_info_idx.is_none() && is_comic_info(&name) {
                comic_info_idx = Some(i);
            } else if is_supported_image(&name) {
                entries.push((i, name));
            }
        }

        if entries.is_empty() {
            return Err("No supported images found in this archive.".into());
        }

        entries.sort_by(|a, b| natord::compare(&a.1, &b.1).then_with(|| a.0.cmp(&b.0)));
        let zip_indices = entries.into_iter().map(|(idx, _)| idx).collect();

        let comic_info = comic_info_idx.and_then(|idx| {
            let mut entry = archive.by_index(idx).ok()?;
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).ok()?;
            parse_comic_info(&bytes)
        });

        Ok(Self {
            backend: ArchiveBackend::ZipParallel(Box::new(ZipParallel {
                path: path.to_path_buf(),
                zip_indices,
                readers: Mutex::new(vec![archive]),
                raw_cache: Mutex::new(RawByteCache::new(RAW_CACHE_BUDGET)),
                focus: Mutex::new(0),
            })),
            comic_info,
        })
    }

    fn open_7z(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("Failed to open file: {e}"))?;
        let mut buf_reader = BufReader::new(file);
        let parsed = SevenZMeta::read(&mut buf_reader, &Password::empty())
            .map_err(|e| format!("Failed to read 7Z/CB7 archive: {e}"))?;

        let mut total_image_bytes: u64 = 0;
        let mut image_entries: Vec<(usize, String)> = Vec::new();
        let mut comic_info_entry: Option<(String, usize)> = None;
        let mut stream_ordinal: usize = 0;

        for entry in &parsed.files {
            if entry.is_directory() || !entry.has_stream() {
                continue;
            }
            let pos = stream_ordinal;
            stream_ordinal += 1;

            let name = entry.name();
            if is_ignored_path(name) {
                continue;
            }
            if comic_info_entry.is_none() && is_comic_info(name) {
                comic_info_entry = Some((name.to_string(), pos));
            } else if is_supported_image(name) {
                total_image_bytes = total_image_bytes.saturating_add(entry.size());
                image_entries.push((pos, name.to_string()));
            }
        }

        let image_count = image_entries.len();
        if image_count == 0 {
            return Err("No supported images found in this archive.".into());
        }

        image_entries.sort_by(|a, b| natord::compare(&a.1, &b.1).then_with(|| a.0.cmp(&b.0)));

        // Path 1: Non-solid 7z — each image is in an independent block, so workers read in parallel.
        if !parsed.is_solid && parsed.blocks.len() >= image_count {
            let mut reader =
                SevenZReader::from_archive(parsed.clone(), buf_reader, Password::empty());
            reader.set_thread_count(1);

            let comic_info = comic_info_entry.and_then(|(name, _)| {
                let bytes = reader.read_file(&name).ok()?;
                parse_comic_info(&bytes)
            });

            let names = image_entries.into_iter().map(|(_, name)| name).collect();

            return Ok(Self {
                backend: ArchiveBackend::SevenZParallel(Box::new(SevenZParallel {
                    path: path.to_path_buf(),
                    parsed,
                    names,
                    readers: Mutex::new(vec![reader]),
                    raw_cache: Mutex::new(RawByteCache::new(RAW_CACHE_BUDGET)),
                    focus: Mutex::new(0),
                })),
                comic_info,
            });
        }

        // Path 2: Small/medium solid 7z (<= 256 MiB) — unpack once in a single sequential pass.
        if total_image_bytes <= MAX_7Z_RAM_CACHE {
            let mut reader = SevenZReader::from_archive(parsed, buf_reader, Password::empty());
            let mut raw_pages: Vec<(String, Vec<u8>)> = Vec::with_capacity(image_count);
            let mut comic_info: Option<ComicInfo> = None;

            reader
                .for_each_entries(|entry, data| {
                    if entry.is_directory() || !entry.has_stream() {
                        return Ok(true);
                    }
                    let name = entry.name();
                    if is_ignored_path(name) {
                        return Ok(true);
                    }

                    if comic_info.is_none() && is_comic_info(name) {
                        let mut buf = Vec::new();
                        data.read_to_end(&mut buf)?;
                        comic_info = parse_comic_info(&buf);
                    } else if is_supported_image(name) {
                        let cap = entry.size().min(MAX_PREALLOC_BYTES) as usize;
                        let mut buf = Vec::with_capacity(cap);
                        data.read_to_end(&mut buf)?;
                        raw_pages.push((name.to_string(), buf));
                    }
                    Ok(true)
                })
                .map_err(|e| format!("Failed to decompress 7Z/CB7 archive: {e}"))?;

            raw_pages.sort_by(|a, b| natord::compare(&a.0, &b.0));
            let pages = raw_pages
                .into_iter()
                .map(|(_, bytes)| Arc::new(bytes))
                .collect();

            return Ok(Self {
                backend: ArchiveBackend::SevenZCached { pages },
                comic_info,
            });
        }

        // Path 3: Large solid 7z (> 256 MiB, e.g. 2 GB archives) — instant open + persistent streamer.
        // Only read ComicInfo.xml on open if it is the very first streamed entry so we never
        // decompress gigabytes of solid data just to read metadata.
        let comic_info = match comic_info_entry {
            Some((name, 0)) => {
                let mut reader =
                    SevenZReader::from_archive(parsed.clone(), buf_reader, Password::empty());
                reader
                    .read_file(&name)
                    .ok()
                    .and_then(|b| parse_comic_info(&b))
            }
            _ => None,
        };

        let ordinal_to_page = build_ordinal_map(stream_ordinal, &image_entries);

        let shared = StreamShared::new(image_count);
        let streamer_shared = Arc::clone(&shared);
        let streamer_path = path.to_path_buf();
        thread::spawn(move || {
            run_7z_solid_streamer(streamer_path, parsed, ordinal_to_page, streamer_shared);
        });

        Ok(Self {
            backend: ArchiveBackend::Streamed(StreamHandle { shared }),
            comic_info,
        })
    }

    fn open_rar(path: &Path) -> Result<Self, String> {
        let mut archive = unrar::Archive::new(path)
            .open_for_processing()
            .map_err(|e| format!("Failed to read RAR/CBR archive: {e}"))?;

        // For solid RARs, only read ComicInfo.xml if it is the very first file so we never
        // decompress solid payloads on open, then list remaining entries in metadata-only mode.
        if archive.is_solid() {
            let mut comic_info = None;
            while let Some(header) = archive
                .read_header()
                .map_err(|e| format!("Failed to inspect RAR entry: {e}"))?
            {
                if !header.entry().is_file() {
                    archive = header
                        .skip()
                        .map_err(|e| format!("Failed to skip RAR entry: {e}"))?;
                    continue;
                }
                let is_ci = is_comic_info(&header.entry().filename.to_string_lossy());
                if is_ci && let Ok((bytes, _)) = header.read() {
                    comic_info = parse_comic_info(&bytes);
                }
                break;
            }
            return Self::finish_open_rar_listing(path, comic_info);
        }

        // Non-solid RAR: scan all headers and read ComicInfo.xml inline in a single pass
        // (`header.skip()` is seek-only on non-solid archives).
        let mut image_entries: Vec<(usize, String)> = Vec::new();
        let mut comic_info: Option<ComicInfo> = None;
        let mut file_ordinal: usize = 0;

        while let Some(header) = archive
            .read_header()
            .map_err(|e| format!("Failed to inspect RAR entry: {e}"))?
        {
            if !header.entry().is_file() {
                archive = header
                    .skip()
                    .map_err(|e| format!("Failed to skip RAR entry: {e}"))?;
                continue;
            }
            let pos = file_ordinal;
            file_ordinal += 1;

            let name = header.entry().filename.to_string_lossy().into_owned();
            if is_ignored_path(&name) {
                archive = header
                    .skip()
                    .map_err(|e| format!("Failed to skip RAR entry: {e}"))?;
                continue;
            }
            if comic_info.is_none() && is_comic_info(&name) {
                match header.read() {
                    Ok((bytes, next)) => {
                        comic_info = parse_comic_info(&bytes);
                        archive = next;
                        continue;
                    }
                    Err(_) => {
                        // A corrupt ComicInfo.xml should not prevent opening the archive.
                        return Self::finish_open_rar_listing(path, comic_info);
                    }
                }
            }
            if is_supported_image(&name) {
                image_entries.push((pos, name));
            }
            archive = header
                .skip()
                .map_err(|e| format!("Failed to skip RAR entry: {e}"))?;
        }

        Self::build_rar_stream(path, image_entries, file_ordinal, comic_info)
    }

    fn finish_open_rar_listing(path: &Path, comic_info: Option<ComicInfo>) -> Result<Self, String> {
        let listing = unrar::Archive::new(path)
            .open_for_listing()
            .map_err(|e| format!("Failed to read RAR/CBR archive: {e}"))?;

        let mut image_entries: Vec<(usize, String)> = Vec::new();
        let mut file_ordinal: usize = 0;

        for header in listing {
            let entry = header.map_err(|e| format!("Failed to inspect RAR entry: {e}"))?;
            if !entry.is_file() {
                continue;
            }
            let pos = file_ordinal;
            file_ordinal += 1;

            let name = entry.filename.to_string_lossy().into_owned();
            if !is_ignored_path(&name) && is_supported_image(&name) {
                image_entries.push((pos, name));
            }
        }

        Self::build_rar_stream(path, image_entries, file_ordinal, comic_info)
    }

    fn build_rar_stream(
        path: &Path,
        mut image_entries: Vec<(usize, String)>,
        file_ordinal: usize,
        comic_info: Option<ComicInfo>,
    ) -> Result<Self, String> {
        if image_entries.is_empty() {
            return Err("No supported images found in this archive.".into());
        }

        image_entries.sort_by(|a, b| natord::compare(&a.1, &b.1).then_with(|| a.0.cmp(&b.0)));
        let page_count = image_entries.len();
        let ordinal_to_page = build_ordinal_map(file_ordinal, &image_entries);

        let shared = StreamShared::new(page_count);
        let streamer_shared = Arc::clone(&shared);
        let streamer_path = path.to_path_buf();
        thread::spawn(move || {
            run_rar_streamer(streamer_path, ordinal_to_page, streamer_shared);
        });

        Ok(Self {
            backend: ArchiveBackend::Streamed(StreamHandle { shared }),
            comic_info,
        })
    }

    pub fn page_count(&self) -> usize {
        match &self.backend {
            ArchiveBackend::ZipParallel(z) => z.zip_indices.len(),
            ArchiveBackend::SevenZParallel(s) => s.names.len(),
            ArchiveBackend::SevenZCached { pages } => pages.len(),
            ArchiveBackend::Streamed(h) => h.shared.page_count,
            ArchiveBackend::Pdf(pdf) => pdf.page_count(),
        }
    }

    pub fn comic_info(&self) -> Option<&ComicInfo> {
        self.comic_info.as_ref()
    }

    /// Updates the reader's current focus page for cache eviction and solid-stream lookahead.
    pub fn set_focus(&self, page: usize) {
        match &self.backend {
            ArchiveBackend::ZipParallel(z) => {
                *z.focus.lock().unwrap_or_else(|e| e.into_inner()) = page;
            }
            ArchiveBackend::SevenZParallel(s) => {
                *s.focus.lock().unwrap_or_else(|e| e.into_inner()) = page;
            }
            ArchiveBackend::SevenZCached { .. } | ArchiveBackend::Pdf(_) => {}
            ArchiveBackend::Streamed(h) => h.shared.set_focus(page),
        }
    }

    /// Wakes workers waiting on a streamed archive so stale jobs can cancel promptly.
    pub fn wake_waiters(&self) {
        if let ArchiveBackend::Streamed(h) = &self.backend {
            h.shared.wake_waiters();
        }
    }

    /// Immediately stops any background streamer thread and unblocks waiting workers.
    pub fn cancel(&self) {
        if let ArchiveBackend::Streamed(h) = &self.backend {
            h.shared.close();
        }
    }

    /// Renders or decodes page `index` directly at `target_h`.
    /// Returns `Ok(None)` if cancelled mid-work.
    pub fn render_page(
        &self,
        index: usize,
        target_h: u32,
        resizer: &mut Resizer,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<DecodedPage>, String> {
        if is_cancelled() {
            return Ok(None);
        }

        if let ArchiveBackend::Pdf(pdf) = &self.backend {
            return pdf.render_page(index, target_h).map(Some);
        }

        let Some(bytes) = self.read_page_bytes(index, is_cancelled)? else {
            return Ok(None);
        };
        if is_cancelled() {
            return Ok(None);
        }
        decode::decode_and_downscale(&bytes, target_h, resizer).map(Some)
    }

    fn read_page_bytes(
        &self,
        index: usize,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Arc<Vec<u8>>>, String> {
        if is_cancelled() {
            return Ok(None);
        }

        match &self.backend {
            ArchiveBackend::SevenZCached { pages } => pages
                .get(index)
                .cloned()
                .map(Some)
                .ok_or_else(|| format!("Page index {index} out of bounds")),
            ArchiveBackend::ZipParallel(z) => read_zip_parallel(z, index, is_cancelled),
            ArchiveBackend::SevenZParallel(s) => read_7z_parallel(s, index, is_cancelled),
            ArchiveBackend::Streamed(h) => h.shared.read_page(index, is_cancelled),
            ArchiveBackend::Pdf(_) => Err("PDF pages must be rendered via render_page".into()),
        }
    }
}

fn build_ordinal_map(
    total_entries: usize,
    sorted_entries: &[(usize, String)],
) -> Vec<Option<usize>> {
    let mut map = vec![None; total_entries];
    for (page_idx, (ord, _)) in sorted_entries.iter().enumerate() {
        if let Some(slot) = map.get_mut(*ord) {
            *slot = Some(page_idx);
        }
    }
    map
}

fn read_zip_parallel(
    zip: &ZipParallel,
    index: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Option<Arc<Vec<u8>>>, String> {
    let &zip_index = zip
        .zip_indices
        .get(index)
        .ok_or_else(|| format!("Page index {index} out of bounds"))?;

    if let Some(cached) = zip
        .raw_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(index)
    {
        return Ok(Some(cached));
    }

    if is_cancelled() {
        return Ok(None);
    }

    let mut reader = match zip.readers.lock().unwrap_or_else(|e| e.into_inner()).pop() {
        Some(r) => r,
        None => {
            let file = File::open(&zip.path).map_err(|e| format!("Failed to open file: {e}"))?;
            ZipArchive::new(BufReader::new(file))
                .map_err(|e| format!("Failed to read ZIP/CBZ archive: {e}"))?
        }
    };

    let buf = {
        let mut entry = reader
            .by_index(zip_index)
            .map_err(|e| format!("Failed to read page {}: {e}", index + 1))?;
        let capacity = entry.size().min(MAX_PREALLOC_BYTES) as usize;
        let mut buf = Vec::with_capacity(capacity);
        entry
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed to decompress page {}: {e}", index + 1))?;
        buf
    };

    {
        let mut pool = zip.readers.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() < MAX_READER_POOL {
            pool.push(reader);
        }
    }

    let bytes = Arc::new(buf);
    let focus = *zip.focus.lock().unwrap_or_else(|e| e.into_inner());
    zip.raw_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(index, Arc::clone(&bytes), focus, |_| false);

    Ok(Some(bytes))
}

fn read_7z_parallel(
    sz: &SevenZParallel,
    index: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Option<Arc<Vec<u8>>>, String> {
    let name = sz
        .names
        .get(index)
        .ok_or_else(|| format!("Page index {index} out of bounds"))?;

    if let Some(cached) = sz
        .raw_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(index)
    {
        return Ok(Some(cached));
    }

    if is_cancelled() {
        return Ok(None);
    }

    let mut reader = match sz.readers.lock().unwrap_or_else(|e| e.into_inner()).pop() {
        Some(r) => r,
        None => {
            let file = File::open(&sz.path).map_err(|e| format!("Failed to open file: {e}"))?;
            let mut r = SevenZReader::from_archive(
                sz.parsed.clone(),
                BufReader::new(file),
                Password::empty(),
            );
            r.set_thread_count(1);
            r
        }
    };

    let buf = reader
        .read_file(name)
        .map_err(|e| format!("Failed to decompress '{name}': {e}"))?;

    {
        let mut pool = sz.readers.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() < MAX_READER_POOL {
            pool.push(reader);
        }
    }

    let bytes = Arc::new(buf);
    let focus = *sz.focus.lock().unwrap_or_else(|e| e.into_inner());
    sz.raw_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(index, Arc::clone(&bytes), focus, |_| false);

    Ok(Some(bytes))
}

fn run_7z_solid_streamer(
    path: PathBuf,
    parsed: SevenZMeta,
    ordinal_to_page: Vec<Option<usize>>,
    shared: Arc<StreamShared>,
) {
    if !shared.wait_for_start() {
        return;
    }

    let mut seen_this_pass = vec![false; shared.page_count];

    loop {
        seen_this_pass.fill(false);
        let mut stream_ordinal: usize = 0;

        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                shared.record_stream_error(format!("Failed to reopen 7Z/CB7 archive: {e}"));
                if !shared.wait_for_next_pass(true) {
                    return;
                }
                continue;
            }
        };
        let mut reader =
            SevenZReader::from_archive(parsed.clone(), BufReader::new(file), Password::empty());

        let mut stopped_early = false;
        let mut current_read_page: Option<usize> = None;
        let res = reader.for_each_entries_with_decision(|entry, data| {
            if entry.is_directory() || !entry.has_stream() {
                return Ok(EntryDecision::Continue);
            }

            let ord = stream_ordinal;
            stream_ordinal += 1;
            let page_idx = ordinal_to_page.get(ord).copied().flatten();
            let action = shared.before_entry(page_idx, &seen_this_pass);
            if let Some(p) = page_idx {
                seen_this_pass[p] = true;
            }

            match action {
                StreamAction::Stop => {
                    stopped_early = true;
                    Ok(EntryDecision::Stop)
                }
                StreamAction::Skip => Ok(EntryDecision::Continue),
                StreamAction::Read(p) => {
                    current_read_page = Some(p);
                    let cap = entry.size().min(MAX_PREALLOC_BYTES) as usize;
                    let mut buf = Vec::with_capacity(cap);
                    data.read_to_end(&mut buf)?;
                    current_read_page = None;
                    shared.store_page(p, Arc::new(buf));
                    Ok(EntryDecision::Continue)
                }
            }
        });

        if let Err(e) = res {
            stopped_early = true;
            if let Some(p) = current_read_page {
                shared.record_page_error(p, format!("Failed to decompress page {}: {e}", p + 1));
            } else {
                shared.record_stream_error(format!("Failed to decompress 7Z/CB7 archive: {e}"));
            }
        }

        if !shared.wait_for_next_pass(stopped_early) {
            return;
        }
    }
}

fn run_rar_streamer(path: PathBuf, ordinal_to_page: Vec<Option<usize>>, shared: Arc<StreamShared>) {
    if !shared.wait_for_start() {
        return;
    }

    let mut seen_this_pass = vec![false; shared.page_count];

    loop {
        seen_this_pass.fill(false);
        let mut file_ordinal: usize = 0;

        let mut archive = match unrar::Archive::new(&path).open_for_processing() {
            Ok(a) => a,
            Err(e) => {
                shared.record_stream_error(format!("Failed to reopen RAR/CBR archive: {e}"));
                if !shared.wait_for_next_pass(true) {
                    return;
                }
                continue;
            }
        };

        let mut stopped_early = false;
        loop {
            let header = match archive.read_header() {
                Ok(Some(h)) => h,
                Ok(None) => break,
                Err(e) => {
                    shared.record_stream_error(format!("Failed to read RAR header: {e}"));
                    stopped_early = true;
                    break;
                }
            };

            if !header.entry().is_file() {
                archive = match header.skip() {
                    Ok(next) => next,
                    Err(e) => {
                        shared.record_stream_error(format!("Failed to skip RAR entry: {e}"));
                        stopped_early = true;
                        break;
                    }
                };
                continue;
            }

            let ord = file_ordinal;
            file_ordinal += 1;
            let page_idx = ordinal_to_page.get(ord).copied().flatten();
            let action = shared.before_entry(page_idx, &seen_this_pass);
            if let Some(p) = page_idx {
                seen_this_pass[p] = true;
            }

            match action {
                StreamAction::Stop => {
                    stopped_early = true;
                    break;
                }
                StreamAction::Skip => {
                    archive = match header.skip() {
                        Ok(next) => next,
                        Err(e) => {
                            shared.record_stream_error(format!("Failed to skip RAR entry: {e}"));
                            stopped_early = true;
                            break;
                        }
                    };
                }
                StreamAction::Read(p) => {
                    let (bytes, next) = match header.read() {
                        Ok(res) => res,
                        Err(e) => {
                            shared.record_page_error(
                                p,
                                format!("Failed to decompress page {}: {e}", p + 1),
                            );
                            stopped_early = true;
                            break;
                        }
                    };
                    archive = next;
                    shared.store_page(p, Arc::new(bytes));
                }
            }
        }

        if !shared.wait_for_next_pass(stopped_early) {
            return;
        }
    }
}

fn detect_format(path: &Path) -> Result<ArchiveFormat, String> {
    let mut file = File::open(path).map_err(|e| format!("Failed to open file: {e}"))?;
    let mut magic = [0u8; 8];
    let n = file.read(&mut magic).unwrap_or(0);

    if n >= 4 && &magic[..4] == b"PK\x03\x04" {
        return Ok(ArchiveFormat::Zip);
    }
    if n >= 5 && &magic[..5] == b"%PDF-" {
        return Ok(ArchiveFormat::Pdf);
    }
    if n >= 6 && &magic[..6] == b"7z\xBC\xAF\x27\x1C" {
        return Ok(ArchiveFormat::SevenZ);
    }
    if n >= 7 && &magic[..7] == b"Rar!\x1A\x07\x00"
        || n >= 8 && &magic[..8] == b"Rar!\x1A\x07\x01\x00"
    {
        return Ok(ArchiveFormat::Rar);
    }

    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("cbz" | "zip") => Ok(ArchiveFormat::Zip),
        Some("cb7" | "7z") => Ok(ArchiveFormat::SevenZ),
        Some("cbr" | "rar") => Ok(ArchiveFormat::Rar),
        Some("pdf") => Ok(ArchiveFormat::Pdf),
        _ => Err("Unsupported archive format.".into()),
    }
}

fn parse_comic_info(bytes: &[u8]) -> Option<ComicInfo> {
    let mut reader = Reader::from_reader(bytes);

    let mut info = ComicInfo::default();
    let mut depth: usize = 0;
    let mut current_tag: Option<String> = None;
    let mut text_buf = String::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                if depth == 2 {
                    let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                    if matches!(name.as_str(), "Series" | "Number" | "Title") {
                        current_tag = Some(name);
                        text_buf.clear();
                    }
                }
            }
            Ok(Event::Text(e)) if current_tag.is_some() => {
                if let Ok(text) = e.unescape() {
                    text_buf.push_str(&text);
                }
            }
            Ok(Event::CData(e)) if current_tag.is_some() => {
                text_buf.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::End(_)) => {
                if depth == 2
                    && let Some(tag) = current_tag.take()
                {
                    let value = text_buf.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !value.is_empty() {
                        match tag.as_str() {
                            "Series" if info.series.is_none() => info.series = Some(value),
                            "Number" if info.number.is_none() => info.number = Some(value),
                            "Title" if info.title.is_none() => info.title = Some(value),
                            _ => {}
                        }
                    }
                    text_buf.clear();
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }

    if info.series.is_some() || info.number.is_some() || info.title.is_some() {
        Some(info)
    } else {
        None
    }
}

fn is_ignored_path(name: &str) -> bool {
    name.starts_with("__MACOSX/") || name.starts_with("__MACOSX\\")
}

fn is_comic_info(name: &str) -> bool {
    Path::new(name)
        .file_name()
        .and_then(|f| f.to_str())
        .is_some_and(|f| f.eq_ignore_ascii_case("ComicInfo.xml"))
}

fn is_supported_image(name: &str) -> bool {
    let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn ordinal_map_preserves_duplicate_filenames() {
        let mut entries = vec![
            (0usize, "01.jpg".to_string()),
            (2usize, "01.jpg".to_string()),
            (3usize, "02.jpg".to_string()),
        ];
        entries.sort_by(|a, b| natord::compare(&a.1, &b.1).then_with(|| a.0.cmp(&b.0)));

        let map = build_ordinal_map(4, &entries);
        assert_eq!(map, vec![Some(0), None, Some(1), Some(2)]);
    }

    #[test]
    fn stream_recovers_after_page_and_stream_errors_on_retry() {
        let shared = StreamShared::new(2);
        let streamer_shared = Arc::clone(&shared);
        let page0_attempts = Arc::new(AtomicUsize::new(0));
        let page0_attempts_bg = Arc::clone(&page0_attempts);

        let handle = thread::spawn(move || {
            if !streamer_shared.wait_for_start() {
                return;
            }
            let mut seen = vec![false; 2];
            let mut stream_failed_once = false;
            loop {
                seen.fill(false);
                if !stream_failed_once {
                    stream_failed_once = true;
                    streamer_shared.record_stream_error("transient I/O error".into());
                    if !streamer_shared.wait_for_next_pass(true) {
                        return;
                    }
                    continue;
                }

                let mut stopped_early = false;
                for ord in 0..2 {
                    let action = streamer_shared.before_entry(Some(ord), &seen);
                    seen[ord] = true;
                    match action {
                        StreamAction::Stop => {
                            stopped_early = true;
                            break;
                        }
                        StreamAction::Skip => {}
                        StreamAction::Read(0) => {
                            if page0_attempts_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                                streamer_shared.record_page_error(0, "corrupt frame".into());
                                stopped_early = true;
                                break;
                            }
                            streamer_shared.store_page(0, Arc::new(vec![10, 20]));
                        }
                        StreamAction::Read(1) => {
                            streamer_shared.store_page(1, Arc::new(vec![30, 40]));
                        }
                        StreamAction::Read(_) => {}
                    }
                }

                if !streamer_shared.wait_for_next_pass(stopped_early) {
                    return;
                }
            }
        });

        let never_cancel = || false;

        // First attempt hits transient stream error.
        let err1 = shared.read_page(0, &never_cancel).unwrap_err();
        assert!(err1.contains("transient"));

        // Retry hits per-page error on page 0.
        let err2 = shared.read_page(0, &never_cancel).unwrap_err();
        assert!(err2.contains("corrupt"));

        // Page 1 still succeeds without being poisoned by page 0's error.
        let p1 = shared.read_page(1, &never_cancel).unwrap().unwrap();
        assert_eq!(&*p1, &[30, 40]);

        // Second retry on page 0 succeeds cleanly.
        let p0 = shared.read_page(0, &never_cancel).unwrap().unwrap();
        assert_eq!(&*p0, &[10, 20]);

        shared.close();
        handle.join().unwrap();
    }

    #[test]
    fn parse_comic_info_accumulates_split_text_and_ignores_nested_tags() {
        let xml = br#"<?xml version="1.0" encoding="utf-8"?>
<ComicInfo>
  <Series>Tom &amp; <!-- split --> Jerry</Series>
  <Number><![CDATA[12]]></Number>
  <Title>  The   Great <!-- note --> Escape </Title>
  <Pages>
    <Page><Title>Nested Page Title</Title></Page>
  </Pages>
</ComicInfo>"#;

        let info = parse_comic_info(xml).expect("ComicInfo.xml should parse");
        assert_eq!(info.series.as_deref(), Some("Tom & Jerry"));
        assert_eq!(info.number.as_deref(), Some("12"));
        assert_eq!(info.title.as_deref(), Some("The Great Escape"));
    }
}
