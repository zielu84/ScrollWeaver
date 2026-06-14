use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::model::{DocumentLayout, PageImage, PageLayout};

const STATE_FILE: &str = "state.json";
const LAYOUT_FILE: &str = "layout.json";
const PAGES_SUBDIR: &str = "pages";
const CHECKPOINT_FORMAT_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStage {
    OcrDone,
    Translating,
    Rendering,
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranslationJob {
    pub input_sha256: String,
    pub lang: String,
    #[serde(default = "default_ocr_lang")]
    pub ocr_lang: String,
    #[serde(default)]
    pub pages: Option<String>,
    pub provider: String,
    pub stage: JobStage,
    pub next_batch_index: usize,
    pub layout: DocumentLayout,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckpointState {
    format_version: u32,
    input_sha256: String,
    lang: String,
    ocr_lang: String,
    #[serde(default)]
    pages: Option<String>,
    provider: String,
    stage: JobStage,
    next_batch_index: usize,
}

fn default_ocr_lang() -> String {
    "eng".to_string()
}

pub fn checkpoint_dir(output_pdf: &Path) -> PathBuf {
    let file_name = output_pdf
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    output_pdf
        .with_file_name(format!("{}.scrollweaver", file_name.to_string_lossy()))
}

pub fn hash_input_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)
        .with_context(|| format!("open input for hashing: {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn save_checkpoint(job: &TranslationJob, output_pdf: &Path) -> Result<()> {
    let dir = checkpoint_dir(output_pdf);
    fs::create_dir_all(&dir).with_context(|| format!("create checkpoint dir: {}", dir.display()))?;
    let pages_dir = dir.join(PAGES_SUBDIR);
    fs::create_dir_all(&pages_dir)
        .with_context(|| format!("create checkpoint pages dir: {}", pages_dir.display()))?;

    write_page_images(&pages_dir, &job.layout)?;

    let layout = strip_layout_images(&job.layout);
    let layout_json = serde_json::to_string_pretty(&layout).context("serialize layout.json")?;
    fs::write(dir.join(LAYOUT_FILE), layout_json)
        .with_context(|| format!("write checkpoint: {}", dir.join(LAYOUT_FILE).display()))?;

    let state = CheckpointState::from_job(job);
    let state_json = serde_json::to_string_pretty(&state).context("serialize state.json")?;
    fs::write(dir.join(STATE_FILE), state_json)
        .with_context(|| format!("write checkpoint: {}", dir.join(STATE_FILE).display()))?;

    Ok(())
}

pub fn load_checkpoint(output_pdf: &Path) -> Result<Option<TranslationJob>> {
    let dir = checkpoint_dir(output_pdf);
    let state_path = dir.join(STATE_FILE);
    if !state_path.exists() {
        return Ok(None);
    }

    let json = fs::read_to_string(&state_path)
        .with_context(|| format!("read checkpoint: {}", state_path.display()))?;

    if dir.join(LAYOUT_FILE).exists() {
        let state: CheckpointState = serde_json::from_str(&json).context("parse state.json")?;
        let layout_json = fs::read_to_string(dir.join(LAYOUT_FILE))
            .with_context(|| format!("read checkpoint: {}", dir.join(LAYOUT_FILE).display()))?;
        let mut layout: DocumentLayout =
            serde_json::from_str(&layout_json).context("parse layout.json")?;
        rehydrate_layout_images(&dir, &mut layout)?;
        return Ok(Some(state.into_job(layout)));
    }

    let mut job: TranslationJob = serde_json::from_str(&json).context("parse legacy state.json")?;
    if job.layout.pages.iter().any(|page| {
        page.images
            .first()
            .is_some_and(|image| image.data.is_empty())
    }) {
        rehydrate_layout_images(&dir, &mut job.layout)?;
    }
    Ok(Some(job))
}

pub fn remove_checkpoint(output_pdf: &Path) -> Result<()> {
    let dir = checkpoint_dir(output_pdf);
    if dir.exists() {
        fs::remove_dir_all(&dir)
            .with_context(|| format!("remove checkpoint dir: {}", dir.display()))?;
    }
    Ok(())
}

pub fn validate_resume(
    job: &TranslationJob,
    input: &Path,
    lang: &str,
    ocr_lang: &str,
    pages: Option<&str>,
) -> Result<()> {
    let current_hash = hash_input_file(input)?;
    if current_hash != job.input_sha256 {
        bail!(
            "input file changed since checkpoint (expected sha256 {})",
            job.input_sha256
        );
    }
    if lang != job.lang {
        bail!("--lang changed since checkpoint; start a new job without --resume");
    }
    if ocr_lang != job.ocr_lang {
        bail!("--ocr-lang changed since checkpoint; start a new job without --resume");
    }
    if pages != job.pages.as_deref() {
        bail!("--pages changed since checkpoint; start a new job without --resume");
    }
    Ok(())
}

/// Whether an existing checkpoint can skip pdftoppm/OCR/text extraction.
pub fn extraction_checkpoint_matches(
    job: &TranslationJob,
    input: &Path,
    ocr_lang: &str,
    pages: Option<&str>,
) -> Result<bool> {
    let current_hash = hash_input_file(input)?;
    Ok(current_hash == job.input_sha256
        && ocr_lang == job.ocr_lang
        && pages == job.pages.as_deref()
        && !job.layout.pages.is_empty()
        && job.layout.pages.iter().any(|page| !page.text_blocks.is_empty()))
}

pub fn clear_translations(layout: &mut DocumentLayout) {
    for block in layout.all_text_blocks_mut() {
        block.translated_text = None;
    }
}

impl CheckpointState {
    fn from_job(job: &TranslationJob) -> Self {
        Self {
            format_version: CHECKPOINT_FORMAT_VERSION,
            input_sha256: job.input_sha256.clone(),
            lang: job.lang.clone(),
            ocr_lang: job.ocr_lang.clone(),
            pages: job.pages.clone(),
            provider: job.provider.clone(),
            stage: job.stage.clone(),
            next_batch_index: job.next_batch_index,
        }
    }

    fn into_job(self, layout: DocumentLayout) -> TranslationJob {
        TranslationJob {
            input_sha256: self.input_sha256,
            lang: self.lang,
            ocr_lang: self.ocr_lang,
            pages: self.pages,
            provider: self.provider,
            stage: self.stage,
            next_batch_index: self.next_batch_index,
            layout,
        }
    }
}

fn write_page_images(pages_dir: &Path, layout: &DocumentLayout) -> Result<()> {
    for page in &layout.pages {
        let Some(image) = page.images.first() else {
            continue;
        };
        if image.data.is_empty() {
            continue;
        }
        let path = page_image_path(pages_dir, page.page_id.0);
        fs::write(&path, &image.data)
            .with_context(|| format!("write checkpoint page image: {}", path.display()))?;
    }
    Ok(())
}

fn strip_layout_images(layout: &DocumentLayout) -> DocumentLayout {
    DocumentLayout {
        pages: layout
            .pages
            .iter()
            .map(|page| PageLayout {
                page_id: page.page_id,
                width: page.width,
                height: page.height,
                text_blocks: page.text_blocks.clone(),
                images: page
                    .images
                    .iter()
                    .map(|image| PageImage {
                        page_id: image.page_id,
                        x: image.x,
                        y: image.y,
                        width: image.width,
                        height: image.height,
                        data: Vec::new(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn rehydrate_layout_images(dir: &Path, layout: &mut DocumentLayout) -> Result<()> {
    let pages_dir = dir.join(PAGES_SUBDIR);
    for page in &mut layout.pages {
        for image in &mut page.images {
            if !image.data.is_empty() {
                continue;
            }
            let path = page_image_path(&pages_dir, page.page_id.0);
            if path.exists() {
                image.data = fs::read(&path).with_context(|| {
                    format!("read checkpoint page image: {}", path.display())
                })?;
            }
        }
    }
    Ok(())
}

fn page_image_path(pages_dir: &Path, page_id: usize) -> PathBuf {
    pages_dir.join(format!("page-{page_id:03}.png"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{PageId, TextBlock};

    #[test]
    fn split_checkpoint_stores_images_outside_layout_json() {
        let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
        let job = TranslationJob {
            input_sha256: "abc".to_string(),
            lang: "pl".to_string(),
            ocr_lang: "eng".to_string(),
            pages: Some("1".to_string()),
            provider: "dummy".to_string(),
            stage: JobStage::Translating,
            next_batch_index: 1,
            layout: DocumentLayout {
                pages: vec![PageLayout {
                    page_id: PageId(0),
                    width: 100.0,
                    height: 100.0,
                    text_blocks: vec![TextBlock {
                        block_id: 0,
                        page_id: PageId(0),
                        bbox: (0.0, 0.0, 10.0, 10.0),
                        original_text: "Hello".to_string(),
                        translated_text: None,
                    }],
                    images: vec![PageImage {
                        page_id: PageId(0),
                        x: 0.0,
                        y: 0.0,
                        width: 10.0,
                        height: 10.0,
                        data: png.clone(),
                    }],
                }],
            },
        };

        let output = tempfile::NamedTempFile::new().expect("temp output");
        save_checkpoint(&job, output.path()).expect("save split checkpoint");

        let dir = checkpoint_dir(output.path());
        let layout_json = fs::read_to_string(dir.join(LAYOUT_FILE)).expect("read layout.json");
        assert!(!layout_json.contains("\"data\": [ 137"));
        assert!(dir.join(PAGES_SUBDIR).join("page-000.png").exists());

        let loaded = load_checkpoint(output.path())
            .expect("load checkpoint")
            .expect("checkpoint exists");
        assert_eq!(loaded.layout.pages[0].images[0].data, png);
    }
}
