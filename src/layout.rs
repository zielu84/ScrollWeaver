use std::path::Path;

use anyhow::{bail, Context, Result};
use image::ImageFormat;
use log::warn;
use miniz_oxide::deflate::{compress_to_vec_zlib, CompressionLevel};
use pdf_writer::{Content, Filter, Finish, Name, Pdf, Rect, Ref, Str};

use crate::font_embed::EmbeddedFont;
use crate::model::{DocumentLayout, PageLayout, TextBlock};
use crate::progress::{Phase, Progress};

#[derive(Debug, Clone, Copy)]
pub struct RenderOptions {
    /// Paint rectangles over original text regions before drawing translation.
    pub cover_text: bool,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self { cover_text: true }
    }
}

struct PdfRefs {
    catalog: Ref,
    page_tree: Ref,
    fallback_type1_font: Ref,
    next: i32,
}

impl PdfRefs {
    fn new() -> Self {
        Self {
            catalog: Ref::new(1),
            page_tree: Ref::new(2),
            fallback_type1_font: Ref::new(3),
            next: 3,
        }
    }

    fn alloc(&mut self) -> Ref {
        self.next += 1;
        Ref::new(self.next)
    }
}

pub fn render_translated_pdf(
    doc: &DocumentLayout,
    output_path: &Path,
    options: RenderOptions,
) -> Result<()> {
    render_translated_pdf_with_progress(doc, output_path, options, None)
}

pub fn render_translated_pdf_with_progress(
    doc: &DocumentLayout,
    output_path: &Path,
    options: RenderOptions,
    progress: Option<&Progress>,
) -> Result<()> {
    if doc.pages.is_empty() {
        bail!("cannot render empty document");
    }

    if let Some(progress) = progress {
        progress.phase(Phase::Render, format!("writing {} pages…", doc.pages.len()));
    }

    let mut embedded_font = EmbeddedFont::try_load_dejavu_sans();
    if let Some(font) = &mut embedded_font {
        for block in doc.all_text_blocks() {
            let text = block
                .translated_text
                .as_deref()
                .unwrap_or(block.original_text.as_str());
            font.register_text(text);
        }
    } else {
        warn!("DejaVu Sans not found; non-ASCII text may not render correctly");
    }

    let mut pdf = Pdf::new();
    let mut refs = PdfRefs::new();

    if let Some(font) = &mut embedded_font {
        font.allocate_refs(&mut || refs.alloc());
        font.write_into_pdf(&mut pdf)?;
    }

    pdf.catalog(refs.catalog).pages(refs.page_tree);

    let mut page_ids = Vec::with_capacity(doc.pages.len());
    let mut content_ids = Vec::with_capacity(doc.pages.len());
    let page_total = doc.pages.len();

    for (page_index, page) in doc.pages.iter().enumerate() {
        if let Some(progress) = progress {
            progress.page(Phase::Render, page_index + 1, page_total, "");
        }

        let page_id = refs.alloc();
        let content_id = refs.alloc();
        page_ids.push(page_id);
        content_ids.push(content_id);

        let embedded_image = embed_page_image(&mut pdf, &mut refs, page)?;

        {
            let mut page_writer = pdf.page(page_id);
            page_writer.parent(refs.page_tree);
            page_writer.media_box(Rect::new(0.0, 0.0, page.width, page.height));
            page_writer.contents(content_id);

            {
                let mut resources = page_writer.resources();
                if let Some(font) = &embedded_font {
                    resources.fonts().pair(font.resource_name, font.type0_ref());
                } else {
                    resources
                        .fonts()
                        .pair(Name(b"F1"), refs.fallback_type1_font);
                }
                if let Some((name, id)) = embedded_image {
                    resources.x_objects().pair(name, id);
                }
            }
            page_writer.finish();
        }

        let mut content = Content::new();
        if let Some((name, _)) = embedded_image {
            draw_background_image(&mut content, page, name);
        }
        draw_text_blocks(&mut content, page, embedded_font.as_ref(), options.cover_text);
        pdf.stream(content_id, &content.finish());
    }

    pdf.pages(refs.page_tree)
        .kids(page_ids)
        .count(doc.pages.len() as i32);

    if embedded_font.is_none() {
        pdf.type1_font(refs.fallback_type1_font)
            .base_font(Name(b"Helvetica"));
    }

    let bytes = pdf.finish();
    std::fs::write(output_path, bytes)
        .with_context(|| format!("write output PDF: {}", output_path.display()))?;

    if let Some(progress) = progress {
        progress.phase(Phase::Render, "done");
    }

    Ok(())
}

