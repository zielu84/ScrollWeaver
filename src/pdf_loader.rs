use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use lopdf::{Document, Object};

use crate::model::{DocumentLayout, PageId, PageImage, PageLayout, PageRange};
use crate::progress::{Phase, Progress};

/// Return the number of pages in a PDF without rasterizing.
pub fn pdf_page_count(path: &Path) -> Result<usize> {
    let document = Document::load(path)
        .with_context(|| format!("open PDF: {}", path.display()))?;
    let count = document.get_pages().len();
    if count == 0 {
        bail!("PDF has no pages: {}", path.display());
    }
    Ok(count)
}

/// Page geometry uses PDF points (MediaBox). Raster images from `pdftoppm` use pixel units.
pub fn load_pdf(path: &Path, page_range: PageRange) -> Result<DocumentLayout> {
    load_pdf_with_progress(path, page_range, None)
}

pub fn load_pdf_with_progress(
    path: &Path,
    page_range: PageRange,
    progress: Option<&Progress>,
) -> Result<DocumentLayout> {
    let document = Document::load(path)
        .with_context(|| format!("open PDF: {}", path.display()))?;

    let pages = document.get_pages();
    if pages.is_empty() {
        bail!("PDF has no pages: {}", path.display());
    }

    let page_range = page_range.clamp_to_document(pages.len())?;
    if let Some(progress) = progress {
        progress.phase(
            Phase::Load,
            format!("rasterizing pages {page_range} via pdftoppm…"),
        );
    }
    let page_list: Vec<(u32, (u32, u16))> = pages
        .iter()
        .map(|(&page_no, &page_object_id)| (page_no, page_object_id))
        .collect();

    let temp_dir = tempfile::tempdir().context("create temp directory for pdftoppm")?;
    let image_prefix = temp_dir.path().join("page");

    let mut pdftoppm = Command::new("pdftoppm");
    pdftoppm.arg("-png");
    if page_range.first > 1 || page_range.last < pages.len() {
        pdftoppm
            .arg("-f")
            .arg(page_range.first.to_string())
            .arg("-l")
            .arg(page_range.last.to_string());
    }
    let pdftoppm_status = pdftoppm
        .arg(path)
        .arg(&image_prefix)
        .status()
        .context("run pdftoppm")?;

    if !pdftoppm_status.success() {
        bail!("pdftoppm failed for {}", path.display());
    }

    let raster_paths = list_raster_paths(&image_prefix, page_range.len())?;

    let mut layouts = Vec::new();
    for (output_index, source_index) in page_range.source_indices().enumerate() {
        let (page_no, page_object_id) = page_list[source_index];
        let (width, height) = page_size_pt(&document, page_object_id)
            .with_context(|| format!("read page size for page {page_no}"))?;

        let image_path = &raster_paths[output_index];
        let image_data = std::fs::read(&image_path).with_context(|| {
            format!(
                "read raster for page {} at {}",
                page_no,
                image_path.display()
            )
        })?;

        let (image_width, image_height) = image_dimensions(&image_data)
            .with_context(|| format!("decode raster for page {page_no}"))?;

        layouts.push(PageLayout {
            page_id: PageId(output_index),
            width,
            height,
            text_blocks: Vec::new(),
            images: vec![PageImage {
                page_id: PageId(output_index),
                x: 0.0,
                y: 0.0,
                width: image_width,
                height: image_height,
                data: image_data,
            }],
        });

        if let Some(progress) = progress {
            progress.page(
                Phase::Load,
                output_index + 1,
                page_range.len(),
                format!("source page {page_no}"),
            );
        }
    }

    if let Some(progress) = progress {
        progress.phase(Phase::Load, format!("done — {} pages loaded", layouts.len()));
    }

    Ok(DocumentLayout { pages: layouts })
}

fn list_raster_paths(prefix: &Path, expected_count: usize) -> Result<Vec<PathBuf>> {
    let parent = prefix
        .parent()
        .context("raster output prefix has no parent directory")?;
    let stem = prefix
        .file_name()
        .and_then(|name| name.to_str())
        .context("raster output prefix is not valid UTF-8")?;
    let name_prefix = format!("{stem}-");

    let mut paths: Vec<PathBuf> = std::fs::read_dir(parent)
        .with_context(|| format!("read raster output dir: {}", parent.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&name_prefix) && name.ends_with(".png"))
        })
        .collect();
    paths.sort();

    if paths.len() != expected_count {
        bail!(
            "expected {expected_count} PNG rasters from pdftoppm in {}, found {}",
            parent.display(),
            paths.len()
        );
    }

    Ok(paths)
}

fn page_size_pt(document: &Document, page_object_id: (u32, u16)) -> Result<(f32, f32)> {
    let page_object = document
        .get_object(page_object_id)
        .context("load page object")?;

    let page_dict = page_object
        .as_dict()
        .context("page object is not a dictionary")?;

    if let Ok(media_box) = page_dict.get(b"MediaBox") {
        return parse_box(media_box);
    }

    if let Ok(parent_ref) = page_dict.get(b"Parent") {
        if let Ok(parent_object) = document.get_object(parent_ref.as_reference()?) {
            if let Ok(parent_dict) = parent_object.as_dict() {
                if let Ok(media_box) = parent_dict.get(b"MediaBox") {
                    return parse_box(media_box);
                }
            }
        }
    }

    bail!("MediaBox not found for page");
}

fn parse_box(value: &Object) -> Result<(f32, f32)> {
    let array = value.as_array().context("MediaBox is not an array")?;
    if array.len() < 4 {
        bail!("MediaBox array is too short");
    }

    let llx = array[0].as_float().context("MediaBox lower-left x")?;
    let lly = array[1].as_float().context("MediaBox lower-left y")?;
    let urx = array[2].as_float().context("MediaBox upper-right x")?;
    let ury = array[3].as_float().context("MediaBox upper-right y")?;

    Ok((urx - llx, ury - lly))
}

fn image_dimensions(image_data: &[u8]) -> Result<(f32, f32)> {
    if image_data.starts_with(b"\x89PNG\r\n\x1a\n") && image_data.len() >= 24 {
        let width = u32::from_be_bytes([
            image_data[16],
            image_data[17],
            image_data[18],
            image_data[19],
        ]) as f32;
        let height = u32::from_be_bytes([
            image_data[20],
            image_data[21],
            image_data[22],
            image_data[23],
        ]) as f32;
        return Ok((width, height));
    }

    bail!("unsupported raster format (expected PNG from pdftoppm)");
}

/// Metadata-only load for unit tests without calling `pdftoppm`.
pub fn load_pdf_metadata(path: &Path) -> Result<DocumentLayout> {
    let document = Document::load(path)
        .with_context(|| format!("open PDF: {}", path.display()))?;

    let pages = document.get_pages();
    if pages.is_empty() {
        bail!("PDF has no pages: {}", path.display());
    }

    let mut layouts = Vec::new();
    for (index, (&page_no, &page_object_id)) in pages.iter().enumerate() {
        let (width, height) = page_size_pt(&document, page_object_id)
            .with_context(|| format!("read page size for page {page_no}"))?;

        layouts.push(PageLayout {
            page_id: PageId(index),
            width,
            height,
            text_blocks: Vec::new(),
            images: Vec::new(),
        });
    }

    Ok(DocumentLayout { pages: layouts })
}
