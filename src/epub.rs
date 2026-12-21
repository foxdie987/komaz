use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::Mutex;
use zip::ZipArchive;

const MAX_PREALLOC_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct TextSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
}

#[derive(Debug, Clone)]
pub enum EpubBlock {
    Heading {
        level: u8,
        text: String,
    },
    Paragraph {
        spans: Vec<TextSpan>,
        blockquote: bool,
    },
    Image {
        path: String,
    },
    Rule,
}

#[derive(Debug, Clone)]
pub struct EpubChapter {
    pub title: String,
    pub blocks: Vec<EpubBlock>,
    pub chapter_number: Option<usize>,
}

pub struct EpubBook {
    archive: Mutex<ZipArchive<BufReader<File>>>,
    lower_index: HashMap<String, usize>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub chapters: Vec<EpubChapter>,
    pub chapter_count: usize,
}

pub fn is_epub(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("epub"))
}

impl EpubBook {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("Failed to open EPUB: {e}"))?;
        let mut archive = ZipArchive::new(BufReader::new(file))
            .map_err(|e| format!("Failed to read EPUB archive: {e}"))?;

        let mut lower_index = HashMap::with_capacity(archive.len());
        for i in 0..archive.len() {
            if let Some(Ok(name)) = archive.name_for_index(i) {
                lower_index.entry(name.to_ascii_lowercase()).or_insert(i);
            }
        }

        let opf_path = find_opf_path(&mut archive, &lower_index)?;
        let opf_bytes = read_zip_entry(&mut archive, &lower_index, &opf_path)
            .ok_or_else(|| format!("Missing OPF package file '{opf_path}'"))?;
        let opf = parse_opf(&opf_bytes, &opf_path)?;

        // Build lowercase chapter-path -> TOC label lookup from EPUB 3 nav and/or EPUB 2 toc.ncx.
        let mut toc_titles = HashMap::new();
        let mut used_nav_toc = false;
        if let Some(ref nav_path) = opf.nav_path
            && let Some(bytes) = read_zip_entry(&mut archive, &lower_index, nav_path)
        {
            toc_titles = parse_nav_toc(&bytes, nav_path);
            used_nav_toc = !toc_titles.is_empty();
        }
        if let Some(ref ncx_path) = opf.ncx_path
            && let Some(bytes) = read_zip_entry(&mut archive, &lower_index, ncx_path)
        {
            for (path, label) in parse_ncx_toc(&bytes, ncx_path) {
                toc_titles.entry(path).or_insert(label);
            }
        }

        let has_linear = opf.spine_items.iter().any(|item| item.linear);
        let mut docs = Vec::new();
        for item in &opf.spine_items {
            let path_lower = item.path.to_ascii_lowercase();
            if has_linear && !item.linear && !toc_titles.contains_key(&path_lower) {
                continue;
            }
            let Some(bytes) = read_zip_entry(&mut archive, &lower_index, &item.path) else {
                continue;
            };
            let blocks = parse_xhtml_chapter(&bytes, &item.path);
            if !blocks.is_empty() {
                docs.push((item.path.clone(), blocks));
            }
        }

        let skip_nav = used_nav_toc.then_some(opf.nav_path.as_deref()).flatten();
        let mut chapters = assemble_chapters(docs, &toc_titles, skip_nav);

        if chapters.is_empty() {
            return Err("No readable chapters found in this EPUB.".into());
        }

        let chapter_count = assign_chapter_numbers(&mut chapters, opf.publisher.as_deref());

        Ok(Self {
            archive: Mutex::new(archive),
            lower_index,
            title: opf.title,
            author: opf.author,
            chapters,
            chapter_count,
        })
    }

    pub fn header_label(&self) -> Option<String> {
        match (&self.title, &self.author) {
            (Some(title), Some(author)) => Some(format!("{title} — {author}")),
            (Some(title), None) => Some(title.clone()),
            _ => None,
        }
    }

    pub fn read_resource(&self, entry_path: &str) -> Result<Vec<u8>, String> {
        let mut archive = self.archive.lock().unwrap_or_else(|e| e.into_inner());
        read_zip_entry(&mut archive, &self.lower_index, entry_path)
            .ok_or_else(|| format!("Resource '{entry_path}' not found in EPUB"))
    }

    /// Label for the wide 2-column footer (e.g. "Ch. 1 / 31" or "Epilogue: ...").
    pub fn section_label(&self, index: usize, max_chars: usize) -> String {
        let Some(chapter) = self.chapters.get(index) else {
            return format!("{} / {}", index + 1, self.chapters.len());
        };
        if let Some(num) = chapter.chapter_number {
            format!("Ch. {num} / {}", self.chapter_count)
        } else {
            truncate_chars(&chapter.title, max_chars)
        }
    }

    /// Compact label for the bottom slider (strips subtitles on non-chapters).
    pub fn short_section_label(&self, index: usize) -> String {
        let Some(chapter) = self.chapters.get(index) else {
            return format!("{} / {}", index + 1, self.chapters.len());
        };
        if let Some(num) = chapter.chapter_number {
            format!("Ch. {num} / {}", self.chapter_count)
        } else {
            truncate_chars(strip_subtitle(&chapter.title), 20)
        }
    }

    /// Concise location label stored for the welcome-screen resume button.
    pub fn resume_section_label(&self, index: usize) -> String {
        let Some(chapter) = self.chapters.get(index) else {
            return format!("Section {}", index + 1);
        };
        if let Some(num) = chapter.chapter_number {
            format!("Ch. {num}")
        } else {
            truncate_chars(strip_subtitle(&chapter.title), 24)
        }
    }
}

