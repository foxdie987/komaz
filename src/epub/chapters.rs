use super::{EpubBlock, EpubChapter};
use std::collections::HashMap;

pub(super) fn assemble_chapters(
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

pub(super) fn assign_chapter_numbers(
    chapters: &mut [EpubChapter],
    publisher: Option<&str>,
) -> usize {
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
        "character introduction",
        "character introductions",
        "author's afterword",
        "translator's afterword",
        "illustrator's note",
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

pub(super) fn strip_subtitle(title: &str) -> &str {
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

pub(super) fn truncate_chars(s: &str, max_chars: usize) -> String {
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

#[cfg(test)]
mod tests {
    use super::super::TextSpan;
    use super::*;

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

        // Verify fallback publisher prefix works even when OPF omits <dc:publisher>.
        let count_no_pub = assign_chapter_numbers(&mut chapters, None);
        assert_eq!(count_no_pub, 3);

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
