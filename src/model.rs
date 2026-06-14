use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRange {
    /// First page, 1-based inclusive (PDF / Poppler convention).
    pub first: usize,
    /// Last page, 1-based inclusive.
    pub last: usize,
}

impl PageRange {
    /// Parse `N` (first N pages) or `START-END` (1-based inclusive range).
    pub fn parse(spec: &str) -> Result<Self> {
        let spec = spec.trim();
        if spec.is_empty() {
            bail!("empty --pages value");
        }

        if let Some((start, end)) = spec.split_once('-') {
            let first: usize = start
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid start page in --pages: {spec}"))?;
            let end = end.trim();
            if end.is_empty() {
                bail!("--pages range missing end page (use N for first N pages)");
            }
            let last: usize = end
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid end page in --pages: {spec}"))?;
            return Ok(Self { first, last });
        }

        let count: usize = spec
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid --pages value: {spec}"))?;
        if count == 0 {
            bail!("--pages count must be at least 1");
        }
        Ok(Self { first: 1, last: count })
    }

    pub fn clamp_to_document(self, page_count: usize) -> Result<Self> {
        if page_count == 0 {
            bail!("PDF has no pages");
        }
        if self.first == 0 || self.last == 0 {
            bail!("page numbers in --pages are 1-based");
        }
        if self.first > self.last {
            bail!(
                "invalid --pages range {}-{}: start page is after end page",
                self.first,
                self.last
            );
        }
        if self.first > page_count {
            bail!(
                "--pages starts at page {} but PDF has only {page_count} pages",
                self.first
            );
        }
        Ok(Self {
            first: self.first,
            last: self.last.min(page_count),
        })
    }

    pub fn len(self) -> usize {
        self.last - self.first + 1
    }

    pub fn source_indices(self) -> impl Iterator<Item = usize> {
        (self.first - 1)..self.last
    }
}

impl std::fmt::Display for PageRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.first, self.last)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PageId(pub usize);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextBlock {
    pub block_id: u64,
    pub page_id: PageId,
    pub bbox: (f32, f32, f32, f32),
    pub original_text: String,
    pub translated_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageImage {
    pub page_id: PageId,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageLayout {
    pub page_id: PageId,
    pub width: f32,
    pub height: f32,
    pub text_blocks: Vec<TextBlock>,
    pub images: Vec<PageImage>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocumentLayout {
    pub pages: Vec<PageLayout>,
}

impl DocumentLayout {
    pub fn all_text_blocks(&self) -> impl Iterator<Item = &TextBlock> {
        self.pages.iter().flat_map(|page| page.text_blocks.iter())
    }

    pub fn all_text_blocks_mut(&mut self) -> impl Iterator<Item = &mut TextBlock> {
        self.pages
            .iter_mut()
            .flat_map(|page| page.text_blocks.iter_mut())
    }
}
