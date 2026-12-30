use super::comic_info::{ComicInfo, is_comic_info, parse_comic_info};
use super::stream::{StreamAction, StreamHandle, StreamShared};
use super::{
    ArchiveBackend, ComicArchive, build_ordinal_map, is_ignored_path, is_supported_image,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

pub(super) fn open_rar(path: &Path) -> Result<ComicArchive, String> {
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
        return finish_open_rar_listing(path, comic_info);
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
                    return finish_open_rar_listing(path, comic_info);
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

    build_rar_stream(path, image_entries, file_ordinal, comic_info)
}

fn finish_open_rar_listing(
    path: &Path,
    comic_info: Option<ComicInfo>,
) -> Result<ComicArchive, String> {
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

    build_rar_stream(path, image_entries, file_ordinal, comic_info)
}

fn build_rar_stream(
    path: &Path,
    mut image_entries: Vec<(usize, String)>,
    file_ordinal: usize,
    comic_info: Option<ComicInfo>,
) -> Result<ComicArchive, String> {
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

    Ok(ComicArchive {
        backend: ArchiveBackend::Streamed(StreamHandle { shared }),
        comic_info,
    })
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
