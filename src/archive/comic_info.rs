use quick_xml::Reader;
use quick_xml::events::Event;
use std::path::Path;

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

pub(super) fn parse_comic_info(bytes: &[u8]) -> Option<ComicInfo> {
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

pub(super) fn is_comic_info(name: &str) -> bool {
    Path::new(name)
        .file_name()
        .and_then(|f| f.to_str())
        .is_some_and(|f| f.eq_ignore_ascii_case("ComicInfo.xml"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
