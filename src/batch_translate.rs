use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use log::{info, warn};
use rayon::prelude::*;

use crate::checkpoint::{save_checkpoint, JobStage, TranslationJob};
use crate::config::TranslationSettings;
use crate::layout::{render_translated_pdf_with_progress, RenderOptions};
use crate::model::DocumentLayout;
use crate::progress::{format_page_set, Progress};
use crate::translator::TranslatorError;

#[derive(Debug, Clone, Copy)]
pub struct ExitStatus {
    code: i32,
}

impl ExitStatus {
    pub fn new(code: i32) -> Self {
        Self { code }
    }

    pub fn code(self) -> i32 {
        self.code
    }
}

impl std::fmt::Display for ExitStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit status {}", self.code)
    }
}

impl std::error::Error for ExitStatus {}

type BlockIndex = (usize, usize);

pub fn translate_pending_batches(
    job: &mut TranslationJob,
    translator: &dyn crate::translator::Translator,
    settings: &TranslationSettings,
    output: &Path,
    partial_output: bool,
    render_options: RenderOptions,
    progress: Option<&Progress>,
) -> Result<()> {
    let batch_size = settings.batch_size.max(1);
    let max_parallel = settings.max_parallel_batches.max(1);
    let batches = batch_indices(&job.layout, batch_size);
    let block_total = count_translatable_blocks(&job.layout);
    let batch_total = batches.len();

    if job.next_batch_index >= batches.len() {
        job.stage = JobStage::Rendering;
        save_checkpoint(job, output)?;
        return Ok(());
    }

    if let Some(progress) = progress {
        progress.phase(
            crate::progress::Phase::Translate,
            format!(
                "starting — {batch_total} batches · {block_total} blocks · from batch {}",
                job.next_batch_index + 1
            ),
        );
    }

    if max_parallel > 1 {
        info!("translating with up to {max_parallel} parallel batches");
    }

    let target_lang = job.lang.clone();
    let max_retries = settings.max_retries_transient;
    let mut idx = job.next_batch_index;

    while idx < batches.len() {
        while idx < batches.len() {
            let texts = collect_original_texts(&job.layout, &batches[idx]);
            if texts.is_empty() {
                job.next_batch_index = idx + 1;
                idx += 1;
            } else {
                break;
            }
        }
        if idx >= batches.len() {
            break;
        }

        let window_end = (idx + max_parallel).min(batches.len());
        let mut works = Vec::new();
        for batch_idx in idx..window_end {
            let texts = collect_original_texts(&job.layout, &batches[batch_idx]);
            if !texts.is_empty() {
                works.push((batch_idx, texts));
            }
        }

        if works.is_empty() {
            idx = window_end;
            continue;
        }

        let mut results: Vec<(usize, Result<Vec<String>>)> = if max_parallel == 1 {
            works
                .into_iter()
                .map(|(batch_idx, texts)| {
                    (
                        batch_idx,
                        translate_batch_with_retries(
                            translator,
                            &texts,
                            &target_lang,
                            max_retries,
                        ),
                    )
                })
                .collect()
        } else {
            works
                .par_iter()
                .map(|(batch_idx, texts)| {
                    (
                        *batch_idx,
                        translate_batch_with_retries(
                            translator,
                            texts,
                            &target_lang,
                            max_retries,
                        ),
                    )
                })
                .collect()
        };

        results.sort_by_key(|(batch_idx, _)| *batch_idx);

        for (batch_idx, result) in results {
            match result {
                Ok(translated) => {
                    apply_translations(&mut job.layout, &batches[batch_idx], translated);
                    job.next_batch_index = batch_idx + 1;
                    job.stage = JobStage::Translating;
                    if let Some(progress) = progress {
                        let blocks_done = count_translated_blocks(&job.layout);
                        let pages = format_page_set(
                            &batches[batch_idx]
                                .iter()
                                .map(|(page_idx, _)| *page_idx)
                                .collect::<Vec<_>>(),
                        );
                        progress.translate_batch(
                            batch_idx + 1,
                            batch_total,
                            blocks_done,
                            block_total,
                            &pages,
                        );
                    }
                    if settings.checkpoint_every_batch {
                        save_checkpoint(job, output)?;
                    }
                }
                Err(err) if is_rate_limited(&err) || is_stop_after_retries(&err) => {
                    return stop_translation_on_limit(
                        job,
                        output,
                        partial_output,
                        render_options,
                        err,
                    );
                }
                Err(err) => return Err(err),
            }
        }

        idx = window_end;
    }

    job.stage = JobStage::Rendering;
    save_checkpoint(job, output)?;
    if let Some(progress) = progress {
        progress.phase(crate::progress::Phase::Translate, "done");
    }
    Ok(())
}

