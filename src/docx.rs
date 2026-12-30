pub use crate::docx_style::Lists;
use crate::docx_style::{flag, ParaProps, RunProps, StyleSheet};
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
    /// For [`INSERTED`] text that continues the look of an existing one: the id
    /// of that text node.
    #[serde(default)]
    pub look: Option<usize>,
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
    /// List id and level behind the label.
    pub list: Option<(i32, usize)>,
    /// No gap to neighbours of the same style.
    pub contextual: bool,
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
    /// Identifies the paragraph on screen; survives splitting and joining.
    #[serde(default)]
    pub key: usize,
    #[serde(default)]
    pub origin: ParagraphOrigin,
}

/// Id of typed text that no text node of the source stands for. It copies the
/// look of another text node, or of the mark of the paragraph in `run_id`.
pub const INSERTED: usize = usize::MAX;

/// How a paragraph relates to the source XML.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ParagraphOrigin {
    /// Source paragraphs that begin in this one, several after joining.
    pub heads: Vec<usize>,
    /// The paragraph begins in the middle of a source one, after a split.
    pub cut: bool,
    /// Source paragraph whose `w:pPr` applies.
    pub props: usize,
    /// Equal for sibling paragraphs with no table or other block between them.
    pub group: usize,
    /// Stands in a text box inside another paragraph.
    pub in_box: bool,
    /// Holds the `w:sectPr` that ends a section.
    pub section_end: bool,
    /// Contains an element that cannot be divided, such as phonetic guides.
    pub solid: bool,
    /// Explicit formatting of the paragraph mark, used for text typed into an
    /// empty paragraph.
    pub size: Option<u16>,
    pub format: RunFormat,
}

