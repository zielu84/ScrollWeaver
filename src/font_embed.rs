use std::collections::BTreeMap;
use std::fs;
use std::hash::Hash;
use std::path::Path;

use anyhow::{Context, Result};
use log::warn;
use pdf_writer::types::{CidFontType, FontFlags, SystemInfo, UnicodeCmap};
use pdf_writer::{Filter, Finish, Name, Pdf, Rect, Ref, Str};
use siphasher::sip128::{Hasher128, SipHasher13};
use subsetter::{subset, GlyphRemapper};
use ttf_parser::{Face, GlyphId};

const SYSTEM_INFO: SystemInfo = SystemInfo {
    registry: Str(b"Adobe"),
    ordering: Str(b"Identity"),
    supplement: 0,
};

const CMAP_NAME: Name = Name(b"Custom");
const FONT_RESOURCE_NAME: Name = Name(b"F1");

const DEJAVU_PATHS: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
];

pub struct EmbeddedFont {
    pub resource_name: Name<'static>,
    type0_ref: Option<Ref>,
    cid_ref: Option<Ref>,
    descriptor_ref: Option<Ref>,
    cmap_ref: Option<Ref>,
    data_ref: Option<Ref>,
    font_data: &'static [u8],
    face: Face<'static>,
    glyph_set: BTreeMap<u16, String>,
    remapper: GlyphRemapper,
    postscript_name: String,
    subset_tag: String,
}

impl EmbeddedFont {
    pub fn type0_ref(&self) -> Ref {
        self.type0_ref
            .expect("embedded font refs were not allocated before writing")
    }

    pub fn try_load_dejavu_sans() -> Option<Self> {
        let path = DEJAVU_PATHS
            .iter()
            .map(Path::new)
            .find(|path| path.is_file())?;
        match Self::from_ttf_path(path) {
            Ok(font) => Some(font),
            Err(err) => {
                warn!("failed to load DejaVu Sans from {}: {err:#}", path.display());
                None
            }
        }
    }

    fn from_ttf_path(path: &Path) -> Result<Self> {
        let bytes = fs::read(path)
            .with_context(|| format!("read font file: {}", path.display()))?;
        let font_data: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        let face = Face::parse(font_data, 0).context("parse TrueType font")?;
        let postscript_name = face
            .names()
            .into_iter()
            .find(|name| name.name_id == ttf_parser::name_id::POST_SCRIPT_NAME)
            .and_then(|name| name.to_string())
            .unwrap_or_else(|| "DejaVuSans".to_string());

        Ok(Self {
            resource_name: FONT_RESOURCE_NAME,
            type0_ref: None,
            cid_ref: None,
            descriptor_ref: None,
            cmap_ref: None,
            data_ref: None,
            font_data,
            face,
            glyph_set: BTreeMap::new(),
            remapper: GlyphRemapper::new(),
            postscript_name,
            subset_tag: String::new(),
        })
    }

    fn cid_ref(&self) -> Ref {
        self.cid_ref
            .expect("embedded font refs were not allocated before writing")
    }

    fn descriptor_ref(&self) -> Ref {
        self.descriptor_ref
            .expect("embedded font refs were not allocated before writing")
    }

    fn cmap_ref(&self) -> Ref {
        self.cmap_ref
            .expect("embedded font refs were not allocated before writing")
    }

    fn data_ref(&self) -> Ref {
        self.data_ref
            .expect("embedded font refs were not allocated before writing")
    }
}

impl EmbeddedFont {
    pub fn register_text(&mut self, text: &str) {
        for ch in text.chars() {
            let Some(glyph) = self.face.glyph_index(ch) else {
                continue;
            };
            self.glyph_set
                .entry(glyph.0)
                .or_insert_with(|| ch.to_string());
        }
    }

    pub fn allocate_refs(&mut self, alloc: &mut dyn FnMut() -> Ref) {
        self.type0_ref = Some(alloc());
        self.cid_ref = Some(alloc());
        self.descriptor_ref = Some(alloc());
        self.cmap_ref = Some(alloc());
        self.data_ref = Some(alloc());
        self.subset_tag = subset_tag(&self.glyph_set);
    }