fn embed_page_image(
    pdf: &mut Pdf,
    refs: &mut PdfRefs,
    page: &PageLayout,
) -> Result<Option<(Name<'static>, Ref)>> {
    let image = match page.images.first() {
        Some(image) => image,
        None => return Ok(None),
    };

    let format = image::guess_format(&image.data).context("guess page image format")?;
    if format != ImageFormat::Png {
        bail!("expected PNG page raster from pdftoppm");
    }

    let dynamic = image::load_from_memory(&image.data).context("decode page PNG")?;
    let level = CompressionLevel::DefaultLevel as u8;
    let width = dynamic.width();
    let height = dynamic.height();
    let (rgb, alpha_mask) = encode_page_rgb_and_alpha(&dynamic);
    let encoded = compress_to_vec_zlib(&rgb, level);

    let image_id = refs.alloc();
    let image_name = Name(b"Im1");

    let mut image_writer = pdf.image_xobject(image_id, &encoded);
    image_writer.filter(Filter::FlateDecode);
    image_writer.width(width as i32);
    image_writer.height(height as i32);
    image_writer.color_space().device_rgb();
    image_writer.bits_per_component(8);

    if let Some(alphas) = alpha_mask {
        let encoded_mask = compress_to_vec_zlib(&alphas, level);
        let s_mask_id = refs.alloc();
        image_writer.s_mask(s_mask_id);
        image_writer.finish();

        let mut s_mask = pdf.image_xobject(s_mask_id, &encoded_mask);
        s_mask.filter(Filter::FlateDecode);
        s_mask.width(width as i32);
        s_mask.height(height as i32);
        s_mask.color_space().device_gray();
        s_mask.bits_per_component(8);
    } else {
        image_writer.finish();
    }

    Ok(Some((image_name, image_id)))
}

fn encode_page_rgb_and_alpha(image: &image::DynamicImage) -> (Vec<u8>, Option<Vec<u8>>) {
    if image.color().has_alpha() {
        let rgba = image.to_rgba8();
        let mut rgb = Vec::with_capacity((rgba.width() as usize) * (rgba.height() as usize) * 3);
        let mut alphas = Vec::with_capacity((rgba.width() as usize) * (rgba.height() as usize));
        for pixel in rgba.pixels() {
            rgb.extend_from_slice(&[pixel[0], pixel[1], pixel[2]]);
            alphas.push(pixel[3]);
        }
        (rgb, Some(alphas))
    } else {
        (image.to_rgb8().into_raw(), None)
    }
}

fn draw_background_image(content: &mut Content, page: &PageLayout, image_name: Name<'_>) {
    content.save_state();
    content.transform([page.width, 0.0, 0.0, page.height, 0.0, 0.0]);
    content.x_object(image_name);
    content.restore_state();
}

fn draw_text_blocks(
    content: &mut Content,
    page: &PageLayout,
    font: Option<&EmbeddedFont>,
    cover_text: bool,
) {
    let (scale_x, scale_y) = page_scales(page);

    if cover_text {
        for block in &page.text_blocks {
            cover_text_block(content, page, block, scale_x, scale_y);
        }
    }
    for block in &page.text_blocks {
        draw_text_block(content, page, block, scale_x, scale_y, font);
    }
}