fn count_translatable_blocks(layout: &DocumentLayout) -> usize {
    layout.all_text_blocks().count()
}

fn count_translated_blocks(layout: &DocumentLayout) -> usize {
    layout
        .all_text_blocks()
        .filter(|block| block.translated_text.is_some())
        .count()
}

fn stop_translation_on_limit(
    job: &mut TranslationJob,
    output: &Path,
    partial_output: bool,
    render_options: RenderOptions,
    err: anyhow::Error,
) -> Result<()> {
    save_checkpoint(job, output)?;
    if partial_output {
        warn!("writing partial output PDF before stop");
        render_translated_pdf_with_progress(&job.layout, output, render_options, None)?;
    }
    if is_rate_limited(&err) {
        if let Some(delay) = err
            .downcast_ref::<TranslatorError>()
            .and_then(|e| e.retry_after())
        {
            warn!(
                "Translation rate limited. Re-run with --resume when quota resets (Retry-After: {}s).",
                delay.as_secs()
            );
        } else {
            warn!("Translation rate limited. Re-run with --resume when quota resets.");
        }
    } else {
        warn!("Translation failed after retries. Re-run with --resume.");
    }
    Err(ExitStatus::new(2).into())
}

fn batch_indices(layout: &DocumentLayout, batch_size: usize) -> Vec<Vec<BlockIndex>> {
    let mut indices = Vec::new();
    for (page_idx, page) in layout.pages.iter().enumerate() {
        for block_idx in 0..page.text_blocks.len() {
            indices.push((page_idx, block_idx));
        }
    }

    indices
        .chunks(batch_size)
        .map(|chunk| chunk.to_vec())
        .collect()
}

pub(crate) fn collect_original_texts(layout: &DocumentLayout, batch: &[BlockIndex]) -> Vec<String> {
    batch
        .iter()
        .filter_map(|(page_idx, block_idx)| {
            let block = layout.pages.get(*page_idx)?.text_blocks.get(*block_idx)?;
            if block.translated_text.is_some() {
                return None;
            }
            Some(block.original_text.clone())
        })
        .collect()
}

fn apply_translations(
    layout: &mut DocumentLayout,
    batch: &[BlockIndex],
    translated: Vec<String>,
) {
    let pending: Vec<BlockIndex> = batch
        .iter()
        .copied()
        .filter(|(page_idx, block_idx)| {
            layout.pages[*page_idx].text_blocks[*block_idx]
                .translated_text
                .is_none()
        })
        .collect();

    for ((page_idx, block_idx), text) in pending.into_iter().zip(translated) {
        layout.pages[page_idx].text_blocks[block_idx].translated_text = Some(text);
    }
}

