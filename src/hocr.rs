use anyhow::Result;
use quick_xml::events::Event;
use quick_xml::name::QName;
use quick_xml::Reader;

use crate::model::{DocumentLayout, PageId, TextBlock};

/// hOCR bbox values are raster pixels: `(x, y, width, height)` with origin top-left.
pub fn extract_text_blocks_from_hocr(hocr_pages: &[(PageId, String)]) -> Result<Vec<TextBlock>> {
    let mut blocks = Vec::new();
    let mut next_block_id = 0_u64;

    for (page_id, hocr_html) in hocr_pages {
        let mut reader = Reader::from_str(hocr_html);
        reader.config_mut().trim_text(true);

        let mut buf = Vec::new();
        let mut line_stack: Vec<LineBuilder> = Vec::new();
        let mut current_word = String::new();
        let mut in_word = false;

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => {
                    let name = e.name();
                    if name == QName(b"span") {
                        if let Some(class) = attr_value(&e, b"class") {
                            if is_line_class(&class) {
                                if let Some(title) = attr_value(&e, b"title") {
                                    if let Some(bbox) = parse_bbox(&title) {
                                        line_stack.push(LineBuilder {
                                            bbox,
                                            text: String::new(),
                                        });
                                    }
                                }
                            } else if is_word_class(&class) {
                                in_word = true;
                                current_word.clear();
                            }
                        }
                    }
                }
                Ok(Event::Text(e)) => {
                    if in_word {
                        current_word.push_str(&e.unescape()?.into_owned());
                    }
                }
                Ok(Event::End(e)) => {
                    let name = e.name();
                    if name == QName(b"span") {
                        if in_word {
                            if let Some(line) = line_stack.last_mut() {
                                if !line.text.is_empty() {
                                    line.text.push(' ');
                                }
                                line.text.push_str(current_word.trim());
                            }
                            in_word = false;
                            current_word.clear();
                        } else if let Some(line) = line_stack.pop() {
                            let text = line.text.trim().to_string();
                            if !text.is_empty() {
                                blocks.push(TextBlock {
                                    block_id: next_block_id,
                                    page_id: *page_id,
                                    bbox: line.bbox,
                                    original_text: text,
                                    translated_text: None,
                                });
                                next_block_id += 1;
                            }
                        }
                    }
                }
                Ok(Event::Eof) => break,
                Err(err) => return Err(err.into()),
                _ => {}
            }
            buf.clear();
        }
    }

    Ok(blocks)
}

pub fn apply_text_blocks(doc: &mut DocumentLayout, blocks: Vec<TextBlock>) {
    for block in blocks {
        if let Some(page) = doc
            .pages
            .iter_mut()
            .find(|page| page.page_id == block.page_id)
        {
            page.text_blocks.push(block);
        }
    }
}

struct LineBuilder {
    bbox: (f32, f32, f32, f32),
    text: String,
}

fn attr_value(element: &quick_xml::events::BytesStart, key: &[u8]) -> Option<String> {
    element
        .attributes()
        .filter_map(|attr| attr.ok())
        .find(|attr| attr.key.as_ref() == key)
        .and_then(|attr| String::from_utf8(attr.value.into_owned()).ok())
}

fn is_line_class(class: &str) -> bool {
    class.contains("ocr_line") || class.contains("ocr_caption")
}

fn is_word_class(class: &str) -> bool {
    class.contains("ocrx_word")
}

fn parse_bbox(title: &str) -> Option<(f32, f32, f32, f32)> {
    let rest = title.split(';').next()?.trim();
    let numbers = rest
        .strip_prefix("bbox")?
        .split_whitespace()
        .filter_map(|part| part.parse::<f32>().ok())
        .collect::<Vec<_>>();
    if numbers.len() < 4 {
        return None;
    }
    let (x0, y0, x1, y1) = (numbers[0], numbers[1], numbers[2], numbers[3]);
    Some((x0, y0, x1 - x0, y1 - y0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    #[test]
    fn parses_test_pdf_page1_fixture() {
        let hocr = fs::read_to_string("tests/fixtures/test_page1.hocr").expect("read fixture");
        let blocks =
            extract_text_blocks_from_hocr(&[(PageId(0), hocr)]).expect("parse fixture");

        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].original_text, "Playtest Kit v1.0");
        assert_eq!(blocks[1].original_text, "2d20 Quick Start");
        assert!(blocks[0].bbox.2 > 0.0 && blocks[0].bbox.3 > 0.0);
    }

    #[test]
    fn skips_malformed_bbox_without_panicking() {
        let hocr = r#"<?xml version="1.0"?>
<html><body><div class="ocr_page">
<span class="ocr_line" title="bbox bad data"><span class="ocrx_word">Hi</span></span>
<span class="ocr_line" title="bbox 10 20 50 30"><span class="ocrx_word">Ok</span></span>
</div></body></html>"#;
        let blocks =
            extract_text_blocks_from_hocr(&[(PageId(0), hocr.to_string())]).expect("parse");

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].original_text, "Ok");
    }

    #[test]
    fn fixture_files_exist() {
        assert!(Path::new("tests/fixtures/test.pdf").exists());
        assert!(Path::new("tests/fixtures/test_page1.hocr").exists());
    }
}