/// Paint over the original text region in the page raster before drawing translation.
fn cover_text_block(
    content: &mut Content,
    page: &PageLayout,
    block: &TextBlock,
    scale_x: f32,
    scale_y: f32,
) {
    if block.bbox.2 <= 0.0 || block.bbox.3 <= 0.0 {
        return;
    }

    const PAD_RASTER_PX: f32 = 4.0;
    let pad_x = PAD_RASTER_PX * scale_x;
    let pad_y = PAD_RASTER_PX * scale_y;
    let x = block.bbox.0 * scale_x - pad_x;
    let width = block.bbox.2 * scale_x + 2.0 * pad_x;
    let height = block.bbox.3 * scale_y + 2.0 * pad_y;
    let y = page.height - (block.bbox.1 + block.bbox.3) * scale_y - pad_y;

    content.save_state();
    content.set_fill_rgb(1.0, 1.0, 1.0);
    content.rect(x, y, width, height);
    content.fill_nonzero();
    content.restore_state();
}

fn clip_text_block(
    content: &mut Content,
    page: &PageLayout,
    block: &TextBlock,
    scale_x: f32,
    scale_y: f32,
) {
    if block.bbox.2 <= 0.0 || block.bbox.3 <= 0.0 {
        return;
    }

    let x = block.bbox.0 * scale_x;
    let width = block.bbox.2 * scale_x;
    let height = block.bbox.3 * scale_y;
    let y = page.height - (block.bbox.1 + block.bbox.3) * scale_y;

    content.rect(x, y, width, height);
    content.clip_nonzero();
    content.end_path();
}

fn draw_text_block(
    content: &mut Content,
    page: &PageLayout,
    block: &TextBlock,
    scale_x: f32,
    scale_y: f32,
    font: Option<&EmbeddedFont>,
) {
    let text = block
        .translated_text
        .as_deref()
        .unwrap_or(block.original_text.as_str());
    if text.is_empty() {
        return;
    }

    let x = block.bbox.0 * scale_x;
    let max_width = block.bbox.2 * scale_x;
    let max_height = block.bbox.3 * scale_y;
    // Place baseline near the bottom of the bbox (pdftotext boxes are line boxes).
    let y = page.height - (block.bbox.1 + block.bbox.3 * 0.82) * scale_y;
    let font_size = match font {
        Some(embedded) => fit_font_size_with_metrics(embedded, text, max_width, max_height),
        None => fit_font_size(text, max_width, max_height),
    };

    content.save_state();
    clip_text_block(content, page, block, scale_x, scale_y);
    content.begin_text();
    content.set_font(
        font.map(|embedded| embedded.resource_name).unwrap_or(Name(b"F1")),
        font_size,
    );
    content.next_line(x, y);
    if let Some(embedded) = font {
        let encoded = embedded.encode_text(text);
        if encoded.is_empty() {
            content.end_text();
            content.restore_state();
            return;
        }
        content.show(Str(&encoded));
    } else {
        content.show(Str(text.as_bytes()));
    }
    content.end_text();
    content.restore_state();
}

fn page_scales(page: &PageLayout) -> (f32, f32) {
    let raster = page.images.first();
    match raster {
        Some(image) if image.width > 0.0 && image.height > 0.0 => {
            (page.width / image.width, page.height / image.height)
        }
        _ => (1.0, 1.0),
    }
}

/// Shrink font size until estimated text width fits the bbox.
fn fit_font_size(text: &str, max_width: f32, max_height: f32) -> f32 {
    if text.is_empty() || max_width <= 0.0 || max_height <= 0.0 {
        return 6.0;
    }

    let mut size = (max_height * 0.85).clamp(6.0, 28.0);
    let estimated_width = |font_size: f32| text.chars().count() as f32 * font_size * 0.55;

    while size > 6.0 && estimated_width(size) > max_width {
        size *= 0.9;
    }

    size.max(6.0)
}

