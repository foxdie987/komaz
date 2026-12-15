use fast_image_resize::images::Image;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, GenericImageView};
use quick_xml::Reader;
use quick_xml::events::Event;
use sevenz_rust2::{ArchiveReader as SevenZReader, Password};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use zip::ZipArchive;

const MAX_PREALLOC_BYTES: u64 = 64 * 1024 * 1024;
const MAX_7Z_RAM_CACHE: u64 = 256 * 1024 * 1024;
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

enum ArchiveBackend {
    Zip {
        archive: Box<Mutex<ZipArchive<BufReader<File>>>>,
        zip_indices: Vec<usize>,
    },
    SevenZCached {
        pages: Vec<Arc<Vec<u8>>>,
    },
    SevenZStream {
        reader: Box<Mutex<SevenZReader<BufReader<File>>>>,
        names: Vec<String>,
    },
    Rar {
        path: PathBuf,
        names: Vec<String>,
    },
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
            backend: ArchiveBackend::Zip {
                archive: Box::new(Mutex::new(archive)),
                zip_indices,
            },
            comic_info,
        })
    }

    fn open_7z(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("Failed to open file: {e}"))?;
        let mut reader = SevenZReader::new(BufReader::new(file), Password::empty())
            .map_err(|e| format!("Failed to read 7Z/CB7 archive: {e}"))?;

        let mut total_image_bytes: u64 = 0;
        let mut image_count: usize = 0;

        for entry in &reader.archive().files {
            if entry.is_directory() || !entry.has_stream() {
                continue;
            }
            let name = entry.name();
            if !is_ignored_path(name) && is_supported_image(name) {
                image_count += 1;
                total_image_bytes = total_image_bytes.saturating_add(entry.size());
            }
        }

        if image_count == 0 {
            return Err("No supported images found in this archive.".into());
        }

        // Fast path: decompress solid/normal 7z in one sequential pass into compressed image bytes.
        if total_image_bytes <= MAX_7Z_RAM_CACHE {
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

        // Fallback for very large archives (> 256 MB): stream entries on demand.
        let mut names = Vec::with_capacity(image_count);
        let mut comic_info_name: Option<String> = None;

        for entry in &reader.archive().files {
            if entry.is_directory() || !entry.has_stream() {
                continue;
            }
            let name = entry.name();
            if is_ignored_path(name) {
                continue;
            }
            if comic_info_name.is_none() && is_comic_info(name) {
                comic_info_name = Some(name.to_string());
            } else if is_supported_image(name) {
                names.push(name.to_string());
            }
        }

        names.sort_by(|a, b| natord::compare(a, b));

        let comic_info = comic_info_name.and_then(|name| {
            let bytes = reader.read_file(&name).ok()?;
            parse_comic_info(&bytes)
        });

        Ok(Self {
            backend: ArchiveBackend::SevenZStream {
                reader: Box::new(Mutex::new(reader)),
                names,
            },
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

        Ok(Self {
            backend: ArchiveBackend::Rar {
                path: path.to_path_buf(),
                names,
            },
            comic_info,
        })
    }

    pub fn page_count(&self) -> usize {
        match &self.backend {
            ArchiveBackend::Zip { zip_indices, .. } => zip_indices.len(),
            ArchiveBackend::SevenZCached { pages } => pages.len(),
            ArchiveBackend::SevenZStream { names, .. } => names.len(),
            ArchiveBackend::Rar { names, .. } => names.len(),
        }
    }

    pub fn comic_info(&self) -> Option<&ComicInfo> {
        self.comic_info.as_ref()
    }

    /// Reads raw compressed image bytes for `index`. Safe to call concurrently from worker threads.
    pub fn read_page_bytes(&self, index: usize) -> Result<Arc<Vec<u8>>, String> {
        match &self.backend {
            ArchiveBackend::SevenZCached { pages } => pages
                .get(index)
                .cloned()
                .ok_or_else(|| format!("Page index {index} out of bounds")),
            ArchiveBackend::Zip {
                archive,
                zip_indices,
            } => {
                let &zip_index = zip_indices
                    .get(index)
                    .ok_or_else(|| format!("Page index {index} out of bounds"))?;
                let mut guard = archive.lock().unwrap_or_else(|e| e.into_inner());
                let mut entry = guard
                    .by_index(zip_index)
                    .map_err(|e| format!("Failed to read page {}: {e}", index + 1))?;
                let capacity = entry.size().min(MAX_PREALLOC_BYTES) as usize;
                let mut buf = Vec::with_capacity(capacity);
                entry
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("Failed to decompress page {}: {e}", index + 1))?;
                Ok(Arc::new(buf))
            }
            ArchiveBackend::SevenZStream { reader, names } => {
                let name = names
                    .get(index)
                    .ok_or_else(|| format!("Page index {index} out of bounds"))?;
                let mut guard = reader.lock().unwrap_or_else(|e| e.into_inner());
                let bytes = guard
                    .read_file(name)
                    .map_err(|e| format!("Failed to decompress '{name}': {e}"))?;
                Ok(Arc::new(bytes))
            }
            ArchiveBackend::Rar { path, names } => {
                let target = names
                    .get(index)
                    .ok_or_else(|| format!("Page index {index} out of bounds"))?;
                read_rar_entry(path, target).map(Arc::new)
            }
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

fn read_rar_entry(path: &Path, target: &str) -> Result<Vec<u8>, String> {
    let mut archive = unrar::Archive::new(path)
        .open_for_processing()
        .map_err(|e| format!("Failed to reopen RAR archive: {e}"))?;

    while let Some(header) = archive
        .read_header()
        .map_err(|e| format!("Failed to read RAR header: {e}"))?
    {
        let name = header.entry().filename.to_string_lossy();
        if name == target {
            let (bytes, _) = header
                .read()
                .map_err(|e| format!("Failed to decompress '{target}': {e}"))?;
            return Ok(bytes);
        }
        archive = header
            .skip()
            .map_err(|e| format!("Failed to skip RAR entry: {e}"))?;
    }

    Err(format!("Entry '{target}' not found in RAR archive"))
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
