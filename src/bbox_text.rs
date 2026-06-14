use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use log::warn;
use quick_xml::events::Event;
use quick_xml::name::QName;
use quick_xml::Reader;

use crate::model::{DocumentLayout, PageId, TextBlock, PageRange};

/// Extract text blocks from PDF text layer via Poppler `pdftotext -bbox`.
/// Bounding boxes are stored in raster pixel coordinates (top-left origin), matching hOCR/OCR.
pub fn extract_text_blocks_from_pdftotext(
    pdf_path: &Path,
    layout: &DocumentLayout,
    page_range: PageRange,
) -> Result<Vec<TextBlock>> {
    let xml = run_pdftotext_bbox(pdf_path, page_range)?;
    parse_pdftotext_bbox(&xml, layout)
}

fn run_pdftotext_bbox(pdf_path: &Path, page_range: PageRange) -> Result<String> {
    let output = Command::new("pdftotext")
        .arg("-bbox")
        .arg("-f")
        .arg(page_range.first.to_string())
        .arg("-l")
        .arg(page_range.last.to_string())
        .arg(pdf_path)
        .arg("-")
        .output()
        .with_context(|| format!("run pdftotext -bbox on {}", pdf_path.display()))?;

    if !output.status.success() {
        anyhow::bail!(
            "pdftotext -bbox failed for {} (exit {:?})",
            pdf_path.display(),
            output.status.code()
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[derive(Debug, Clone)]
struct BboxWord {
    x_min: f32,
    y_min: f32,
    x_max: f32,
    y_max: f32,
    text: String,
}

pub fn parse_pdftotext_bbox(xml: &str, layout: &DocumentLayout) -> Result<Vec<TextBlock>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut blocks = Vec::new();
    let mut next_block_id = 0_u64;
    let mut buf = Vec::new();
    let mut page_index = 0_usize;
    let mut current_words: Vec<BboxWord> = Vec::new();
    let mut in_page = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name() == QName(b"page") => {
                in_page = true;
                current_words.clear();
            }
            Ok(Event::End(e)) if e.name() == QName(b"page") => {
                if in_page {
                    append_page_lines(
                        &mut blocks,
                        &mut next_block_id,
                        page_index,
                        &current_words,
                        layout,
                    );
                    page_index += 1;
                }
                in_page = false;
                current_words.clear();
            }
            Ok(Event::Start(e)) if e.name() == QName(b"word") && in_page => {
                if let (Some(x_min), Some(y_min), Some(x_max), Some(y_max)) = (
                    attr_f32(&e, b"xMin"),
                    attr_f32(&e, b"yMin"),
                    attr_f32(&e, b"xMax"),
                    attr_f32(&e, b"yMax"),
                ) {
                    let mut text = String::new();
                    if let Ok(Event::Text(t)) = reader.read_event_into(&mut buf) {
                        text = t.unescape()?.into_owned();
                    }
                    let text = normalize_word_text(&text);
                    if !text.is_empty() {
                        current_words.push(BboxWord {
                            x_min,
                            y_min,
                            x_max,
                            y_max,
                            text,
                        });
                    }
                }
            }
            Ok(Event::Empty(e)) if e.name() == QName(b"word") => {
                if let (Some(x_min), Some(y_min), Some(x_max), Some(y_max), Some(text)) = (
                    attr_f32(&e, b"xMin"),
                    attr_f32(&e, b"yMin"),
                    attr_f32(&e, b"xMax"),
                    attr_f32(&e, b"yMax"),
                    attr_string(&e, b"text"),
                ) {
                    let text = normalize_word_text(&text);
                    if !text.is_empty() {
                        current_words.push(BboxWord {
                            x_min,
                            y_min,
                            x_max,
                            y_max,
                            text,
                        });
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(err.into()),
            _ => {}
        }
        buf.clear();
    }

    Ok(blocks)
}

fn append_page_lines(
    blocks: &mut Vec<TextBlock>,
    next_block_id: &mut u64,
    page_index: usize,
    words: &[BboxWord],
    layout: &DocumentLayout,
) {
    let Some(page) = layout.pages.get(page_index) else {
        warn!("pdftotext page {page_index} exceeds document page count");
        return;
    };

    let raster = match page.images.first() {
        Some(image) if image.width > 0.0 && image.height > 0.0 => image,
        _ => {
            warn!(
                "page {page_index} has no raster dimensions; skipping pdftotext blocks"
            );
            return;
        }
    };

    for line in group_words_into_lines(words, page.width) {
        let (x_min, y_min, x_max, y_max) = line.bbox;
        let bbox = pdf_box_to_raster_bbox(
            x_min,
            y_min,
            x_max,
            y_max,
            page.width,
            page.height,
            raster.width,
            raster.height,
        );

        blocks.push(TextBlock {
            block_id: *next_block_id,
            page_id: page.page_id,
            bbox,
            original_text: line.text,
            translated_text: None,
        });
        *next_block_id += 1;
    }
}

#[derive(Debug, Clone)]
struct TextLine {
    bbox: (f32, f32, f32, f32),
    text: String,
}

fn group_words_into_lines(words: &[BboxWord], page_width: f32) -> Vec<TextLine> {
    if words.is_empty() {
        return Vec::new();
    }

    let column_boundaries = detect_column_boundaries(words, page_width);

    let mut sorted: Vec<&BboxWord> = words.iter().collect();
    sorted.sort_by(|a, b| {
        a.y_min
            .partial_cmp(&b.y_min)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.x_min.partial_cmp(&b.x_min).unwrap_or(std::cmp::Ordering::Equal))
    });

    const LINE_TOLERANCE_PT: f32 = 4.0;
    let mut lines = Vec::new();
    let mut current: Vec<&BboxWord> = Vec::new();
    let mut line_y: f32 = sorted[0].y_min;

    for word in sorted {
        if current.is_empty() || (word.y_min - line_y).abs() <= LINE_TOLERANCE_PT {
            if current.is_empty() {
                line_y = word.y_min;
            }
            current.push(word);
        } else {
            lines.extend(split_line_by_columns(&current, &column_boundaries));
            current = vec![word];
            line_y = word.y_min;
        }
    }

    if !current.is_empty() {
        lines.extend(split_line_by_columns(&current, &column_boundaries));
    }

    lines
}

/// Detect vertical gutters by voting for wide X gaps that repeat across many lines.
fn detect_column_boundaries(words: &[BboxWord], page_width: f32) -> Vec<f32> {
    use std::collections::HashMap;

    if words.len() < 8 {
        return Vec::new();
    }

    const MIN_GAP_PT: f32 = 12.0;
    const MIN_VOTES: u32 = 3;
    const QUANTIZE_PT: f32 = 2.0;

    let mut sorted: Vec<&BboxWord> = words.iter().collect();
    sorted.sort_by(|a, b| {
        a.y_min
            .partial_cmp(&b.y_min)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.x_min.partial_cmp(&b.x_min).unwrap_or(std::cmp::Ordering::Equal))
    });

    let mut votes: HashMap<i32, u32> = HashMap::new();
    let mut current_y: Option<f32> = None;
    let mut row: Vec<&BboxWord> = Vec::new();

    let flush_row = |row: &[&BboxWord], votes: &mut HashMap<i32, u32>| {
        if row.len() < 2 {
            return;
        }
        let mut row_sorted = row.to_vec();
        row_sorted.sort_by(|a, b| {
            a.x_min
                .partial_cmp(&b.x_min)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for pair in row_sorted.windows(2) {
            let gap = pair[1].x_min - pair[0].x_max;
            if gap >= MIN_GAP_PT {
                let boundary = (pair[0].x_max + pair[1].x_min) * 0.5;
                let key = (boundary / QUANTIZE_PT).round() as i32;
                *votes.entry(key).or_default() += 1;
            }
        }
    };

    for word in sorted {
        match current_y {
            None => {
                current_y = Some(word.y_min);
                row.push(word);
            }
            Some(y) if (word.y_min - y).abs() <= 4.0 => row.push(word),
            Some(_) => {
                flush_row(&row, &mut votes);
                row.clear();
                row.push(word);
                current_y = Some(word.y_min);
            }
        }
    }
    flush_row(&row, &mut votes);

    let mut scored: Vec<(f32, u32)> = votes
        .into_iter()
        .map(|(key, count)| (key as f32 * QUANTIZE_PT, count))
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)));

    let main_min = page_width * 0.42;
    let main_max = page_width * 0.58;
    let mut boundaries: Vec<f32> = scored
        .iter()
        .filter(|(boundary, count)| {
            *count >= MIN_VOTES && *boundary >= main_min && *boundary <= main_max
        })
        .take(1)
        .map(|(boundary, _)| *boundary)
        .collect();

    if let Some(sidebar_boundary) = detect_sidebar_boundary(words, page_width) {
        if !boundaries
            .iter()
            .any(|existing| (existing - sidebar_boundary).abs() < 20.0)
        {
            boundaries.push(sidebar_boundary);
            boundaries.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        }
    }

    dedup_nearby_boundaries(boundaries, 20.0)
}