fn fit_font_size_with_metrics(
    font: &EmbeddedFont,
    text: &str,
    max_width: f32,
    max_height: f32,
) -> f32 {
    if text.is_empty() || max_width <= 0.0 || max_height <= 0.0 {
        return 6.0;
    }

    let mut size = (max_height * 0.85).clamp(6.0, 28.0);
    while size > 6.0 && font.measure_width(text, size) > max_width {
        size *= 0.9;
    }
    size.max(6.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PageId, PageImage, TextBlock};

    #[test]
    fn renders_single_block_pdf() {
        let doc = DocumentLayout {
            pages: vec![PageLayout {
                page_id: PageId(0),
                width: 200.0,
                height: 100.0,
                text_blocks: vec![TextBlock {
                    block_id: 0,
                    page_id: PageId(0),
                    bbox: (10.0, 10.0, 80.0, 12.0),
                    original_text: "Hello".to_string(),
                    translated_text: Some("[pl] Hello".to_string()),
                }],
                images: Vec::new(),
            }],
        };

        let output = tempfile::NamedTempFile::new().expect("temp output");
        render_translated_pdf(&doc, output.path(), RenderOptions::default()).expect("render pdf");
        let bytes = std::fs::read(output.path()).expect("read output");
        assert!(bytes.starts_with(b"%PDF"));
        assert!(bytes.len() > 100);
    }

    #[test]
    fn renders_polish_text_when_dejavu_available() {
        use crate::font_embed::EmbeddedFont;

        if EmbeddedFont::try_load_dejavu_sans().is_none() {
            return;
        }

        let doc = DocumentLayout {
            pages: vec![PageLayout {
                page_id: PageId(0),
                width: 200.0,
                height: 100.0,
                text_blocks: vec![TextBlock {
                    block_id: 0,
                    page_id: PageId(0),
                    bbox: (10.0, 10.0, 180.0, 20.0),
                    original_text: "Zażółć".to_string(),
                    translated_text: Some("[pl] Zażółć".to_string()),
                }],
                images: Vec::new(),
            }],
        };

        let output = tempfile::NamedTempFile::new().expect("temp output");
        render_translated_pdf(&doc, output.path(), RenderOptions::default())
            .expect("render polish pdf");
        let bytes = std::fs::read(output.path()).expect("read output");
        assert!(bytes.starts_with(b"%PDF"));
        assert!(bytes.len() > 500);
    }

    #[test]
    fn encode_page_rgb_uses_three_bytes_per_pixel() {
        use image::{ImageBuffer, Rgb};

        let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_pixel(2, 2, Rgb([10, 20, 30]));
        let dynamic = image::DynamicImage::ImageRgb8(img);
        let (rgb, alpha) = encode_page_rgb_and_alpha(&dynamic);
        assert_eq!(rgb.len(), 2 * 2 * 3);
        assert!(alpha.is_none());
    }

    #[test]
    fn cover_text_block_uses_page_coordinates() {
        let page = PageLayout {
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
        };
        let block = TextBlock {
            block_id: 0,
            page_id: PageId(0),
            bbox: (281.0, 635.0, 660.0, 80.0),
            original_text: "Title".to_string(),
            translated_text: Some("[pl] Title".to_string()),
        };

        let mut content = Content::new();
        cover_text_block(&mut content, &page, &block, 1241.0 / 595.276, 1754.0 / 841.89);
        let bytes = content.finish();
        assert!(bytes.len() > 20, "cover should emit PDF operators");
        let ops = std::str::from_utf8(&bytes).expect("content stream utf-8");
        assert!(ops.contains('q'), "expected save/restore in cover: {ops}");
    }

    #[test]
    fn fit_font_size_shrinks_long_text() {
        let short = fit_font_size("Hi", 100.0, 20.0);
        let long = fit_font_size(
            "This is a much longer translated line that should shrink",
            100.0,
            20.0,
        );
        assert!(long < short);
        assert!(long >= 6.0);
    }
}
