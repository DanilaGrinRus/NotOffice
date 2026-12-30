use crate::docx_style::{flag, ListCounters, ParaProps, RunProps, StyleSheet};
use crate::xml_text::text_part;
use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer, XmlVersion};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;
use zip::read::ZipArchive;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const DOCUMENT_XML: &str = "word/document.xml";
const MAX_DOCX_PACKAGE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DOCX_PART_BYTES: u64 = 32 * 1024 * 1024;
const MAX_DOCX_UNCOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
const MAX_DOCX_PARTS: usize = 4_096;
const MAX_DOCX_PARAGRAPHS: usize = 100_000;
const MAX_DOCX_FRAGMENTS: usize = 500_000;
const MAX_DOCX_FRAGMENT_BYTES: usize = 1_048_576;
const MAX_DOCX_TEXT_BYTES: usize = 16 * 1024 * 1024;
const TEMP_CREATE_ATTEMPTS: u32 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct RunFormat {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TextFragment {
    /// Position in document.xml's ordered sequence of w:t nodes.
    pub id: usize,
    pub text: String,
    /// OOXML run containing this text fragment.
    pub run_id: usize,
    /// Explicit w:sz value in half-points; None inherits document styles.
    pub font_size_half_points: Option<u16>,
    pub format: RunFormat,
    /// Appearance inherited from styles; for display only, never saved.
    #[serde(default)]
    pub style: RunStyle,
}

/// Formatting a run inherits from document, paragraph and character styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct RunStyle {
    /// Index into [`DocumentModel::fonts`].
    pub font: Option<u16>,
    pub size: Option<u16>,
    pub format: RunFormat,
    pub color: Option<[u8; 3]>,
}

impl TextFragment {
    pub fn size_half_points(&self) -> Option<u16> {
        self.font_size_half_points.or(self.style.size)
    }

    /// Explicit formatting combined with the inherited one.
    pub fn visible_format(&self) -> RunFormat {
        let (own, inherited) = (self.format, self.style.format);
        RunFormat {
            bold: own.bold || inherited.bold,
            italic: own.italic || inherited.italic,
            underline: own.underline || inherited.underline,
            strike: own.strike || inherited.strike,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum LineRule {
    /// 240ths of a single line.
    #[default]
    Auto,
    AtLeast,
    Exact,
}

/// Resolved paragraph geometry in twentieths of a point; for display only.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ParagraphLayout {
    pub left: i32,
    pub right: i32,
    /// Relative to `left`; negative values are hanging indents.
    pub first_line: i32,
    pub before: u32,
    pub after: u32,
    /// Zero means natural single spacing.
    pub line: u32,
    pub line_rule: LineRule,
    pub page_break_before: bool,
    /// Automatic list number or bullet, which Word does not store as text.
    pub label: Option<String>,
    pub tabs: Vec<i32>,
    /// Style of the paragraph mark; gives empty paragraphs their height.
    pub mark: RunStyle,
}

/// Page box from the first `w:sectPr`, in twentieths of a point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DocumentPage {
    pub landscape: bool,
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct Paragraph {
    pub fragments: Vec<TextFragment>,
    /// A Word page break that follows this paragraph.
    pub page_break_after: bool,
    pub alignment: ParagraphAlignment,
    #[serde(default)]
    pub layout: ParagraphLayout,
}

impl Paragraph {
    pub fn text(&self) -> String {
        self.fragments
            .iter()
            .map(|fragment| fragment.text.as_str())
            .collect()
    }

    /// Replace the paragraph text, keeping every unchanged character in the run
    /// it came from. New text joins the run on the left of the edit.
    pub fn set_text(&mut self, text: &str) {
        let old = self.text();
        // Control characters are illegal in XML 1.0: Word refuses such a file.
        let new = text
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .filter(|c| !matches!(c, '\u{fffe}' | '\u{ffff}'))
            .collect::<String>();
        if old == new || self.fragments.is_empty() {
            return;
        }
        let prefix = old
            .char_indices()
            .zip(new.chars())
            .find(|((_, a), b)| a != b)
            .map_or(old.len().min(new.len()), |((index, _), _)| index);
        let suffix = old[prefix..]
            .chars()
            .rev()
            .zip(new[prefix..].chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum::<usize>();
        let removed = prefix..old.len() - suffix;
        let mut inserted = Some(&new[prefix..new.len() - suffix]);
        let mut start = 0;
        for fragment in &mut self.fragments {
            let end = start + fragment.text.len();
            let from = removed.start.clamp(start, end) - start;
            let to = removed.end.clamp(start, end) - start;
            // `<=` keeps typing at a run boundary in the run on the left.
            let addition = if prefix <= end {
                inserted.take().unwrap_or_default()
            } else {
                ""
            };
            if from != to || !addition.is_empty() {
                fragment.text.replace_range(from..to, addition);
            }
            start = end;
        }
    }
}

/// A caret position: paragraph index and character offset in its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct DocPosition {
    pub paragraph: usize,
    pub offset: usize,
}

/// Properties to change on a selection; `None` leaves the property alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FormatChange {
    pub size: Option<u16>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub strike: Option<bool>,
}

impl Paragraph {
    /// Character count of the paragraph text.
    pub fn len_chars(&self) -> usize {
        self.fragments.iter().map(|f| f.text.chars().count()).sum()
    }

    /// Make `offset` a boundary between two fragments and return the index of
    /// the fragment after it. Both halves keep the id of their source node.
    fn split_at(&mut self, offset: usize) -> usize {
        let mut start = 0;
        for index in 0..self.fragments.len() {
            let length = self.fragments[index].text.chars().count();
            if offset <= start {
                return index;
            }
            if offset < start + length {
                let fragment = &mut self.fragments[index];
                let at = byte_offset(&fragment.text, offset - start);
                let mut tail = fragment.clone();
                tail.text = fragment.text.split_off(at);
                self.fragments.insert(index + 1, tail);
                return index + 1;
            }
            start += length;
        }
        self.fragments.len()
    }

