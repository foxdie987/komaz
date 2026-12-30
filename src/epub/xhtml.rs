use super::{
    EpubBlock, TextSpan, collapse_ws, decode_xml_text, get_attr, local_name_lower,
    resolve_relative_path,
};
use quick_xml::Reader;
use quick_xml::events::Event;

pub(super) fn parse_xhtml_chapter(bytes: &[u8], chapter_path: &str) -> Vec<EpubBlock> {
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

    let flush_heading =
        |heading_level: &mut Option<u8>, heading_buf: &mut String, blocks: &mut Vec<EpubBlock>| {
            if let Some(level) = heading_level.take() {
                let clean = collapse_ws(heading_buf).trim().to_string();
                if !clean.is_empty() {
                    blocks.push(EpubBlock::Heading { level, text: clean });
                }
            }
            heading_buf.clear();
        };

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
                            flush_heading(&mut heading_level, &mut heading_buf, &mut blocks);
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                            bold_depth = 0;
                            italic_depth = 0;
                            heading_level = tag[1..].parse::<u8>().ok();
                        }
                        "p" | "div" | "li" | "section" | "article" => {
                            flush_heading(&mut heading_level, &mut heading_buf, &mut blocks);
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                            bold_depth = 0;
                            italic_depth = 0;
                        }
                        "blockquote" => {
                            flush_heading(&mut heading_level, &mut heading_buf, &mut blocks);
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                            bold_depth = 0;
                            italic_depth = 0;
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
                            flush_heading(&mut heading_level, &mut heading_buf, &mut blocks);
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                            bold_depth = 0;
                            italic_depth = 0;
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
                        flush_heading(&mut heading_level, &mut heading_buf, &mut blocks);
                        flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                        bold_depth = 0;
                        italic_depth = 0;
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
                            flush_heading(&mut heading_level, &mut heading_buf, &mut blocks);
                            bold_depth = 0;
                            italic_depth = 0;
                        }
                        "p" | "div" | "li" | "section" | "article" => {
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                            bold_depth = 0;
                            italic_depth = 0;
                        }
                        "blockquote" => {
                            flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
                            bold_depth = 0;
                            italic_depth = 0;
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

    flush_heading(&mut heading_level, &mut heading_buf, &mut blocks);
    flush_paragraph(&mut current_spans, &mut blocks, quote_depth > 0);
    blocks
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
    fn unclosed_inline_styles_and_headings_reset_at_block_boundaries() {
        let html = br#"<html><body>
<h1>Unclosed Heading
<p>Start <i>italic <b>bold</p>
<p>Plain next paragraph.</p>
</body></html>"#;

        let blocks = parse_xhtml_chapter(html, "OEBPS/ch1.xhtml");
        assert_eq!(blocks.len(), 3);
        assert!(
            matches!(&blocks[0], EpubBlock::Heading { level: 1, text } if text == "Unclosed Heading")
        );
        let EpubBlock::Paragraph { spans: p1, .. } = &blocks[1] else {
            panic!("expected first paragraph");
        };
        assert!(p1.iter().any(|s| s.italic));
        assert!(p1.iter().any(|s| s.bold && s.italic));

        let EpubBlock::Paragraph { spans: p2, .. } = &blocks[2] else {
            panic!("expected second paragraph");
        };
        assert_eq!(p2.len(), 1);
        assert_eq!(p2[0].text, "Plain next paragraph.");
        assert!(!p2[0].bold);
        assert!(!p2[0].italic);
    }
}