struct SpineItem {
    path: String,
    linear: bool,
}

struct OpfData {
    title: Option<String>,
    author: Option<String>,
    publisher: Option<String>,
    spine_items: Vec<SpineItem>,
    nav_path: Option<String>,
    ncx_path: Option<String>,
}

fn find_opf_path(
    archive: &mut ZipArchive<BufReader<File>>,
    lower_index: &HashMap<String, usize>,
) -> Result<String, String> {
    if let Some(bytes) = read_zip_entry(archive, lower_index, "META-INF/container.xml") {
        let mut reader = Reader::from_reader(bytes.as_slice());
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e) | Event::Empty(e))
                    if e.local_name().as_ref().eq_ignore_ascii_case(b"rootfile") =>
                {
                    if let Some(full_path) = get_attr(&e, "full-path") {
                        return Ok(normalize_zip_path(&full_path));
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    // Fallback: locate the first .opf entry in the archive.
    for i in 0..archive.len() {
        if let Some(Ok(name)) = archive.name_for_index(i)
            && name.to_ascii_lowercase().ends_with(".opf")
        {
            return Ok(name.into_owned());
        }
    }

    Err("Could not locate OPF package file in EPUB.".into())
}

fn parse_opf(bytes: &[u8], opf_path: &str) -> Result<OpfData, String> {
    let mut reader = Reader::from_reader(bytes);
    let mut buf = Vec::new();

    let mut title: Option<String> = None;
    let mut author: Option<String> = None;
    let mut publisher: Option<String> = None;
    let mut current_meta_tag: Option<String> = None;
    let mut meta_buf = String::new();
    let mut manifest: HashMap<String, String> = HashMap::new();
    let mut spine_refs: Vec<(String, bool)> = Vec::new();
    let mut nav_path: Option<String> = None;
    let mut ncx_path: Option<String> = None;
    let mut spine_toc_id: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = local_name_lower(&e);
                match tag.as_str() {
                    "title" | "creator" | "publisher" => {
                        current_meta_tag = Some(tag);
                        meta_buf.clear();
                    }
                    "item" => {
                        record_manifest_item(
                            &e,
                            opf_path,
                            &mut manifest,
                            &mut nav_path,
                            &mut ncx_path,
                        );
                    }
                    "spine" => {
                        if spine_toc_id.is_none() {
                            spine_toc_id = get_attr(&e, "toc");
                        }
                    }
                    "itemref" => {
                        if let Some(idref) = get_attr(&e, "idref") {
                            let linear = !get_attr(&e, "linear")
                                .is_some_and(|v| v.eq_ignore_ascii_case("no"));
                            spine_refs.push((idref, linear));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let tag = local_name_lower(&e);
                match tag.as_str() {
                    "item" => {
                        record_manifest_item(
                            &e,
                            opf_path,
                            &mut manifest,
                            &mut nav_path,
                            &mut ncx_path,
                        );
                    }
                    "itemref" => {
                        if let Some(idref) = get_attr(&e, "idref") {
                            let linear = !get_attr(&e, "linear")
                                .is_some_and(|v| v.eq_ignore_ascii_case("no"));
                            spine_refs.push((idref, linear));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if current_meta_tag.is_some() => {
                meta_buf.push_str(&decode_xml_text(e.as_ref()));
            }
            Ok(Event::CData(e)) if current_meta_tag.is_some() => {
                meta_buf.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::End(e)) => {
                if let Some(tag) = current_meta_tag.as_deref()
                    && e.local_name().as_ref().eq_ignore_ascii_case(tag.as_bytes())
                {
                    let val = collapse_ws(&meta_buf).trim().to_string();
                    if !val.is_empty() {
                        match tag {
                            "title" if title.is_none() => title = Some(val),
                            "creator" if author.is_none() => author = Some(val),
                            "publisher" if publisher.is_none() => publisher = Some(val),
                            _ => {}
                        }
                    }
                    current_meta_tag = None;
                    meta_buf.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("Failed to parse EPUB OPF: {e}")),
            _ => {}
        }
        buf.clear();
    }

    if ncx_path.is_none()
        && let Some(id) = spine_toc_id
    {
        ncx_path = manifest.get(&id).cloned();
    }

    let spine_items = spine_refs
        .into_iter()
        .filter_map(|(id, linear)| {
            manifest
                .get(&id)
                .cloned()
                .map(|path| SpineItem { path, linear })
        })
        .collect();

    Ok(OpfData {
        title,
        author,
        publisher,
        spine_items,
        nav_path,
        ncx_path,
    })
}

fn record_manifest_item(
    e: &BytesStart<'_>,
    opf_path: &str,
    manifest: &mut HashMap<String, String>,
    nav_path: &mut Option<String>,
    ncx_path: &mut Option<String>,
) {
    let Some(id) = get_attr(e, "id") else {
        return;
    };
    let Some(href) = get_attr(e, "href") else {
        return;
    };
    let resolved = resolve_relative_path(opf_path, &href);

    if nav_path.is_none()
        && get_attr(e, "properties").is_some_and(|p| p.split_whitespace().any(|tok| tok == "nav"))
    {
        *nav_path = Some(resolved.clone());
    }
    if ncx_path.is_none()
        && get_attr(e, "media-type")
            .is_some_and(|m| m.eq_ignore_ascii_case("application/x-dtbncx+xml"))
    {
        *ncx_path = Some(resolved.clone());
    }

    manifest.insert(id, resolved);
}

fn assemble_chapters(
    docs: Vec<(String, Vec<EpubBlock>)>,
    toc_titles: &HashMap<String, String>,
    skip_nav_path: Option<&str>,
) -> Vec<EpubChapter> {
    let skip_nav_lower = skip_nav_path.map(str::to_ascii_lowercase);
    let toc_match_count = docs
        .iter()
        .filter(|(path, _)| toc_titles.contains_key(&path.to_ascii_lowercase()))
        .count();
    let reliable_toc =
        toc_match_count >= 3 || (toc_match_count > 0 && toc_match_count * 2 >= docs.len());

    let any_headings = docs.iter().any(|(_, blocks)| {
        blocks
            .iter()
            .any(|b| matches!(b, EpubBlock::Heading { text, .. } if !text.is_empty()))
    });
    let all_image_only = docs
        .iter()
        .all(|(_, blocks)| blocks.iter().all(|b| matches!(b, EpubBlock::Image { .. })));

    let mut chapters: Vec<EpubChapter> = Vec::new();
    let mut fallback_ch_num: usize = 0;
    let mut fallback_illus_num: usize = 0;

    for (path, blocks) in docs {
        if blocks.is_empty() {
            continue;
        }
        let path_lower = path.to_ascii_lowercase();
        let toc_title = toc_titles.get(&path_lower).cloned();

        // Skip the EPUB 3 navigation document when it is not listed as a chapter itself
        // (Komaz already renders an interactive Chapters sidebar).
        if toc_title.is_none()
            && skip_nav_lower.as_deref() == Some(path_lower.as_str())
            && reliable_toc
        {
            continue;
        }

        if let Some(title) = toc_title {
            chapters.push(EpubChapter {
                title,
                blocks,
                chapter_number: None,
            });
            continue;
        }

        let is_image_only = blocks.iter().all(|b| matches!(b, EpubBlock::Image { .. }));
        let heading = blocks.iter().find_map(|b| match b {
            EpubBlock::Heading { text, .. } if !text.is_empty() => Some(text.clone()),
            _ => None,
        });

        // Merge untitled continuations / illustration inserts into their parent chapter.
        let should_merge = if reliable_toc {
            true
        } else if all_image_only {
            false
        } else {
            is_image_only || (any_headings && heading.is_none())
        };

        if should_merge && let Some(prev) = chapters.last_mut() {
            prev.blocks.extend(blocks);
            continue;
        }

        let title = heading.unwrap_or_else(|| {
            if is_image_only {
                fallback_illus_num += 1;
                if chapters.is_empty() && fallback_illus_num == 1 {
                    "Cover".to_string()
                } else {
                    format!("Illustration {fallback_illus_num}")
                }
            } else {
                fallback_ch_num += 1;
                format!("Chapter {fallback_ch_num}")
            }
        });

        chapters.push(EpubChapter {
            title,
            blocks,
            chapter_number: None,
        });
    }

    chapters
}

fn assign_chapter_numbers(chapters: &mut [EpubChapter], publisher: Option<&str>) -> usize {
    let mut count = 0;
    for ch in chapters.iter_mut() {
        if is_non_chapter_section(&ch.title, &ch.blocks, publisher) {
            ch.chapter_number = None;
        } else {
            count += 1;
            ch.chapter_number = Some(count);
        }
    }
    count
}

fn is_non_chapter_section(title: &str, blocks: &[EpubBlock], publisher: Option<&str>) -> bool {
    let normalized = title.trim().to_ascii_lowercase();
    if starts_with_chapter_marker(&normalized) {
        return false;
    }
    if blocks.iter().all(|b| matches!(b, EpubBlock::Image { .. })) {
        return true;
    }
    matches_publisher_section(&normalized, publisher) || is_non_chapter_title(&normalized)
}

fn matches_publisher_section(norm: &str, publisher: Option<&str>) -> bool {
    let Some(pub_raw) = publisher else {
        return false;
    };
    let pub_lower = pub_raw.trim().to_ascii_lowercase();
    if pub_lower.len() < 3 {
        return false;
    }
    if norm == pub_lower {
        return true;
    }
    if let Some(rest) = norm.strip_prefix("about ") {
        let rest = rest.trim();
        if rest == pub_lower
            || rest.contains(&pub_lower)
            || (rest.len() >= 4 && pub_lower.starts_with(rest))
        {
            return true;
        }
    }
    false
}

fn starts_with_chapter_marker(lower: &str) -> bool {
    if let Some(rest) = lower.strip_prefix("chapter") {
        return rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphabetic();
    }
    if let Some(rest) = lower
        .strip_prefix("ch.")
        .or_else(|| lower.strip_prefix("ch "))
    {
        return rest.trim_start().starts_with(|c: char| c.is_ascii_digit());
    }
    if let Some(rest) = lower.strip_prefix("episode") {
        return rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphabetic();
    }
    if lower.starts_with('第') {
        return lower.contains(['章', '話', '節', '部']);
    }
    false
}

fn is_non_chapter_title(lower: &str) -> bool {
    let norm = lower.replace('’', "'");

    const EXACT_OR_HEAD: &[&str] = &[
        "cover",
        "front cover",
        "back cover",
        "cover art",
        "cover image",
        "cover page",
        "title",
        "title page",
        "titlepage",
        "half title",
        "half-title",
        "frontispiece",
        "front matter",
        "frontmatter",
        "back matter",
        "backmatter",
        "table of contents",
        "contents",
        "toc",
        "navigation",
        "dedication",
        "epigraph",
        "foreword",
        "preface",
        "introduction",
        "prologue",
        "prelude",
        "interlude",
        "intermission",
        "epilogue",
        "afterword",
        "postscript",
        "illustration",
        "illustrations",
        "color illustration",
        "color illustrations",
        "colour illustration",
        "colour illustrations",
        "color insert",
        "color inserts",
        "colour insert",
        "colour inserts",
        "insert",
        "inserts",
        "gallery",
        "art gallery",
        "character",
        "characters",
        "character profile",
        "character profiles",
        "cast",
        "map",
        "maps",
        "glossary",
        "appendix",
        "appendices",
        "side story",
        "side stories",
        "short story",
        "short stories",
        "bonus",
        "bonus story",
        "bonus chapter",
        "extra",
        "extras",
        "extra story",
        "extra chapter",
        "omake",
        "special",
        "copyright",
        "colophon",
        "credits",
        "legal",
        "acknowledgments",
        "acknowledgements",
        "author's note",
        "authors' note",
        "translator's note",
        "translator's notes",
        "translators' note",
        "translators' notes",
        "about the author",
        "about the publisher",
        "about the translator",
        "newsletter",
        "sign up",
        "signup",
        "stay up to date",
        "preview",
        "excerpt",
        "teaser",
        "next volume",
        "about this ",
        "about j-novel",
        "about yen ",
        "about seven seas",
        "about kodansha",
        "about viz",
        "about one peace",
        "about cross infinite",
        "about tentai",
        "about hanashi",
        "about square enix",
        "also by ",
        "more from ",
        "other books by ",
        "mailing list",
        "thank you for reading",
    ];

    for &kw in EXACT_OR_HEAD {
        if let Some(rest) = norm.strip_prefix(kw)
            && (rest.is_empty()
                || rest.starts_with(" -")
                || rest
                    .trim_start()
                    .starts_with([':', '–', '—', '(', '/', '.', '：'])
                || rest
                    .strip_prefix(' ')
                    .is_some_and(|after| after.starts_with(|c: char| c.is_ascii_digit())))
        {
            return true;
        }
    }

    const SPACE_PREFIXES: &[&str] = &[
        "prologue ",
        "epilogue ",
        "interlude ",
        "afterword ",
        "foreword ",
        "preface ",
        "appendix ",
        "bonus ",
        "side story ",
        "short story ",
        "extra story ",
        "extra chapter",
        "copyright ",
        "color illustration",
        "colour illustration",
        "color insert",
        "colour insert",
        "about the ",
        "translator's note",
        "author's note",
        "preview of ",
        "excerpt from ",
        "stay up to date",
    ];

    if SPACE_PREFIXES.iter().any(|p| norm.starts_with(p)) {
        return true;
    }

    const CJK_PREFIXES: &[&str] = &[
        "表紙",
        "カバー",
        "口絵",
        "イラスト",
        "目次",
        "プロローグ",
        "序章",
        "まえがき",
        "はじめに",
        "幕間",
        "閑話",
        "番外編",
        "特典",
        "エピローグ",
        "終章",
        "あとがき",
        "おわりに",
        "奥付",
        "著作権",
    ];

    CJK_PREFIXES.iter().any(|p| norm.starts_with(p))
}

fn strip_subtitle(title: &str) -> &str {
    let trimmed = title.trim();
    let split_pos = trimmed
        .find([':', '—', '–', '：'])
        .into_iter()
        .chain(trimmed.find(" - "))
        .min();
    match split_pos {
        Some(pos) if !trimmed[..pos].trim().is_empty() => trimmed[..pos].trim(),
        _ => trimmed,
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = trimmed.chars().take(keep).collect();
    let trimmed_end = out.trim_end().len();
    out.truncate(trimmed_end);
    out.push('…');
    out
}

fn parse_nav_toc(bytes: &[u8], nav_path: &str) -> HashMap<String, String> {
    let mut reader = Reader::from_reader(bytes);
    let mut buf = Vec::new();
    let mut toc_map = HashMap::new();
    let mut fallback_map = HashMap::new();
    let mut nav_depth: usize = 0;
    let mut toc_nav_depth: Option<usize> = None;
    let mut current_href: Option<String> = None;
    let mut current_label = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = local_name_lower(&e);
                if tag == "nav" {
                    nav_depth += 1;
                    if toc_nav_depth.is_none()
                        && get_attr(&e, "type").is_some_and(|v| {
                            v.split_whitespace().any(|t| t.eq_ignore_ascii_case("toc"))
                        })
                    {
                        toc_nav_depth = Some(nav_depth);
                    }
                } else if tag == "a"
                    && let Some(href) = get_attr(&e, "href")
                {
                    current_href =
                        Some(resolve_relative_path(nav_path, &href).to_ascii_lowercase());
                    current_label.clear();
                }
            }
            Ok(Event::Text(e)) if current_href.is_some() => {
                current_label.push_str(&decode_xml_text(e.as_ref()));
            }
            Ok(Event::CData(e)) if current_href.is_some() => {
                current_label.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if tag == "a" {
                    if let Some(href) = current_href.take() {
                        let clean = collapse_ws(&current_label).trim().to_string();
                        if !clean.is_empty() {
                            if toc_nav_depth.is_some() {
                                toc_map.entry(href.clone()).or_insert_with(|| clean.clone());
                            }
                            fallback_map.entry(href).or_insert(clean);
                        }
                    }
                } else if tag == "nav" {
                    if toc_nav_depth == Some(nav_depth) {
                        toc_nav_depth = None;
                    }
                    nav_depth = nav_depth.saturating_sub(1);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    if !toc_map.is_empty() {
        toc_map
    } else {
        fallback_map
    }
}

fn parse_ncx_toc(bytes: &[u8], ncx_path: &str) -> HashMap<String, String> {
    let mut reader = Reader::from_reader(bytes);
    let mut buf = Vec::new();
    let mut map = HashMap::new();
    let mut in_text = false;
    let mut pending_label = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = local_name_lower(&e);
                if tag == "text" {
                    in_text = true;
                    pending_label.clear();
                } else if tag == "content"
                    && let Some(src) = get_attr(&e, "src")
                {
                    let label = collapse_ws(&pending_label).trim().to_string();
                    if !label.is_empty() {
                        map.entry(resolve_relative_path(ncx_path, &src).to_ascii_lowercase())
                            .or_insert(label);
                    }
                }
            }
            Ok(Event::Empty(e)) if local_name_lower(&e) == "content" => {
                if let Some(src) = get_attr(&e, "src") {
                    let label = collapse_ws(&pending_label).trim().to_string();
                    if !label.is_empty() {
                        map.entry(resolve_relative_path(ncx_path, &src).to_ascii_lowercase())
                            .or_insert(label);
                    }
                }
            }
            Ok(Event::Text(e)) if in_text => {
                pending_label.push_str(&decode_xml_text(e.as_ref()));
            }
            Ok(Event::CData(e)) if in_text => {
                pending_label.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::End(e)) if e.local_name().as_ref().eq_ignore_ascii_case(b"text") => {
                in_text = false;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    map
}

fn parse_xhtml_chapter(bytes: &[u8], chapter_path: &str) -> Vec<EpubBlock> {
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().check_end_names = false;
    let mut buf = Vec::new();

    let mut blocks: Vec<EpubBlock> = Vec::new();
    let mut current_spans: Vec<TextSpan> = Vec::new();
    let mut heading_level: Option<u8> = None;
    let mut heading_buf = String::new();

    let mut skip_tag: Option<String> = None;
    let mut skip_depth: usize = 0;
    let mut bold_depth: usize = 0;
    let mut italic_depth: usize = 0;
    let mut quote_depth: usize = 0;

    let flush_paragraph =
        |spans: &mut Vec<TextSpan>, blocks: &mut Vec<EpubBlock>, blockquote: bool| {
            let trimmed = trim_spans(std::mem::take(spans));
            if !trimmed.is_empty() {
                blocks.push(EpubBlock::Paragraph {
                    spans: trimmed,
                    blockquote,
                });
            }
        };

    let push_text = |raw: &str,
                     heading_level: Option<u8>,
                     heading_buf: &mut String,
                     spans: &mut Vec<TextSpan>,
                     bold: bool,
                     italic: bool| {
        let collapsed = collapse_ws(raw);
        if collapsed.is_empty() {
            return;
        }
        if heading_level.is_some() {
            heading_buf.push_str(&collapsed);
            return;
        }
        if let Some(last) = spans.last_mut()
            && last.bold == bold
            && last.italic == italic
        {
            if last.text.ends_with([' ', '\n']) && collapsed.starts_with(' ') {
                last.text.push_str(collapsed.trim_start_matches(' '));
            } else {
                last.text.push_str(&collapsed);
            }
        } else {
            let text = if spans.last().is_some_and(|s| s.text.ends_with([' ', '\n'])) {
                collapsed.trim_start_matches(' ').to_string()
            } else {
                collapsed
            };
            if !text.is_empty() {
                spans.push(TextSpan { text, bold, italic });
            }
        }
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = local_name_lower(&e);
                if skip_depth > 0 {
                    if skip_tag.as_deref() == Some("head") && tag == "body" {
                        skip_tag = None;
                        skip_depth = 0;
                    } else if skip_tag.as_deref() == Some(tag.as_str()) {
                        skip_depth += 1;
                    }
                } else if matches!(
                    tag.as_str(),
                    "head" | "script" | "style" | "title" | "rt" | "rp"
                ) {
                    skip_tag = Some(tag);
                    skip_depth = 1;
                } else {
                    match tag.as_str() {
                        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                            heading_level = tag[1..].parse::<u8>().ok();
                            heading_buf.clear();
                        }
                        "p" | "div" | "li" | "section" | "article" => {
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                        }
                        "blockquote" => {
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                            quote_depth += 1;
                        }
                        "b" | "strong" => bold_depth += 1,
                        "i" | "em" | "cite" => italic_depth += 1,
                        "br" => {
                            if heading_level.is_some() {
                                heading_buf.push(' ');
                            } else {
                                current_spans.push(TextSpan {
                                    text: "\n".to_string(),
                                    bold: false,
                                    italic: false,
                                });
                            }
                        }
                        "hr" => {
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                            blocks.push(EpubBlock::Rule);
                        }
                        "img" | "image" => {
                            if let Some(src) = get_attr(&e, "src").or_else(|| get_attr(&e, "href"))
                            {
                                flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                                blocks.push(EpubBlock::Image {
                                    path: resolve_relative_path(chapter_path, &src),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::Empty(e)) if skip_depth == 0 => {
                let tag = local_name_lower(&e);
                match tag.as_str() {
                    "br" => {
                        if heading_level.is_some() {
                            heading_buf.push(' ');
                        } else {
                            current_spans.push(TextSpan {
                                text: "\n".to_string(),
                                bold: false,
                                italic: false,
                            });
                        }
                    }
                    "hr" => {
                        flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                        blocks.push(EpubBlock::Rule);
                    }
                    "img" | "image" => {
                        if let Some(src) = get_attr(&e, "src").or_else(|| get_attr(&e, "href")) {
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                            blocks.push(EpubBlock::Image {
                                path: resolve_relative_path(chapter_path, &src),
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if skip_depth == 0 => {
                let text = decode_xml_text(e.as_ref());
                push_text(
                    &text,
                    heading_level,
                    &mut heading_buf,
                    &mut current_spans,
                    bold_depth > 0,
                    italic_depth > 0,
                );
            }
            Ok(Event::CData(e)) if skip_depth == 0 => {
                let text = String::from_utf8_lossy(e.as_ref());
                push_text(
                    &text,
                    heading_level,
                    &mut heading_buf,
                    &mut current_spans,
                    bold_depth > 0,
                    italic_depth > 0,
                );
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if skip_depth > 0 {
                    if skip_tag.as_deref() == Some(tag.as_str()) {
                        skip_depth -= 1;
                        if skip_depth == 0 {
                            skip_tag = None;
                        }
                    } else if tag == "ruby" && matches!(skip_tag.as_deref(), Some("rt" | "rp")) {
                        skip_tag = None;
                        skip_depth = 0;
                    }
                } else {
                    match tag.as_str() {
                        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                            if let Some(level) = heading_level.take() {
                                let clean = collapse_ws(&heading_buf).trim().to_string();
                                if !clean.is_empty() {
                                    blocks.push(EpubBlock::Heading { level, text: clean });
                                }
                            }
                            heading_buf.clear();
                        }
                        "p" | "div" | "li" | "section" | "article" => {
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                        }
                        "blockquote" => {
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                            quote_depth = quote_depth.saturating_sub(1);
                        }
                        "b" | "strong" => bold_depth = bold_depth.saturating_sub(1),
                        "i" | "em" | "cite" => italic_depth = italic_depth.saturating_sub(1),
                        _ => {}
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
    blocks
}

fn read_zip_entry(
    archive: &mut ZipArchive<BufReader<File>>,
    lower_index: &HashMap<String, usize>,
    path: &str,
) -> Option<Vec<u8>> {
    let mut entry = if let Ok(e) = archive.by_name(path) {
        e
    } else {
        let &idx = lower_index.get(&path.to_ascii_lowercase())?;
        archive.by_index(idx).ok()?
    };
    let cap = entry.size().min(MAX_PREALLOC_BYTES) as usize;
    let mut buf = Vec::with_capacity(cap);
    entry.read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn local_name_lower(e: &BytesStart<'_>) -> String {
    String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase()
}

fn get_attr(e: &BytesStart<'_>, wanted_local: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr
            .key
            .local_name()
            .as_ref()
            .eq_ignore_ascii_case(wanted_local.as_bytes())
            && let Ok(val) = attr.unescape_value()
        {
            return Some(val.into_owned());
        }
    }
    None
}

fn resolve_relative_path(base_file: &str, href: &str) -> String {
    let clean_href = href.split(['#', '?']).next().unwrap_or(href).trim();
    let decoded = percent_decode(clean_href);
    let combined = if let Some(stripped) = decoded.strip_prefix('/') {
        stripped.to_string()
    } else if let Some((dir, _)) = base_file.rsplit_once('/') {
        format!("{dir}/{decoded}")
    } else {
        decoded
    };
    normalize_zip_path(&combined)
}

fn normalize_zip_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

fn trim_spans(mut spans: Vec<TextSpan>) -> Vec<TextSpan> {
    while let Some(first) = spans.first_mut() {
        let trimmed = first.text.trim_start().to_string();
        if trimmed.is_empty() {
            spans.remove(0);
        } else {
            first.text = trimmed;
            break;
        }
    }
    while let Some(last) = spans.last_mut() {
        let trimmed = last.text.trim_end().to_string();
        if trimmed.is_empty() {
            spans.pop();
        } else {
            last.text = trimmed;
            break;
        }
    }
    spans
}

fn decode_xml_text(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    if !text.contains('&') {
        return text.into_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_ref();
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';')
            && semi > 0
            && semi <= 12
            && let Some(decoded) = decode_entity(&after_amp[..semi])
        {
            out.push_str(&decoded);
            rest = &after_amp[semi + 1..];
            continue;
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_entity(name: &str) -> Option<String> {
    if let Some(num_str) = name.strip_prefix('#') {
        let code = if let Some(hex) = num_str.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num_str.parse::<u32>().ok()?
        };
        return char::from_u32(code).map(|c| c.to_string());
    }

    let resolved = match name {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "…",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "laquo" => "«",
        "raquo" => "»",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "times" => "×",
        "middot" => "·",
        "bull" => "•",
        "deg" => "°",
        "starf" => "★",
        _ => return None,
    };
    Some(resolved.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html5_void_tags_in_head_do_not_drop_body() {
        let html = br#"<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8">
  <link rel="stylesheet" href="style.css">
  <title>Chapter 1</title>
</head>
<body>
  <h1>Chapter 1</h1>
  <p>Hello world.</p>
</body>
</html>"#;

        let blocks = parse_xhtml_chapter(html, "OEBPS/ch1.xhtml");
        assert_eq!(blocks.len(), 2);
        assert!(matches!(&blocks[0], EpubBlock::Heading { level: 1, text } if text == "Chapter 1"));
        assert!(matches!(
            &blocks[1],
            EpubBlock::Paragraph { spans, .. } if spans.len() == 1 && spans[0].text == "Hello world."
        ));
    }

    #[test]
    fn unclosed_head_recovers_on_body_and_ruby_skips_furigana() {
        let html = r#"<html><head><meta charset="utf-8"><body>
<p><ruby>東京<rp>(</rp><rt>とうきょう</ruby>へ</p>
</body></html>"#
            .as_bytes();

        let blocks = parse_xhtml_chapter(html, "OEBPS/ch1.xhtml");
        assert_eq!(blocks.len(), 1);
        let EpubBlock::Paragraph { spans, .. } = &blocks[0] else {
            panic!("expected paragraph");
        };
        let joined: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "東京へ");
    }

    #[test]
    fn opf_decodes_entities_and_split_metadata() {
        let opf = br#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Arc One &mdash; <!-- note --> Awakening</dc:title>
    <dc:creator><![CDATA[Jane & Doe]]></dc:creator>
  </metadata>
  <manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#;

        let data = parse_opf(opf, "OEBPS/content.opf").expect("opf should parse");
        assert_eq!(data.title.as_deref(), Some("Arc One — Awakening"));
        assert_eq!(data.author.as_deref(), Some("Jane & Doe"));
    }

    #[test]
    fn mid_chapter_inserts_and_continuations_merge_into_parent_chapter() {
        let img = |p: &str| {
            vec![EpubBlock::Image {
                path: p.to_string(),
            }]
        };
        let para = |t: &str| {
            vec![EpubBlock::Paragraph {
                spans: vec![TextSpan {
                    text: t.to_string(),
                    bold: false,
                    italic: false,
                }],
                blockquote: false,
            }]
        };

        let docs = vec![
            ("Text/cover.xhtml".into(), img("Images/Cover.jpg")),
            ("Text/frontmatter5.xhtml".into(), img("Images/FM5.jpg")),
            (
                "Text/toc.xhtml".into(),
                vec![EpubBlock::Heading {
                    level: 1,
                    text: "Table of Contents".into(),
                }],
            ),
            ("Text/chapter1.xhtml".into(), para("Ch 1")),
            ("Text/chapter2.xhtml".into(), para("Ch 2 part A")),
            ("Text/insert1.xhtml".into(), img("Images/Insert1.jpg")),
            ("Text/chapter2_1.xhtml".into(), para("Ch 2 part B")),
            ("Text/chapter3.xhtml".into(), para("Ch 3")),
            ("Text/frontmatter1.xhtml".into(), img("Images/FM1.jpg")),
            ("Text/frontmatter2.xhtml".into(), img("Images/FM2.jpg")),
        ];

        let toc = HashMap::from([
            ("text/cover.xhtml".into(), "Cover".into()),
            ("text/chapter1.xhtml".into(), "Chapter 1: Maomao".into()),
            (
                "text/chapter2.xhtml".into(),
                "Chapter 2: The Two Consorts".into(),
            ),
            ("text/chapter3.xhtml".into(), "Chapter 3: Jinshi".into()),
            (
                "text/frontmatter1.xhtml".into(),
                "Color Illustrations".into(),
            ),
        ]);

        let chapters = assemble_chapters(docs, &toc, Some("Text/toc.xhtml"));
        let titles: Vec<&str> = chapters.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Cover",
                "Chapter 1: Maomao",
                "Chapter 2: The Two Consorts",
                "Chapter 3: Jinshi",
                "Color Illustrations",
            ]
        );
        assert_eq!(chapters[0].blocks.len(), 2);
        assert_eq!(chapters[2].blocks.len(), 3);
        assert_eq!(chapters[4].blocks.len(), 2);
    }

    #[test]
    fn nav_toc_prefers_toc_section_over_landmarks() {
        let nav = br#"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
<body>
  <nav epub:type="landmarks">
    <ol><li><a href="chapter1.xhtml">Start Reading</a></li></ol>
  </nav>
  <nav epub:type="toc">
    <ol><li><a href="Chapter1.xhtml#top">Chapter 1: Maomao</a></li></ol>
  </nav>
</body>
</html>"#;

        let map = parse_nav_toc(nav, "Text/toc.xhtml");
        assert_eq!(
            map.get("text/chapter1.xhtml").map(String::as_str),
            Some("Chapter 1: Maomao")
        );
    }

    #[test]
    fn non_chapters_are_excluded_from_chapter_numbering() {
        let img = |p: &str| {
            vec![EpubBlock::Image {
                path: p.to_string(),
            }]
        };
        let para = |t: &str| {
            vec![EpubBlock::Paragraph {
                spans: vec![TextSpan {
                    text: t.to_string(),
                    bold: false,
                    italic: false,
                }],
                blockquote: false,
            }]
        };
        let make = |title: &str, blocks: Vec<EpubBlock>| EpubChapter {
            title: title.to_string(),
            blocks,
            chapter_number: None,
        };

        let mut chapters = vec![
            make("Cover", img("Images/Cover.jpg")),
            make("Prologue: Awakening", para("Prologue text")),
            make("Chapter 1: Maomao", para("Ch 1")),
            make("Chapter 2: Covert Operations", para("Ch 2")),
            make("Interlude: Meanwhile", para("Interlude")),
            make("Chapter 3: Jinshi", para("Ch 3")),
            make("Epilogue: The Eunuch and the Courtesan", para("Epilogue")),
            make("Color Illustrations", img("Images/FM1.jpg")),
            make("Bonus Translator’s Notes", para("Notes")),
            make("About J-Novel Club", para("Publisher info")),
            make("Copyright", para("Copyright")),
        ];

        let count = assign_chapter_numbers(&mut chapters, Some("J-Novel Club"));
        let nums: Vec<Option<usize>> = chapters.iter().map(|c| c.chapter_number).collect();
        assert_eq!(count, 3);
        assert_eq!(
            nums,
            vec![
                None,
                None,
                Some(1),
                Some(2),
                None,
                Some(3),
                None,
                None,
                None,
                None,
                None,
            ]
        );
    }
}