fn detect_sidebar_boundary(words: &[BboxWord], page_width: f32) -> Option<f32> {
    let min_sidebar_x = page_width * 0.76;
    let sidebar: Vec<&BboxWord> = words
        .iter()
        .filter(|word| word.x_min >= min_sidebar_x)
        .collect();
    if sidebar.is_empty() {
        return None;
    }
    let min_sidebar_words = (words.len() / 15).max(1);
    if sidebar.len() < min_sidebar_words {
        return None;
    }

    let sidebar_left = sidebar
        .iter()
        .map(|word| word.x_min)
        .fold(f32::INFINITY, f32::min);
    Some((sidebar_left - 6.0).max(page_width * 0.68))
}

fn dedup_nearby_boundaries(boundaries: Vec<f32>, min_distance: f32) -> Vec<f32> {
    if boundaries.len() <= 1 {
        return boundaries;
    }

    let mut deduped = vec![boundaries[0]];
    for boundary in boundaries.into_iter().skip(1) {
        if boundary - deduped.last().copied().unwrap_or(0.0) >= min_distance {
            deduped.push(boundary);
        }
    }
    deduped
}

fn split_line_by_columns(words: &[&BboxWord], column_boundaries: &[f32]) -> Vec<TextLine> {
    if words.is_empty() {
        return Vec::new();
    }

    if column_boundaries.is_empty() {
        return split_words_into_line_segments(words);
    }

    let column_count = column_boundaries.len() + 1;
    let mut columns: Vec<Vec<&BboxWord>> = vec![Vec::new(); column_count];
    for word in words {
        let index = column_index(word, column_boundaries);
        columns[index].push(*word);
    }

    columns
        .iter()
        .filter(|column| !column.is_empty())
        .flat_map(|column| split_words_into_line_segments(column))
        .collect()
}

