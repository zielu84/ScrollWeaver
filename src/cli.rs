use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::Parser;
use log::{info, warn};

use crate::batch_translate::translate_pending_batches;
use crate::bbox_text::{
    extract_text_blocks_from_pdftotext, pages_with_pdftotext_blocks,
};
use crate::checkpoint::{
    checkpoint_dir, clear_translations, extraction_checkpoint_matches, hash_input_file,
    load_checkpoint, remove_checkpoint, save_checkpoint, validate_resume, JobStage,
    TranslationJob,
};
use crate::config::{load_translator_config, TranslatorConfig};
use crate::hocr::{apply_text_blocks, extract_text_blocks_from_hocr};
use crate::layout::{render_translated_pdf_with_progress, RenderOptions};
use crate::model::{DocumentLayout, PageRange};
use crate::ocr::run_ocr_on_document_with_progress;
use crate::pdf_loader::{load_pdf_with_progress, pdf_page_count};
use crate::progress::{Phase, Progress};
use crate::translator::build_translator;

pub use crate::batch_translate::ExitStatus;

#[derive(Parser, Debug)]
#[command(
    name = "translate-pdf",
    about = "Translate PDF files locally while preserving layout"
)]
pub struct Args {
    /// Input PDF path
    pub input: PathBuf,

    /// Output PDF path
    pub output: PathBuf,

    /// Target language code (ISO 639-1)
    #[arg(long, default_value = "pl")]
    pub lang: String,

    /// Tesseract OCR language (e.g. eng, pol, eng+pol)
    #[arg(long, default_value = "eng")]
    pub ocr_lang: String,

    /// LLM provider name from translator config
    #[arg(long)]
    pub provider: Option<String>,

    /// Path to translator TOML config
    #[arg(long, default_value = "config/translator.toml")]
    pub config: PathBuf,

    /// Resume from checkpoint after rate limit or interrupt
    #[arg(long)]
    pub resume: bool,

    /// Parallel OCR thread count (default: CPU cores)
    #[arg(long)]
    pub threads: Option<usize>,

    /// Write partial PDF on rate limit / retry exhaustion (still exits 2)
    #[arg(long)]
    pub partial_output: bool,

    /// Page selection: N (first N pages) or START-END (1-based inclusive, e.g. 1-4)
    #[arg(long, value_name = "PAGES")]
    pub pages: Option<String>,

    /// Re-run text extraction even when a matching OCR checkpoint exists
    #[arg(long)]
    pub force: bool,

    /// Remove checkpoint directory after successful completion
    #[arg(long)]
    pub clean_checkpoint: bool,

    /// Override translation.max_parallel_batches from config
    #[arg(long, value_name = "N")]
    pub parallel_batches: Option<usize>,

    /// Override translation.batch_size from config
    #[arg(long, value_name = "N")]
    pub batch_size: Option<usize>,

    /// Do not paint white rectangles over original text before drawing translation
    #[arg(long)]
    pub no_text_cover: bool,
}

pub fn run() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args = Args::parse();

    if !args.input.exists() {
        bail!("input file not found: {}", args.input.display());
    }

    let translator_config = load_translator_config(&args.config)
        .with_context(|| format!("failed to load config: {}", args.config.display()))?;

    let provider = args
        .provider
        .as_deref()
        .unwrap_or(translator_config.default_provider.as_str());

    info!(
        "translate-pdf {} -> {} (lang={}, ocr_lang={}, pages={}, provider={}, resume={}, partial_output={}, force={}, clean_checkpoint={}, parallel_batches={}, batch_size={})",
        args.input.display(),
        args.output.display(),
        args.lang,
        args.ocr_lang,
        args.pages.as_deref().unwrap_or("all"),
        provider,
        args.resume,
        args.partial_output,
        args.force,
        args.clean_checkpoint,
        args.parallel_batches.unwrap_or(translator_config.translation.max_parallel_batches),
        args.batch_size.unwrap_or(translator_config.translation.batch_size)
    );

    if let Some(threads) = args.threads {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global()
            .context("init rayon thread pool")?;
    }

    run_pipeline(&args, &translator_config, provider)
}

fn render_options(args: &Args) -> RenderOptions {
    RenderOptions {
        cover_text: !args.no_text_cover,
    }
}

fn run_pipeline(args: &Args, config: &TranslatorConfig, provider: &str) -> Result<()> {
    let mut job = if args.resume {
        match load_checkpoint(&args.output)? {
            Some(mut job) => {
                validate_resume(
                    &job,
                    &args.input,
                    &args.lang,
                    &args.ocr_lang,
                    args.pages.as_deref(),
                )?;
                if let Some(new_provider) = &args.provider {
                    job.provider = new_provider.clone();
                }
                job
            }
            None => {
                let checkpoint_path = checkpoint_dir(&args.output);
                warn!(
                    "--resume: no checkpoint at {} — starting full pipeline",
                    checkpoint_path.display()
                );
                let progress = Progress;
                progress.phase(
                    Phase::Load,
                    format!(
                        "no checkpoint at {} — extracting (omit --resume on first run)",
                        checkpoint_path.display()
                    ),
                );
                start_job(args, provider)?
            }
        }
    } else {
        start_job(args, provider)?
    };

    if job.stage == JobStage::Done {
        info!("job already complete");
        return Ok(());
    }

    if matches!(job.stage, JobStage::OcrDone | JobStage::Translating) {
        translate_batches(
            &mut job,
            config,
            &args.output,
            args.partial_output,
            args.parallel_batches,
            args.batch_size,
            render_options(args),
        )?;
    }

    if job.stage == JobStage::Rendering || all_blocks_translated(&job.layout) {
        let progress = Progress;
        info!("rendering output PDF");
        render_translated_pdf_with_progress(
            &job.layout,
            &args.output,
            render_options(args),
            Some(&progress),
        )?;
        job.stage = JobStage::Done;
        save_checkpoint(&job, &args.output)?;
        info!("wrote {}", args.output.display());
        if args.clean_checkpoint {
            remove_checkpoint(&args.output)?;
            info!("removed checkpoint for {}", args.output.display());
        }
    }

    Ok(())
}