fn translate_batch_with_retries(
    translator: &dyn crate::translator::Translator,
    texts: &[String],
    target_lang: &str,
    max_retries_transient: u32,
) -> Result<Vec<String>> {
    let mut attempt = 0_u32;
    loop {
        match translator.translate_batch(texts, target_lang) {
            Ok(translated) => return Ok(translated),
            Err(err) if is_rate_limited(&err) => return Err(err),
            Err(err) if is_count_mismatch(&err) && texts.len() > 1 => {
                let mid = texts.len() / 2;
                warn!(
                    "translation count mismatch for batch of {}, splitting into {} + {}",
                    texts.len(),
                    mid,
                    texts.len() - mid
                );
                let mut left = translate_batch_with_retries(
                    translator,
                    &texts[..mid],
                    target_lang,
                    max_retries_transient,
                )?;
                let right = translate_batch_with_retries(
                    translator,
                    &texts[mid..],
                    target_lang,
                    max_retries_transient,
                )?;
                left.extend(right);
                return Ok(left);
            }
            Err(err) if is_transient(&err) && attempt < max_retries_transient => {
                attempt += 1;
                if let Some(delay) =
                    retry_delay(err.downcast_ref::<TranslatorError>().and_then(|e| e.retry_after()))
                {
                    warn!(
                        "transient translation error (attempt {}/{}), sleeping {}s: {err:#}",
                        attempt,
                        max_retries_transient,
                        delay.as_secs()
                    );
                    std::thread::sleep(delay);
                } else {
                    warn!(
                        "transient translation error (attempt {}/{}): {err:#}",
                        attempt, max_retries_transient
                    );
                }
            }
            Err(err) if is_transient(&err) => {
                return Err(TranslatorError::Transient {
                    message: format!("failed after {max_retries_transient} retries: {err:#}"),
                    retry_after: None,
                }
                .into());
            }
            Err(err) => return Err(err),
        }
    }
}

fn is_count_mismatch(err: &anyhow::Error) -> bool {
    err.to_string().contains("translation count mismatch")
}

fn is_transient(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<TranslatorError>(),
        Some(TranslatorError::Transient { .. })
    )
}

fn is_stop_after_retries(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<TranslatorError>(),
        Some(TranslatorError::Transient { message, .. }) if message.starts_with("failed after ")
    )
}

fn retry_delay(retry_after: Option<Duration>) -> Option<Duration> {
    retry_after.map(|delay| delay.min(Duration::from_secs(60)))
}