fn column_index(word: &BboxWord, column_boundaries: &[f32]) -> usize {
    let center_x = (word.x_min + word.x_max) * 0.5;
    let mut column = 0_usize;
    for boundary in column_boundaries {
        if center_x >= *boundary {
            column += 1;
        } else {
            break;
        }
    }
    column
}

/// Words sharing a line (similar Y) may belong to separate columns; split on wide X gaps.
fn split_words_into_line_segments(words: &[&BboxWord]) -> Vec<TextLine> {
    if words.is_empty() {
        return Vec::new();
    }

    let mut sorted: Vec<&BboxWord> = words.to_vec();
    sorted.sort_by(|a, b| {
        a.x_min
            .partial_cmp(&b.x_min)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    const COLUMN_GAP_PT: f32 = 36.0;
    let mut segments: Vec<Vec<&BboxWord>> = vec![vec![sorted[0]]];
    for word in &sorted[1..] {
        let prev = segments.last().unwrap().last().unwrap();
        if word.x_min - prev.x_max > COLUMN_GAP_PT {
            segments.push(vec![*word]);
        } else {
            segments.last_mut().unwrap().push(*word);
        }
    }

    segments
        .iter()
        .filter_map(|segment| words_to_line(segment))
        .collect()
}

fn words_to_line(words: &[&BboxWord]) -> Option<TextLine> {
    if words.is_empty() {
        return None;
    }

    let mut x_min = words[0].x_min;
    let mut y_min = words[0].y_min;
    let mut x_max = words[0].x_max;
    let mut y_max = words[0].y_max;
    let mut parts = Vec::with_capacity(words.len());

    for word in words {
        x_min = x_min.min(word.x_min);
        y_min = y_min.min(word.y_min);
        x_max = x_max.max(word.x_max);
        y_max = y_max.max(word.y_max);
        parts.push(word.text.as_str());
    }

    let text = normalize_line_text(&parts.join(" "));
    if text.is_empty() {
        return None;
    }

    Some(TextLine {
        bbox: (x_min, y_min, x_max, y_max),
        text,
    })
}

fn pdf_box_to_raster_bbox(
    x_min: f32,
    y_min: f32,
    x_max: f32,
    y_max: f32,
    page_width: f32,
    _page_height: f32,
    raster_width: f32,
    raster_height: f32,
) -> (f32, f32, f32, f32) {
    let sx = raster_width / page_width;
    let sy = raster_height / _page_height;
    let x = x_min * sx;
    let width = (x_max - x_min) * sx;
    let y = y_min * sy;
    let height = (y_max - y_min) * sy;
    (x, y, width, height)
}

fn normalize_word_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_line_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn attr_f32(element: &quick_xml::events::BytesStart, key: &[u8]) -> Option<f32> {
    attr_string(element, key)?.parse().ok()
}

fn attr_string(element: &quick_xml::events::BytesStart, key: &[u8]) -> Option<String> {
    element
        .attributes()
        .filter_map(|attr| attr.ok())
        .find(|attr| attr.key.as_ref() == key)
        .and_then(|attr| String::from_utf8(attr.value.into_owned()).ok())
}

/// Pages that received at least one text block from pdftotext.
pub fn pages_with_pdftotext_blocks(blocks: &[TextBlock]) -> Vec<PageId> {
    let mut pages: Vec<PageId> = blocks.iter().map(|block| block.page_id).collect();
    pages.sort_by_key(|id| id.0);
    pages.dedup();
    pages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PageImage, PageLayout};

    const PAGE1_BBOX_SNIPPET: &str = r#"<doc>
  <page width="595.275600" height="841.889800">
    <word xMin="134.937600" yMin="304.529700" xMax="296.887200" yMax="355.325700">Playtest</word>
    <word xMin="308.886000" yMin="304.529700" xMax="366.846000" yMax="355.325700">Kit</word>
    <word xMin="378.844800" yMin="304.529700" xMax="460.845600" yMax="355.325700">v1.0</word>
    <word xMin="131.887800" yMin="366.689700" xMax="227.935800" yMax="417.485700">2d20</word>
    <word xMin="239.941800" yMin="366.689700" xMax="353.953800" yMax="417.485700">Quick</word>
    <word xMin="365.959800" yMin="366.689700" xMax="463.908600" yMax="417.485700">Start</word>
  </page>
</doc>"#;

    fn test_layout() -> DocumentLayout {
        DocumentLayout {
            pages: vec![PageLayout {
                page_id: PageId(0),
                width: 595.276,
                height: 841.89,
                text_blocks: Vec::new(),
                images: vec![PageImage {
                    page_id: PageId(0),
                    x: 0.0,
                    y: 0.0,
                    width: 1241.0,
                    height: 1754.0,
                    data: Vec::new(),
                }],
            }],
        }
    }

    #[test]
    fn parses_pdftotext_page1_lines() {
        let blocks = parse_pdftotext_bbox(PAGE1_BBOX_SNIPPET, &test_layout()).expect("parse bbox");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].original_text, "Playtest Kit v1.0");
        assert_eq!(blocks[1].original_text, "2d20 Quick Start");
        assert_eq!(blocks[0].page_id, PageId(0));
        assert!(blocks[0].bbox.2 > 0.0 && blocks[0].bbox.3 > 0.0);
    }

    #[test]
    fn pdf_box_converts_to_top_left_raster_coordinates() {
        let bbox = pdf_box_to_raster_bbox(
            134.9376,
            304.5297,
            460.8456,
            355.3257,
            595.276,
            841.89,
            1241.0,
            1754.0,
        );
        assert!(bbox.0 > 280.0 && bbox.0 < 290.0);
        assert!(bbox.1 > 630.0 && bbox.1 < 670.0);
    }

    #[test]
    fn splits_same_line_words_on_wide_horizontal_gap() {
        let words = vec![
            BboxWord {
                x_min: 50.0,
                y_min: 100.0,
                x_max: 120.0,
                y_max: 112.0,
                text: "Left".to_string(),
            },
            BboxWord {
                x_min: 350.0,
                y_min: 100.0,
                x_max: 420.0,
                y_max: 112.0,
                text: "Right".to_string(),
            },
        ];
        let lines = split_words_into_line_segments(&words.iter().collect::<Vec<_>>());
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "Left");
        assert_eq!(lines[1].text, "Right");
    }

    #[test]
    fn splits_two_column_line_with_small_gutter() {
        let words = vec![
            BboxWord {
                x_min: 109.0,
                y_min: 410.0,
                x_max: 289.0,
                y_max: 422.0,
                text: "briefness".to_string(),
            },
            BboxWord {
                x_min: 308.0,
                y_min: 410.0,
                x_max: 340.0,
                y_max: 422.0,
                text: "corridor.".to_string(),
            },
            BboxWord {
                x_min: 485.0,
                y_min: 410.0,
                x_max: 503.0,
                y_max: 422.0,
                text: "been".to_string(),
            },
        ];
        let refs: Vec<&BboxWord> = words.iter().collect();
        let boundaries = vec![299.0, 479.0];
        let lines = split_line_by_columns(&refs, &boundaries);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].text, "briefness");
        assert_eq!(lines[1].text, "corridor.");
        assert_eq!(lines[2].text, "been");
    }

    #[test]
    fn gap_voting_detects_repeated_two_column_gutter() {
        let mut words = Vec::new();
        for row in 0..6 {
            let y = 100.0 + row as f32 * 16.0;
            words.push(BboxWord {
                x_min: 72.0,
                y_min: y,
                x_max: 260.0,
                y_max: y + 12.0,
                text: format!("left-{row}"),
            });
            words.push(BboxWord {
                x_min: 310.0,
                y_min: y,
                x_max: 520.0,
                y_max: y + 12.0,
                text: format!("right-{row}"),
            });
        }
        let boundaries = detect_column_boundaries(&words, 612.0);
        assert_eq!(boundaries.len(), 1);
        assert!(boundaries[0] > 260.0 && boundaries[0] < 310.0);
    }
}