/// Place of a drawing or page break in the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Anchor {
    pub paragraph: usize,
    /// The last text node before it in the same paragraph.
    pub after: Option<usize>,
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
        if old == new {
            return;
        }
        if self.fragments.is_empty() {
            self.fragments.push(TextFragment {
                id: INSERTED,
                text: new,
                run_id: self.origin.props,
                font_size_half_points: self.origin.size,
                format: self.origin.format,
                style: self.layout.mark,
                look: None,
            });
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
    pub(crate) fn split_at(&mut self, offset: usize) -> usize {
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
    pub(crate) fn merge_fragments(&mut self) {
        let mut merged: Vec<TextFragment> = Vec::with_capacity(self.fragments.len());
        for fragment in self.fragments.drain(..) {
            match merged.last_mut() {
                Some(last)
                    if last.id == fragment.id
                        && (last.id != INSERTED
                            || (last.look, last.run_id) == (fragment.look, fragment.run_id))
                        && last.text.is_empty() =>
                {
                    *last = fragment
                }
                Some(last)
                    if last.id == fragment.id
                        && (last.id != INSERTED
                            || (last.look, last.run_id) == (fragment.look, fragment.run_id))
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
    /// Source positions of page breaks and drawings.
    #[serde(default)]
    pub page_breaks: Vec<Anchor>,
    #[serde(default)]
    pub drawings: Vec<Anchor>,
    /// Source paragraph of every text node, by id.
    #[serde(default)]
    pub text_owners: std::sync::Arc<Vec<usize>>,
    #[serde(default)]
    pub lists: std::sync::Arc<Lists>,
    /// Last key given to a new paragraph.
    #[serde(default)]
    pub next_key: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DocxImage {
    #[serde(with = "crate::base64_bytes")]
    pub bytes: Vec<u8>,
    /// Paragraph containing this drawing reference (including table paragraphs).
    pub paragraph_index: usize,
    /// OOXML drawing size in English Metric Units, when available.
    pub extent_emu: Option<(u64, u64)>,
    /// Where the drawing is in the source, to follow paragraph edits.
    #[serde(default)]
    pub anchor: Option<Anchor>,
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
        // Hidden copies and the numbering of paragraphs may differ; what the
        // reader sees may not. Text boxes float, so where they are listed
        // among the other paragraphs says nothing.
        type Look = (ParagraphAlignment, Vec<(String, Option<u16>, RunFormat)>);
        fn outline(model: &DocumentModel) -> (Vec<Option<Look>>, Vec<Look>) {
            let (mut flow, mut boxes) = (Vec::new(), Vec::new());
            let mut add = |flow: &mut Vec<Option<Look>>, index: usize| {
                let paragraph = &model.paragraphs[index];
                let look = (paragraph.alignment, runs(paragraph));
                if paragraph.origin.in_box {
                    boxes.push(look);
                } else {
                    flow.push(Some(look));
                }
            };
            for block in &model.blocks {
                match block {
                    DocumentBlock::Paragraph(index) => add(&mut flow, *index),
                    DocumentBlock::Table { rows, .. } => {
                        for row in rows {
                            for cell in &row.cells {
                                flow.push(None);
                                cell.iter().for_each(|index| add(&mut flow, *index));
                            }
                            flow.push(None);
                        }
                        flow.push(None);
                    }
                }
            }
            (flow, boxes)
        }
        let breaks = |model: &Self| {
            let paragraphs = model.paragraphs.iter();
            paragraphs
                .filter(|paragraph| paragraph.page_break_after)
                .count()
        };
        breaks(self) == breaks(other) && outline(self) == outline(other)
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

    /// Replace the selection within or across paragraphs and return the caret
    /// after the inserted text. A line feed in it is a line break. Paragraphs
    /// left without a border are joined; tables and images stay.
    pub fn replace_range(
        &mut self,
        start: DocPosition,
        end: DocPosition,
        text: &str,
    ) -> DocPosition {
        let ranges: Vec<_> = self.ranges(start, end).collect();
        let Some((first, first_range)) = ranges.first().cloned() else {
            return start;
        };
        for (index, range) in ranges {
            let paragraph = &mut self.paragraphs[index];
            let mut value = paragraph.text();
            let bytes = byte_offset(&value, range.start)..byte_offset(&value, range.end);
            value.replace_range(bytes, if index == first { text } else { "" });
            paragraph.set_text(&value);
        }
        let paragraph = &self.paragraphs[first];
        let kept = text
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .count();
        let caret = DocPosition {
            paragraph: first,
            offset: (first_range.start + kept).min(paragraph.len_chars()),
        };
        if end.paragraph > start.paragraph {
            self.join_range(start.paragraph, end.paragraph);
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
        let images = embedded_images(&mut archive, &document_xml, &model)?;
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

    /// Let images follow the paragraphs they stand in after an edit.
    pub fn sync_images(&mut self) {
        for image in &mut self.images {
            if let Some(index) = image.anchor.and_then(|anchor| self.model.locate(anchor)) {
                image.paragraph_index = index;
            }
        }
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
        let images = embedded_images(&mut archive, &xml, &model)?;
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
    model: &DocumentModel,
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
    let mut drawings = model.drawings.iter();
    let mut anchor = None;
    let mut extent = None;
    let mut relationship_id = None;
    loop {
        match reader.read_event()? {
            Event::Start(event) if event.name().as_ref() == b"w:p" => {
                paragraph_index = next_paragraph;
                next_paragraph += 1;
            }
            Event::Empty(event) if event.name().as_ref() == b"w:p" => next_paragraph += 1,
            Event::Empty(event) if event.name().as_ref() == b"w:drawing" => {
                drawings.next();
            }
            Event::Start(event) if event.name().as_ref() == b"w:drawing" => {
                in_drawing = true;
                anchor = drawings.next().copied();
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
                    references.push((name, paragraph_index, extent, anchor));
                }
                in_drawing = false;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let mut images = Vec::with_capacity(references.len());
    let mut total_bytes = 0;
    for (name, paragraph_index, extent_emu, anchor) in references {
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
                anchor,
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
    let mut page_breaks = Vec::new();
    let mut drawings = Vec::new();
    // For every open element, the group its child paragraphs belong to. Any
    // other block between two paragraphs starts a new group.
    let mut groups: Vec<usize> = vec![0];
    let mut next_group = 1;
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
        if matches!(raw, Event::End(_)) && groups.len() > 1 {
            groups.pop();
        }
        match raw {
            Event::Start(event) | Event::Empty(event) => {
                let qname = event.name();
                let name = qname.as_ref();
                let parent = groups.last_mut().expect("root group");
                let group = *parent;
                if name != b"w:p" && !is_marker(name) {
                    *parent = next_group;
                    next_group += 1;
                }
                if is_start {
                    groups.push(next_group);
                    next_group += 1;
                }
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
                    b"w:sectPr" if paragraph_props > 0 => {
                        if let Some(frame) = open_paragraphs.last() {
                            paragraphs[frame.index].origin.section_end = true;
                        }
                    }
                    b"w:ruby" => {
                        if let Some(frame) = open_paragraphs.last() {
                            paragraphs[frame.index].origin.solid = true;
                        }
                    }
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
                        paragraphs.push(Paragraph {
                            key: index,
                            origin: ParagraphOrigin {
                                heads: vec![index],
                                props: index,
                                group,
                                in_box: !open_paragraphs.is_empty(),
                                ..Default::default()
                            },
                            ..Default::default()
                        });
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
                            if let Some(frame) = open_paragraphs.last() {
                                let paragraph = &mut paragraphs[frame.index];
                                let anchor = Anchor {
                                    paragraph: frame.index,
                                    after: paragraph.fragments.last().map(|f| f.id),
                                };
                                if is_page_break(&event) {
                                    paragraph.page_break_after = true;
                                    page_breaks.push(anchor);
                                } else if name == b"w:drawing" {
                                    drawings.push(anchor);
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
                                    look: None,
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
                        let (alignment, layout, style) =
                            sheet.paragraph_layout(&frame.props, &frame.mark, &mut fonts);
                        let paragraph = &mut paragraphs[frame.index];
                        paragraph.alignment = alignment;
                        paragraph.layout = layout;
                        paragraph.origin.size = frame.mark.size;
                        paragraph.origin.format = frame.mark.explicit_format();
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
    // Group numbers depend on unrelated elements; number them by appearance so
    // that equal documents give equal models.
    let mut known = HashMap::new();
    for paragraph in &mut paragraphs {
        let next = known.len();
        paragraph.origin.group = *known.entry(paragraph.origin.group).or_insert(next);
    }
    let mut text_owners = vec![0; next_id];
    for (index, paragraph) in paragraphs.iter().enumerate() {
        for fragment in &paragraph.fragments {
            text_owners[fragment.id] = index;
        }
    }
    let mut model = DocumentModel {
        text_owners: std::sync::Arc::new(text_owners),
        next_key: paragraphs.len(),
        paragraphs,
        blocks,
        fonts,
        page,
        page_breaks,
        drawings,
        lists: std::sync::Arc::new(sheet.lists.clone()),
    };
    model.number_lists();
    Ok(model)
}

/// Elements allowed between two paragraphs that can still be joined: they mark
/// positions and are equally valid inside a paragraph. Property elements come
/// before the first paragraph.
fn is_marker(name: &[u8]) -> bool {
    matches!(
        name,
        b"w:bookmarkStart"
            | b"w:bookmarkEnd"
            | b"w:proofErr"
            | b"w:permStart"
            | b"w:permEnd"
            | b"w:commentRangeStart"
            | b"w:commentRangeEnd"
    )
}

/// Formatting that differs from the source run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct RunEdit {
    size: Option<u16>,
    format: Option<RunFormat>,
    /// Inherited attributes that need an explicit "off".
    cancel: RunFormat,
}

/// What to write at one place of the source.
#[derive(Clone, Copy)]
enum Piece<'a> {
    /// Text of a source node, or a part of it with its own formatting.
    Text { text: &'a str, edit: RunEdit },
    /// Text without a source node, written as a run of its own.
    Typed {
        text: &'a str,
        edit: RunEdit,
        look: Look,
    },
    /// End the paragraph and start one with the properties of `props`.
    Break { props: usize },
}

/// Whose character properties typed text copies.
#[derive(Clone, Copy)]
enum Look {
    /// The run of a source text node.
    Text(usize),
    /// The mark of a source paragraph.
    Mark(usize),
}

/// The model laid out along the source: what follows the start of each source
/// paragraph and what stands in place of each text node.
struct Plan<'a> {
    heads: Vec<Vec<Piece<'a>>>,
    /// In front of each text node, still outside its text.
    before: Vec<Vec<Piece<'a>>>,
    texts: Vec<Vec<Piece<'a>>>,
    /// Behind everything in each source paragraph, notes and images included.
    tails: Vec<Vec<Piece<'a>>>,
    /// Source paragraph whose properties to write at each start; `None` when
    /// the paragraph continues the one before it.
    starts: Vec<Option<usize>>,
    /// Whether the end of each source paragraph is still an end.
    ends: Vec<bool>,
}

fn run_edit(
    fragment: &TextFragment,
    size: Option<u16>,
    format: RunFormat,
    inherited: RunFormat,
) -> Result<RunEdit, DocxError> {
    let new_size = fragment
        .font_size_half_points
        .filter(|new| Some(*new) != size);
    if new_size.is_some_and(|size| !(12..=144).contains(&size)) {
        return Err(DocxError::UnsafeSave("font size must be 6–72 pt".into()));
    }
    // An attribute the user switched off may still be on in the style. The
    // difference in the inherited part reveals it; an explicit "off" is
    // written then.
    let now = fragment.style.format;
    let cancel = RunFormat {
        bold: inherited.bold && !now.bold,
        italic: inherited.italic && !now.italic,
        underline: inherited.underline && !now.underline,
        strike: inherited.strike && !now.strike,
    };
    let changed = fragment.format != format || cancel != RunFormat::default();
    Ok(RunEdit {
        size: new_size,
        format: changed.then_some(fragment.format),
        cancel,
    })
}

/// A place between the elements of the source.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Head(usize),
    Before(usize),
    Text(usize),
    Tail(usize),
}

impl<'a> Plan<'a> {
    fn push(&mut self, place: Place, piece: Piece<'a>) {
        match place {
            Place::Head(index) => self.heads[index].push(piece),
            Place::Before(id) => self.before[id].push(piece),
            Place::Text(id) => self.texts[id].push(piece),
            Place::Tail(index) => self.tails[index].push(piece),
        }
    }

    fn new(model: &'a DocumentModel, original: &DocumentModel) -> Result<Self, DocxError> {
        let invalid = |reason: &str| DocxError::InvalidDocumentXml(reason.into());
        let count = original.paragraphs.len();
        let mut sources: Vec<(usize, &TextFragment)> = original
            .paragraphs
            .iter()
            .enumerate()
            .flat_map(|(index, paragraph)| paragraph.fragments.iter().map(move |f| (index, f)))
            .collect();
        sources.sort_by_key(|(_, fragment)| fragment.id);
        let mut plan = Self {
            heads: vec![Vec::new(); count],
            before: vec![Vec::new(); sources.len()],
            texts: vec![Vec::new(); sources.len()],
            tails: vec![Vec::new(); count],
            starts: vec![None; count],
            ends: vec![true; count],
        };
        let mut seen = vec![false; count];
        let mut last_head: Option<usize> = None;
        // Where the next piece without a source node goes, and the source
        // paragraph this place is in.
        let mut place: Option<(Place, usize)> = None;
        let owner_of = |fragment: &TextFragment| sources.get(fragment.id).map(|(owner, _)| *owner);
        for (index, paragraph) in model.paragraphs.iter().enumerate() {
            let origin = &paragraph.origin;
            if origin.props >= count {
                return Err(invalid("model contains more paragraphs than XML"));
            }
            for head in &origin.heads {
                if *head >= count || std::mem::replace(&mut seen[*head], true) {
                    return Err(invalid("a source paragraph is used twice"));
                }
            }
            // The next source text after a position, in this paragraph or in
            // the halves cut from it.
            let next_text = |from: usize| -> Option<&TextFragment> {
                let rest = paragraph.fragments[from..].iter();
                rest.chain(
                    model.paragraphs[index + 1..]
                        .iter()
                        .take_while(|next| next.origin.cut)
                        .flat_map(|next| &next.fragments),
                )
                .find(|fragment| fragment.id != INSERTED)
            };
            let mut joined = origin.heads.iter().copied().peekable();
            if origin.cut {
                let (current, owner) =
                    place.ok_or_else(|| invalid("a new paragraph has no place in the source"))?;
                let target = match next_text(0) {
                    // The cut goes through a text node: stay inside it.
                    Some(next) if current == Place::Text(next.id) => current,
                    // More text of the same source paragraph follows; what is
                    // between them stays with the first half.
                    Some(next) if owner_of(next) == Some(owner) => Place::Before(next.id),
                    _ => Place::Tail(owner),
                };
                plan.push(
                    target,
                    Piece::Break {
                        props: origin.props,
                    },
                );
                place = Some((target, owner));
            } else {
                let first = joined
                    .next()
                    .ok_or_else(|| invalid("a new paragraph has no place in the source"))?;
                plan.starts[first] = Some(origin.props);
                place = Some((Place::Head(first), first));
                last_head = Some(first);
            }
            // The others continue this paragraph, so the one before each of
            // them does not end.
            for head in joined.clone() {
                if let Some(previous) = last_head.replace(head) {
                    plan.ends[previous] = false;
                }
            }
            for (position, fragment) in paragraph.fragments.iter().enumerate() {
                if fragment.id == INSERTED {
                    if fragment.text.is_empty() {
                        continue;
                    }
                    let (look, edit) = match fragment.look {
                        Some(id) => {
                            let (_, source) = sources
                                .get(id)
                                .ok_or_else(|| invalid("typed text has no source look"))?;
                            let edit = run_edit(
                                fragment,
                                source.font_size_half_points,
                                source.format,
                                source.style.format,
                            )?;
                            (Look::Text(id), edit)
                        }
                        None => {
                            let mark = original
                                .paragraphs
                                .get(fragment.run_id)
                                .ok_or_else(|| invalid("typed text has no paragraph"))?;
                            let edit = run_edit(
                                fragment,
                                mark.origin.size,
                                mark.origin.format,
                                mark.layout.mark.format,
                            )?;
                            (Look::Mark(fragment.run_id), edit)
                        }
                    };
                    let (current, mut owner) =
                        place.ok_or_else(|| invalid("typed text has no place in the source"))?;
                    let next = next_text(position + 1);
                    let mut target = current;
                    if !next.is_some_and(|next| owner_of(next) == Some(owner)) {
                        // Nothing of this source paragraph follows. If the text
                        // was typed into a joined empty one, it belongs there.
                        let limit = next.and_then(owner_of).unwrap_or(usize::MAX);
                        if let Some(head) = joined.next_if(|head| *head < limit) {
                            owner = head;
                        }
                        target = Place::Tail(owner);
                    }
                    plan.push(
                        target,
                        Piece::Typed {
                            text: &fragment.text,
                            edit,
                            look,
                        },
                    );
                    place = Some((target, owner));
                    continue;
                }
                let (owner, source) = sources
                    .get(fragment.id)
                    .ok_or_else(|| invalid("model contains more fragments than XML"))?;
                while joined.next_if(|head| head <= owner).is_some() {}
                let edit = run_edit(
                    fragment,
                    source.font_size_half_points,
                    source.format,
                    source.style.format,
                )?;
                plan.texts[fragment.id].push(Piece::Text {
                    text: &fragment.text,
                    edit,
                });
                place = Some((Place::Text(fragment.id), *owner));
            }
            if let Some(head) = joined.last() {
                place = Some((Place::Tail(head), head));
            }
        }
        let complete = seen.iter().all(|seen| *seen)
            && plan
                .texts
                .iter()
                .all(|pieces| matches!(pieces.first(), Some(Piece::Text { .. })));
        if !complete {
            return Err(invalid(
                "model contains fewer paragraphs or fragments than XML",
            ));
        }
        Ok(plan)
    }
}

/// Start tag and `w:pPr` of a source paragraph.
#[derive(Default)]
struct SourceParagraph {
    start: Option<BytesStart<'static>>,
    props: Vec<Event<'static>>,
}

impl SourceParagraph {
    /// Also collects the `w:rPr` of every run, in document order.
    fn read_all(xml: &[u8]) -> Result<(Vec<Self>, Vec<Vec<Event<'static>>>), DocxError> {
        let mut reader = Reader::from_reader(Cursor::new(xml));
        reader.config_mut().trim_text(false);
        let mut buffer = Vec::new();
        let mut all: Vec<Self> = Vec::new();
        let mut runs: Vec<Vec<Event<'static>>> = Vec::new();
        // Whose first child comes next, and the depth inside its properties.
        #[derive(Clone, Copy, PartialEq)]
        enum Owner {
            None,
            Paragraph,
            Run(usize),
        }
        let mut waiting = Owner::None;
        let mut depth = 0usize;
        loop {
            let event = reader.read_event_into(&mut buffer)?;
            if depth > 0 {
                match &event {
                    Event::Start(_) => depth += 1,
                    Event::End(_) => depth -= 1,
                    _ => {}
                }
                match waiting {
                    Owner::Run(index) => runs[index].push(event.into_owned()),
                    _ => {
                        if let Some(paragraph) = all.last_mut() {
                            paragraph.props.push(event.into_owned());
                        }
                    }
                }
                if depth == 0 {
                    waiting = Owner::None;
                }
                buffer.clear();
                continue;
            }
            match &event {
                Event::Eof => return Ok((all, runs)),
                Event::Start(e) | Event::Empty(e) => {
                    let is_start = matches!(event, Event::Start(_));
                    let owner = std::mem::replace(&mut waiting, Owner::None);
                    let name = e.name();
                    match (name.as_ref(), owner) {
                        (b"w:p", _) => {
                            all.push(Self {
                                start: Some(e.to_owned().into_owned()),
                                props: Vec::new(),
                            });
                            if is_start {
                                waiting = Owner::Paragraph;
                            }
                        }
                        (b"w:r", _) if is_start => {
                            waiting = Owner::Run(runs.len());
                            runs.push(Vec::new());
                        }
                        (b"w:pPr", Owner::Paragraph) => {
                            depth = usize::from(is_start);
                            waiting = owner;
                            if let Some(paragraph) = all.last_mut() {
                                paragraph.props.push(event.into_owned());
                            }
                        }
                        (b"w:rPr", Owner::Run(index)) => {
                            depth = usize::from(is_start);
                            waiting = owner;
                            runs[index].push(event.into_owned());
                        }
                        _ => {}
                    }
                }
                Event::End(_) => waiting = Owner::None,
                _ => {}
            }
            buffer.clear();
        }
    }

    /// Direct children of `w:pPr`, each with everything inside it.
    fn children(&self) -> Vec<&[Event<'static>]> {
        let mut children = Vec::new();
        let mut depth = 0usize;
        let mut from = 0;
        for (index, event) in self.props.iter().enumerate() {
            let before = depth;
            match event {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth -= 1,
                _ => {}
            }
            if before == 1 && !matches!(event, Event::End(_)) {
                from = index;
            }
            let closed = before == 2 && depth == 1;
            let single = before == 1 && depth == 1;
            if closed || single {
                children.push(&self.props[from..=index]);
            }
        }
        children
    }

    fn is_child(child: &[Event<'_>], names: &[&[u8]]) -> bool {
        matches!(
            child.first(),
            Some(Event::Start(e) | Event::Empty(e)) if names.contains(&e.name().as_ref())
        )
    }

    /// Start a paragraph that did not exist in the source.
    fn write_new(&self, writer: &mut Writer<Vec<u8>>) -> Result<(), DocxError> {
        let mut start = BytesStart::new("w:p");
        if let Some(source) = &self.start {
            // Paragraph ids must stay unique in the document.
            for attribute in source.attributes().flatten() {
                if !attribute.key.as_ref().starts_with(b"w14:") {
                    start.push_attribute(attribute);
                }
            }
        }
        writer.write_event(Event::Start(start))?;
        if self.props.is_empty() {
            return Ok(());
        }
        writer.write_event(Event::Start(BytesStart::new("w:pPr")))?;
        for child in self.children() {
            if Self::is_child(child, &[b"w:rPr"]) {
                write_run_properties(writer, &without_revisions(child), RunEdit::default())?;
            } else if !Self::is_child(child, &[b"w:pageBreakBefore", b"w:sectPr", b"w:pPrChange"]) {
                for event in child {
                    writer.write_event(event.borrow())?;
                }
            }
        }
        writer.write_event(Event::End(BytesEnd::new("w:pPr")))?;
        Ok(())
    }

    /// Character properties of the paragraph mark, for text typed into it.
    fn mark_props(&self) -> Vec<Event<'static>> {
        self.children()
            .into_iter()
            .find(|child| Self::is_child(child, &[b"w:rPr"]))
            .map(without_revisions)
            .unwrap_or_default()
    }
}

/// A `w:rPr` without tracked changes: they describe the original text, and
/// marks of inserted or deleted paragraphs are not allowed in a run at all.
fn without_revisions(props: &[Event<'static>]) -> Vec<Event<'static>> {
    let mut kept = Vec::with_capacity(props.len());
    let mut skipped = 0usize;
    for event in props {
        match event {
            Event::Start(_) if skipped > 0 => skipped += 1,
            Event::End(_) if skipped > 0 => skipped -= 1,
            _ if skipped > 0 => {}
            Event::Start(e) | Event::Empty(e)
                if matches!(
                    e.name().as_ref(),
                    b"w:ins" | b"w:del" | b"w:moveFrom" | b"w:moveTo" | b"w:rPrChange"
                ) =>
            {
                skipped = usize::from(matches!(event, Event::Start(_)));
            }
            event => kept.push(event.clone()),
        }
    }
    kept
}

/// A source run while its content is copied. It may be written as several runs
/// when parts of its text got different formatting.
struct OutputRun {
    start: BytesStart<'static>,
    /// The original `w:rPr`, copied verbatim unless the run is edited.
    props: Vec<Event<'static>>,
    props_pending: bool,
    /// Formatting of the run now open in the output; `None` after typed text,
    /// when the run was closed and not opened again yet.
    edit: Option<RunEdit>,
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
            edit: Some(edit),
            sequence: TextSequence::default(),
            ends_with_break: false,
        }
    }

    fn flush_props(&mut self, writer: &mut Writer<Vec<u8>>) -> Result<(), DocxError> {
        if std::mem::take(&mut self.props_pending) {
            write_run_properties(writer, &self.props, self.edit.unwrap_or_default())?;
        }
        Ok(())
    }

    fn open(&mut self, writer: &mut Writer<Vec<u8>>, edit: RunEdit) -> Result<(), DocxError> {
        writer.write_event(Event::Start(self.start.borrow()))?;
        write_run_properties(writer, &self.props, edit)?;
        self.edit = Some(edit);
        self.ends_with_break = false;
        Ok(())
    }

    /// Make sure following content is written with this formatting.
    fn switch(&mut self, writer: &mut Writer<Vec<u8>>, edit: RunEdit) -> Result<(), DocxError> {
        if self.edit != Some(edit) {
            if self.edit.is_some() {
                writer.write_event(Event::End(BytesEnd::new("w:r")))?;
            }
            self.open(writer, edit)?;
        }
        Ok(())
    }
}

/// A source paragraph while its content is copied.
struct OutputParagraph {
    /// Open elements between the paragraph and the current place, such as a
    /// hyperlink and the run in it.
    open: Vec<BytesStart<'static>>,
    /// Its own `w:pPr` was already written from the plan.
    skip_props: bool,
    index: usize,
    ends: bool,
}

struct DocumentWriter<'a> {
    writer: Writer<Vec<u8>>,
    sources: Vec<SourceParagraph>,
    /// Properties of every source run and the run of every text node.
    run_props: Vec<Vec<Event<'static>>>,
    text_runs: Vec<usize>,
    plan: Plan<'a>,
    paragraphs: Vec<OutputParagraph>,
    runs: Vec<OutputRun>,
}

impl DocumentWriter<'_> {
    /// Typed text as a complete run. Called between runs.
    fn write_typed(&mut self, text: &str, edit: RunEdit, look: Look) -> Result<(), DocxError> {
        let props = match look {
            Look::Mark(paragraph) => self.sources[paragraph].mark_props(),
            Look::Text(id) => self
                .text_runs
                .get(id)
                .and_then(|run| self.run_props.get(*run))
                .map(|props| without_revisions(props))
                .unwrap_or_default(),
        };
        self.writer
            .write_event(Event::Start(BytesStart::new("w:r")))?;
        write_run_properties(&mut self.writer, &props, edit)?;
        write_text_with_breaks(&mut self.writer, &BytesStart::new("w:t"), text, false)?;
        self.writer.write_event(Event::End(BytesEnd::new("w:r")))?;
        Ok(())
    }

    /// Pieces that stand between source elements.
    fn write_between(&mut self, pieces: Vec<Piece<'_>>) -> Result<(), DocxError> {
        for piece in pieces {
            match piece {
                Piece::Break { props } => self.break_paragraph(props)?,
                Piece::Typed { text, edit, look } => {
                    // Inside a text box the innermost open run may belong to the
                    // paragraph around it.
                    let in_run = self.paragraphs.last().is_some_and(|paragraph| {
                        let mut open = paragraph.open.iter();
                        open.any(|element| is_name(element.name().as_ref(), b"w:r"))
                    });
                    if let Some(run) = self.runs.last_mut().filter(|_| in_run) {
                        if run.edit.take().is_some() {
                            self.writer.write_event(Event::End(BytesEnd::new("w:r")))?;
                        }
                    }
                    self.write_typed(text, edit, look)?;
                }
                Piece::Text { .. } => {}
            }
        }
        Ok(())
    }

    /// Close everything up to the paragraph, start a new one and reopen it all.
    fn break_paragraph(&mut self, props: usize) -> Result<(), DocxError> {
        let paragraph = self
            .paragraphs
            .last()
            .ok_or_else(|| DocxError::InvalidDocumentXml("text outside w:p".into()))?;
        let run_open = self.runs.last().is_none_or(|run| run.edit.is_some());
        for element in paragraph.open.iter().rev() {
            if run_open || !is_name(element.name().as_ref(), b"w:r") {
                self.writer.write_event(Event::End(element.to_end()))?;
            }
        }
        self.writer.write_event(Event::End(BytesEnd::new("w:p")))?;
        self.sources[props].write_new(&mut self.writer)?;
        for element in &paragraph.open {
            if is_name(element.name().as_ref(), b"w:r") {
                if let Some(run) = self.runs.last_mut() {
                    let edit = run.edit.unwrap_or_default();
                    run.open(&mut self.writer, edit)?;
                }
            } else {
                self.writer.write_event(Event::Start(element.borrow()))?;
            }
        }
        Ok(())
    }

    /// Start of a source paragraph. Returns false if the event itself was
    /// written unchanged and nothing else has to happen.
    fn start_paragraph(&mut self, index: usize, event: Event<'_>) -> Result<(), DocxError> {
        let is_empty = matches!(event, Event::Empty(_));
        let pieces = std::mem::take(&mut self.plan.heads[index]);
        let start = self.plan.starts[index];
        let ends = self.plan.ends[index];
        if is_empty
            && pieces.is_empty()
            && ends
            && start == Some(index)
            && self.plan.tails[index].is_empty()
        {
            self.writer.write_event(event)?;
            return Ok(());
        }
        if let (Some(props), Event::Start(tag) | Event::Empty(tag)) = (start, &event) {
            self.writer.write_event(Event::Start(tag.borrow()))?;
            for event in &self.sources[props].props {
                self.writer.write_event(event.borrow())?;
            }
        }
        self.paragraphs.push(OutputParagraph {
            open: Vec::new(),
            skip_props: true,
            index,
            ends,
        });
        self.write_between(pieces)?;
        if is_empty {
            self.end_paragraph()?;
        }
        Ok(())
    }

    fn end_paragraph(&mut self) -> Result<(), DocxError> {
        if let Some(paragraph) = self.paragraphs.last() {
            let pieces = std::mem::take(&mut self.plan.tails[paragraph.index]);
            self.write_between(pieces)?;
        }
        if self.paragraphs.pop().is_none_or(|paragraph| paragraph.ends) {
            self.writer.write_event(Event::End(BytesEnd::new("w:p")))?;
        }
        Ok(())
    }

    /// Everything the plan puts in place of one source text node.
    fn write_text(
        &mut self,
        id: usize,
        node: &BytesStart<'_>,
        is_text: bool,
    ) -> Result<(), DocxError> {
        let pieces = self
            .plan
            .texts
            .get_mut(id)
            .map(std::mem::take)
            .ok_or_else(|| {
                DocxError::InvalidDocumentXml("model contains fewer fragments than XML".into())
            })?;
        let before = std::mem::take(&mut self.plan.before[id]);
        self.write_between(before)?;
        for (index, piece) in pieces.into_iter().enumerate() {
            match piece {
                Piece::Break { props } => self.break_paragraph(props)?,
                Piece::Typed { .. } => self.write_between(vec![piece])?,
                Piece::Text { text, edit } => {
                    let keep_node = index == 0 && is_text;
                    let mut after_break = false;
                    if let Some(run) = self.runs.last_mut() {
                        run.switch(&mut self.writer, edit)?;
                        after_break = run.ends_with_break;
                        run.ends_with_break = text.ends_with(['\n', '\t']);
                    }
                    if keep_node && after_break {
                        write_text_node(&mut self.writer, node, "")?;
                    }
                    write_text_with_breaks(&mut self.writer, node, text, keep_node)?;
                }
            }
        }
        Ok(())
    }
}

/// Rewrites text, paragraph borders and the run properties changed by the
/// editor. Everything else in the document, including unknown elements, is
/// copied through.
pub fn rewrite_document_xml(
    original_xml: &[u8],
    model: &DocumentModel,
    original: &DocumentModel,
) -> Result<Vec<u8>, DocxError> {
    let plan = Plan::new(model, original)?;
    // A run starts with the properties of its first text, which avoids an
    // empty run before it.
    let mut first_edits: HashMap<usize, RunEdit> = HashMap::new();
    for fragment in original.paragraphs.iter().flat_map(|p| &p.fragments) {
        if let Some(Piece::Text { edit, .. }) = plan.texts[fragment.id].first() {
            first_edits.entry(fragment.run_id).or_insert(*edit);
        }
    }
    let (sources, run_props) = SourceParagraph::read_all(original_xml)?;
    let mut text_runs = vec![usize::MAX; plan.texts.len()];
    for fragment in original.paragraphs.iter().flat_map(|p| &p.fragments) {
        text_runs[fragment.id] = fragment.run_id;
    }
    if sources.len() != original.paragraphs.len() {
        return Err(DocxError::InvalidDocumentXml(
            "paragraphs do not match the XML".into(),
        ));
    }
    let mut out = DocumentWriter {
        writer: Writer::new(Vec::new()),
        sources,
        run_props,
        text_runs,
        plan,
        paragraphs: Vec::new(),
        runs: Vec::new(),
    };
    let mut reader = Reader::from_reader(Cursor::new(original_xml));
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut in_text = false;
    let mut next_paragraph = 0usize;
    let mut next_text = 0usize;
    let mut next_run = 0usize;
    // Depth inside the w:rPr that is being collected or the w:pPr skipped.
    let mut props_depth = 0usize;
    let mut skipped_depth = 0usize;
    // Text directly inside a paragraph, without a run.
    let mut loose = TextSequence::default();

    loop {
        let event = reader.read_event_into(&mut buffer)?;
        let is_start = matches!(event, Event::Start(_));
        if skipped_depth > 0 {
            match &event {
                Event::Start(_) => skipped_depth += 1,
                Event::End(_) => skipped_depth -= 1,
                _ => {}
            }
            buffer.clear();
            continue;
        }
        if let Some(run) = out.runs.last_mut().filter(|run| run.props_pending) {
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
            run.flush_props(&mut out.writer)?;
        }
        match event {
            Event::Start(ref start) | Event::Empty(ref start) => {
                let qname = start.name();
                let name = qname.as_ref();
                let nested = !out.runs.is_empty();
                let sequence = out
                    .runs
                    .last_mut()
                    .map_or(&mut loose, |run| &mut run.sequence);
                if name == b"w:t" {
                    in_text = is_start;
                    if sequence.text() {
                        out.write_text(next_text, start, true)?;
                        next_text += 1;
                    }
                } else if !is_start && nested && break_character(start).is_some() {
                    if sequence.line_break() {
                        out.write_text(next_text, &BytesStart::new("w:t"), false)?;
                        next_text += 1;
                    }
                } else {
                    *sequence = TextSequence::Closed;
                    if let Some(run) = out.runs.last_mut() {
                        run.ends_with_break = false;
                        if run.edit.is_none() {
                            // Back from typed text to the content of this run.
                            run.switch(&mut out.writer, RunEdit::default())?;
                        }
                    }
                    let direct = out
                        .paragraphs
                        .last_mut()
                        .filter(|paragraph| paragraph.open.is_empty());
                    if name == b"w:p" {
                        out.start_paragraph(next_paragraph, event)?;
                        next_paragraph += 1;
                    } else if name == b"w:pPr"
                        && direct.is_some_and(|p| std::mem::take(&mut p.skip_props))
                    {
                        skipped_depth = usize::from(is_start);
                    } else {
                        if is_start {
                            let element = start.to_owned().into_owned();
                            if let Some(paragraph) = out.paragraphs.last_mut() {
                                paragraph.open.push(element.clone());
                            }
                            if name == b"w:r" {
                                let edit = first_edits.get(&next_run).copied().unwrap_or_default();
                                next_run += 1;
                                out.runs.push(OutputRun::new(element, edit));
                            }
                        }
                        out.writer.write_event(event)?;
                    }
                }
            }
            Event::End(ref end) => {
                let qname = end.name();
                match qname.as_ref() {
                    b"w:t" => in_text = false,
                    b"w:p" => out.end_paragraph()?,
                    name => {
                        let closed =
                            name == b"w:r" && out.runs.pop().is_some_and(|run| run.edit.is_none());
                        if let Some(paragraph) = out.paragraphs.last_mut() {
                            paragraph.open.pop();
                        }
                        if !closed {
                            out.writer.write_event(event)?;
                        }
                    }
                }
            }
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) if in_text => {}
            Event::Eof => break,
            other => out.writer.write_event(other)?,
        }
        buffer.clear();
    }
    if next_text != out.plan.texts.len() || next_paragraph != out.sources.len() {
        return Err(DocxError::InvalidDocumentXml(
            "model contains more fragments than XML".into(),
        ));
    }
    Ok(out.writer.into_inner())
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
    // Children with their place in the schema; new ones go where they belong.
    let mut children: Vec<(usize, Vec<Event<'_>>)> = Vec::new();
    let mut depth = 0usize;
    for event in copied {
        depth -= usize::from(matches!(event, Event::End(_)));
        match (event, children.last_mut()) {
            (Event::Start(e) | Event::Empty(e), _) if depth == 0 => {
                let place = run_property_place(e.name().as_ref());
                children.push((place, vec![event.borrow()]));
            }
            (_, Some((_, child))) => child.push(event.borrow()),
            (_, None) => {}
        }
        depth += usize::from(matches!(event, Event::Start(_)));
    }
    let mut insert = |element: BytesStart<'static>| {
        let place = run_property_place(element.name().as_ref());
        let after = children.iter().position(|(other, _)| *other > place);
        let at = after.unwrap_or(children.len());
        children.insert(at, (place, vec![Event::Empty(element)]));
    };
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
        insert(element);
    }
    if let Some(size) = edit.size {
        let mut element = BytesStart::new("w:sz");
        element.push_attribute(("w:val", size.to_string().as_str()));
        insert(element);
    }
    writer.write_event(Event::Start(BytesStart::new("w:rPr")))?;
    for event in children.into_iter().flat_map(|(_, child)| child) {
        writer.write_event(event)?;
    }
    for event in change {
        writer.write_event(event.borrow())?;
    }
    writer.write_event(Event::End(BytesEnd::new("w:rPr")))?;
    Ok(())
}

/// Position of a child of `w:rPr` in the schema. Unknown ones stay last.
fn run_property_place(name: &[u8]) -> usize {
    const ORDER: [&str; 30] = [
        "w:rStyle",
        "w:rFonts",
        "w:b",
        "w:bCs",
        "w:i",
        "w:iCs",
        "w:caps",
        "w:smallCaps",
        "w:strike",
        "w:dstrike",
        "w:outline",
        "w:shadow",
        "w:emboss",
        "w:imprint",
        "w:noProof",
        "w:snapToGrid",
        "w:vanish",
        "w:webHidden",
        "w:color",
        "w:spacing",
        "w:w",
        "w:kern",
        "w:position",
        "w:sz",
        "w:szCs",
        "w:highlight",
        "w:u",
        "w:effect",
        "w:bdr",
        "w:shd",
    ];
    let known = ORDER.iter().position(|known| known.as_bytes() == name);
    known.unwrap_or(ORDER.len())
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

        let mut package = DocxPackage::open(&input).unwrap();
        assert!(package.images.iter().all(|image| image.anchor.is_some()));
        for image in &mut package.images {
            image.anchor = None;
        }
        assert_eq!(
            package.images,
            vec![
                DocxImage {
                    anchor: None,
                    bytes: png.to_vec(),
                    paragraph_index: 1,
                    extent_emu: Some((914400, 457200))
                },
                DocxImage {
                    anchor: None,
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
        assert!(output.contains(r#"<w:rPr><w:b w:val="0"/><w:strike/><w:u w:val="dotted"/><w:rPrChange><w:rPr><w:i/></w:rPr></w:rPrChange></w:rPr>"#), "{output}");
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
    fn replacing_a_selection_joins_its_ends_and_returns_the_caret() {
        let xml = body(
            "<w:p><w:r><w:t>Первый</w:t></w:r></w:p><w:p/><w:p><w:r><w:t>Второй</w:t></w:r></w:p>",
        );
        let mut model = parse_document_xml(xml.as_bytes()).unwrap();
        let at = |paragraph, offset| DocPosition { paragraph, offset };
        assert_eq!(model.range_text(at(0, 3), at(2, 2)), "вый\n\nВт");
        assert_eq!(model.replace_range(at(0, 3), at(2, 2), "Ё"), at(0, 4));
        assert_eq!(model.paragraphs.len(), 1);
        assert_eq!(model.paragraphs[0].text(), "ПерЁорой");
        let (start, end) = whole(&model);
        assert_eq!(model.replace_range(start, end, ""), at(0, 0));
        assert_eq!(model.end(), at(0, 0));
    }

    fn at(paragraph: usize, offset: usize) -> DocPosition {
        DocPosition { paragraph, offset }
    }

    fn texts(model: &DocumentModel) -> Vec<String> {
        model
            .reading_order()
            .into_iter()
            .map(|index| model.paragraphs[index].text())
            .collect()
    }

    /// Save, reopen and return the written document.xml.
    fn saved_xml(package: &mut DocxPackage) -> String {
        let path = package.source_path().to_path_buf();
        package.save(&path).unwrap();
        let reopened = DocxPackage::open(&path).unwrap();
        assert!(reopened.model.same_content(&package.model));
        String::from_utf8(reopened.original_document_xml).unwrap()
    }

    #[test]
    fn enter_makes_a_paragraph_with_the_same_properties() {
        let (_folder, mut package) = package_with(
            r#"<w:p w14:paraId="1" w:rsidR="2"><w:pPr><w:pageBreakBefore/><w:jc w:val="both"/></w:pPr><w:hyperlink w:anchor="a"><w:r><w:rPr><w:b/></w:rPr><w:t>Один два</w:t></w:r></w:hyperlink><w:r><w:t>!</w:t></w:r></w:p><w:p><w:r><w:t>Конец</w:t></w:r></w:p>"#,
            &[],
        );
        assert_eq!(package.model.split_paragraph(at(0, 4)), at(1, 0));
        assert_eq!(texts(&package.model), ["Один", " два!", "Конец"]);
        let tail = &package.model.paragraphs[1];
        assert_eq!(tail.alignment, ParagraphAlignment::Justify);
        assert!(!tail.layout.page_break_before);
        let keys: HashSet<_> = package.model.paragraphs.iter().map(|p| p.key).collect();
        assert_eq!(keys.len(), 3);
        let xml = saved_xml(&mut package);
        assert!(
            xml.contains(concat!(
                r#"<w:t>Один</w:t></w:r></w:hyperlink></w:p>"#,
                r#"<w:p w:rsidR="2"><w:pPr><w:jc w:val="both"/></w:pPr>"#,
                r#"<w:hyperlink w:anchor="a"><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve"> два</w:t></w:r></w:hyperlink>"#,
                r#"<w:r><w:t>!</w:t></w:r></w:p>"#
            )),
            "{xml}"
        );
        assert_eq!(xml.matches("w14:paraId").count(), 1);
        // At the start, at the end, and repeatedly.
        package.model.split_paragraph(at(0, 0));
        let end = package.model.end();
        let end = package.model.split_paragraph(end);
        assert_eq!(package.model.split_paragraph(end), at(5, 0));
        assert_eq!(
            texts(&package.model),
            ["", "Один", " два!", "Конец", "", ""]
        );
        saved_xml(&mut package);
    }

    #[test]
    fn joining_restores_the_original_document() {
        let source = r#"<w:p><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:t>Один</w:t></w:r></w:p><w:bookmarkStart w:id="0" w:name="x"/><w:p/><w:p><w:pPr><w:jc w:val="end"/></w:pPr><w:r><w:t>Два</w:t></w:r></w:p>"#;
        let (_folder, mut package) = package_with(source, &[]);
        let original = package.model.clone();
        // The empty line disappears and the text keeps its own alignment.
        assert_eq!(package.model.join_paragraphs(1, 2), Some(at(1, 0)));
        assert_eq!(texts(&package.model), ["Один", "Два"]);
        assert_eq!(
            package.model.paragraphs[1].alignment,
            ParagraphAlignment::Right
        );
        saved_xml(&mut package);
        assert_eq!(package.model.join_paragraphs(0, 1), Some(at(0, 4)));
        assert_eq!(
            package.model.paragraphs[0].alignment,
            ParagraphAlignment::Center
        );
        let xml = saved_xml(&mut package);
        assert_eq!(xml.matches("</w:p>").count(), 1, "{xml}");
        assert!(xml.contains("w:bookmarkStart"));
        // Undo after saving brings every paragraph back.
        package.model = original;
        let xml = saved_xml(&mut package);
        assert!(xml.contains(source), "{xml}");
        // Splitting and joining at the same place changes nothing in the file.
        let caret = package.model.split_paragraph(at(0, 2));
        assert_eq!(
            package.model.join_paragraphs(0, caret.paragraph),
            Some(at(0, 2))
        );
        assert!(saved_xml(&mut package).contains(source));
    }

    #[test]
    fn empty_paragraphs_accept_text_with_the_look_of_their_mark() {
        let (_folder, mut package) = package_with(
            r#"<w:p><w:pPr><w:rPr><w:b/><w:sz w:val="40"/></w:rPr></w:pPr></w:p><w:p/><w:p><w:r><w:drawing/></w:r></w:p>"#,
            &[],
        );
        let caret = package
            .model
            .insert_paragraphs(at(0, 0), at(0, 0), "Первая\r\nВторая");
        assert_eq!(caret, at(1, 6));
        package.model.replace_range(at(2, 0), at(2, 0), "Третья");
        package.model.replace_range(at(3, 0), at(3, 0), "Рисунок");
        assert_eq!(
            texts(&package.model),
            ["Первая", "Вторая", "Третья", "Рисунок"]
        );
        let first = &package.model.paragraphs[1].fragments[0];
        assert_eq!(
            (first.size_half_points(), first.format.bold),
            (Some(40), true)
        );
        let xml = saved_xml(&mut package);
        assert_eq!(
            xml.matches(r#"<w:r><w:rPr><w:b/><w:sz w:val="40"/></w:rPr><w:t>"#)
                .count(),
            2,
            "{xml}"
        );
        // Typed text can be formatted, split and joined like any other.
        let bold = FormatChange {
            bold: Some(false),
            italic: Some(true),
            ..Default::default()
        };
        assert!(package.model.format_range(at(0, 1), at(1, 3), bold));
        package.model.join_paragraphs(0, 1).unwrap();
        package.model.split_paragraph(at(0, 8));
        assert_eq!(texts(&package.model)[..2], ["ПерваяВт", "орая"]);
        saved_xml(&mut package);
    }

    #[test]
    fn section_ends_and_tables_are_not_joined() {
        let (_folder, mut package) = package_with(
            r#"<w:p><w:pPr><w:sectPr/></w:pPr><w:r><w:t>Раздел</w:t></w:r></w:p><w:p><w:r><w:t>А</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Б</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>В</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:p><w:r><w:t>Г</w:t></w:r></w:p><w:sdt><w:sdtContent><w:p><w:r><w:t>Д</w:t></w:r></w:p></w:sdtContent></w:sdt>"#,
            &[],
        );
        let before = package.model.clone();
        for (first, second) in [(0, 1), (1, 2), (2, 3), (3, 4), (1, 4), (4, 5)] {
            assert_eq!(package.model.join_paragraphs(first, second), None);
        }
        assert_eq!(package.model, before);
        // A section keeps its border: Enter gives a line break there.
        package.model.split_paragraph(at(0, 3));
        assert_eq!(package.model.paragraphs[0].text(), "Раз\nдел");
        package.model.split_paragraph(at(2, 1));
        let DocumentBlock::Table { rows, .. } = &package.model.blocks[2] else {
            panic!("table expected");
        };
        assert_eq!(rows[0].cells, [vec![2, 3], vec![4]]);
        let xml = saved_xml(&mut package);
        assert_eq!(xml.matches("<w:sectPr/>").count(), 1);
        // Deleting everything keeps the table and the section.
        let end = package.model.end();
        package.model.replace_range(at(0, 0), end, "");
        assert!(texts(&package.model).iter().all(String::is_empty));
        saved_xml(&mut package);
    }

    #[test]
    fn images_and_page_breaks_stay_between_the_same_words() {
        let (_folder, mut package) = package_with(
            r#"<w:p><w:r><w:t>До</w:t><w:drawing/><w:t>после</w:t></w:r></w:p><w:p><w:r><w:t>А</w:t><w:br w:type="page"/><w:t>Б</w:t></w:r></w:p>"#,
            &[],
        );
        let image = package.model.drawings[0];
        let located = |package: &DocxPackage| package.model.locate(image).unwrap();
        package.model.split_paragraph(at(0, 1));
        assert_eq!(located(&package), 1);
        package.model.split_paragraph(at(0, 0));
        assert_eq!(located(&package), 2);
        let breaks: Vec<_> = package
            .model
            .paragraphs
            .iter()
            .map(|p| p.page_break_after)
            .collect();
        assert_eq!(breaks, [false, false, false, true]);
        package.model.split_paragraph(at(3, 1));
        assert!(package.model.paragraphs[3].page_break_after);
        package.model.join_paragraphs(3, 4).unwrap();
        package.model.join_paragraphs(2, 3).unwrap();
        assert!(package.model.paragraphs[2].page_break_after);
        let xml = saved_xml(&mut package);
        let order: Vec<_> = ["<w:drawing/>", "после", "А", r#"w:type="page""#, "Б"]
            .iter()
            .map(|part| xml.find(part).unwrap())
            .collect();
        assert!(order.is_sorted(), "{xml}");
    }

    #[test]
    fn automatic_numbers_follow_new_and_removed_paragraphs() {
        let numbering = br#"<w:numbering><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1)"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num></w:numbering>"#;
        let item = |text: &str| {
            format!(
                r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>"#
            )
        };
        let (_folder, mut package) = package_with(
            &(item("Один") + &item("Два")),
            &[("word/numbering.xml", numbering)],
        );
        let labels = |package: &DocxPackage| -> Vec<String> {
            let paragraphs = package.model.paragraphs.iter();
            paragraphs
                .map(|p| p.layout.label.clone().unwrap())
                .collect()
        };
        package.model.split_paragraph(at(0, 4));
        assert_eq!(labels(&package), ["1)", "2)", "3)"]);
        saved_xml(&mut package);
        package.model.join_paragraphs(0, 1).unwrap();
        assert_eq!(labels(&package), ["1)", "2)"]);
        // The numbering also reaches the window process.
        let json = serde_json::to_vec(&package.model).unwrap();
        let mut copy: DocumentModel = serde_json::from_slice(&json).unwrap();
        assert_eq!(copy, package.model);
        copy.split_paragraph(at(0, 1));
        assert_eq!(copy.paragraphs[2].layout.label.as_deref(), Some("3)"));
    }

    /// Thousands of random edits: after each batch the file must reopen with
    /// exactly the text and formatting of the editor.
    #[test]
    fn random_edits_always_save_what_the_editor_shows() {
        let inner = "<w:txbxContent><w:p><w:r><w:t>Надпись</w:t></w:r></w:p><w:p/></w:txbxContent>";
        let source = body(&format!(
            r#"<w:p><w:pPr><w:rPr><w:i/></w:rPr></w:pPr></w:p><w:p><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:b/><w:rPrChange><w:rPr><w:i/></w:rPr></w:rPrChange></w:rPr><w:t>Один</w:t><w:tab/><w:t>два</w:t><w:t>три</w:t></w:r><w:hyperlink><w:r><w:t>ссылка</w:t></w:r></w:hyperlink></w:p><w:bookmarkEnd w:id="1"/><w:p/><w:p><w:r><w:br/><w:t>с переноса</w:t><w:drawing/><w:br w:type="page"/><w:t>хвост</w:t></w:r></w:p><w:p><w:r><w:t>Рамка</w:t><mc:AlternateContent><mc:Choice>{inner}</mc:Choice><mc:Fallback>{inner}</mc:Fallback></mc:AlternateContent><w:t>после</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Ячейка</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p/></w:tc></w:tr></w:tbl><w:p/></w:tc><w:tc><w:p><w:r><w:t>Вторая</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:p><w:pPr><w:sectPr/></w:pPr></w:p><w:p><w:r><w:t>Конец</w:t></w:r></w:p>"#
        ));
        let original = parse_document_xml(source.as_bytes()).unwrap();
        let same = rewrite_document_xml(source.as_bytes(), &original, &original).unwrap();
        assert_eq!(String::from_utf8(same).unwrap(), source);
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % limit.max(1) as u64) as usize
        };
        for round in 0..2_000 {
            let mut model = original.clone();
            let mut history = Vec::new();
            for _ in 0..1 + round % 12 {
                let mut pick = |model: &DocumentModel| {
                    let paragraph = random(model.paragraphs.len());
                    at(
                        paragraph,
                        random(model.paragraphs[paragraph].len_chars() + 1),
                    )
                };
                let (a, b) = (pick(&model), pick(&model));
                let (start, end) = (a.min(b), a.max(b));
                let action = random(8);
                history.push((action, start, end));
                match action {
                    0..=2 => {
                        model.split_paragraph(a);
                    }
                    3 | 4 => {
                        if let Some(next) = model.neighbour(a.paragraph, true) {
                            model.join_paragraphs(a.paragraph, next);
                        }
                    }
                    5 => {
                        model.insert_paragraphs(a, a, "Ж\n\nя\t<&>");
                    }
                    6 if random(4) == 0 => {
                        model.replace_range(start, end, "Q");
                    }
                    _ => {
                        let change = FormatChange {
                            size: (random(2) == 0).then_some(30),
                            bold: Some(random(2) == 0),
                            ..Default::default()
                        };
                        model.format_range(start, end, change);
                    }
                }
            }
            let xml = rewrite_document_xml(source.as_bytes(), &model, &original)
                .unwrap_or_else(|error| panic!("round {round}: {error} {history:?}"));
            let reopened = parse_document_xml(&xml)
                .unwrap_or_else(|error| panic!("round {round}: {error} {history:?}"));
            assert!(
                reopened.same_content(&model),
                "round {round}: {history:?}\n{:?}\n{:?}\n{}",
                texts(&model),
                texts(&reopened),
                String::from_utf8_lossy(&xml)
            );
            let xml = String::from_utf8(xml).unwrap();
            for kept in [
                "<w:drawing/>",
                "<w:bookmarkEnd",
                "<w:sectPr/>",
                "<mc:Choice>",
            ] {
                assert_eq!(xml.matches(kept).count(), 1, "round {round}: {kept}");
            }
        }
    }

    #[test]
    fn a_new_paragraph_leaves_notes_fields_and_links_behind() {
        let note = r#"<w:r><w:footnoteReference w:id="2"/></w:r>"#;
        let field = r#"<w:r><w:fldChar w:fldCharType="begin"/></w:r><w:r><w:t>дата</w:t></w:r><w:r><w:fldChar w:fldCharType="end"/></w:r>"#;
        let (_folder, mut package) = package_with(
            &format!(
                r#"<w:p><w:r><w:rPr><w:rStyle w:val="S"/><w:b/></w:rPr><w:t>Текст.</w:t></w:r>{note}</w:p><w:p>{field}</w:p><w:p><w:fldSimple w:instr="DATE"><w:r><w:t>поле</w:t></w:r></w:fldSimple></w:p><w:p><w:hyperlink w:anchor="a"><w:r><w:t>ссылка</w:t></w:r></w:hyperlink><w:r><w:t xml:space="preserve"> после</w:t></w:r></w:p>"#
            ),
            &[],
        );
        for index in [3, 2, 1, 0] {
            let length = if index == 3 {
                6
            } else {
                package.model.paragraphs[index].len_chars()
            };
            let caret = package.model.split_paragraph(at(index, length));
            package.model.replace_range(caret, caret, "Новый");
        }
        let xml = saved_xml(&mut package);
        // The new text looks like the text before it.
        assert!(xml.contains(&format!(r#"{note}</w:p><w:p><w:r><w:rPr><w:rStyle w:val="S"/><w:b/></w:rPr><w:t>Новый</w:t></w:r></w:p>"#)), "{xml}");
        assert!(
            xml.contains(&format!(
                "{field}</w:p><w:p><w:r><w:t>Новый</w:t></w:r></w:p>"
            )),
            "{xml}"
        );
        assert_eq!(xml.matches("fldSimple w:instr").count(), 1, "{xml}");
        assert_eq!(xml.matches("<w:hyperlink").count(), 1, "{xml}");
        assert!(xml.contains("Новый после"), "{xml}");
        // Joining puts it behind the note, where it was read.
        package.model.join_paragraphs(0, 1).unwrap();
        let xml = saved_xml(&mut package);
        assert!(xml.find("footnoteReference").unwrap() < xml.find("Новый").unwrap());
    }

    #[test]
    fn text_typed_below_an_image_stays_below_it_after_joining() {
        let (_folder, mut package) = package_with(
            "<w:p><w:r><w:drawing/></w:r></w:p><w:p/><w:p><w:r><w:t>А</w:t></w:r><w:r><w:drawing/></w:r></w:p><w:p/>",
            &[],
        );
        package.model.replace_range(at(3, 0), at(3, 0), "вторая");
        package.model.replace_range(at(1, 0), at(1, 0), "первая");
        package.model.join_paragraphs(2, 3).unwrap();
        package.model.join_paragraphs(0, 1).unwrap();
        let xml = saved_xml(&mut package);
        let order: Vec<_> = xml
            .match_indices("<w:drawing/>")
            .map(|(at, _)| at)
            .collect();
        assert!(order[0] < xml.find("первая").unwrap(), "{xml}");
        assert!(order[1] < xml.find("вторая").unwrap(), "{xml}");
    }

    #[test]
    fn tracked_marks_and_phonetic_guides_stay_valid() {
        let revision = r#"<w:ins w:id="1" w:author="x"/>"#;
        let ruby = r#"<w:ruby><w:rubyPr/><w:rt><w:r><w:t>あ</w:t></w:r></w:rt><w:rubyBase><w:r><w:t>漢字</w:t></w:r></w:rubyBase></w:ruby>"#;
        let (_folder, mut package) = package_with(
            &format!(
                r#"<w:p><w:pPr><w:rPr>{revision}<w:b/></w:rPr></w:pPr></w:p><w:p><w:r>{ruby}</w:r></w:p>"#
            ),
            &[],
        );
        let caret = package
            .model
            .insert_paragraphs(at(0, 0), at(0, 0), "раз\nдва");
        assert_eq!(caret, at(1, 3));
        package.model.split_paragraph(at(2, 2));
        assert_eq!(package.model.paragraphs.len(), 3, "a guide is not divided");
        // Nor after it was joined to plain text.
        let mut joined = package.model.clone();
        joined.join_paragraphs(1, 2).unwrap();
        let end = joined.paragraphs[1].len_chars();
        joined.split_paragraph(at(1, end - 1));
        assert_eq!(joined.paragraphs.len(), 2);
        let xml = saved_xml(&mut package);
        assert_eq!(xml.matches("<w:ins ").count(), 1, "{xml}");
        assert_eq!(
            xml.matches("<w:r><w:rPr><w:b/></w:rPr><w:t>").count(),
            2,
            "{xml}"
        );
        assert_eq!(xml.matches("<w:ruby>").count(), 1);
    }

    #[test]
    fn new_character_properties_take_their_place_in_the_schema() {
        let (_folder, mut package) = package_with(
            r#"<w:p><w:r><w:rPr><w:rStyle w:val="S"/><w:i/><w:color w:val="FF0000"/><w:shd w:val="clear"><w:x/></w:shd><w:lang w:val="ru-RU"/><w:rPrChange><w:rPr><w:b/></w:rPr></w:rPrChange></w:rPr><w:t>Текст</w:t></w:r></w:p>"#,
            &[],
        );
        let format = RunFormat {
            bold: true,
            italic: true,
            underline: true,
            ..Default::default()
        };
        let fragment = &mut package.model.paragraphs[0].fragments[0];
        fragment.format = format;
        fragment.font_size_half_points = Some(30);
        let xml = saved_xml(&mut package);
        let expected = r#"<w:rStyle w:val="S"/><w:b/><w:i/><w:color w:val="FF0000"/><w:sz w:val="30"/><w:u w:val="single"/><w:shd w:val="clear"><w:x/></w:shd><w:lang w:val="ru-RU"/><w:rPrChange>"#;
        assert!(xml.contains(expected), "{xml}");
    }
}
