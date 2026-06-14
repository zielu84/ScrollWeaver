# Scrollweaver

<p align="center">
  <img src="assets/scrollweaver-big.png" alt="Scrollweaver — PDF translation with layout preserved" width="800">
</p>

**Scrollweaver** is a local CLI that translates PDF documents while keeping page layout,
graphics, and multi-column structure intact. It runs entirely in Docker — your host
only needs Docker Compose.

The `translate-pdf` binary rasterizes each page, extracts text positions (embedded text
layer or OCR), sends text to a configurable translation API in batches, and writes a
new PDF with translated text placed in the original bounding boxes.

## Highlights

- **Layout preservation** — full-page background raster keeps artwork, frames, photos,
  and column structure; translated text is drawn into detected regions with automatic
  font shrinking.
- **Smart text extraction** — uses Poppler `pdftotext -bbox` when a text layer exists;
  runs Tesseract OCR only on pages that need it.
- **Multi-column aware** — detects gutters and sidebars so text blocks are not merged
  across columns.
- **Resumable jobs** — checkpoints after extraction and after each translation batch;
  resume with `--resume` after rate limits or interruptions (exit code 2).
- **Multiple translation backends** — OpenAI, Codex, Cursor (via bundled proxy), Ollama,
  or any OpenAI-compatible HTTP API; swap providers without re-running OCR.
- **Page ranges** — translate `--pages 1-4` or the first N pages of large documents.
- **Parallel processing** — configurable OCR threads and concurrent translation batches.
- **Unicode output** — embeds DejaVu Sans for Polish and other non-ASCII scripts.
- **Progress reporting** — phase and per-page status on stderr (`progress: [...]`),
  independent of log level.
- **Optional text masking** — white rectangles over original text regions by default;
  use `--no-text-cover` to keep the raster background visible under translations.

## Requirements

- Docker and Docker Compose on the host
- An API key for your chosen translation provider (except `--provider dummy`)

## Quick start

```bash
git clone https://github.com/YOUR_USER/scrollweaver.git
cd scrollweaver

cp config/translator.example.toml config/translator.toml
cp .env.example .env
# Edit .env — set OPENAI_API_KEY and/or CURSOR_API_KEY

mkdir -p data
cp your-document.pdf data/input.pdf

make build
make translate INPUT=input.pdf OUTPUT=output.pdf LANG=pl PROVIDER=openai
```

Translated PDF: `data/output.pdf`  
Checkpoint (if created): `data/output.pdf.scrollweaver/`

## Usage

### Basic translation

```bash
make translate INPUT=input.pdf OUTPUT=output.pdf LANG=pl PROVIDER=openai
```

Direct CLI invocation:

```bash
docker compose run --rm scrollweaver-cli \
  /data/input.pdf /data/output.pdf \
  --lang pl \
  --ocr-lang eng \
  --provider openai \
  --config /config/translator.toml
```

Place input PDFs in `data/` — that directory is mounted as `/data` in the container.

### Page selection

```bash
# First 4 pages
make translate INPUT=doc.pdf OUTPUT=doc-pl-4p.pdf PAGES=4 LANG=pl PROVIDER=openai

# Inclusive range (1-based)
make translate INPUT=doc.pdf OUTPUT=doc-pl.pdf PAGES=1-4 LANG=pl PROVIDER=openai
```

### Cursor provider

Cursor dashboard keys (`crsr_…`) use a local OpenAI-compatible proxy included in this
repository:

```bash
make translate-cursor INPUT=input.pdf OUTPUT=output.pdf LANG=pl
```

This starts the `cursor-openai-api` service and runs translation with `PROVIDER=cursor`.

### OpenAI provider

```bash
make translate-live INPUT=input.pdf OUTPUT=output.pdf LANG=pl
```

Requires `OPENAI_API_KEY=sk-…` in `.env`.

### Resume after interruption

When translation hits a rate limit or quota, the process exits with code **2** and
saves progress to `data/{output}.scrollweaver/`.

```bash
make translate INPUT=input.pdf OUTPUT=output.pdf LANG=pl RESUME=1 PROVIDER=openai

# Switch provider for remaining blocks
make translate INPUT=input.pdf OUTPUT=output.pdf LANG=pl RESUME=1 PROVIDER=codex
```

If no checkpoint exists yet, `--resume` starts a full run instead of failing.

Check saved checkpoints:

```bash
make checkpoint-status
```

### Reuse OCR without re-translating

When a matching checkpoint exists (same input file, `--pages`, `--ocr-lang`), a new run
reuses extracted text automatically. Change target language to re-translate without
re-running OCR:

