use super::comic_info::{ComicInfo, is_comic_info, parse_comic_info};
use super::stream::{StreamAction, StreamHandle, StreamShared};
use super::{
    ArchiveBackend, ComicArchive, MAX_PREALLOC_BYTES, MAX_READER_POOL, RAW_CACHE_BUDGET,
    RawByteCache, build_ordinal_map, is_ignored_path, is_supported_image,
};
use sevenz_rust2::{Archive as SevenZMeta, ArchiveReader as SevenZReader, EntryDecision, Password};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

const MAX_7Z_RAM_CACHE: u64 = 256 * 1024 * 1024;

pub(super) struct SevenZParallel {
    path: PathBuf,
    parsed: SevenZMeta,
    pub(super) names: Vec<String>,
    readers: Mutex<Vec<SevenZReader<BufReader<File>>>>,
    raw_cache: Mutex<RawByteCache>,
    pub(super) focus: Mutex<usize>,
}

pub(super) fn open_7z(path: &Path) -> Result<ComicArchive, String> {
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
        let mut reader = SevenZReader::from_archive(parsed.clone(), buf_reader, Password::empty());
        reader.set_thread_count(1);

        let comic_info = comic_info_entry.and_then(|(name, _)| {
            let bytes = reader.read_file(&name).ok()?;
            parse_comic_info(&bytes)
        });

        let names = image_entries.into_iter().map(|(_, name)| name).collect();

        return Ok(ComicArchive {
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

        return Ok(ComicArchive {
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

    Ok(ComicArchive {
        backend: ArchiveBackend::Streamed(StreamHandle { shared }),
        comic_info,
    })
}

pub(super) fn read_7z_parallel(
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