fn start_job(args: &Args, provider: &str) -> Result<TranslationJob> {
    if !args.force {
        if let Some(mut cached) = load_checkpoint(&args.output)? {
            if extraction_checkpoint_matches(
                &cached,
                &args.input,
                &args.ocr_lang,
                args.pages.as_deref(),
            )? {
                if cached.stage == JobStage::Done && cached.lang == args.lang {
                    info!(
                        "job already complete ({} pages; use --force to re-run)",
                        cached.layout.pages.len()
                    );
                    return Ok(cached);
                }

                info!("reusing OCR checkpoint (use --force to re-extract text)");
                if cached.lang != args.lang {
                    info!(
                        "target language changed ({} -> {}); reusing extracted text blocks",
                        cached.lang, args.lang
                    );
                    clear_translations(&mut cached.layout);
                    cached.lang = args.lang.clone();
                    cached.next_batch_index = 0;
                    cached.stage = JobStage::OcrDone;
                }
                cached.provider = provider.to_string();
                return Ok(cached);
            }
        }
    }

    extract_and_checkpoint(args, provider)
}

fn resolve_page_range(pages: Option<&str>, document_page_count: usize) -> Result<PageRange> {
    match pages {
        Some(spec) => PageRange::parse(spec)?.clamp_to_document(document_page_count),
        None => Ok(PageRange {
            first: 1,
            last: document_page_count,
        }),
    }
}

fn extract_and_checkpoint(args: &Args, provider: &str) -> Result<TranslationJob> {
    let progress = Progress;
    let total_pages = pdf_page_count(&args.input)?;
    let page_range = resolve_page_range(args.pages.as_deref(), total_pages)?;
    progress.phase(
        Phase::Load,
        format!("pages {page_range} of {total_pages}"),
    );
    let mut layout = load_pdf_with_progress(&args.input, page_range, Some(&progress))?;
    info!(
        "loaded {} pages (source pages {} of {})",
        layout.pages.len(),
        page_range,
        total_pages
    );

    progress.phase(Phase::ExtractPdftotext, "extracting text layer…");
    let pdftotext_blocks = match extract_text_blocks_from_pdftotext(
        &args.input,
        &layout,
        page_range,
    ) {
        Ok(blocks) => {
            let pages = pages_with_pdftotext_blocks(&blocks);
            progress.phase(
                Phase::ExtractPdftotext,
                format!("done — {} blocks on {} pages", blocks.len(), pages.len()),
            );
            info!(
                "pdftotext extracted {} text blocks on {} pages",
                blocks.len(),
                pages.len()
            );
            blocks
        }
        Err(err) => {
            progress.phase(
                Phase::ExtractPdftotext,
                format!("failed ({err:#}); falling back to OCR"),
            );
            warn!("pdftotext -bbox failed ({err:#}); OCR will run on all pages");
            Vec::new()
        }
    };
    let skip_ocr_pages = pages_with_pdftotext_blocks(&pdftotext_blocks);
    apply_text_blocks(&mut layout, pdftotext_blocks);

    let hocr_pages =
        run_ocr_on_document_with_progress(&layout, &args.ocr_lang, &skip_ocr_pages, Some(&progress))?;
    let ocr_blocks = extract_text_blocks_from_hocr(&hocr_pages)?;
    apply_text_blocks(&mut layout, ocr_blocks);
    let block_total: usize = layout.pages.iter().map(|p| p.text_blocks.len()).sum();
    progress.phase(
        Phase::ExtractOcr,
        format!("extraction complete — {block_total} text blocks total"),
    );
    info!("extracted {block_total} text blocks total");

    let job = TranslationJob {
        input_sha256: hash_input_file(&args.input)?,
        lang: args.lang.clone(),
        ocr_lang: args.ocr_lang.clone(),
        pages: args.pages.clone(),
        provider: provider.to_string(),
        stage: JobStage::OcrDone,
        next_batch_index: 0,
        layout,
    };
    save_checkpoint(&job, &args.output)?;
    Ok(job)
}

fn translate_batches(
    job: &mut TranslationJob,
    config: &TranslatorConfig,
    output: &Path,
    partial_output: bool,
    parallel_batches: Option<usize>,
    batch_size: Option<usize>,
    render_options: RenderOptions,
) -> Result<()> {
    let translator = build_translator(&job.provider, config)?;
    let settings = config
        .translation
        .clone()
        .with_cli_overrides(parallel_batches, batch_size);
    let progress = Progress;
    translate_pending_batches(
        job,
        translator.as_ref(),
        &settings,
        output,
        partial_output,
        render_options,
        Some(&progress),
    )
}

fn all_blocks_translated(layout: &DocumentLayout) -> bool {
    layout
        .all_text_blocks()
        .all(|block| block.translated_text.is_some())
}