```bash
make translate INPUT=doc.pdf OUTPUT=doc-de.pdf PAGES=1-4 LANG=de PROVIDER=openai
```

Force full re-extraction:

```bash
make translate INPUT=doc.pdf OUTPUT=doc.pdf PAGES=1-4 FORCE=1 LANG=pl PROVIDER=openai
```

Remove checkpoint after successful completion:

```bash
make translate INPUT=doc.pdf OUTPUT=doc.pdf CLEAN_CHECKPOINT=1 LANG=pl PROVIDER=openai
```

### Offline dry run (no API key)

```bash
make translate INPUT=input.pdf OUTPUT=output-dummy.pdf LANG=pl PROVIDER=dummy
```

The dummy provider prefixes each segment with `[lang]` for pipeline testing.

## CLI reference

| Flag | Description | Default |
| --- | --- | --- |
| `--lang <CODE>` | Target language (ISO 639-1) | `pl` |
| `--ocr-lang <LANG>` | Tesseract language (`eng`, `pol`, `eng+pol`, …) | `eng` |
| `--pages <SPEC>` | `N` (first N pages) or `START-END` (1-based inclusive) | all pages |
| `--provider <NAME>` | Provider from config | `default_provider` in TOML |
| `--config <PATH>` | Translator config file | `config/translator.toml` |
| `--resume` | Continue from checkpoint | off |
| `--force` | Re-run text extraction | off |
| `--clean-checkpoint` | Delete checkpoint after success | off |
| `--partial-output` | Write partial PDF before exit 2 | off |
| `--no-text-cover` | Skip white masks over original text | off |
| `--threads <N>` | Parallel OCR threads | CPU cores |
| `--parallel-batches <N>` | Concurrent translation batches | from config |
| `--batch-size <N>` | Texts per API request | from config |

## Providers

Configure providers in `config/translator.toml` (copy from `config/translator.example.toml`).

| Name | API key env | Endpoint |
| --- | --- | --- |
| `openai` | `OPENAI_API_KEY` | `https://api.openai.com/v1` |
| `codex` | `OPENAI_API_KEY` | `https://api.openai.com/v1` |
| `cursor` | `CURSOR_API_KEY` | `http://cursor-openai-api:8080/v1` (Compose profile `cursor`) |
| `local` | `LOCAL_LLM_API_KEY` (optional) | Ollama or other local server |
| `dummy` | none | offline prefix mode |

### Translation settings (`[translation]`)

| Key | Description | Default |
| --- | --- | --- |
| `batch_size` | Text segments per API request | `150` |
| `max_parallel_batches` | Concurrent batch requests | `1` |
| `max_retries_transient` | Retries on 503 / network errors | `3` |
| `checkpoint_every_batch` | Save after each successful batch | `true` |

Raise `max_parallel_batches` only when your API quota allows parallel requests.

## How it works

```
PDF input
  → rasterize pages (pdftoppm)
  → extract text boxes (pdftotext -bbox and/or Tesseract hOCR)
  → batch translate via HTTP API
  → render new PDF (page image + optional text masks + translated text)
```

Each output page is a new PDF page with the source page as a background image.
Original text in the raster is covered with white rectangles before translated lines
are drawn (unless `--no-text-cover` is set). This approach works for scanned PDFs,
complex layouts, and documents where direct PDF text editing is unreliable.

## Make targets

| Target | Description |
| --- | --- |
| `make build` | Build the `scrollweaver-cli` Docker image |
| `make translate` | Run translation (see variables below) |
| `make translate-live` | Translate with OpenAI provider |
| `make translate-cursor` | Start Cursor proxy and translate |
| `make checkpoint-status` | List checkpoints in `data/` |
| `make shell` | Open a shell in the dev container |

Common variables: `INPUT`, `OUTPUT`, `LANG`, `OCR_LANG`, `PAGES`, `PROVIDER`,
`RESUME=1`, `FORCE=1`, `BATCH_SIZE`, `PARALLEL_BATCHES`, `CLEAN_CHECKPOINT=1`.

## Project layout

```
scrollweaver/
├── src/                    # Rust source (translate-pdf CLI)
├── config/                 # translator.example.toml
├── docker/                 # cursor-openai-api proxy image
├── data/                   # mount point for PDFs (gitignored)
├── Dockerfile
├── docker-compose.yml
├── Makefile
└── Cargo.toml
```

## License

Licensed under the [GNU General Public License v3.0 or later](LICENSE) (GPL-3.0-or-later).