    pub fn write_into_pdf(&mut self, pdf: &mut Pdf) -> Result<()> {
        if self.glyph_set.is_empty() {
            anyhow::bail!("embedded font has no glyphs");
        }

        let type0_ref = self.type0_ref();
        let cid_ref = self.cid_ref();
        let descriptor_ref = self.descriptor_ref();
        let cmap_ref = self.cmap_ref();
        let data_ref = self.data_ref();

        self.remapper = GlyphRemapper::new();
        for glyph in self.glyph_set.keys().copied() {
            self.remapper.remap(glyph);
        }

        let base_font = format!("{}+{}", self.subset_tag, self.postscript_name);
        let base_font_name = Name(base_font.as_bytes());

        pdf.type0_font(type0_ref)
            .base_font(base_font_name)
            .encoding_predefined(Name(b"Identity-H"))
            .descendant_font(cid_ref)
            .to_unicode(cmap_ref);

        let mut cid = pdf.cid_font(cid_ref);
        cid.subtype(CidFontType::Type2);
        cid.base_font(base_font_name);
        cid.system_info(SYSTEM_INFO);
        cid.font_descriptor(descriptor_ref);
        cid.default_width(0.0);
        cid.cid_to_gid_map_predefined(Name(b"Identity"));

        let num_glyphs = self.face.number_of_glyphs();
        let mut widths = vec![0.0; num_glyphs as usize];
        for (&original_glyph, text) in &self.glyph_set {
            let Some(remapped) = self.remapper.get(original_glyph) else {
                continue;
            };
            let advance = self
                .face
                .glyph_hor_advance(GlyphId(original_glyph))
                .unwrap_or(0);
            widths[remapped as usize] = to_font_units(&self.face, advance as f32);
            let _ = text;
        }

        let mut start = 0;
        let mut start_width = widths[0];
        let mut width_writer = cid.widths();
        for (index, width) in widths.iter().enumerate().skip(1) {
            if *width != start_width || index == widths.len() - 1 {
                if start_width != 0.0 {
                    width_writer.same(start as u16, index as u16, start_width);
                }
                start = index as i32;
                start_width = *width;
            }
        }
        width_writer.finish();
        cid.finish();

        let mut flags = FontFlags::empty();
        flags.insert(FontFlags::SYMBOLIC);
        flags.set(FontFlags::FIXED_PITCH, self.face.is_monospaced());
        flags.set(FontFlags::ITALIC, self.face.is_italic());

        let bbox = self.face.global_bounding_box();
        let font_bbox = Rect::new(
            to_font_units(&self.face, bbox.x_min.into()),
            to_font_units(&self.face, bbox.y_min.into()),
            to_font_units(&self.face, bbox.x_max.into()),
            to_font_units(&self.face, bbox.y_max.into()),
        );

        let mut descriptor = pdf.font_descriptor(descriptor_ref);
        descriptor
            .name(base_font_name)
            .flags(flags)
            .bbox(font_bbox)
            .italic_angle(self.face.italic_angle())
            .ascent(to_font_units(
                &self.face,
                self.face
                    .typographic_ascender()
                    .unwrap_or(self.face.ascender())
                    .into(),
            ))
            .descent(to_font_units(
                &self.face,
                self.face
                    .typographic_descender()
                    .unwrap_or(self.face.descender())
                    .into(),
            ))
            .cap_height(to_font_units(
                &self.face,
                self.face
                    .capital_height()
                    .unwrap_or(self.face.ascender())
                    .into(),
            ))
            .stem_v(10.0 + 0.244 * (f32::from(self.face.weight().to_number()) - 50.0));

        let subsetted = subset(self.font_data, 0, &self.remapper).context("subset font")?;
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(
            &subsetted,
            miniz_oxide::deflate::CompressionLevel::DefaultLevel as u8,
        );

        descriptor.font_file2(data_ref);
        descriptor.finish();

        let mut cmap = UnicodeCmap::new(CMAP_NAME, SYSTEM_INFO);
        for (&original_glyph, text) in &self.glyph_set {
            let Some(remapped) = self.remapper.get(original_glyph) else {
                continue;
            };
            if !text.is_empty() {
                cmap.pair_with_multiple(remapped, text.chars());
            }
        }
        pdf.cmap(cmap_ref, &cmap.finish());

        let mut stream = pdf.stream(data_ref, &compressed);
        stream.filter(Filter::FlateDecode);
        stream.finish();

        Ok(())
    }

    pub fn encode_text(&self, text: &str) -> Vec<u8> {
        let mut encoded = Vec::with_capacity(text.len() * 2);
        for ch in text.chars() {
            let Some(glyph) = self.face.glyph_index(ch) else {
                continue;
            };
            let Some(remapped) = self.remapper.get(glyph.0) else {
                continue;
            };
            encoded.push((remapped >> 8) as u8);
            encoded.push((remapped & 0xff) as u8);
        }
        encoded
    }

    pub fn measure_width(&self, text: &str, font_size: f32) -> f32 {
        let scale = font_size / 1000.0;
        text.chars()
            .filter_map(|ch| {
                self.face
                    .glyph_index(ch)
                    .and_then(|glyph| self.face.glyph_hor_advance(glyph))
                    .map(|advance| advance as f32 * scale)
            })
            .sum()
    }
}

fn to_font_units(face: &Face<'_>, value: f32) -> f32 {
    (value / face.units_per_em() as f32) * 1000.0
}

fn subset_tag(glyphs: &BTreeMap<u16, String>) -> String {
    const LEN: usize = 6;
    const BASE: u128 = 26;
    let mut hash = hash128(glyphs);
    let mut letters = [b'A'; LEN];
    for letter in &mut letters {
        *letter = b'A' + (hash % BASE) as u8;
        hash /= BASE;
    }
    std::str::from_utf8(&letters)
        .expect("subset tag is ASCII")
        .to_string()
}

fn hash128<T: Hash>(value: &T) -> u128 {
    let mut state = SipHasher13::new();
    value.hash(&mut state);
    state.finish128().as_u128()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_dejavu_when_available() {
        let Some(mut font) = EmbeddedFont::try_load_dejavu_sans() else {
            return;
        };
        font.register_text("Zażółć gęślą jaźń");
        assert!(!font.glyph_set.is_empty());
    }
}
