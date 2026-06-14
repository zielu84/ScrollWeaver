use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use leptess::LepTess;
use log::warn;
use rayon::prelude::*;

use crate::model::{DocumentLayout, PageId, PageImage};
use crate::progress::{Phase, Progress};

/// Run Tesseract hOCR on page rasters in parallel, optionally skipping pages.
pub fn run_ocr_on_document(
    doc: &DocumentLayout,
    lang: &str,
    skip_pages: &[PageId],
) -> Result<Vec<(PageId, String)>> {
    run_ocr_on_document_with_progress(doc, lang, skip_pages, None)
}

pub fn run_ocr_on_document_with_progress(
    doc: &DocumentLayout,
    lang: &str,
    skip_pages: &[PageId],
    progress: Option<&Progress>,
) -> Result<Vec<(PageId, String)>> {
    let skip: HashSet<PageId> = skip_pages.iter().copied().collect();
    let ocr_page_count = doc
        .pages
        .iter()
        .filter(|page| !skip.contains(&page.page_id))
        .count();

    if ocr_page_count == 0 {
        if let Some(progress) = progress {
            progress.phase(Phase::ExtractOcr, "skipped — pdftotext covered all pages");
        }
        return Ok(Vec::new());
    }

    if let Some(progress) = progress {
        progress.phase(
            Phase::ExtractOcr,
            format!("starting — {ocr_page_count} pages via Tesseract"),
        );
    }

    let done = AtomicUsize::new(0);
    let mut results: Vec<(PageId, String)> = doc
        .pages
        .par_iter()
        .filter(|page| !skip.contains(&page.page_id))
        .map(|page| {
            let result = ocr_page(page.page_id, &page.images, lang);
            if let Some(progress) = progress {
                let current = done.fetch_add(1, Ordering::Relaxed) + 1;
                progress.page(
                    Phase::ExtractOcr,
                    current,
                    ocr_page_count,
                    format!("output page {}", page.page_id.0 + 1),
                );
            }
            result
        })
        .collect::<Result<Vec<_>>>()?;

    results.sort_by_key(|(page_id, _)| page_id.0);

    if let Some(progress) = progress {
        progress.phase(Phase::ExtractOcr, "done");
    }

    Ok(results)
}

fn ocr_page(page_id: PageId, images: &[PageImage], lang: &str) -> Result<(PageId, String)> {
    let image = images
        .first()
        .with_context(|| format!("page {} has no raster image for OCR", page_id.0))?;

    let hocr = ocr_image(image, lang)
        .with_context(|| format!("OCR failed for page {}", page_id.0))?;

    if hocr.trim().is_empty() {
        warn!("empty hOCR result for page {}", page_id.0);
    }

    Ok((page_id, hocr))
}

fn ocr_image(image: &PageImage, lang: &str) -> Result<String> {
    let temp_dir = tempfile::tempdir().context("create OCR temp directory")?;
    let image_path = temp_dir.path().join("page.png");
    std::fs::write(&image_path, &image.data).context("write OCR temp image")?;

    let mut tess = LepTess::new(None, lang).context("init Tesseract")?;
    tess.set_image(
        image_path
            .to_str()
            .context("OCR temp path is not valid UTF-8")?,
    )
    .context("load image into Tesseract")?;

    tess.get_hocr_text(0).context("generate hOCR")
}
