use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, GenericImageView};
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
pub const MAX_TEX_DIM: u32 = 8192;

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

pub struct DecodedPage {
    pub image: image::RgbaImage,
    pub src_width: u32,
    pub src_height: u32,
}

enum ArchiveFormat {
    Zip,
    SevenZ,
    Rar,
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
        pinned: Option<&HashMap<usize, usize>>,
    ) {
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        if let Some(old) = self.entries.insert(index, bytes) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        }
        self.evict_over_budget(index, focus, pinned);
    }

    fn evict_over_budget(
        &mut self,
        just_inserted: usize,
        focus: usize,
        pinned: Option<&HashMap<usize, usize>>,
    ) {
        while self.total_bytes > self.budget && self.entries.len() > 1 {
            let victim = self
                .entries
                .keys()
                .copied()
                .filter(|&k| {
                    k != just_inserted && k != focus && pinned.is_none_or(|p| !p.contains_key(&k))
                })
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

struct StreamState {
    closed: bool,
    started: bool,
    focus: usize,
    cache: RawByteCache,
    waiters: HashMap<usize, usize>,
    full_passes: u64,
    stream_error: Option<String>,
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
                waiters: HashMap::new(),
                full_passes: 0,
                stream_error: None,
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

    fn set_error(&self, message: String) {
        let mut st = self.lock();
        st.stream_error = Some(message);
        drop(st);
        self.cv.notify_all();
    }

    fn store_page(&self, index: usize, bytes: Arc<Vec<u8>>) {
        let mut st = self.lock();
        let StreamState {
            focus,
            cache,
            waiters,
            ..
        } = &mut *st;
        cache.insert(index, bytes, *focus, Some(waiters));
        drop(st);
        self.cv.notify_all();
    }

    fn wait_for_start(&self) -> bool {
        let mut st = self.lock();
        while !st.closed && !st.started && st.waiters.is_empty() {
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
            if st.waiters.contains_key(&st.focus)
                && !st.cache.contains(st.focus)
                && seen_this_pass.get(st.focus).copied().unwrap_or(false)
            {
                return StreamAction::Stop;
            }

            let mut any_waiter_ahead = false;
            let mut any_waiter_passed = false;
            for &w in st.waiters.keys() {
                if !st.cache.contains(w) {
                    if seen_this_pass.get(w).copied().unwrap_or(false) {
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
                && (st.focus..=lookahead_hi).any(|i| !st.cache.contains(i) && !seen_this_pass[i]);

            if any_waiter_ahead || any_lookahead_ahead {
                if let Some(p) = page_idx
                    && !st.cache.contains(p)
                    && (st.waiters.contains_key(&p)
                        || (p >= st.focus.saturating_sub(STREAM_KEEP_BEHIND) && p <= lookahead_hi))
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
            if st.waiters.keys().any(|&w| !st.cache.contains(w)) {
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

        let start_full_passes = {
            let mut st = self.lock();
            if let Some(bytes) = st.cache.get(index) {
                return Ok(Some(bytes));
            }
            if st.closed || is_cancelled() {
                return Ok(None);
            }
            if let Some(err) = st.stream_error.clone() {
                return Err(err);
            }
            *st.waiters.entry(index).or_insert(0) += 1;
            let passes = st.full_passes;
            drop(st);
            self.cv.notify_all();
            passes
        };

        struct WaiterGuard<'a> {
            shared: &'a StreamShared,
            index: usize,
        }
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                let mut st = self.shared.lock();
                if let Some(count) = st.waiters.get_mut(&self.index) {
                    if *count <= 1 {
                        st.waiters.remove(&self.index);
                    } else {
                        *count -= 1;
                    }
                }
            }
        }
        let _guard = WaiterGuard {
            shared: self,
            index,
        };

        let mut st = self.lock();
        loop {
            if let Some(bytes) = st.cache.get(index) {
                return Ok(Some(bytes));
            }
            if st.closed || is_cancelled() {
                return Ok(None);
            }
            if let Some(err) = st.stream_error.clone() {
                return Err(err);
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
        }
    }

    fn open_zip(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("Failed to open file: {e}"))?;
        let mut archive = ZipArchive::new(BufReader::new(file))
            .map_err(|e| format!("Failed to read ZIP/CBZ archive: {e}"))?;

        let mut entries: Vec<(usize, String)> = Vec::new();
        let mut comic_info_idx: Option<usize> = None;

        for i in 0..archive.len() {
            let entry = archive
                .by_index(i)
                .map_err(|e| format!("Failed to inspect archive entry {i}: {e}"))?;

            let name = entry.name().map_or_else(
                |_| String::from_utf8_lossy(entry.name_raw()).into_owned(),
                |n| n.into_owned(),
            );

            if entry.is_dir() || is_ignored_path(&name) {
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

        entries.sort_by(|a, b| natord::compare(&a.1, &b.1));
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
        let mut names = Vec::new();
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
                names.push(name.to_string());
            }
        }

        let image_count = names.len();
        if image_count == 0 {
            return Err("No supported images found in this archive.".into());
        }

        names.sort_by(|a, b| natord::compare(a, b));

        // Path 1: Non-solid 7z — each image is in an independent block, so workers read in parallel.
        if !parsed.is_solid && parsed.blocks.len() >= image_count {
            let mut reader =
                SevenZReader::from_archive(parsed.clone(), buf_reader, Password::empty());
            reader.set_thread_count(1);

            let comic_info = comic_info_entry.and_then(|(name, _)| {
                let bytes = reader.read_file(&name).ok()?;
                parse_comic_info(&bytes)
            });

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

        let name_to_page: HashMap<String, usize> = names
            .into_iter()
            .enumerate()
            .map(|(page_idx, name)| (name, page_idx))
            .collect();

        let shared = StreamShared::new(image_count);
        let streamer_shared = Arc::clone(&shared);
        let streamer_path = path.to_path_buf();
        thread::spawn(move || {
            run_7z_solid_streamer(streamer_path, parsed, name_to_page, streamer_shared);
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

        let mut names = Vec::new();
        let mut comic_info: Option<ComicInfo> = None;

        while let Some(header) = archive
            .read_header()
            .map_err(|e| format!("Failed to inspect RAR entry: {e}"))?
        {
            let entry = header.entry();
            let name = entry.filename.to_string_lossy().into_owned();
            let is_file = entry.is_file() && !is_ignored_path(&name);

            if is_file && comic_info.is_none() && is_comic_info(&name) {
                let (bytes, next) = header
                    .read()
                    .map_err(|e| format!("Failed to read ComicInfo.xml: {e}"))?;
                comic_info = parse_comic_info(&bytes);
                archive = next;
            } else {
                if is_file && is_supported_image(&name) {
                    names.push(name);
                }
                archive = header
                    .skip()
                    .map_err(|e| format!("Failed to skip RAR entry: {e}"))?;
            }
        }

        if names.is_empty() {
            return Err("No supported images found in this archive.".into());
        }

        names.sort_by(|a, b| natord::compare(a, b));
        let page_count = names.len();
        let name_to_page: HashMap<String, usize> = names
            .into_iter()
            .enumerate()
            .map(|(page_idx, name)| (name, page_idx))
            .collect();

        let shared = StreamShared::new(page_count);
        let streamer_shared = Arc::clone(&shared);
        let streamer_path = path.to_path_buf();
        thread::spawn(move || {
            run_rar_streamer(streamer_path, name_to_page, streamer_shared);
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
            ArchiveBackend::SevenZCached { .. } => {}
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

    /// Reads raw compressed image bytes for `index`. Returns `Ok(None)` if cancelled while waiting.
    pub fn read_page_bytes(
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
        }
    }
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
        .insert(index, Arc::clone(&bytes), focus, None);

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
        .insert(index, Arc::clone(&bytes), focus, None);

    Ok(Some(bytes))
}

fn run_7z_solid_streamer(
    path: PathBuf,
    parsed: SevenZMeta,
    name_to_page: HashMap<String, usize>,
    shared: Arc<StreamShared>,
) {
    if !shared.wait_for_start() {
        return;
    }

    let mut seen_this_pass = vec![false; shared.page_count];

    loop {
        seen_this_pass.fill(false);

        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                shared.set_error(format!("Failed to reopen 7Z/CB7 archive: {e}"));
                return;
            }
        };
        let mut reader =
            SevenZReader::from_archive(parsed.clone(), BufReader::new(file), Password::empty());

        let mut stopped_early = false;
        let res = reader.for_each_entries_with_decision(|entry, data| {
            if entry.is_directory() || !entry.has_stream() {
                return Ok(EntryDecision::Continue);
            }

            let page_idx = name_to_page.get(entry.name()).copied();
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
                    let cap = entry.size().min(MAX_PREALLOC_BYTES) as usize;
                    let mut buf = Vec::with_capacity(cap);
                    data.read_to_end(&mut buf)?;
                    shared.store_page(p, Arc::new(buf));
                    Ok(EntryDecision::Continue)
                }
            }
        });

        if let Err(e) = res {
            shared.set_error(format!("Failed to decompress 7Z/CB7 archive: {e}"));
            return;
        }

        if !shared.wait_for_next_pass(stopped_early) {
            return;
        }
    }
}

fn run_rar_streamer(
    path: PathBuf,
    name_to_page: HashMap<String, usize>,
    shared: Arc<StreamShared>,
) {
    if !shared.wait_for_start() {
        return;
    }

    let mut seen_this_pass = vec![false; shared.page_count];

    loop {
        seen_this_pass.fill(false);

        let mut archive = match unrar::Archive::new(&path).open_for_processing() {
            Ok(a) => a,
            Err(e) => {
                shared.set_error(format!("Failed to reopen RAR/CBR archive: {e}"));
                return;
            }
        };

        let mut stopped_early = false;
        loop {
            let header = match archive.read_header() {
                Ok(Some(h)) => h,
                Ok(None) => break,
                Err(e) => {
                    shared.set_error(format!("Failed to read RAR header: {e}"));
                    return;
                }
            };

            let is_file = header.entry().is_file();
            if !is_file {
                archive = match header.skip() {
                    Ok(next) => next,
                    Err(e) => {
                        shared.set_error(format!("Failed to skip RAR entry: {e}"));
                        return;
                    }
                };
                continue;
            }

            let name = header.entry().filename.to_string_lossy();
            let page_idx = name_to_page.get(name.as_ref()).copied();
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
                            shared.set_error(format!("Failed to skip RAR entry: {e}"));
                            return;
                        }
                    };
                }
                StreamAction::Read(p) => {
                    let (bytes, next) = match header.read() {
                        Ok(res) => res,
                        Err(e) => {
                            shared.set_error(format!("Failed to decompress RAR entry: {e}"));
                            return;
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

fn detect_format(path: &Path) -> Result<ArchiveFormat, String> {
    let mut file = File::open(path).map_err(|e| format!("Failed to open file: {e}"))?;
    let mut magic = [0u8; 8];
    let n = file.read(&mut magic).unwrap_or(0);

    if n >= 4 && &magic[..4] == b"PK\x03\x04" {
        return Ok(ArchiveFormat::Zip);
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
        _ => Err("Unsupported archive format.".into()),
    }
}

fn parse_comic_info(bytes: &[u8]) -> Option<ComicInfo> {
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().trim_text(true);

    let mut info = ComicInfo::default();
    let mut current_tag: Option<String> = None;
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                current_tag = Some(name);
            }
            Ok(Event::Text(e)) => {
                if let Some(tag) = current_tag.as_deref()
                    && let Ok(text) = e.unescape()
                {
                    let value = text.trim();
                    if !value.is_empty() {
                        match tag {
                            "Series" => info.series = Some(value.to_string()),
                            "Number" => info.number = Some(value.to_string()),
                            "Title" => info.title = Some(value.to_string()),
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::End(_)) => current_tag = None,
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
