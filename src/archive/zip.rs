use super::comic_info::{ComicInfo, is_comic_info, parse_comic_info};
use super::{
    ArchiveBackend, ComicArchive, MAX_PREALLOC_BYTES, MAX_READER_POOL, RAW_CACHE_BUDGET,
    RawByteCache, is_ignored_path, is_supported_image,
};
use ::zip::ZipArchive;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub(super) struct ZipParallel {
    path: PathBuf,
    pub(super) zip_indices: Vec<usize>,
    readers: Mutex<Vec<ZipArchive<BufReader<File>>>>,
    raw_cache: Mutex<RawByteCache>,
    pub(super) focus: Mutex<usize>,
}

pub(super) fn open_zip(path: &Path) -> Result<ComicArchive, String> {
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

    let comic_info: Option<ComicInfo> = comic_info_idx.and_then(|idx| {
        let mut entry = archive.by_index(idx).ok()?;
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).ok()?;
        parse_comic_info(&bytes)
    });

    Ok(ComicArchive {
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

pub(super) fn read_zip_parallel(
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