    /// Join neighbours that came from one node and look the same again.
    fn merge_fragments(&mut self) {
        let mut merged: Vec<TextFragment> = Vec::with_capacity(self.fragments.len());
        for fragment in self.fragments.drain(..) {
            match merged.last_mut() {
                Some(last) if last.id == fragment.id && last.text.is_empty() => *last = fragment,
                Some(last)
                    if last.id == fragment.id
                        && (fragment.text.is_empty()
                            || (last.font_size_half_points, last.format, last.style)
                                == (
                                    fragment.font_size_half_points,
                                    fragment.format,
                                    fragment.style,
                                )) =>
                {
                    last.text.push_str(&fragment.text)
                }
                _ => merged.push(fragment),
            }
        }
        self.fragments = merged;
    }
}

fn byte_offset(text: &str, characters: usize) -> usize {
    text.char_indices()
        .nth(characters)
        .map_or(text.len(), |(index, _)| index)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ParagraphAlignment {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DocumentBlock {
    Paragraph(usize),
    Table {
        rows: Vec<TableRow>,
        /// Preferred column widths in twentieths of a point, from `w:tblGrid`.
        grid_widths: Vec<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct TableRow {
    /// Paragraph indexes for each table cell, in document order.
    pub cells: Vec<Vec<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct DocumentModel {
    pub paragraphs: Vec<Paragraph>,
    /// Top-level paragraphs and table rows preserved for approximate display.
    pub blocks: Vec<DocumentBlock>,
    /// Font names referenced by [`RunStyle::font`].
    #[serde(default)]
    pub fonts: Vec<String>,
    #[serde(default)]
    pub page: Option<DocumentPage>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DocxImage {
    #[serde(with = "crate::base64_bytes")]
    pub bytes: Vec<u8>,
    /// Paragraph containing this drawing reference (including table paragraphs).
    pub paragraph_index: usize,
    /// OOXML drawing size in English Metric Units, when available.
    pub extent_emu: Option<(u64, u64)>,
}

impl DocumentModel {
    /// Equality of everything that Save writes, however the text is divided
    /// into runs.
    pub fn same_content(&self, other: &Self) -> bool {
        fn runs(paragraph: &Paragraph) -> Vec<(String, Option<u16>, RunFormat)> {
            let mut runs: Vec<(String, Option<u16>, RunFormat)> = Vec::new();
            for fragment in &paragraph.fragments {
                let (size, format) = (fragment.font_size_half_points, fragment.format);
                match runs.last_mut() {
                    _ if fragment.text.is_empty() => {}
                    Some(last) if (last.1, last.2) == (size, format) => {
                        last.0.push_str(&fragment.text)
                    }
                    _ => runs.push((fragment.text.clone(), size, format)),
                }
            }
            runs
        }
        self.blocks == other.blocks
            && self.paragraphs.len() == other.paragraphs.len()
            && self.paragraphs.iter().zip(&other.paragraphs).all(|(a, b)| {
                a.page_break_after == b.page_break_after
                    && a.alignment == b.alignment
                    && runs(a) == runs(b)
            })
    }

    pub fn end(&self) -> DocPosition {
        let paragraph = self.paragraphs.len().saturating_sub(1);
        DocPosition {
            paragraph,
            offset: self.paragraphs.last().map_or(0, Paragraph::len_chars),
        }
    }

    /// The selected part of every paragraph the range touches.
    fn ranges(
        &self,
        start: DocPosition,
        end: DocPosition,
    ) -> impl Iterator<Item = (usize, std::ops::Range<usize>)> + '_ {
        let last = end.paragraph.min(self.paragraphs.len().saturating_sub(1));
        (start.paragraph..self.paragraphs.len().min(last + 1)).map(move |index| {
            let length = self.paragraphs[index].len_chars();
            let from = if index == start.paragraph {
                start.offset.min(length)
            } else {
                0
            };
            let to = if index == end.paragraph {
                end.offset.min(length)
            } else {
                length
            };
            (index, from..to.max(from))
        })
    }

    /// Change formatting of exactly the selected characters.
    pub fn format_range(
        &mut self,
        start: DocPosition,
        end: DocPosition,
        change: FormatChange,
    ) -> bool {
        if change.size.is_some_and(|size| !(12..=144).contains(&size)) {
            return false;
        }
        let ranges: Vec<_> = self.ranges(start, end).collect();
        let mut changed = false;
        for (index, range) in ranges {
            if range.is_empty() {
                continue;
            }
            let paragraph = &mut self.paragraphs[index];
            let first = paragraph.split_at(range.start);
            let last = paragraph.split_at(range.end);
            for fragment in &mut paragraph.fragments[first..last] {
                if change.size.is_some() && fragment.font_size_half_points != change.size {
                    fragment.font_size_half_points = change.size;
                    changed = true;
                }
                // An inherited attribute can be switched off as well: writing
                // it explicitly first makes Save emit the "off" value.
                let visible = fragment.visible_format();
                let mut format = fragment.format;
                for (wanted, own, shown) in [
                    (change.bold, &mut format.bold, visible.bold),
                    (change.italic, &mut format.italic, visible.italic),
                    (change.underline, &mut format.underline, visible.underline),
                    (change.strike, &mut format.strike, visible.strike),
                ] {
                    if let Some(wanted) = wanted.filter(|wanted| *wanted != shown) {
                        *own = wanted;
                        changed = true;
                    }
                }
                for (wanted, inherited) in [
                    (change.bold, &mut fragment.style.format.bold),
                    (change.italic, &mut fragment.style.format.italic),
                    (change.underline, &mut fragment.style.format.underline),
                    (change.strike, &mut fragment.style.format.strike),
                ] {
                    *inherited &= wanted != Some(false);
                }
                fragment.format = format;
            }
            paragraph.merge_fragments();
        }
        changed
    }

    /// Size shared by the whole selection and the attributes every selected
    /// character has.
    pub fn range_format(&self, start: DocPosition, end: DocPosition) -> (Option<u16>, RunFormat) {
        let mut state: Option<(Option<u16>, RunFormat)> = None;
        for (index, range) in self.ranges(start, end) {
            let mut at = 0;
            for fragment in &self.paragraphs[index].fragments {
                let from = at;
                at += fragment.text.chars().count();
                if at <= range.start || from >= range.end {
                    continue;
                }
                let (size, format) = (fragment.size_half_points(), fragment.visible_format());
                state = Some(match state {
                    None => (size, format),
                    Some((common, shared)) => (
                        common.filter(|common| Some(*common) == size),
                        RunFormat {
                            bold: shared.bold && format.bold,
                            italic: shared.italic && format.italic,
                            underline: shared.underline && format.underline,
                            strike: shared.strike && format.strike,
                        },
                    ),
                });
            }
        }
        state.unwrap_or_default()
    }

    pub fn range_text(&self, start: DocPosition, end: DocPosition) -> String {
        self.ranges(start, end)
            .map(|(index, range)| {
                let text = self.paragraphs[index].text();
                text[byte_offset(&text, range.start)..byte_offset(&text, range.end)].to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Replace the selection and return the caret after the inserted text.
    /// Paragraphs, tables and images stay; only their text is removed.
    pub fn replace_range(
        &mut self,
        start: DocPosition,
        end: DocPosition,
        text: &str,
    ) -> DocPosition {
        let ranges: Vec<_> = self.ranges(start, end).collect();
        let mut inserted = Some(text);
        let mut caret = start;
        for (index, range) in ranges {
            let paragraph = &mut self.paragraphs[index];
            if paragraph.fragments.is_empty() {
                continue;
            }
            let mut value = paragraph.text();
            let bytes = byte_offset(&value, range.start)..byte_offset(&value, range.end);
            let addition = inserted.take().unwrap_or_default();
            value.replace_range(bytes, addition);
            paragraph.set_text(&value);
            if !addition.is_empty() || caret.paragraph == index {
                caret = DocPosition {
                    paragraph: index,
                    offset: (range.start + addition.chars().count()).min(paragraph.len_chars()),
                };
            }
        }
        caret
    }

    pub fn fragment(&self, id: usize) -> Option<&TextFragment> {
        self.paragraphs
            .iter()
            .flat_map(|p| &p.fragments)
            .find(|f| f.id == id)
    }

    pub fn fragment_mut(&mut self, id: usize) -> Option<&mut TextFragment> {
        self.paragraphs
            .iter_mut()
            .flat_map(|paragraph| paragraph.fragments.iter_mut())
            .find(|fragment| fragment.id == id)
    }
}

#[derive(Debug)]
pub enum DocxError {
    Io(std::io::Error),
    Zip(zip::result::ZipError),
    Xml(quick_xml::Error),
    MissingDocumentXml,
    InvalidDocumentXml(String),
    InvalidPackage(String),
    ResourceLimit(String),
    SourceChanged,
    UnsafeSave(String),
}

impl std::fmt::Display for DocxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "file operation failed: {error}"),
            Self::Zip(error) => write!(f, "DOCX ZIP operation failed: {error}"),
            Self::Xml(error) => write!(f, "DOCX XML operation failed: {error}"),
            Self::MissingDocumentXml => write!(f, "DOCX does not contain word/document.xml"),
            Self::InvalidDocumentXml(reason) => write!(f, "invalid word/document.xml: {reason}"),
            Self::InvalidPackage(reason) => write!(f, "unsafe or invalid DOCX package: {reason}"),
            Self::ResourceLimit(reason) => write!(f, "DOCX exceeds a safety limit: {reason}"),
            Self::SourceChanged => write!(
                f,
                "source document changed outside NotOffice; save was cancelled to avoid overwriting it"
            ),
            Self::UnsafeSave(reason) => write!(f, "document was not replaced: {reason}"),
        }
    }
}

impl std::error::Error for DocxError {}
impl From<std::io::Error> for DocxError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}
impl From<zip::result::ZipError> for DocxError {
    fn from(value: zip::result::ZipError) -> Self {
        Self::Zip(value)
    }
}
impl From<quick_xml::Error> for DocxError {
    fn from(value: quick_xml::Error) -> Self {
        Self::Xml(value)
    }
}

/// A DOCX package retains the original package bytes and only transforms
/// word/document.xml during save.  Relationships, styles, images and unknown
/// package parts are copied through untouched.
pub struct DocxPackage {
    source: PathBuf,
    /// A converted legacy document must be saved to a separate DOCX destination.
    imported_legacy: bool,
    source_fingerprint: SourceFingerprint,
    original_document_xml: Vec<u8>,
    /// Immutable package captured at open, so Save Copy cannot combine stale
    /// edits with externally replaced relationships, media or unknown parts.
    original_package: Vec<u8>,
    pub model: DocumentModel,
    /// Supported embedded Word media, retained for preview/print output.
    pub images: Vec<DocxImage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceFingerprint {
    byte_len: u64,
    modified: Option<SystemTime>,
    content_hash: u64,
}

impl DocxPackage {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DocxError> {
        let source = path.as_ref().to_path_buf();
        let source_fingerprint = source_fingerprint(&source)?;
        let mut original_package = Vec::new();
        File::open(&source)?
            .take(MAX_DOCX_PACKAGE_BYTES + 1)
            .read_to_end(&mut original_package)?;
        if original_package.len() as u64 > MAX_DOCX_PACKAGE_BYTES {
            return Err(DocxError::ResourceLimit(
                "package grew beyond the input limit while opening".into(),
            ));
        }
        if source_fingerprint != self::source_fingerprint(&source)?
            || source_fingerprint.content_hash != content_hash(&original_package)
        {
            return Err(DocxError::SourceChanged);
        }
        let mut archive = ZipArchive::new(Cursor::new(original_package.as_slice()))?;
        validate_package(&mut archive)?;
        let mut document_xml = Vec::new();
        archive
            .by_name(DOCUMENT_XML)
            .map_err(|error| match error {
                zip::result::ZipError::FileNotFound => DocxError::MissingDocumentXml,
                other => DocxError::Zip(other),
            })?
            .read_to_end(&mut document_xml)?;
        let model = parse_styled_document(&document_xml, &style_sheet(&mut archive))?;
        let images = embedded_images(&mut archive, &document_xml)?;
        Ok(Self {
            source,
            imported_legacy: false,
            source_fingerprint,
            original_document_xml: document_xml,
            original_package,
            model,
            images,
        })
    }

    pub fn worker_parts(&self) -> (&[u8], &[u8], bool) {
        (
            &self.original_package,
            &self.original_document_xml,
            self.imported_legacy,
        )
    }

    pub fn from_worker_parts(
        source: PathBuf,
        original_package: Vec<u8>,
        original_document_xml: Vec<u8>,
        model: DocumentModel,
        imported_legacy: bool,
    ) -> Result<Self, DocxError> {
        if original_package.len() as u64 > MAX_DOCX_PACKAGE_BYTES
            || original_document_xml.len() as u64 > MAX_DOCX_PACKAGE_BYTES
        {
            return Err(DocxError::ResourceLimit(
                "worker package state exceeds the input limit".into(),
            ));
        }
        let source_fingerprint = source_fingerprint(&source)?;
        Ok(Self {
            source,
            imported_legacy,
            source_fingerprint,
            original_document_xml,
            original_package,
            model,
            images: Vec::new(),
        })
    }

    pub fn from_isolated_model(
        source: PathBuf,
        model: DocumentModel,
        images: Vec<DocxImage>,
    ) -> Result<Self, DocxError> {
        let source_fingerprint = source_fingerprint(&source)?;
        let mut original_package = Vec::new();
        File::open(&source)?
            .take(MAX_DOCX_PACKAGE_BYTES + 1)
            .read_to_end(&mut original_package)?;
        if original_package.len() as u64 > MAX_DOCX_PACKAGE_BYTES {
            return Err(DocxError::ResourceLimit(
                "package grew beyond the input limit while opening".into(),
            ));
        }
        if source_fingerprint != self::source_fingerprint(&source)?
            || source_fingerprint.content_hash != content_hash(&original_package)
        {
            return Err(DocxError::SourceChanged);
        }
        let mut archive = ZipArchive::new(Cursor::new(original_package.as_slice()))?;
        validate_package(&mut archive)?;
        let mut original_document_xml = Vec::new();
        archive
            .by_name(DOCUMENT_XML)?
            .read_to_end(&mut original_document_xml)?;
        Ok(Self {
            source,
            imported_legacy: false,
            source_fingerprint,
            original_document_xml,
            original_package,
            model,
            images,
        })
    }

    /// The document as it was opened, including the inherited formatting.
    fn source_model(&self) -> Result<DocumentModel, DocxError> {
        let mut archive = ZipArchive::new(Cursor::new(self.original_package.as_slice()))?;
        parse_styled_document(&self.original_document_xml, &style_sheet(&mut archive))
    }

    pub fn source_path(&self) -> &Path {
        &self.source
    }

    pub fn requires_save_as(&self) -> bool {
        self.imported_legacy
    }

    /// Convert only the recovered passive content. Binary DOC styles, table
    /// structure, fields and executable streams are deliberately not copied.
    pub fn from_legacy(
        source: &Path,
        legacy: &crate::doc::LegacyDocPackage,
        anchors: &[Option<usize>],
        widths: &[f32],
    ) -> Result<Self, DocxError> {
        let fingerprint = source_fingerprint(source)?;
        let parts = crate::doc_export::build_package_parts(legacy, anchors, widths)?;
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in parts {
            zip.start_file(name, SimpleFileOptions::default())?;
            zip.write_all(&bytes)?;
        }
        let original_package = zip.finish()?.into_inner();
        if original_package.len() as u64 > MAX_DOCX_PACKAGE_BYTES {
            return Err(DocxError::ResourceLimit(
                "converted package is too large".into(),
            ));
        }
        let mut archive = ZipArchive::new(Cursor::new(original_package.as_slice()))?;
        validate_package(&mut archive)?;
        let mut xml = Vec::new();
        archive.by_name(DOCUMENT_XML)?.read_to_end(&mut xml)?;
        let model = parse_styled_document(&xml, &style_sheet(&mut archive))?;
        let images = embedded_images(&mut archive, &xml)?;
        Ok(Self {
            source: source.to_path_buf(),
            imported_legacy: true,
            source_fingerprint: fingerprint,
            original_document_xml: xml,
            model,
            images,
            original_package,
        })
    }

    /// Recovery must validate even OPC parts that the current renderer does not
    /// read. Stream the bounded immutable snapshot to check every entry's CRC;
    /// otherwise damaged unknown parts could silently poison the next Save As.
    pub(crate) fn verify_all_parts(&self) -> Result<(), DocxError> {
        let mut archive = ZipArchive::new(Cursor::new(self.original_package.as_slice()))?;
        validate_package(&mut archive)?;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index)?;
            let expected = entry.size();
            let actual = std::io::copy(
                &mut entry.by_ref().take(MAX_DOCX_PART_BYTES + 1),
                &mut std::io::sink(),
            )?;
            if actual != expected || actual > MAX_DOCX_PART_BYTES {
                return Err(DocxError::InvalidPackage(
                    "part size differs from ZIP metadata".into(),
                ));
            }
        }
        Ok(())
    }

    /// Save and adopt the destination as the session's new baseline. Failed
    /// saves leave the opened package/model untouched. Save As therefore changes
    /// where the next normal Save writes and refreshes conflict detection.
    pub fn save(&mut self, destination: impl AsRef<Path>) -> Result<(), DocxError> {
        self.save_as(destination.as_ref())?;
        let saved = Self::open(destination)?;
        if !self.adopt_saved(saved) {
            return Err(DocxError::SourceChanged);
        }
        Ok(())
    }

    /// Continue editing after a save. The original XML and the model stay, so
    /// undo history made before the save still fits the document; only the
    /// file identity changes. Returns false if the file holds something else.
    pub fn adopt_saved(&mut self, saved: Self) -> bool {
        if !saved.model.same_content(&self.model) {
            return false;
        }
        self.source = saved.source;
        self.source_fingerprint = saved.source_fingerprint;
        self.imported_legacy = false;
        true
    }

    /// Rebuild the package beside the destination, validate its edited XML,
    /// then replace the destination.  If an existing destination is replaced,
    /// its `.bak` copy is created first.
    pub fn destination_is_source(&self, destination: &Path) -> Result<bool, DocxError> {
        paths_refer_to_same_file(&self.source, destination)
    }

    pub fn source_changed(&self) -> Result<bool, DocxError> {
        Ok(source_fingerprint(&self.source)? != self.source_fingerprint)
    }

    pub fn save_as(&self, destination: impl AsRef<Path>) -> Result<(), DocxError> {
        let destination = destination.as_ref();
        let replaces_source = paths_refer_to_same_file(&self.source, destination)?;
        if self.imported_legacy && replaces_source {
            return Err(DocxError::UnsafeSave(
                "the original DOC is protected; choose a separate DOCX file".into(),
            ));
        }
        if replaces_source && source_fingerprint(&self.source)? != self.source_fingerprint {
            return Err(DocxError::SourceChanged);
        }
        let replacement_xml = rewrite_document_xml(
            &self.original_document_xml,
            &self.model,
            &self.source_model()?,
        )?;
        // Parsing the new XML before creating a ZIP avoids replacing a valid file
        // with a package that this model itself cannot reopen.
        parse_document_xml(&replacement_xml)?;

        let (temp_path, temp_file) = create_temporary_peer(destination)?;
        let copy_result = self.write_rebuilt_package(temp_file, &replacement_xml);
        if let Err(error) = copy_result {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }

        if replaces_source && source_fingerprint(&self.source)? != self.source_fingerprint {
            let _ = fs::remove_file(&temp_path);
            return Err(DocxError::SourceChanged);
        }

        if let Err(error) = verify_rebuilt_package(&temp_path, &replacement_xml) {
            return Err(DocxError::UnsafeSave(format!(
                "temporary package kept at {} after verification failed: {error}",
                temp_path.display()
            )));
        }

        replace_destination(&temp_path, destination).map_err(|error| {
            DocxError::UnsafeSave(format!(
                "temporary package kept at {}: {error}",
                temp_path.display()
            ))
        })
    }

    fn write_rebuilt_package(
        &self,
        temp_file: File,
        replacement_xml: &[u8],
    ) -> Result<(), DocxError> {
        let mut source_zip = ZipArchive::new(Cursor::new(self.original_package.as_slice()))?;
        validate_package(&mut source_zip)?;
        let mut output_zip = ZipWriter::new(temp_file);

        for index in 0..source_zip.len() {
            let mut entry = source_zip.by_index(index)?;
            let name = entry.name()?.into_owned();
            if is_active_docx_part(&name) {
                // Never propagate macros, embedded OLE/scripts or active UI
                // payloads through a normal Save. The clean-copy path creates
                // the same package without these parts; a normal Save simply
                // omits them.
                continue;
            }
            let options = SimpleFileOptions::default().compression_method(if entry.is_dir() {
                CompressionMethod::Stored
            } else {
                entry.compression()
            });
            if entry.is_dir() {
                output_zip.add_directory(name, options)?;
                continue;
            }
            output_zip.start_file(name.clone(), options)?;
            if name == DOCUMENT_XML {
                output_zip.write_all(replacement_xml)?;
            } else {
                std::io::copy(&mut entry, &mut output_zip)?;
            }
        }
        let mut file = output_zip.finish()?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    }
}

/// Optional formatting parts. A missing or damaged one only loses styling.
fn style_sheet<R: Read + Seek>(archive: &mut ZipArchive<R>) -> StyleSheet {
    let mut part = |name: &str| {
        let mut bytes = Vec::new();
        archive
            .by_name(name)
            .ok()?
            .take(MAX_DOCX_PART_BYTES)
            .read_to_end(&mut bytes)
            .ok()?;
        Some(bytes)
    };
    let styles = part("word/styles.xml");
    let theme = part("word/theme/theme1.xml");
    let numbering = part("word/numbering.xml");
    StyleSheet::from_parts(styles.as_deref(), theme.as_deref(), numbering.as_deref())
}

fn xml_attribute(event: &BytesStart<'_>, name: &[u8]) -> Option<String> {
    event.attributes().flatten().find_map(|attribute| {
        (attribute.key.as_ref() == name)
            .then(|| {
                attribute
                    .normalized_value(XmlVersion::Implicit1_0)
                    .ok()
                    .map(|value| value.into_owned())
            })
            .flatten()
    })
}

fn image_part_name(target: &str) -> Option<String> {
    let name = if let Some(absolute) = target.strip_prefix('/') {
        absolute.to_owned()
    } else {
        format!("word/{target}")
    };
    let lower = name.to_ascii_lowercase();
    (is_safe_package_part(&name)
        && lower.starts_with("word/media/")
        && [".png", ".jpg", ".jpeg"]
            .iter()
            .any(|extension| lower.ends_with(extension)))
    .then_some(name)
}

fn embedded_images<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    document_xml: &[u8],
) -> Result<Vec<DocxImage>, DocxError> {
    // Missing/malformed relationships must not prevent the safe text-only
    // roundtrip of packages that older NotOffice versions could already open.
    let mut relationships = HashMap::new();
    if let Ok(mut entry) = archive.by_name("word/_rels/document.xml.rels") {
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        let mut reader = Reader::from_reader(bytes.as_slice());
        loop {
            match reader.read_event() {
                Ok(Event::Empty(event) | Event::Start(event))
                    if event.local_name().as_ref() == b"Relationship" =>
                {
                    if xml_attribute(&event, b"TargetMode").as_deref() == Some("External") {
                        continue;
                    }
                    if !xml_attribute(&event, b"Type").is_some_and(|kind| kind.ends_with("/image"))
                    {
                        continue;
                    }
                    if let (Some(id), Some(name)) = (
                        xml_attribute(&event, b"Id"),
                        xml_attribute(&event, b"Target")
                            .and_then(|target| image_part_name(&target)),
                    ) {
                        relationships.insert(id, name);
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
        }
    }
    let mut references = Vec::new();
    let mut reader = Reader::from_reader(document_xml);
    let mut paragraph_index = 0;
    let mut next_paragraph = 0;
    let mut in_drawing = false;
    let mut extent = None;
    let mut relationship_id = None;
    loop {
        match reader.read_event()? {
            Event::Start(event) if event.name().as_ref() == b"w:p" => {
                paragraph_index = next_paragraph;
                next_paragraph += 1;
            }
            Event::Empty(event) if event.name().as_ref() == b"w:p" => next_paragraph += 1,
            Event::Start(event) if event.name().as_ref() == b"w:drawing" => {
                in_drawing = true;
                extent = None;
                relationship_id = None;
            }
            Event::Empty(event) | Event::Start(event) if in_drawing => {
                if event.name().as_ref() == b"wp:extent" {
                    extent = xml_attribute(&event, b"cx")
                        .and_then(|width| width.parse::<u64>().ok())
                        .zip(
                            xml_attribute(&event, b"cy")
                                .and_then(|height| height.parse::<u64>().ok()),
                        )
                        .filter(|(width, height)| *width > 0 && *height > 0);
                } else if event.name().as_ref() == b"a:blip" {
                    relationship_id = xml_attribute(&event, b"r:embed");
                }
            }
            Event::End(event) if event.name().as_ref() == b"w:drawing" => {
                if let Some(name) = relationship_id
                    .take()
                    .and_then(|id| relationships.get(&id).cloned())
                {
                    references.push((name, paragraph_index, extent));
                }
                in_drawing = false;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let mut images = Vec::with_capacity(references.len());
    let mut total_bytes = 0;
    for (name, paragraph_index, extent_emu) in references {
        let Ok(mut entry) = archive.by_name(&name) else {
            continue;
        };
        if entry.size() > 12 * 1024 * 1024 {
            return Err(DocxError::ResourceLimit(format!(
                "embedded image {name} exceeds 12 MiB"
            )));
        }
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes)?;
        total_bytes += bytes.len();
        if total_bytes > 48 * 1024 * 1024 {
            return Err(DocxError::ResourceLimit(
                "referenced image budget exceeds 48 MiB".into(),
            ));
        }
        if !bytes.is_empty() {
            images.push(DocxImage {
                bytes,
                paragraph_index,
                extent_emu,
            });
        }
    }
    Ok(images)
}

pub(crate) fn source_fingerprint(path: &Path) -> Result<SourceFingerprint, DocxError> {
    let metadata = fs::metadata(path)?;
    if metadata.len() > MAX_DOCX_PACKAGE_BYTES {
        return Err(DocxError::ResourceLimit(format!(
            "package is {} bytes; the maximum is {MAX_DOCX_PACKAGE_BYTES}",
            metadata.len()
        )));
    }
    let mut file = File::open(path)?;
    let mut buffer = [0_u8; 64 * 1024];
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut bytes_read = 0_u64;
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        bytes_read += count as u64;
        if bytes_read > MAX_DOCX_PACKAGE_BYTES {
            return Err(DocxError::ResourceLimit(
                "package grew beyond the fingerprint limit".into(),
            ));
        }
        for byte in &buffer[..count] {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    if bytes_read != metadata.len() {
        return Err(DocxError::SourceChanged);
    }
    Ok(SourceFingerprint {
        byte_len: metadata.len(),
        modified: metadata.modified().ok(),
        content_hash: hash,
    })
}

fn content_hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

pub(crate) fn paths_refer_to_same_file(left: &Path, right: &Path) -> Result<bool, DocxError> {
    if left == right {
        return Ok(true);
    }
    if !left.exists() || !right.exists() {
        return Ok(false);
    }
    if fs::canonicalize(left)? == fs::canonicalize(right)? {
        return Ok(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        fn identity(path: &Path) -> std::io::Result<(u32, u32, u32)> {
            let file = File::open(path)?;
            let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
            // SAFETY: the file owns a live handle and info points to writable
            // storage of the required type. It is read only after API success.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let info = unsafe { info.assume_init() };
            Ok((
                info.dwVolumeSerialNumber,
                info.nFileIndexHigh,
                info.nFileIndexLow,
            ))
        }
        Ok(identity(left)? == identity(right)?)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let left = fs::metadata(left)?;
        let right = fs::metadata(right)?;
        Ok(left.dev() == right.dev() && left.ino() == right.ino())
    }
    #[cfg(not(any(windows, unix)))]
    Ok(false)
}

fn is_safe_package_part(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('\\')
        && Path::new(name)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn is_active_docx_part(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("word/embeddings/")
        || lower.starts_with("word/activex/")
        || lower.starts_with("word/vba")
        || lower == "word/vbaproject.bin"
        || lower.starts_with("customui/")
        || lower.starts_with("word/glossary/")
        || lower.starts_with("word/oleobjects/")
}

fn validate_package<R: Read + Seek>(archive: &mut ZipArchive<R>) -> Result<(), DocxError> {
    if archive.len() > MAX_DOCX_PARTS {
        return Err(DocxError::ResourceLimit(format!(
            "package contains more than {MAX_DOCX_PARTS} parts"
        )));
    }
    let mut names = HashSet::with_capacity(archive.len());
    let mut total_uncompressed = 0_u64;
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        let name = entry.name()?.into_owned();
        if !is_safe_package_part(&name) {
            return Err(DocxError::InvalidPackage(format!(
                "unsafe part name {name:?}"
            )));
        }
        if !names.insert(name.clone()) {
            return Err(DocxError::InvalidPackage(format!(
                "duplicate part name {name:?}"
            )));
        }
        if entry.size() > MAX_DOCX_PART_BYTES {
            return Err(DocxError::ResourceLimit(format!(
                "part {name:?} exceeds {MAX_DOCX_PART_BYTES} bytes"
            )));
        }
        total_uncompressed = total_uncompressed
            .checked_add(entry.size())
            .ok_or_else(|| DocxError::ResourceLimit("total uncompressed size overflowed".into()))?;
        if total_uncompressed > MAX_DOCX_UNCOMPRESSED_BYTES {
            return Err(DocxError::ResourceLimit(format!(
                "total uncompressed size exceeds {MAX_DOCX_UNCOMPRESSED_BYTES} bytes"
            )));
        }
    }
    if !names.contains(DOCUMENT_XML) {
        return Err(DocxError::MissingDocumentXml);
    }
    Ok(())
}

fn verify_rebuilt_package(temp_path: &Path, expected_xml: &[u8]) -> Result<(), DocxError> {
    // Written by this program a moment ago, within the package limit.
    let bytes = fs::read(temp_path)?;
    let mut archive = ZipArchive::new(Cursor::new(bytes.as_slice()))?;
    validate_package(&mut archive)?;
    let mut document_xml = Vec::new();
    archive
        .by_name(DOCUMENT_XML)?
        .read_to_end(&mut document_xml)?;
    if document_xml != expected_xml {
        return Err(DocxError::UnsafeSave(
            "rebuilt word/document.xml differs from the validated replacement".into(),
        ));
    }
    parse_document_xml(&document_xml)?;
    Ok(())
}

pub(crate) fn create_temporary_peer(destination: &Path) -> Result<(PathBuf, File), DocxError> {
    let file_name = destination
        .file_name()
        .unwrap_or_else(|| OsStr::new("document.docx"));
    for attempt in 0..TEMP_CREATE_ATTEMPTS {
        let mut temporary_name = OsString::from(".");
        temporary_name.push(file_name);
        temporary_name.push(format!(
            ".liteoffice-v071-{}-{attempt}.tmp",
            std::process::id()
        ));
        let temporary_path = destination.with_file_name(temporary_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
        {
            Ok(file) => return Ok((temporary_path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(DocxError::Io(error)),
        }
    }
    Err(DocxError::UnsafeSave(format!(
        "could not create a unique temporary file beside {}",
        destination.display()
    )))
}

fn available_backup_path(destination: &Path) -> std::io::Result<PathBuf> {
    let extension = destination
        .extension()
        .unwrap_or_else(|| OsStr::new("docx"))
        .to_string_lossy();
    let base = destination.with_extension(format!("{extension}.bak"));
    if !base.exists() {
        return Ok(base);
    }
    for suffix in 1_u32..=1_000 {
        let mut file_name = base
            .file_name()
            .unwrap_or_else(|| OsStr::new("document.docx.bak"))
            .to_os_string();
        file_name.push(format!(".{suffix}"));
        let candidate = base.with_file_name(file_name);
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "too many existing NotOffice backup files",
    ))
}

#[cfg(not(windows))]
pub fn replace_destination(temp_path: &Path, destination: &Path) -> std::io::Result<()> {
    if destination.exists() {
        fs::copy(destination, available_backup_path(destination)?)?;
    }
    fs::rename(temp_path, destination)
}

/// Windows does not let `std::fs::rename` replace an existing file.  ReplaceFileW
/// performs that operation as one filesystem action and leaves the former file as
/// the requested backup, so there is never a point where a successful save has
/// deleted the old document before the new package is in place.
#[cfg(windows)]
pub fn replace_destination(temp_path: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

    if !destination.exists() {
        return fs::rename(temp_path, destination);
    }
    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
    let replaced = wide(destination);
    let replacement = wide(temp_path);
    let backup_path = available_backup_path(destination)?;
    let backup = wide(&backup_path);
    let result = unsafe {
        ReplaceFileW(
            replaced.as_ptr(),
            replacement.as_ptr(),
            backup.as_ptr(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn is_name(event_name: &[u8], expected: &[u8]) -> bool {
    event_name == expected
}

fn twips_width(event: &BytesStart<'_>) -> Option<u32> {
    event.attributes().flatten().find_map(|attribute| {
        (attribute.key.as_ref() == b"w:w")
            .then(|| {
                std::str::from_utf8(attribute.value.as_ref())
                    .ok()?
                    .parse()
                    .ok()
            })
            .flatten()
    })
}

fn is_page_break(event: &BytesStart<'_>) -> bool {
    if is_name(event.name().as_ref(), b"w:lastRenderedPageBreak") {
        return true;
    }
    is_name(event.name().as_ref(), b"w:br")
        && event.attributes().flatten().any(|attribute| {
            attribute.key.as_ref() == b"w:type" && attribute.value.as_ref() == b"page"
        })
}

/// Tracks which text nodes of a run belong to one editable fragment.
///
/// Line breaks and tabs are part of the fragment text, so `t br t` is a single
/// fragment while two adjacent `w:t` nodes stay separate. The parser and the
/// writer share these rules; that keeps fragment ids stable across Save.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TextSequence {
    #[default]
    Closed,
    AfterText,
    AfterBreak,
}

impl TextSequence {
    /// Returns true when this `w:t` begins a new fragment.
    fn text(&mut self) -> bool {
        std::mem::replace(self, Self::AfterText) != Self::AfterBreak
    }

    /// Returns true when this break or tab begins a new fragment.
    fn line_break(&mut self) -> bool {
        std::mem::replace(self, Self::AfterBreak) == Self::Closed
    }
}

/// The character shown for an in-line break element. Page and column breaks are
/// structure rather than text and are always copied through unchanged.
fn break_character(event: &BytesStart<'_>) -> Option<char> {
    match event.name().as_ref() {
        b"w:tab" => Some('\t'),
        b"w:br" => match xml_attribute(event, b"w:type").as_deref() {
            None | Some("textWrapping") => Some('\n'),
            _ => None,
        },
        _ => None,
    }
}

struct RunFrame {
    id: usize,
    props: RunProps,
    sequence: TextSequence,
    /// Positions of this run's fragments: paragraph index, fragment index.
    fragments: Vec<(usize, usize)>,
}

impl RunFrame {
    fn new(id: usize) -> Self {
        Self {
            id,
            props: RunProps::default(),
            sequence: TextSequence::default(),
            fragments: Vec::new(),
        }
    }
}

struct ParagraphFrame {
    index: usize,
    props: ParaProps,
    mark: RunProps,
}

fn document_page(size: &BytesStart<'_>, margins: Option<&BytesStart<'_>>) -> Option<DocumentPage> {
    let twips = |event: &BytesStart<'_>, name: &[u8]| {
        // Negative top/bottom margins mean "exactly"; the distance is the same.
        xml_attribute(event, name)?
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite())
            .map(|value| value.abs().min(31_680.0) as u32)
    };
    let margins = margins?;
    Some(DocumentPage {
        landscape: twips(size, b"w:w")? > twips(size, b"w:h")?,
        left: twips(margins, b"w:left")?,
        right: twips(margins, b"w:right")?,
        top: twips(margins, b"w:top")?,
        bottom: twips(margins, b"w:bottom")?,
    })
}

pub fn parse_document_xml(xml: &[u8]) -> Result<DocumentModel, DocxError> {
    parse_styled_document(xml, &StyleSheet::default())
}

fn parse_styled_document(xml: &[u8], sheet: &StyleSheet) -> Result<DocumentModel, DocxError> {
    let mut reader = Reader::from_reader(Cursor::new(xml));
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut paragraphs: Vec<Paragraph> = Vec::new();
    let mut contextual = Vec::new();
    let mut blocks = Vec::new();
    let mut fonts = Vec::new();
    let mut counters = ListCounters::default();
    let mut page_size: Option<BytesStart<'static>> = None;
    let mut page_margins: Option<BytesStart<'static>> = None;
    // Text boxes nest whole paragraphs and runs inside a run.
    let mut open_paragraphs: Vec<ParagraphFrame> = Vec::new();
    let mut open_runs = vec![RunFrame::new(usize::MAX)];
    let mut table_depth: usize = 0;
    let mut table_rows = Vec::new();
    let mut table_grid_widths = Vec::new();
    let mut current_table_row: Option<TableRow> = None;
    let mut current_table_cell: Option<Vec<usize>> = None;
    let mut paragraph_props: usize = 0;
    let mut run_props: usize = 0;
    // Tracked changes keep the *previous* properties in nested elements.
    let mut old_props: usize = 0;
    // mc:Fallback repeats the text of mc:Choice for old applications.
    let mut fallback: usize = 0;
    let mut in_text = false;
    let mut next_id = 0;
    let mut next_run_id = 0;

    loop {
        let raw = reader.read_event_into(&mut buffer)?;
        let is_start = matches!(raw, Event::Start(_));
        match raw {
            Event::Start(event) | Event::Empty(event) => {
                let qname = event.name();
                let name = qname.as_ref();
                if old_props > 0 {
                    old_props += usize::from(is_start);
                    buffer.clear();
                    continue;
                }
                match name {
                    b"w:pPrChange" | b"w:rPrChange" | b"w:sectPrChange" | b"w:tblGridChange" => {
                        old_props = usize::from(is_start);
                    }
                    b"mc:Fallback" => fallback += usize::from(is_start),
                    b"w:pPr" => paragraph_props += usize::from(is_start),
                    b"w:rPr" => run_props += usize::from(is_start),
                    b"w:pgSz" if page_size.is_none() => page_size = Some(event.to_owned()),
                    b"w:pgMar" if page_margins.is_none() => page_margins = Some(event.to_owned()),
                    // Inside w:pPr this is the paragraph mark, not a run.
                    _ if run_props > 0 && paragraph_props > 0 => {
                        if let Some(paragraph) = open_paragraphs.last_mut() {
                            paragraph.mark.read(&event);
                        }
                    }
                    _ if run_props > 0 => {
                        if let Some(run) = open_runs.last_mut() {
                            run.props.read(&event);
                        }
                    }
                    _ if paragraph_props > 0 => {
                        if let Some(paragraph) = open_paragraphs.last_mut() {
                            paragraph.props.read(&event);
                        }
                    }
                    b"w:tbl" if is_start => {
                        if table_depth == 0 {
                            table_rows.clear();
                            table_grid_widths.clear();
                        }
                        table_depth += 1;
                    }
                    b"w:gridCol" if table_depth == 1 => {
                        if let Some(width) = twips_width(&event) {
                            table_grid_widths.push(width);
                        }
                    }
                    // Nested tables are flattened into the cell that holds them.
                    b"w:tr" if is_start && table_depth == 1 => {
                        current_table_row = Some(TableRow::default());
                    }
                    b"w:tc" if is_start && table_depth == 1 => {
                        current_table_cell = Some(Vec::new());
                    }
                    b"w:p" => {
                        let index = paragraphs.len();
                        paragraphs.push(Paragraph::default());
                        contextual.push(Default::default());
                        if fallback == 0 {
                            if let Some(cell) = current_table_cell.as_mut() {
                                cell.push(index);
                            } else {
                                blocks.push(DocumentBlock::Paragraph(index));
                            }
                        }
                        if is_start {
                            open_paragraphs.push(ParagraphFrame {
                                index,
                                props: ParaProps::default(),
                                mark: RunProps::default(),
                            });
                        } else {
                            let (alignment, layout, style) = sheet.paragraph_layout(
                                &ParaProps::default(),
                                &RunProps::default(),
                                &mut counters,
                                &mut fonts,
                            );
                            paragraphs[index].alignment = alignment;
                            paragraphs[index].layout = layout;
                            contextual[index] = style;
                        }
                    }
                    b"w:r" if is_start => {
                        if let Some(outer) = open_runs.last_mut() {
                            outer.sequence = TextSequence::Closed;
                        }
                        open_runs.push(RunFrame::new(next_run_id));
                        next_run_id += 1;
                    }
                    _ => {
                        let nested = open_runs.len() > 1;
                        let run = open_runs.last_mut().expect("sentinel run");
                        let character = (!is_start && nested)
                            .then(|| break_character(&event))
                            .flatten();
                        let is_text = name == b"w:t";
                        if !is_text && character.is_none() {
                            run.sequence = TextSequence::Closed;
                            if is_page_break(&event) {
                                if let Some(frame) = open_paragraphs.last() {
                                    paragraphs[frame.index].page_break_after = true;
                                }
                            }
                        } else {
                            let begins = if is_text {
                                run.sequence.text()
                            } else {
                                run.sequence.line_break()
                            };
                            let index = open_paragraphs
                                .last()
                                .ok_or_else(|| {
                                    DocxError::InvalidDocumentXml("w:t outside w:p".into())
                                })?
                                .index;
                            let fragments = &mut paragraphs[index].fragments;
                            if begins {
                                run.fragments.push((index, fragments.len()));
                                fragments.push(TextFragment {
                                    id: next_id,
                                    text: String::new(),
                                    run_id: run.id,
                                    font_size_half_points: None,
                                    format: RunFormat::default(),
                                    style: RunStyle::default(),
                                });
                                next_id += 1;
                            }
                            if let (Some(c), Some(fragment)) = (character, fragments.last_mut()) {
                                fragment.text.push(c);
                            }
                            in_text = is_text && is_start;
                        }
                    }
                }
            }
            Event::End(_) if old_props > 0 => old_props -= 1,
            Event::End(event) => match event.name().as_ref() {
                b"mc:Fallback" => fallback = fallback.saturating_sub(1),
                b"w:pPr" => paragraph_props = paragraph_props.saturating_sub(1),
                b"w:rPr" => run_props = run_props.saturating_sub(1),
                b"w:t" => in_text = false,
                b"w:r" if open_runs.len() > 1 => {
                    let run = open_runs.pop().expect("length was checked");
                    let default = ParaProps::default();
                    let props = open_paragraphs.last().map_or(&default, |p| &p.props);
                    let style = sheet.run_style(props, &run.props, &mut fonts);
                    for (paragraph, fragment) in run.fragments {
                        let fragment = &mut paragraphs[paragraph].fragments[fragment];
                        fragment.font_size_half_points = run.props.size;
                        fragment.format = run.props.explicit_format();
                        fragment.style = style;
                    }
                }
                b"w:p" => {
                    if let Some(frame) = open_paragraphs.pop() {
                        let (alignment, layout, style) = sheet.paragraph_layout(
                            &frame.props,
                            &frame.mark,
                            &mut counters,
                            &mut fonts,
                        );
                        paragraphs[frame.index].alignment = alignment;
                        paragraphs[frame.index].layout = layout;
                        contextual[frame.index] = style;
                    }
                }
                b"w:tc" if table_depth == 1 => {
                    if let (Some(row), Some(cell)) =
                        (current_table_row.as_mut(), current_table_cell.take())
                    {
                        row.cells.push(cell);
                    }
                }
                b"w:tr" if table_depth == 1 => {
                    if let Some(row) = current_table_row.take() {
                        table_rows.push(row);
                    }
                }
                b"w:tbl" => {
                    table_depth = table_depth.saturating_sub(1);
                    if table_depth == 0 {
                        blocks.push(DocumentBlock::Table {
                            rows: std::mem::take(&mut table_rows),
                            grid_widths: std::mem::take(&mut table_grid_widths),
                        });
                    }
                }
                _ => {}
            },
            event @ (Event::Text(_) | Event::GeneralRef(_)) if in_text => {
                let value = text_part(&event)
                    .transpose()
                    .map_err(DocxError::InvalidDocumentXml)?
                    .unwrap_or_default();
                if let Some(fragment) = open_paragraphs
                    .last()
                    .and_then(|frame| paragraphs[frame.index].fragments.last_mut())
                {
                    fragment.text.push_str(&value);
                }
            }
            Event::CData(text) if in_text => {
                let value = std::str::from_utf8(text.as_ref())
                    .map_err(|error| DocxError::InvalidDocumentXml(error.to_string()))?;
                if let Some(fragment) = open_paragraphs
                    .last()
                    .and_then(|frame| paragraphs[frame.index].fragments.last_mut())
                {
                    fragment.text.push_str(value);
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    if !open_paragraphs.is_empty() {
        return Err(DocxError::InvalidDocumentXml("unterminated w:p".into()));
    }
    for index in 1..paragraphs.len() {
        if contextual[index - 1].style == contextual[index].style {
            if contextual[index - 1].enabled {
                paragraphs[index - 1].layout.after = 0;
            }
            if contextual[index].enabled {
                paragraphs[index].layout.before = 0;
            }
        }
    }
    let page = page_size.and_then(|size| document_page(&size, page_margins.as_ref()));
    if paragraphs.is_empty() && next_id == 0 {
        return Err(DocxError::InvalidDocumentXml(
            "no editable paragraphs or text fragments found".into(),
        ));
    }
    if paragraphs.len() > MAX_DOCX_PARAGRAPHS || blocks.len() > MAX_DOCX_PARAGRAPHS {
        return Err(DocxError::ResourceLimit(
            "document paragraph/block count exceeds the 100000 budget".into(),
        ));
    }
    let mut fragment_count = 0usize;
    let mut total_text = 0usize;
    for paragraph in &paragraphs {
        fragment_count = fragment_count.saturating_add(paragraph.fragments.len());
        if fragment_count > MAX_DOCX_FRAGMENTS {
            return Err(DocxError::ResourceLimit(
                "document fragment count exceeds the 500000 budget".into(),
            ));
        }
        for fragment in &paragraph.fragments {
            if fragment.text.len() > MAX_DOCX_FRAGMENT_BYTES {
                return Err(DocxError::ResourceLimit(
                    "a document text fragment exceeds 1 MiB".into(),
                ));
            }
            total_text = total_text.saturating_add(fragment.text.len());
            if total_text > MAX_DOCX_TEXT_BYTES {
                return Err(DocxError::ResourceLimit(
                    "document text exceeds the 16 MiB budget".into(),
                ));
            }
        }
    }
    Ok(DocumentModel {
        paragraphs,
        blocks,
        fonts,
        page,
    })
}

/// One output run's worth of a source text node.
struct FragmentPart<'a> {
    text: &'a str,
    edit: RunEdit,
}

/// Formatting that differs from the source run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct RunEdit {
    size: Option<u16>,
    format: Option<RunFormat>,
    /// Inherited attributes that need an explicit "off".
    cancel: RunFormat,
}

/// Group the model by source node. Ids must match the source exactly, otherwise
/// text would land in the wrong place.
fn fragment_parts<'a>(
    model: &'a DocumentModel,
    original: &DocumentModel,
) -> Result<Vec<Vec<FragmentPart<'a>>>, DocxError> {
    let mut sources: Vec<&TextFragment> = original
        .paragraphs
        .iter()
        .flat_map(|paragraph| &paragraph.fragments)
        .collect();
    sources.sort_by_key(|fragment| fragment.id);
    let mut parts: Vec<Vec<FragmentPart<'a>>> = sources.iter().map(|_| Vec::new()).collect();
    for fragment in model.paragraphs.iter().flat_map(|p| &p.fragments) {
        let source = sources.get(fragment.id).ok_or_else(|| {
            DocxError::InvalidDocumentXml("model contains more fragments than XML".into())
        })?;
        let size = fragment
            .font_size_half_points
            .filter(|size| Some(*size) != source.font_size_half_points);
        if size.is_some_and(|size| !(12..=144).contains(&size)) {
            return Err(DocxError::UnsafeSave("font size must be 6–72 pt".into()));
        }
        // An attribute the user switched off may still be on in the style. The
        // difference in the inherited part reveals it; an explicit "off" is
        // written then.
        let (was, now) = (source.style.format, fragment.style.format);
        let cancel = RunFormat {
            bold: was.bold && !now.bold,
            italic: was.italic && !now.italic,
            underline: was.underline && !now.underline,
            strike: was.strike && !now.strike,
        };
        let changed = fragment.format != source.format || cancel != RunFormat::default();
        parts[fragment.id].push(FragmentPart {
            text: &fragment.text,
            edit: RunEdit {
                size,
                format: changed.then_some(fragment.format),
                cancel,
            },
        });
    }
    if parts.iter().any(Vec::is_empty) {
        return Err(DocxError::InvalidDocumentXml(
            "model contains fewer fragments than XML".into(),
        ));
    }
    Ok(parts)
}

/// A source run while its content is copied. It may be written as several runs
/// when parts of its text got different formatting.
struct OutputRun {
    start: BytesStart<'static>,
    /// The original `w:rPr`, copied verbatim unless the run is edited.
    props: Vec<Event<'static>>,
    props_pending: bool,
    edit: RunEdit,
    sequence: TextSequence,
    /// The text written last ends with a break; a following w:t would be read
    /// as its continuation.
    ends_with_break: bool,
}

impl OutputRun {
    fn new(start: BytesStart<'static>, edit: RunEdit) -> Self {
        Self {
            start,
            props: Vec::new(),
            props_pending: true,
            edit,
            sequence: TextSequence::default(),
            ends_with_break: false,
        }
    }

    fn flush_props(&mut self, writer: &mut Writer<Vec<u8>>) -> Result<(), DocxError> {
        if std::mem::take(&mut self.props_pending) {
            write_run_properties(writer, &self.props, self.edit)?;
        }
        Ok(())
    }

    fn write_parts(
        &mut self,
        writer: &mut Writer<Vec<u8>>,
        node: &BytesStart<'_>,
        parts: &[FragmentPart<'_>],
        is_text: bool,
    ) -> Result<(), DocxError> {
        for (index, part) in parts.iter().enumerate() {
            if part.edit != self.edit {
                writer.write_event(Event::End(BytesEnd::new("w:r")))?;
                writer.write_event(Event::Start(self.start.borrow()))?;
                self.edit = part.edit;
                write_run_properties(writer, &self.props, self.edit)?;
                self.ends_with_break = false;
            }
            if index == 0 && is_text && self.ends_with_break {
                write_text_node(writer, node, "")?;
            }
            write_text_with_breaks(writer, node, part.text, index == 0 && is_text)?;
            self.ends_with_break = part.text.ends_with(['\n', '\t']);
        }
        Ok(())
    }
}

/// Rewrites text and the run properties changed by the editor. Everything else
/// in the document, including unknown elements, is copied through.
pub fn rewrite_document_xml(
    original_xml: &[u8],
    model: &DocumentModel,
    original: &DocumentModel,
) -> Result<Vec<u8>, DocxError> {
    let parts = fragment_parts(model, original)?;
    // A run starts with the properties of its first text, which avoids an
    // empty run before it.
    let mut first_edits: HashMap<usize, RunEdit> = HashMap::new();
    for fragment in original.paragraphs.iter().flat_map(|p| &p.fragments) {
        first_edits
            .entry(fragment.run_id)
            .or_insert(parts[fragment.id][0].edit);
    }
    let mut parts = parts.iter();
    let mut next_parts = || {
        parts.next().ok_or_else(|| {
            DocxError::InvalidDocumentXml("model contains fewer fragments than XML".into())
        })
    };
    let mut reader = Reader::from_reader(Cursor::new(original_xml));
    reader.config_mut().trim_text(false);
    let mut writer = Writer::new(Vec::new());
    let mut buffer = Vec::new();
    let mut in_text = false;
    let mut paragraph_props = 0usize;
    let mut run_index = 0usize;
    // Depth inside the w:rPr that is being collected.
    let mut props_depth = 0usize;
    let mut runs: Vec<OutputRun> = Vec::new();
    // Text directly inside a paragraph, without a run, is not formatted.
    let mut loose = OutputRun::new(BytesStart::new("w:r"), RunEdit::default());
    loose.props_pending = false;

    loop {
        let event = reader.read_event_into(&mut buffer)?;
        if let Some(run) = runs.last_mut().filter(|run| run.props_pending) {
            let is_props = |name: &[u8]| is_name(name, b"w:rPr");
            let collected = match &event {
                Event::Start(e) if props_depth > 0 || is_props(e.name().as_ref()) => {
                    props_depth += 1;
                    true
                }
                Event::End(_) if props_depth > 0 => {
                    props_depth -= 1;
                    true
                }
                Event::Empty(e) => props_depth > 0 || is_props(e.name().as_ref()),
                Event::Text(_) | Event::Comment(_) => true,
                _ => false,
            };
            if collected {
                run.props.push(event.into_owned());
                buffer.clear();
                continue;
            }
            run.flush_props(&mut writer)?;
        }
        let is_start = matches!(event, Event::Start(_));
        match event {
            Event::Start(ref start) | Event::Empty(ref start) => {
                let nested = !runs.is_empty();
                let run = runs.last_mut().unwrap_or(&mut loose);
                let is_text = is_name(start.name().as_ref(), b"w:t");
                let is_break =
                    !is_start && nested && paragraph_props == 0 && break_character(start).is_some();
                if is_text {
                    in_text = is_start;
                    if run.sequence.text() {
                        run.write_parts(&mut writer, start, next_parts()?, true)?;
                    }
                } else if is_break {
                    if run.sequence.line_break() {
                        let node = BytesStart::new("w:t");
                        run.write_parts(&mut writer, &node, next_parts()?, false)?;
                    }
                } else {
                    if paragraph_props == 0 {
                        run.sequence = TextSequence::Closed;
                        run.ends_with_break = false;
                    }
                    if is_start && is_name(start.name().as_ref(), b"w:pPr") {
                        paragraph_props += 1;
                    } else if is_start && is_name(start.name().as_ref(), b"w:r") {
                        let edit = first_edits.get(&run_index).copied().unwrap_or_default();
                        run_index += 1;
                        runs.push(OutputRun::new(start.to_owned().into_owned(), edit));
                    }
                    writer.write_event(event)?;
                }
            }
            Event::End(ref end) => {
                if is_name(end.name().as_ref(), b"w:t") {
                    in_text = false;
                } else {
                    if is_name(end.name().as_ref(), b"w:pPr") {
                        paragraph_props = paragraph_props.saturating_sub(1);
                    } else if is_name(end.name().as_ref(), b"w:r") {
                        runs.pop();
                    }
                    writer.write_event(event)?;
                }
            }
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) if in_text => {}
            Event::Eof => break,
            other => writer.write_event(other)?,
        }
        buffer.clear();
    }
    if parts.next().is_some() {
        return Err(DocxError::InvalidDocumentXml(
            "model contains more fragments than XML".into(),
        ));
    }
    Ok(writer.into_inner())
}

fn write_text_node(
    writer: &mut Writer<Vec<u8>>,
    start: &BytesStart<'_>,
    text: &str,
) -> Result<(), DocxError> {
    writer.write_event(Event::Start(text_node_start(start, text)?))?;
    writer.write_event(Event::Text(BytesText::new(text)))?;
    writer.write_event(Event::End(BytesEnd::new("w:t")))?;
    Ok(())
}

fn write_text_with_breaks(
    writer: &mut Writer<Vec<u8>>,
    start: &BytesStart<'_>,
    replacement: &str,
    keep_leading_node: bool,
) -> Result<(), DocxError> {
    let first_end = replacement.find(['\n', '\t']).unwrap_or(replacement.len());
    let (first, mut rest) = replacement.split_at(first_end);
    // An emptied fragment still needs one node to keep its identity.
    if keep_leading_node || !first.is_empty() || rest.is_empty() {
        write_text_node(writer, start, first)?;
    }
    while let Some(character) = rest.chars().next() {
        let element = if character == '\t' { "w:tab" } else { "w:br" };
        writer.write_event(Event::Empty(BytesStart::new(element)))?;
        rest = &rest[1..];
        let end = rest.find(['\n', '\t']).unwrap_or(rest.len());
        if end > 0 {
            write_text_node(writer, start, &rest[..end])?;
        }
        rest = &rest[end..];
    }
    Ok(())
}

fn text_node_start<'a>(
    start: &BytesStart<'a>,
    replacement: &str,
) -> Result<BytesStart<'static>, DocxError> {
    let mut updated = start.to_owned();
    // Word may otherwise strip spaces newly introduced by an edit/replacement.
    if replacement.starts_with(char::is_whitespace) || replacement.ends_with(char::is_whitespace) {
        updated.clear_attributes();
        for attribute in start.attributes() {
            let attribute =
                attribute.map_err(|error| DocxError::InvalidDocumentXml(error.to_string()))?;
            if attribute.key.as_ref() != b"xml:space" {
                updated.push_attribute(attribute);
            }
        }
        updated.push_attribute(("xml:space", "preserve"));
    }
    Ok(updated)
}

const FORMAT_ELEMENTS: [&str; 4] = ["w:b", "w:i", "w:u", "w:strike"];

/// Write a run's `w:rPr` (possibly absent) with the edit applied.
fn write_run_properties(
    writer: &mut Writer<Vec<u8>>,
    props: &[Event<'static>],
    edit: RunEdit,
) -> Result<(), DocxError> {
    if edit == RunEdit::default() {
        for event in props {
            writer.write_event(event.borrow())?;
        }
        return Ok(());
    }
    let flags = |format: RunFormat| [format.bold, format.italic, format.underline, format.strike];
    let wanted = edit.format.map(flags);
    // Also set below for elements that are dropped while they were on.
    let mut write_off = flags(edit.cancel);
    // Elements already holding the wanted value are kept, so for instance a
    // dotted underline survives switching bold.
    let mut kept = [false; 4];
    let mut copied: Vec<&Event<'static>> = Vec::new();
    let mut change: Vec<&Event<'static>> = Vec::new();
    let mut depth = 0usize;
    let mut skipping = false;
    for event in props {
        let (opens, closes) = (
            matches!(event, Event::Start(_)),
            matches!(event, Event::End(_)),
        );
        depth -= usize::from(closes);
        let at = depth;
        depth += usize::from(opens);
        if at == 0 {
            // The w:rPr element itself is written below.
            continue;
        }
        if at == 1 {
            skipping = false;
            if let Event::Start(e) | Event::Empty(e) = event {
                let name = e.name();
                let index = FORMAT_ELEMENTS
                    .iter()
                    .position(|element| element.as_bytes() == name.as_ref());
                if let (Some(index), Some(wanted)) = (index, wanted) {
                    if !opens && flag(e) == wanted[index] {
                        kept[index] = true;
                    } else {
                        skipping = true;
                        write_off[index] = true;
                    }
                } else if edit.size.is_some() && name.as_ref() == b"w:sz" {
                    skipping = true;
                } else if name.as_ref() == b"w:rPrChange" || !change.is_empty() {
                    // Tracked old formatting must stay the last child.
                    change.push(event);
                    continue;
                }
            }
        }
        if skipping {
            continue;
        }
        if change.is_empty() {
            copied.push(event);
        } else {
            change.push(event);
        }
    }
    writer.write_event(Event::Start(BytesStart::new("w:rPr")))?;
    for event in copied {
        writer.write_event(event.borrow())?;
    }
    for (index, enabled) in wanted.into_iter().flatten().enumerate() {
        if kept[index] || !(enabled || write_off[index]) {
            continue;
        }
        let name = FORMAT_ELEMENTS[index];
        let mut element = BytesStart::new(name);
        match (name, enabled) {
            ("w:u", true) => element.push_attribute(("w:val", "single")),
            ("w:u", false) => element.push_attribute(("w:val", "none")),
            // An explicit "off" also wins over a bold paragraph style.
            (_, false) => element.push_attribute(("w:val", "0")),
            (_, true) => {}
        }
        writer.write_event(Event::Empty(element))?;
    }
    if let Some(size) = edit.size {
        let mut element = BytesStart::new("w:sz");
        element.push_attribute(("w:val", size.to_string().as_str()));
        writer.write_event(Event::Empty(element))?;
    }
    for event in change {
        writer.write_event(event.borrow())?;
    }
    writer.write_event(Event::End(BytesEnd::new("w:rPr")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t xml:space="preserve">Hello </w:t></w:r><w:r><w:t>world</w:t></w:r></w:p></w:body></w:document>"#;

    fn rewrite(xml: &[u8], model: &DocumentModel) -> Result<Vec<u8>, DocxError> {
        super::rewrite_document_xml(xml, model, &parse_document_xml(xml)?)
    }

    fn whole(model: &DocumentModel) -> (DocPosition, DocPosition) {
        (DocPosition::default(), model.end())
    }

    /// Format the whole paragraph text that came from one source node.
    fn set_format(model: &mut DocumentModel, id: usize, format: RunFormat) -> bool {
        let (paragraph, start, length) = model
            .paragraphs
            .iter()
            .enumerate()
            .find_map(|(index, paragraph)| {
                let mut start = 0;
                paragraph.fragments.iter().find_map(|fragment| {
                    let length = fragment.text.chars().count();
                    start += length;
                    (fragment.id == id).then_some((index, start - length, length))
                })
            })
            .unwrap();
        let at = |offset| DocPosition { paragraph, offset };
        model.format_range(
            at(start),
            at(start + length),
            FormatChange {
                size: None,
                bold: Some(format.bold),
                italic: Some(format.italic),
                underline: Some(format.underline),
                strike: Some(format.strike),
            },
        )
    }

    fn resize(model: &mut DocumentModel, size: u16) -> bool {
        let (start, end) = whole(model);
        let size = Some(size);
        model.format_range(
            start,
            end,
            FormatChange {
                size,
                ..Default::default()
            },
        )
    }

    fn fixture(path: &Path) {
        fixture_with_parts(path, XML.as_bytes(), &[]);
    }

    fn fixture_with_parts(path: &Path, document_xml: &[u8], extra_parts: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file("[Content_Types].xml", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"<Types/>").unwrap();
        zip.start_file(DOCUMENT_XML, SimpleFileOptions::default())
            .unwrap();
        zip.write_all(document_xml).unwrap();
        zip.start_file("word/media/keep.bin", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(&[1, 2, 3, 4]).unwrap();
        for (name, bytes) in extra_parts {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn parses_fragments_in_xml_order() {
        let model = parse_document_xml(XML.as_bytes()).unwrap();
        assert_eq!(model.paragraphs[0].fragments[0].text, "Hello ");
        assert_eq!(model.paragraphs[0].fragments[1].text, "world");
        assert_eq!(model.blocks, vec![DocumentBlock::Paragraph(0)]);
    }

    #[test]
    fn keeps_table_cell_boundaries_for_display() {
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Left</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Right</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let model = parse_document_xml(xml.as_bytes()).unwrap();
        assert_eq!(
            model.blocks,
            vec![DocumentBlock::Table {
                rows: vec![TableRow {
                    cells: vec![vec![0], vec![1]]
                }],
                grid_widths: vec![],
            }]
        );
    }

    #[test]
    fn reads_table_grid_column_widths() {
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:tbl><w:tblGrid><w:gridCol w:w="2000"/><w:gridCol w:w="4000"/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>Left</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Right</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let model = parse_document_xml(xml.as_bytes()).unwrap();
        assert!(matches!(
            &model.blocks[0],
            DocumentBlock::Table { grid_widths, .. } if grid_widths == &[2000, 4000]
        ));
    }

    #[test]
    fn keeps_explicit_page_breaks_for_display() {
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>First</w:t><w:br w:type="page"/></w:r></w:p><w:p><w:r><w:t>Second</w:t></w:r></w:p></w:body></w:document>"#;
        let model = parse_document_xml(xml.as_bytes()).unwrap();
        assert!(model.paragraphs[0].page_break_after);
        assert!(!model.paragraphs[1].page_break_after);
    }

    #[test]
    fn keeps_centered_paragraph_alignment() {
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:t>Title</w:t></w:r></w:p></w:body></w:document>"#;
        let model = parse_document_xml(xml.as_bytes()).unwrap();
        assert_eq!(model.paragraphs[0].alignment, ParagraphAlignment::Center);
    }

    #[test]
    fn rewrites_text_without_damaging_attributes() {
        let mut model = parse_document_xml(XML.as_bytes()).unwrap();
        model.fragment_mut(1).unwrap().text = "XML & ZIP".into();
        let rewritten = rewrite(XML.as_bytes(), &model).unwrap();
        let text = String::from_utf8(rewritten).unwrap();
        assert!(text.contains("xml:space=\"preserve\""));
        assert!(text.contains("XML &amp; ZIP"));
        assert_eq!(parse_document_xml(text.as_bytes()).unwrap(), model);
    }

    #[test]
    fn deleted_text_nodes_keep_their_identity_after_save_and_reopen() {
        let mut model = parse_document_xml(XML.as_bytes()).unwrap();
        model.fragment_mut(0).unwrap().text.clear();
        let rewritten = rewrite(XML.as_bytes(), &model).unwrap();
        assert_eq!(parse_document_xml(&rewritten).unwrap(), model);
    }

    #[test]
    fn empty_text_nodes_can_be_edited_without_shifting_later_fragment_ids() {
        let xml = br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t/><w:t></w:t><w:t>Third</w:t></w:r></w:p></w:body></w:document>"#;
        let mut model = parse_document_xml(xml).unwrap();
        assert_eq!(model.paragraphs[0].fragments.len(), 3);
        model.fragment_mut(0).unwrap().text = " First ".into();
        model.fragment_mut(1).unwrap().text = "Second".into();
        let rewritten = rewrite(xml, &model).unwrap();
        assert_eq!(parse_document_xml(&rewritten).unwrap(), model);
        assert!(String::from_utf8(rewritten)
            .unwrap()
            .contains("xml:space=\"preserve\""));
    }

    #[test]
    fn newly_inserted_edge_spaces_are_preserved_for_word_readers() {
        let xml = XML.replace(" xml:space=\"preserve\"", "");
        let mut model = parse_document_xml(xml.as_bytes()).unwrap();
        model.fragment_mut(1).unwrap().text = " replacement ".into();
        let rewritten = rewrite(xml.as_bytes(), &model).unwrap();
        let output = String::from_utf8(rewritten).unwrap();
        assert!(output.contains("<w:t xml:space=\"preserve\"> replacement </w:t>"));
        assert_eq!(parse_document_xml(output.as_bytes()).unwrap(), model);
    }

    #[test]
    fn reads_explicit_run_size_and_updates_it() {
        let xml = br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:rPr><w:b/><w:sz w:val="24"/></w:rPr><w:t>Hello</w:t><w:t>world</w:t></w:r></w:p></w:body></w:document>"#;
        let mut model = parse_document_xml(xml).unwrap();
        assert_eq!(
            model.paragraphs[0].fragments[0].font_size_half_points,
            Some(24)
        );
        assert_eq!(
            model.paragraphs[0].fragments[1].font_size_half_points,
            Some(24)
        );
        assert!(resize(&mut model, 36));
        assert_eq!(
            model.paragraphs[0].fragments[1].font_size_half_points,
            Some(36)
        );
        let rewritten = rewrite(xml, &model).unwrap();
        let output = String::from_utf8(rewritten.clone()).unwrap();
        assert!(output.contains("<w:b/>") || output.contains("<w:b />"));
        assert!(output.contains("w:sz w:val=\"36\""));
        let roundtrip = parse_document_xml(&rewritten).unwrap();
        assert_eq!(
            roundtrip.paragraphs[0].fragments[0].font_size_half_points,
            Some(36)
        );
    }

    #[test]
    fn inserts_missing_run_properties_without_touching_unicode() {
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Русский текст ✓</w:t></w:r></w:p></w:body></w:document>"#;
        let mut model = parse_document_xml(xml.as_bytes()).unwrap();
        assert!(resize(&mut model, 28));
        let rewritten = rewrite(xml.as_bytes(), &model).unwrap();
        let roundtrip = parse_document_xml(&rewritten).unwrap();
        assert_eq!(roundtrip.paragraphs[0].fragments[0].text, "Русский текст ✓");
        assert_eq!(
            roundtrip.paragraphs[0].fragments[0].font_size_half_points,
            Some(28)
        );
    }

    #[test]
    fn safe_save_keeps_package_parts_and_writes_backup() {
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("input.docx");
        let output = folder.path().join("output.docx");
        fixture(&input);
        fixture(&output);
        let mut package = DocxPackage::open(&input).unwrap();
        package.model.fragment_mut(0).unwrap().text = "Updated ".into();
        package.save_as(&output).unwrap();
        let reloaded = DocxPackage::open(&output).unwrap();
        assert_eq!(reloaded.model.paragraphs[0].fragments[0].text, "Updated ");
        let mut archive = ZipArchive::new(File::open(&output).unwrap()).unwrap();
        let mut media = Vec::new();
        archive
            .by_name("word/media/keep.bin")
            .unwrap()
            .read_to_end(&mut media)
            .unwrap();
        assert_eq!(media, [1, 2, 3, 4]);
        assert!(output.with_extension("docx.bak").exists());
    }

    #[test]
    fn opens_supported_embedded_raster_for_printing() {
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("image.docx");
        let png = include_bytes!("officeart_test.png");
        let drawing = r#"<w:p><w:r><w:drawing><wp:inline><wp:extent cx="914400" cy="457200"/><a:graphic><a:blip r:embed="image"/></a:graphic></wp:inline></w:drawing></w:r></w:p>"#;
        let xml = format!(
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><w:body><w:p><w:r><w:t>Before</w:t></w:r></w:p>{drawing}{drawing}</w:body></w:document>"#
        );
        let rels = br#"<Relationships><Relationship Id="image" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/image1.png"/></Relationships>"#;
        fixture_with_parts(
            &input,
            xml.as_bytes(),
            &[
                ("word/media/image1.png", png),
                ("word/media/unused.png", png),
                ("word/_rels/document.xml.rels", rels),
            ],
        );

        let package = DocxPackage::open(&input).unwrap();
        assert_eq!(
            package.images,
            vec![
                DocxImage {
                    bytes: png.to_vec(),
                    paragraph_index: 1,
                    extent_emu: Some((914400, 457200))
                },
                DocxImage {
                    bytes: png.to_vec(),
                    paragraph_index: 2,
                    extent_emu: Some((914400, 457200))
                }
            ]
        );
    }

    #[test]
    fn image_relationships_cannot_escape_the_docx_package() {
        assert_eq!(
            image_part_name("media/picture.png").as_deref(),
            Some("word/media/picture.png")
        );
        assert_eq!(
            image_part_name("/word/media/picture.jpg").as_deref(),
            Some("word/media/picture.jpg")
        );
        for path in [
            "../../private.png",
            "media/../../../private.png",
            "https://example.test/image.png",
            "C:\\private.png",
            "media/drawing.svg",
        ] {
            assert!(
                image_part_name(path).is_none(),
                "accepted unsafe/unsupported path {path}"
            );
        }
    }

    #[test]
    fn roundtrip_edit_preserves_unknown_parts_and_malformed_relationships() {
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("input.docx");
        let output = folder.path().join("output.docx");
        let relationship = b"this is deliberately not XML";
        let unknown_part = b"opaque custom payload";
        fixture_with_parts(
            &input,
            XML.as_bytes(),
            &[
                ("word/_rels/document.xml.rels", relationship.as_slice()),
                ("word/custom/unknown.bin", unknown_part.as_slice()),
            ],
        );

        let mut package = DocxPackage::open(&input).unwrap();
        package.model.fragment_mut(1).unwrap().text = "changed ✓".into();
        package.save_as(&output).unwrap();

        let reopened = DocxPackage::open(&output).unwrap();
        assert_eq!(reopened.model.fragment(1).unwrap().text, "changed ✓");
        let mut archive = ZipArchive::new(File::open(&output).unwrap()).unwrap();
        for (name, expected) in [
            ("word/_rels/document.xml.rels", relationship.as_slice()),
            ("word/custom/unknown.bin", unknown_part.as_slice()),
        ] {
            let mut actual = Vec::new();
            archive
                .by_name(name)
                .unwrap()
                .read_to_end(&mut actual)
                .unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn missing_relationships_do_not_block_a_safe_roundtrip() {
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("input.docx");
        let output = folder.path().join("output.docx");
        fixture(&input);

        let mut package = DocxPackage::open(&input).unwrap();
        package.model.fragment_mut(0).unwrap().text = "Updated ".into();
        package.save_as(&output).unwrap();

        assert_eq!(
            DocxPackage::open(&output)
                .unwrap()
                .model
                .fragment(0)
                .unwrap()
                .text,
            "Updated "
        );
    }

    #[test]
    fn external_change_cancels_overwrite_and_keeps_original_bytes() {
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("input.docx");
        fixture(&input);
        let package = DocxPackage::open(&input).unwrap();
        let external_xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>External change</w:t></w:r></w:p></w:body></w:document>"#;
        fixture_with_parts(&input, external_xml.as_bytes(), &[]);
        let externally_changed_bytes = fs::read(&input).unwrap();

        assert!(matches!(
            package.save_as(&input),
            Err(DocxError::SourceChanged)
        ));
        assert_eq!(fs::read(&input).unwrap(), externally_changed_bytes);
        assert!(!input.with_extension("docx.bak").exists());
    }

    #[test]
    fn repeated_saves_of_our_own_changes_do_not_look_like_an_external_conflict() {
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("input.docx");
        fixture(&input);
        let mut package = DocxPackage::open(&input).unwrap();
        package.model.fragment_mut(0).unwrap().text = "First save ".into();
        package.save(&input).unwrap();
        package.model.fragment_mut(0).unwrap().text = "Second save ".into();
        package.save(&input).unwrap();
        assert_eq!(
            DocxPackage::open(&input)
                .unwrap()
                .model
                .fragment(0)
                .unwrap()
                .text,
            "Second save "
        );
    }

    #[test]
    fn saving_a_copy_after_an_external_change_preserves_the_opened_package_parts() {
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("input.docx");
        let output = folder.path().join("my-copy.docx");
        fixture_with_parts(
            &input,
            XML.as_bytes(),
            &[("word/custom/state.bin", b"opened state")],
        );
        let mut package = DocxPackage::open(&input).unwrap();
        package.model.fragment_mut(0).unwrap().text = "My unsaved edit ".into();
        fixture_with_parts(
            &input,
            XML.as_bytes(),
            &[("word/custom/state.bin", b"external state")],
        );
        let external = fs::read(&input).unwrap();
        package.save_as(&output).unwrap();
        assert_eq!(fs::read(&input).unwrap(), external);
        let mut archive = ZipArchive::new(File::open(&output).unwrap()).unwrap();
        let mut content = Vec::new();
        archive
            .by_name("word/custom/state.bin")
            .unwrap()
            .read_to_end(&mut content)
            .unwrap();
        assert_eq!(content, b"opened state");
    }

    #[test]
    fn save_copy_still_works_after_the_original_file_is_removed() {
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("removed.docx");
        let copy = folder.path().join("copy.docx");
        fixture(&input);
        fixture(&copy);
        let mut package = DocxPackage::open(&input).unwrap();
        package.model.fragment_mut(0).unwrap().text = "Still available in memory ".into();
        fs::remove_file(&input).unwrap();
        package.save(&copy).unwrap();
        assert!(!input.exists());
        assert_eq!(package.source_path(), copy);
        assert_eq!(
            DocxPackage::open(&copy)
                .unwrap()
                .model
                .fragment(0)
                .unwrap()
                .text,
            "Still available in memory "
        );
        assert!(copy.with_extension("docx.bak").exists());
    }

    #[test]
    fn write_error_leaves_the_source_document_untouched() {
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("input.docx");
        fixture(&input);
        let original = fs::read(&input).unwrap();
        let package = DocxPackage::open(&input).unwrap();
        let output = folder.path().join("missing-parent").join("output.docx");

        assert!(package.save_as(&output).is_err());
        assert_eq!(fs::read(&input).unwrap(), original);
    }

    #[test]
    fn save_does_not_overwrite_an_existing_backup() {
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("input.docx");
        let output = folder.path().join("output.docx");
        fixture(&input);
        fixture(&output);
        let backup = output.with_extension("docx.bak");
        fs::write(&backup, b"older backup remains intact").unwrap();

        let mut package = DocxPackage::open(&input).unwrap();
        package.model.fragment_mut(0).unwrap().text = "Updated ".into();
        package.save_as(&output).unwrap();

        assert_eq!(fs::read(&backup).unwrap(), b"older backup remains intact");
        assert!(backup.with_file_name("output.docx.bak.1").exists());
    }

    #[test]
    fn corrupt_zip_and_invalid_document_xml_are_rejected() {
        let folder = tempfile::tempdir().unwrap();
        let corrupt = folder.path().join("corrupt.docx");
        fs::write(&corrupt, b"not a ZIP").unwrap();
        assert!(DocxPackage::open(&corrupt).is_err());

        let invalid_xml = folder.path().join("invalid-xml.docx");
        fixture_with_parts(&invalid_xml, b"<w:document><w:p>", &[]);
        let error = match DocxPackage::open(&invalid_xml) {
            Ok(_) => panic!("invalid XML unexpectedly opened"),
            Err(error) => error,
        };
        assert!(
            matches!(error, DocxError::Xml(_) | DocxError::InvalidDocumentXml(_)),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn unsafe_package_paths_are_rejected_before_copying() {
        assert!(!is_safe_package_part("../outside.xml"));
        assert!(!is_safe_package_part("word\\document.xml"));
        assert!(!is_safe_package_part("/absolute.xml"));
        assert!(is_safe_package_part("word/document.xml"));
    }

    #[test]
    fn package_file_size_limit_is_checked_before_zip_parsing() {
        let folder = tempfile::tempdir().unwrap();
        let oversized = folder.path().join("oversized.docx");
        let file = File::create(&oversized).unwrap();
        file.set_len(MAX_DOCX_PACKAGE_BYTES + 1).unwrap();
        drop(file);

        assert!(matches!(
            DocxPackage::open(&oversized),
            Err(DocxError::ResourceLimit(_))
        ));
    }

    #[test]
    fn bulk_font_change_including_table_runs_roundtrips() {
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Русский ✓</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:rPr><w:sz w:val="20"/></w:rPr><w:t>Cell</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#;
        let mut model = parse_document_xml(xml.as_bytes()).unwrap();
        assert!(resize(&mut model, 36));
        assert!(!resize(&mut model, 36));
        let rewritten = rewrite(xml.as_bytes(), &model).unwrap();
        let reparsed = parse_document_xml(&rewritten).unwrap();
        assert_eq!(reparsed.paragraphs[0].fragments[0].text, "Русский ✓");
        assert!(reparsed
            .paragraphs
            .iter()
            .flat_map(|p| p.fragments.iter())
            .all(|f| f.font_size_half_points == Some(36)));
        let (start, end) = whole(&reparsed);
        assert_eq!(reparsed.range_format(start, end).0, Some(36));
    }
    #[test]
    fn line_breaks_are_parsed_rewritten_and_round_trip_as_text() {
        let xml = br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>One</w:t><w:br/><w:t>Two</w:t><w:br/><w:t>Three</w:t></w:r></w:p></w:body></w:document>"#;
        let model = parse_document_xml(xml).unwrap();
        let text = model
            .paragraphs
            .iter()
            .flat_map(|paragraph| paragraph.fragments.iter())
            .map(|fragment| fragment.text.as_str())
            .collect::<String>();
        assert_eq!(text, "One\nTwo\nThree");

        let rewritten = rewrite(xml, &model).unwrap();
        let rewritten_text = String::from_utf8_lossy(&rewritten);
        assert!(rewritten_text.contains("<w:br/>"));
        let reparsed = parse_document_xml(&rewritten).unwrap();
        let reparsed_text = reparsed
            .paragraphs
            .iter()
            .flat_map(|paragraph| paragraph.fragments.iter())
            .map(|fragment| fragment.text.as_str())
            .collect::<String>();
        assert_eq!(reparsed_text, "One\nTwo\nThree");
        assert_eq!(reparsed_text.matches('\n').count(), 2);
    }
    #[test]
    fn run_formatting_is_parsed_edited_and_round_tripped() {
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:rPr><w:b/><w:i/><w:u w:val="single"/><w:strike/></w:rPr><w:t>Styled</w:t></w:r></w:p></w:body></w:document>"#;
        let mut model = parse_document_xml(xml.as_bytes()).unwrap();
        let format = model.paragraphs[0].fragments[0].format;
        assert!(format.bold && format.italic && format.underline && format.strike);
        assert!(set_format(
            &mut model,
            0,
            RunFormat {
                bold: false,
                italic: true,
                underline: false,
                strike: true
            }
        ));
        let rewritten = rewrite(xml.as_bytes(), &model).unwrap();
        let reparsed = parse_document_xml(&rewritten).unwrap();
        let format = reparsed.paragraphs[0].fragments[0].format;
        assert!(!format.bold && format.italic && !format.underline && format.strike);
        let text = String::from_utf8_lossy(&rewritten);
        assert!(!text.contains("<w:b/>"));
        assert!(text.contains("<w:i/>"));
        assert!(text.contains("<w:strike/>"));
    }

    fn body(content: &str) -> String {
        format!(
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"><w:body>{content}</w:body></w:document>"#
        )
    }

    fn package_with(content: &str, parts: &[(&str, &[u8])]) -> (tempfile::TempDir, DocxPackage) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("source.docx");
        fixture_with_parts(&path, body(content).as_bytes(), parts);
        let package = DocxPackage::open(&path).unwrap();
        (folder, package)
    }

    #[test]
    fn official_letter_formatting_is_resolved_from_styles_and_strict_names() {
        let styles = br#"<w:styles><w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="Times New Roman"/></w:rPr></w:rPrDefault></w:docDefaults><w:style w:type="paragraph" w:styleId="Normal" w:default="1"><w:pPr><w:spacing w:before="0" w:after="40"/><w:jc w:val="start"/></w:pPr><w:rPr><w:sz w:val="20"/></w:rPr></w:style><w:style w:type="paragraph" w:styleId="Heading1"><w:basedOn w:val="Normal"/><w:rPr><w:b/><w:sz w:val="32"/></w:rPr></w:style><w:style w:type="character" w:styleId="Hyperlink"><w:rPr><w:color w:val="0000FF"/><w:u w:val="single"/></w:rPr></w:style></w:styles>"#;
        let (_folder, package) = package_with(
            r#"<w:p><w:pPr><w:pStyle w:val="Normal"/><w:spacing w:lineRule="atLeast" w:line="0"/><w:ind w:firstLine="227"/><w:jc w:val="both"/><w:rPr><w:b/></w:rPr></w:pPr><w:r><w:rPr><w:sz w:val="24"/></w:rPr><w:t>Text</w:t></w:r></w:p><w:p><w:pPr><w:pStyle w:val="Heading1"/><w:ind w:start="100" w:end="50"/><w:jc w:val="end"/></w:pPr><w:r><w:t>Head</w:t></w:r></w:p><w:p><w:r><w:rPr><w:rStyle w:val="Hyperlink"/><w:color w:val="000000"/><w:u w:val="none"/></w:rPr><w:t>Link</w:t></w:r></w:p><w:p/><w:sectPr><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:left="567" w:right="567" w:top="567" w:bottom="777"/></w:sectPr>"#,
            &[("word/styles.xml", styles)],
        );
        let model = &package.model;
        let [text, head, link, empty] = model.paragraphs.as_slice() else {
            panic!("a self-closed empty paragraph is still a line");
        };
        assert_eq!(text.alignment, ParagraphAlignment::Justify);
        assert_eq!((text.layout.first_line, text.layout.after), (227, 40));
        assert_eq!(
            (text.layout.line, text.layout.line_rule),
            (0, LineRule::AtLeast)
        );
        assert_eq!(text.fragments[0].size_half_points(), Some(24));
        assert!(!text.fragments[0].visible_format().bold);
        let font = text.fragments[0].style.font.unwrap();
        assert_eq!(model.fonts[usize::from(font)], "Times New Roman");
        assert_eq!(head.alignment, ParagraphAlignment::Right);
        assert_eq!((head.layout.left, head.layout.right), (100, 50));
        assert_eq!(head.fragments[0].font_size_half_points, None);
        assert_eq!(head.fragments[0].size_half_points(), Some(32));
        assert!(head.fragments[0].visible_format().bold);
        assert!(
            !head.fragments[0].format.bold,
            "Save must not see it as an edit"
        );
        assert!(!link.fragments[0].visible_format().underline);
        assert_eq!(link.fragments[0].style.color, Some([0, 0, 0]));
        assert!(empty.fragments.is_empty());
        let page = model.page.unwrap();
        assert_eq!((page.left, page.bottom, page.landscape), (567, 777, false));
    }

    #[test]
    fn typing_line_breaks_and_tabs_can_be_saved_repeatedly() {
        let (_folder, mut package) = package_with(
            "<w:p><w:r><w:t>One</w:t><w:t>Two</w:t></w:r><w:r><w:t>Three</w:t></w:r></w:p>",
            &[],
        );
        let path = package.source_path().to_path_buf();
        for (index, text) in ["One\n", "\n\tTwo\n", ""].into_iter().enumerate() {
            package.model.fragment_mut(index).unwrap().text = text.into();
            let expected = package.model.clone();
            package.save(&path).unwrap();
            assert!(package.model.same_content(&expected), "{:?}", package.model);
        }
        // An undo snapshot taken before Save still fits the saved document.
        package.model.fragment_mut(1).unwrap().text = "Two".into();
        package.save(&path).unwrap();
        assert_eq!(package.model.paragraphs[0].text(), "One\nTwo");
    }

    #[test]
    fn breaks_and_tabs_before_the_first_text_are_shown_and_saved() {
        let (_folder, mut package) = package_with(
            r#"<w:p><w:pPr><w:tabs><w:tab w:val="clear" w:pos="720"/><w:tab w:val="left" w:pos="4511"/></w:tabs></w:pPr><w:r><w:br/><w:t>A</w:t><w:tab/><w:t>B</w:t></w:r><w:r><w:tab/></w:r><w:r><w:br w:type="column"/><w:t>C</w:t></w:r></w:p>"#,
            &[],
        );
        assert_eq!(package.model.paragraphs[0].text(), "\nA\tB\tC");
        assert_eq!(package.model.paragraphs[0].layout.tabs, [4511]);
        let path = package.source_path().to_path_buf();
        package.model.fragment_mut(2).unwrap().text = "D".into();
        package.save(&path).unwrap();
        assert_eq!(package.model.paragraphs[0].text(), "\nA\tB\tD");
        let xml = String::from_utf8(package.original_document_xml.clone()).unwrap();
        assert!(xml.contains(r#"<w:br w:type="column"/>"#));
        assert!(xml.contains(r#"<w:tab w:val="left" w:pos="4511"/>"#));
        assert_eq!(xml.matches("<w:tab/>").count(), 2);
    }

    #[test]
    fn text_boxes_open_once_and_survive_formatting_edits() {
        let inner = "<w:txbxContent><w:p><w:r><w:t>Box</w:t></w:r></w:p></w:txbxContent>";
        let (_folder, mut package) = package_with(
            &format!("<w:p><w:r><w:t>Before</w:t><mc:AlternateContent><mc:Choice>{inner}</mc:Choice><mc:Fallback>{inner}</mc:Fallback></mc:AlternateContent><w:t>After</w:t></w:r></w:p><w:p><w:r><w:t>Next</w:t></w:r></w:p>"),
            &[],
        );
        assert_eq!(package.model.paragraphs[0].text(), "BeforeAfter");
        let shown: Vec<_> = package
            .model
            .blocks
            .iter()
            .map(|block| match block {
                DocumentBlock::Paragraph(index) => package.model.paragraphs[*index].text(),
                DocumentBlock::Table { .. } => unreachable!(),
            })
            .collect();
        assert_eq!(shown, ["BeforeAfter", "Box", "Next"]);
        let bold = RunFormat {
            bold: true,
            ..Default::default()
        };
        for text in ["Before", "Next"] {
            let id = package
                .model
                .paragraphs
                .iter()
                .flat_map(|p| &p.fragments)
                .find(|f| f.text == text)
                .unwrap()
                .id;
            assert!(set_format(&mut package.model, id, bold));
        }
        let path = package.source_path().to_path_buf();
        package.save(&path).unwrap();
        let formats: Vec<_> = package
            .model
            .paragraphs
            .iter()
            .flat_map(|p| &p.fragments)
            .map(|f| (f.text.as_str(), f.format.bold))
            .collect();
        assert_eq!(
            formats,
            [
                ("Before", true),
                ("After", false),
                ("Box", false),
                ("Box", false),
                ("Next", true)
            ]
        );
    }

    #[test]
    fn nested_tables_do_not_destroy_the_outer_row() {
        let xml = body("<w:tbl><w:tr><w:tc><w:p><w:r><w:t>A</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>B</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:p/></w:tc><w:tc><w:p><w:r><w:t>C</w:t></w:r></w:p></w:tc></w:tr></w:tbl>");
        let model = parse_document_xml(xml.as_bytes()).unwrap();
        assert_eq!(
            model.blocks,
            [DocumentBlock::Table {
                rows: vec![TableRow {
                    cells: vec![vec![0, 1, 2], vec![3]]
                }],
                grid_widths: vec![],
            }]
        );
    }

    #[test]
    fn format_edits_keep_unrelated_run_properties() {
        let xml = body(
            r#"<w:p><w:r><w:rPr><w:b w:val="0"/><w:u w:val="dotted"/><w:rPrChange><w:rPr><w:i/></w:rPr></w:rPrChange></w:rPr><w:t>X</w:t></w:r></w:p>"#,
        );
        let mut model = parse_document_xml(xml.as_bytes()).unwrap();
        let mut format = model.paragraphs[0].fragments[0].format;
        assert!(!format.italic, "tracked old formatting is not current");
        format.strike = true;
        assert!(set_format(&mut model, 0, format));
        let output = rewrite(xml.as_bytes(), &model).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains(r#"<w:rPr><w:b w:val="0"/><w:u w:val="dotted"/><w:strike/><w:rPrChange><w:rPr><w:i/></w:rPr></w:rPrChange></w:rPr>"#), "{output}");
        // Switching off bold must hold even where the style is bold.
        let xml = body("<w:p><w:r><w:rPr><w:b/></w:rPr><w:t>X</w:t></w:r></w:p>");
        let mut model = parse_document_xml(xml.as_bytes()).unwrap();
        assert!(set_format(&mut model, 0, RunFormat::default()));
        let output = rewrite(xml.as_bytes(), &model).unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .contains(r#"<w:b w:val="0"/>"#));
    }

    #[test]
    fn paragraph_edits_stay_in_the_run_they_touch() {
        let xml = body("<w:p><w:r><w:t>Один </w:t></w:r><w:r><w:t>два</w:t></w:r><w:r><w:t> три</w:t></w:r></w:p>");
        let original = parse_document_xml(xml.as_bytes()).unwrap().paragraphs[0].clone();
        let edited = |text: &str| {
            let mut paragraph = original.clone();
            paragraph.set_text(text);
            assert_eq!(paragraph.fragments.len(), 3);
            paragraph
                .fragments
                .into_iter()
                .map(|f| f.text)
                .collect::<Vec<_>>()
        };
        assert_eq!(edited("Один дваX три"), ["Один ", "дваX", " три"]);
        assert_eq!(edited("XОдин два три"), ["XОдин ", "два", " три"]);
        assert_eq!(edited("Один два три!"), ["Один ", "два", " три!"]);
        assert_eq!(edited("ОдZри"), ["ОдZ", "", "ри"]);
        assert_eq!(edited(""), ["", "", ""]);
        assert_eq!(edited("Один два\u{b} три"), ["Один ", "два", " три"]);
    }

    #[test]
    fn xml_entities_survive_reading_editing_and_saving() {
        let source =
            "A &amp; B &lt;c&gt; &quot;d&quot; &apos;&#1071;&#x416; <![CDATA[<x> & y]]>&amp;amp;";
        let decoded = "A & B <c> \"d\" 'ЯЖ <x> & y&amp;";
        let (_folder, mut package) = package_with(
            &format!(
                r#"<w:p><w:r><w:t>{source}</w:t></w:r><w:r><w:instrText>IF 1 &lt; 2 &amp; 3</w:instrText></w:r><w:r><w:t>&amp;</w:t></w:r></w:p>"#
            ),
            &[],
        );
        assert_eq!(package.model.fragment(0).unwrap().text, decoded);
        assert_eq!(package.model.fragment(1).unwrap().text, "&");
        let path = package.source_path().to_path_buf();
        // Repeated saves must neither drop, double nor re-escape entities.
        for _ in 0..3 {
            package.save(&path).unwrap();
            assert_eq!(package.model.paragraphs[0].text(), format!("{decoded}&"));
        }
        package.model.fragment_mut(1).unwrap().text = "<&>\n&lt;".into();
        package.save(&path).unwrap();
        assert_eq!(package.model.fragment(1).unwrap().text, "<&>\n&lt;");
        let xml = String::from_utf8(package.original_document_xml.clone()).unwrap();
        assert!(xml.contains("<w:instrText>IF 1 &lt; 2 &amp; 3</w:instrText>"));
        let unknown = body("<w:p><w:r><w:t>&unknown;</w:t></w:r></w:p>");
        assert!(parse_document_xml(unknown.as_bytes()).is_err());
    }

    #[test]
    fn formatting_applies_to_the_selected_characters_only_and_is_saved() {
        let (_folder, mut package) = package_with(
            r#"<w:p><w:r w:rsidR="1"><w:rPr><w:i/><w:lang w:val="ru-RU"/></w:rPr><w:t>Один два три</w:t></w:r><w:r><w:t>!</w:t></w:r></w:p><w:p><w:r><w:t>Второй</w:t><w:br/><w:t>абзац</w:t></w:r></w:p>"#,
            &[],
        );
        let path = package.source_path().to_path_buf();
        let at = |paragraph, offset| DocPosition { paragraph, offset };
        let bold = FormatChange {
            bold: Some(true),
            ..Default::default()
        };
        let runs = |model: &DocumentModel, paragraph: usize| {
            model.paragraphs[paragraph]
                .fragments
                .iter()
                .map(|f| {
                    (
                        f.text.clone(),
                        f.format.bold,
                        f.format.italic,
                        f.font_size_half_points,
                    )
                })
                .collect::<Vec<_>>()
        };
        let unchanged = package.model.clone();
        assert!(package.model.format_range(at(0, 5), at(0, 8), bold));
        assert!(!package.model.format_range(at(0, 5), at(0, 8), bold));
        // Across paragraphs, from the middle of one to the middle of the next.
        let size = FormatChange {
            size: Some(40),
            ..Default::default()
        };
        assert!(package.model.format_range(at(0, 9), at(1, 9), size));
        let expected_first = [
            ("Один ".to_owned(), false, true, None),
            ("два".into(), true, true, None),
            (" ".into(), false, true, None),
            ("три".into(), false, true, Some(40)),
            ("!".into(), false, false, Some(40)),
        ];
        assert_eq!(runs(&package.model, 0), expected_first);
        assert!(package.model.range_format(at(0, 5), at(0, 8)).1.bold);
        assert!(!package.model.range_format(at(0, 0), at(0, 8)).1.bold);
        assert_eq!(package.model.range_format(at(0, 9), at(1, 9)).0, Some(40));
        for _ in 0..2 {
            package.save(&path).unwrap();
        }
        let reopened = DocxPackage::open(&path).unwrap();
        assert_eq!(runs(&reopened.model, 0), expected_first);
        assert_eq!(reopened.model.paragraphs[1].text(), "Второй\nабзац");
        let xml = String::from_utf8(reopened.original_document_xml).unwrap();
        assert_eq!(xml.matches(r#"<w:r w:rsidR="1">"#).count(), 4);
        assert_eq!(xml.matches(r#"<w:lang w:val="ru-RU"/>"#).count(), 4);
        // Undo to a state from before both edits and saves.
        package.model = unchanged.clone();
        package.save(&path).unwrap();
        assert!(DocxPackage::open(&path)
            .unwrap()
            .model
            .same_content(&unchanged));
        // Undoing the format in the editor joins the pieces again.
        let mut model = unchanged.clone();
        model.format_range(at(0, 5), at(0, 8), bold);
        model.format_range(
            at(0, 0),
            at(0, 12),
            FormatChange {
                bold: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(model.paragraphs[0].fragments.len(), 2);
    }

    #[test]
    fn bold_from_a_style_can_be_switched_off_for_a_selection() {
        let styles = br#"<w:styles><w:style w:type="paragraph" w:styleId="H"><w:rPr><w:b/></w:rPr></w:style></w:styles>"#;
        let (_folder, mut package) = package_with(
            r#"<w:p><w:pPr><w:pStyle w:val="H"/></w:pPr><w:r><w:t>Заголовок</w:t></w:r></w:p>"#,
            &[("word/styles.xml", styles)],
        );
        let path = package.source_path().to_path_buf();
        let at = |offset| DocPosition {
            paragraph: 0,
            offset,
        };
        let off = FormatChange {
            bold: Some(false),
            ..Default::default()
        };
        assert!(package.model.format_range(at(0), at(4), off));
        package.save(&path).unwrap();
        let reopened = DocxPackage::open(&path).unwrap();
        let bold: Vec<_> = reopened.model.paragraphs[0]
            .fragments
            .iter()
            .map(|f| (f.text.as_str(), f.visible_format().bold))
            .collect();
        assert_eq!(bold, [("Заго", false), ("ловок", true)]);
    }

    #[test]
    fn replacing_a_selection_keeps_paragraphs_and_returns_the_caret() {
        let xml = body(
            "<w:p><w:r><w:t>Первый</w:t></w:r></w:p><w:p/><w:p><w:r><w:t>Второй</w:t></w:r></w:p>",
        );
        let mut model = parse_document_xml(xml.as_bytes()).unwrap();
        let at = |paragraph, offset| DocPosition { paragraph, offset };
        assert_eq!(model.range_text(at(0, 3), at(2, 2)), "вый\n\nВт");
        assert_eq!(model.replace_range(at(0, 3), at(2, 2), "Ё"), at(0, 4));
        assert_eq!(model.paragraphs[0].text(), "ПерЁ");
        assert_eq!(model.paragraphs[2].text(), "орой");
        let (start, end) = whole(&model);
        assert_eq!(model.replace_range(start, end, ""), at(0, 0));
        assert_eq!(model.range_text(start, model.end()), "\n\n");
    }
}