fn is_rate_limited(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<TranslatorError>(),
        Some(TranslatorError::RateLimited { .. } | TranslatorError::QuotaExhausted)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint::TranslationJob;
    use crate::model::{PageId, PageLayout, TextBlock};

    #[test]
    fn batch_indices_skip_already_translated_on_resume() {
        let layout = DocumentLayout {
            pages: vec![PageLayout {
                page_id: PageId(0),
                width: 100.0,
                height: 100.0,
                text_blocks: vec![
                    TextBlock {
                        block_id: 0,
                        page_id: PageId(0),
                        bbox: (0.0, 0.0, 10.0, 10.0),
                        original_text: "done".to_string(),
                        translated_text: Some("[pl] done".to_string()),
                    },
                    TextBlock {
                        block_id: 1,
                        page_id: PageId(0),
                        bbox: (0.0, 0.0, 10.0, 10.0),
                        original_text: "todo".to_string(),
                        translated_text: None,
                    },
                ],
                images: Vec::new(),
            }],
        };

        let texts = collect_original_texts(&layout, &[(0, 0), (0, 1)]);
        assert_eq!(texts, vec!["todo".to_string()]);
    }

    #[test]
    fn translate_batch_with_retries_stops_after_transient_limit() {
        struct AlwaysTransient;

        impl crate::translator::Translator for AlwaysTransient {
            fn translate_batch(
                &self,
                _texts: &[String],
                _target_lang: &str,
            ) -> Result<Vec<String>> {
                Err(TranslatorError::Transient {
                    message: "503".to_string(),
                    retry_after: None,
                }
                .into())
            }
        }

        let err = translate_batch_with_retries(&AlwaysTransient, &["x".to_string()], "pl", 2)
            .expect_err("should fail after retries");
        assert!(err.to_string().contains("failed after 2 retries"));
    }

    #[test]
    fn translate_batch_with_retries_splits_on_count_mismatch() {
        use crate::translator::DummyTranslator;

        struct ShortBatch;

        impl crate::translator::Translator for ShortBatch {
            fn translate_batch(
                &self,
                texts: &[String],
                target_lang: &str,
            ) -> Result<Vec<String>> {
                if texts.len() > 1 {
                    return Err(TranslatorError::Transient {
                        message: format!(
                            "translation count mismatch: expected {}, got {}",
                            texts.len(),
                            texts.len().saturating_sub(1)
                        ),
                        retry_after: None,
                    }
                    .into());
                }
                DummyTranslator::new("[{lang}]".to_string()).translate_batch(texts, target_lang)
            }
        }

        let texts: Vec<String> = (0..4).map(|idx| format!("block-{idx}")).collect();
        let translated =
            translate_batch_with_retries(&ShortBatch, &texts, "pl", 0).expect("split translate");
        assert_eq!(translated.len(), 4);
        assert_eq!(translated[0], "[pl] block-0");
    }

    #[test]
    fn resume_skips_already_translated_blocks() {
        let layout = DocumentLayout {
            pages: vec![PageLayout {
                page_id: PageId(0),
                width: 595.0,
                height: 842.0,
                text_blocks: vec![
                    TextBlock {
                        block_id: 0,
                        page_id: PageId(0),
                        bbox: (0.0, 0.0, 10.0, 10.0),
                        original_text: "Playtest Kit v1.0".to_string(),
                        translated_text: Some("[pl] Playtest Kit v1.0".to_string()),
                    },
                    TextBlock {
                        block_id: 1,
                        page_id: PageId(0),
                        bbox: (0.0, 0.0, 10.0, 10.0),
                        original_text: "2d20 Quick Start".to_string(),
                        translated_text: None,
                    },
                ],
                images: Vec::new(),
            }],
        };

        let pending = collect_original_texts(&layout, &[(0, 0), (0, 1)]);
        assert_eq!(pending, vec!["2d20 Quick Start".to_string()]);
    }

    #[test]
    fn parallel_batches_translate_all_blocks_in_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        use crate::config::TranslationSettings;
        use crate::translator::DummyTranslator;

        struct TrackingTranslator {
            in_flight: Arc<AtomicUsize>,
            peak_in_flight: Arc<AtomicUsize>,
            inner: DummyTranslator,
        }

        impl crate::translator::Translator for TrackingTranslator {
            fn translate_batch(
                &self,
                texts: &[String],
                target_lang: &str,
            ) -> Result<Vec<String>> {
                let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak_in_flight.fetch_max(current, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                let result = self.inner.translate_batch(texts, target_lang);
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                result
            }
        }

        let blocks: Vec<TextBlock> = (0..6)
            .map(|idx| TextBlock {
                block_id: idx,
                page_id: PageId(0),
                bbox: (0.0, 0.0, 10.0, 10.0),
                original_text: format!("block-{idx}"),
                translated_text: None,
            })
            .collect();

        let mut job = TranslationJob {
            input_sha256: "test".to_string(),
            lang: "pl".to_string(),
            ocr_lang: "eng".to_string(),
            pages: None,
            provider: "dummy".to_string(),
            stage: JobStage::OcrDone,
            next_batch_index: 0,
            layout: DocumentLayout {
                pages: vec![PageLayout {
                    page_id: PageId(0),
                    width: 100.0,
                    height: 100.0,
                    text_blocks: blocks,
                    images: Vec::new(),
                }],
            },
        };

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));
        let translator = TrackingTranslator {
            in_flight: Arc::clone(&in_flight),
            peak_in_flight: Arc::clone(&peak_in_flight),
            inner: DummyTranslator::new("[{lang}]".to_string()),
        };

        let settings = TranslationSettings {
            batch_size: 1,
            max_retries_transient: 0,
            checkpoint_every_batch: false,
            max_parallel_batches: 3,
        };

        let output = tempfile::NamedTempFile::new().expect("temp output");
        translate_pending_batches(
            &mut job,
            &translator,
            &settings,
            output.path(),
            false,
            RenderOptions::default(),
            None,
        )
        .expect("translate in parallel");

        assert_eq!(job.stage, JobStage::Rendering);
        assert!(job.layout.pages[0]
            .text_blocks
            .iter()
            .all(|block| block.translated_text.is_some()));
        assert_eq!(
            job.layout.pages[0].text_blocks[0]
                .translated_text
                .as_deref(),
            Some("[pl] block-0")
        );
        assert!(peak_in_flight.load(Ordering::SeqCst) >= 2);
    }
}
