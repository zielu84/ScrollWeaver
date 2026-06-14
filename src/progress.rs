//! Human-readable progress on stderr (always visible, independent of `RUST_LOG`).

use std::io::{self, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Load,
    ExtractPdftotext,
    ExtractOcr,
    Translate,
    Render,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Phase::Load => "load",
            Phase::ExtractPdftotext => "extract/pdftotext",
            Phase::ExtractOcr => "extract/ocr",
            Phase::Translate => "translate",
            Phase::Render => "render",
        }
    }
}

#[derive(Debug, Default)]
pub struct Progress;

impl Progress {
    pub fn phase(&self, phase: Phase, message: impl AsRef<str>) {
        let _ = writeln!(
            io::stderr(),
            "progress: [{}] {}",
            phase.label(),
            message.as_ref()
        );
    }

    pub fn page(&self, phase: Phase, current: usize, total: usize, detail: impl AsRef<str>) {
        let detail = detail.as_ref();
        if detail.is_empty() {
            self.phase(phase, format!("page {current}/{total}"));
        } else {
            self.phase(phase, format!("page {current}/{total} — {detail}"));
        }
    }

    pub fn translate_batch(
        &self,
        batch: usize,
        batch_total: usize,
        blocks_done: usize,
        block_total: usize,
        pages: &str,
    ) {
        self.phase(
            Phase::Translate,
            format!(
                "batch {batch}/{batch_total} · blocks {blocks_done}/{block_total} · pages {pages}"
            ),
        );
    }
}

pub fn format_page_set(page_indices: &[usize]) -> String {
    if page_indices.is_empty() {
        return "—".to_string();
    }

    let mut pages: Vec<usize> = page_indices
        .iter()
        .map(|idx| idx + 1)
        .collect::<Vec<_>>();
    pages.sort_unstable();
    pages.dedup();

    let mut ranges = Vec::new();
    let mut start = pages[0];
    let mut prev = pages[0];

    for &page in &pages[1..] {
        if page == prev + 1 {
            prev = page;
            continue;
        }
        push_page_range(&mut ranges, start, prev);
        start = page;
        prev = page;
    }
    push_page_range(&mut ranges, start, prev);
    ranges.join(", ")
}

fn push_page_range(out: &mut Vec<String>, start: usize, end: usize) {
    if start == end {
        out.push(start.to_string());
    } else {
        out.push(format!("{start}-{end}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_page_ranges() {
        assert_eq!(format_page_set(&[]), "—");
        assert_eq!(format_page_set(&[0]), "1");
        assert_eq!(format_page_set(&[0, 1, 2, 4]), "1-3, 5");
    }
}
