use super::{
    collapse_ws, decode_xml_text, get_attr, local_name_lower, normalize_zip_path, read_zip_entry,
    resolve_relative_path,
};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use zip::ZipArchive;

pub(super) struct SpineItem {
    pub(super) path: String,
    pub(super) linear: bool,
}

pub(super) struct OpfData {
    pub(super) title: Option<String>,
    pub(super) author: Option<String>,
    pub(super) publisher: Option<String>,
    pub(super) spine_items: Vec<SpineItem>,
    pub(super) nav_path: Option<String>,
    pub(super) ncx_path: Option<String>,
}

pub(super) fn find_opf_path(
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

pub(super) fn parse_opf(bytes: &[u8], opf_path: &str) -> Result<OpfData, String> {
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

pub(super) fn parse_nav_toc(bytes: &[u8], nav_path: &str) -> HashMap<String, String> {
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

pub(super) fn parse_ncx_toc(bytes: &[u8], ncx_path: &str) -> HashMap<String, String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opf_decodes_entities_and_split_metadata() {
        let opf = br#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Arc One &mdash; <!-- note --> Awakening</dc:title>
    <dc:creator><![CDATA[Jane & Doe]]></dc:creator>
    <dc:publisher>J-Novel Club</dc:publisher>
  </metadata>
  <manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#;

        let data = parse_opf(opf, "OEBPS/content.opf").expect("opf should parse");
        assert_eq!(data.title.as_deref(), Some("Arc One — Awakening"));
        assert_eq!(data.author.as_deref(), Some("Jane & Doe"));
        assert_eq!(data.publisher.as_deref(), Some("J-Novel Club"));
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
}
