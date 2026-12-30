//! Resolves inherited WordprocessingML formatting for display and printing.
//!
//! Everything here is read-only: the resolved values never flow back into the
//! package. Saving keeps styles.xml, numbering.xml and unknown properties intact.
use crate::docx::{LineRule, ParagraphAlignment, ParagraphLayout, RunFormat, RunStyle};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use std::collections::{HashMap, HashSet};

/// Longest `w:basedOn` chain followed; also breaks cyclic style definitions.
const MAX_STYLE_DEPTH: usize = 16;
const LEVELS: usize = 9;
/// Gap used only for packages without styles.xml (7.5 pt).
const UNSTYLED_PARAGRAPH_GAP: u32 = 150;

pub(crate) fn attribute(event: &BytesStart<'_>, name: &[u8]) -> Option<String> {
    event.attributes().flatten().find_map(|attribute| {
        (attribute.key.as_ref() == name)
            .then(|| {
                attribute
                    .normalized_value(XmlVersion::Implicit1_0)
                    .ok()
                    .map(|v| v.into_owned())
            })
            .flatten()
    })
}

fn number(event: &BytesStart<'_>, name: &[u8]) -> Option<i32> {
    // Some producers write fractional twips; Word accepts them as integers.
    let value = attribute(event, name)?.trim().parse::<f32>().ok()?;
    value
        .is_finite()
        .then_some(value.clamp(-31_680.0, 31_680.0) as i32)
}

/// OOXML on/off element: present without a value means "on".
pub(crate) fn flag(event: &BytesStart<'_>) -> bool {
    !matches!(
        attribute(event, b"w:val").as_deref(),
        Some("0" | "false" | "off" | "none")
    )
}

fn overlay<T: Clone>(target: &mut Option<T>, source: &Option<T>) {
    if source.is_some() {
        target.clone_from(source);
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RunProps {
    style: Option<String>,
    font: Option<FontRef>,
    pub(crate) size: Option<u16>,
    pub(crate) bold: Option<bool>,
    pub(crate) italic: Option<bool>,
    pub(crate) underline: Option<bool>,
    pub(crate) strike: Option<bool>,
    /// `Some(None)` is the explicit "auto" colour.
    color: Option<Option<[u8; 3]>>,
}

#[derive(Debug, Clone)]
enum FontRef {
    Name(String),
    MajorTheme,
    MinorTheme,
}

impl RunProps {
    pub(crate) fn read(&mut self, event: &BytesStart<'_>) {
        match event.name().as_ref() {
            b"w:rStyle" => self.style = attribute(event, b"w:val"),
            b"w:rFonts" => {
                let theme = attribute(event, b"w:asciiTheme")
                    .or_else(|| attribute(event, b"w:hAnsiTheme"))
                    .map(|theme| {
                        if theme.starts_with("major") {
                            FontRef::MajorTheme
                        } else {
                            FontRef::MinorTheme
                        }
                    });
                let name = attribute(event, b"w:ascii")
                    .or_else(|| attribute(event, b"w:hAnsi"))
                    .filter(|name| !name.trim().is_empty())
                    .map(FontRef::Name);
                overlay(&mut self.font, &theme.or(name));
            }
            b"w:sz" => {
                if let Some(size) = number(event, b"w:val").filter(|size| *size > 0) {
                    self.size = Some(size as u16);
                }
            }
            b"w:b" => self.bold = Some(flag(event)),
            b"w:i" => self.italic = Some(flag(event)),
            b"w:u" => self.underline = Some(flag(event)),
            b"w:strike" => self.strike = Some(flag(event)),
            b"w:color" => {
                self.color = attribute(event, b"w:val").map(|value| {
                    let rgb = u32::from_str_radix(&value, 16).ok()?;
                    (value.len() == 6).then_some([(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8])
                })
            }
            _ => {}
        }
    }

    /// Only the properties written on the run itself; these are what Save edits.
    pub(crate) fn explicit_format(&self) -> RunFormat {
        RunFormat {
            bold: self.bold.unwrap_or(false),
            italic: self.italic.unwrap_or(false),
            underline: self.underline.unwrap_or(false),
            strike: self.strike.unwrap_or(false),
        }
    }

    fn apply(&mut self, other: &Self) {
        overlay(&mut self.font, &other.font);
        overlay(&mut self.size, &other.size);
        overlay(&mut self.bold, &other.bold);
        overlay(&mut self.italic, &other.italic);
        overlay(&mut self.underline, &other.underline);
        overlay(&mut self.strike, &other.strike);
        overlay(&mut self.color, &other.color);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ParaProps {
    style: Option<String>,
    alignment: Option<ParagraphAlignment>,
    left: Option<i32>,
    right: Option<i32>,
    first_line: Option<i32>,
    before: Option<i32>,
    after: Option<i32>,
    line: Option<i32>,
    line_rule: Option<LineRule>,
    page_break_before: Option<bool>,
    contextual: Option<bool>,
    /// Position and whether the stop is cleared.
    tabs: Vec<(i32, bool)>,
    num_id: Option<i32>,
    level: Option<i32>,
}

impl ParaProps {
    pub(crate) fn read(&mut self, event: &BytesStart<'_>) {
        match event.name().as_ref() {
            b"w:pStyle" => self.style = attribute(event, b"w:val"),
            b"w:jc" => {
                self.alignment = attribute(event, b"w:val").map(|value| match value.as_str() {
                    "center" => ParagraphAlignment::Center,
                    "right" | "end" => ParagraphAlignment::Right,
                    "both" | "distribute" => ParagraphAlignment::Justify,
                    _ => ParagraphAlignment::Left,
                })
            }
            b"w:ind" => {
                // `start`/`end` are the strict-OOXML names of `left`/`right`.
                let left = number(event, b"w:left").or_else(|| number(event, b"w:start"));
                let right = number(event, b"w:right").or_else(|| number(event, b"w:end"));
                let first = number(event, b"w:hanging")
                    .map(|value| -value)
                    .or_else(|| number(event, b"w:firstLine"));
                overlay(&mut self.left, &left);
                overlay(&mut self.right, &right);
                overlay(&mut self.first_line, &first);
            }
            b"w:spacing" => {
                overlay(&mut self.before, &number(event, b"w:before"));
                overlay(&mut self.after, &number(event, b"w:after"));
                if let Some(line) = number(event, b"w:line") {
                    self.line = Some(line);
                    self.line_rule = Some(match attribute(event, b"w:lineRule").as_deref() {
                        Some("exact") => LineRule::Exact,
                        Some("atLeast") => LineRule::AtLeast,
                        _ => LineRule::Auto,
                    });
                }
            }
            b"w:pageBreakBefore" => self.page_break_before = Some(flag(event)),
            b"w:contextualSpacing" => self.contextual = Some(flag(event)),
            b"w:tab" => {
                if let Some(position) = number(event, b"w:pos") {
                    let clear = attribute(event, b"w:val").as_deref() == Some("clear");
                    self.tabs.push((position, clear));
                }
            }
            b"w:numId" => self.num_id = number(event, b"w:val"),
            b"w:ilvl" => self.level = number(event, b"w:val"),
            _ => {}
        }
    }

    fn apply(&mut self, other: &Self) {
        overlay(&mut self.alignment, &other.alignment);
        overlay(&mut self.left, &other.left);
        overlay(&mut self.right, &other.right);
        overlay(&mut self.first_line, &other.first_line);
        overlay(&mut self.before, &other.before);
        overlay(&mut self.after, &other.after);
        overlay(&mut self.line, &other.line);
        overlay(&mut self.line_rule, &other.line_rule);
        overlay(&mut self.page_break_before, &other.page_break_before);
        overlay(&mut self.contextual, &other.contextual);
        overlay(&mut self.num_id, &other.num_id);
        overlay(&mut self.level, &other.level);
        self.tabs.extend_from_slice(&other.tabs);
    }

    fn tab_stops(&self) -> Vec<i32> {
        let mut stops = Vec::new();
        for (position, clear) in &self.tabs {
            stops.retain(|stop| stop != position);
            if !clear && *position > 0 {
                stops.push(*position);
            }
        }
        stops.sort_unstable();
        stops
    }
}

#[derive(Debug, Default)]
struct Style {
    based_on: Option<String>,
    paragraph: ParaProps,
    run: RunProps,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Level {
    start: Option<u32>,
    format: String,
    text: String,
    /// Only needed while the document is parsed.
    #[serde(skip)]
    paragraph: ParaProps,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Numbering {
    abstract_id: i32,
    start_overrides: HashMap<usize, u32>,
}

/// List definitions of numbering.xml, kept with the model so that numbers
/// follow when paragraphs are added or removed.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Lists {
    levels: HashMap<i32, Vec<Level>>,
    numbering: HashMap<i32, Numbering>,
}

/// Formatting context of one package. The default value describes a package
/// that has no styles, theme or numbering parts.
#[derive(Debug, Default)]
pub(crate) struct StyleSheet {
    present: bool,
    default_paragraph: ParaProps,
    default_run: RunProps,
    default_style: Option<String>,
    styles: HashMap<String, Style>,
    major_font: Option<String>,
    minor_font: Option<String>,
    pub(crate) lists: Lists,
}

/// Malformed optional parts must never block opening the document text, so the
/// readers below stop at the first XML error and keep what they already have.
fn for_each_event(xml: &[u8], mut visit: impl FnMut(&Event<'_>)) {
    let mut reader = Reader::from_reader(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(event) => visit(&event),
        }
    }
}

impl StyleSheet {
    pub(crate) fn from_parts(
        styles: Option<&[u8]>,
        theme: Option<&[u8]>,
        numbering: Option<&[u8]>,
    ) -> Self {
        let mut sheet = Self::default();
        if let Some(xml) = styles {
            sheet.present = true;
            sheet.read_styles(xml);
        }
        if let Some(xml) = theme {
            sheet.read_theme(xml);
        }
        if let Some(xml) = numbering {
            sheet.read_numbering(xml);
        }
        sheet
    }

    fn read_styles(&mut self, xml: &[u8]) {
        let mut current: Option<(String, Style)> = None;
        // Conditional table formatting and tracked changes repeat pPr/rPr with
        // values that do not belong to the style itself.
        let mut ignored = 0usize;
        for_each_event(xml, |event| match event {
            Event::Start(e)
                if matches!(
                    e.name().as_ref(),
                    b"w:tblStylePr" | b"w:pPrChange" | b"w:rPrChange"
                ) =>
            {
                ignored += 1;
            }
            Event::End(e)
                if matches!(
                    e.name().as_ref(),
                    b"w:tblStylePr" | b"w:pPrChange" | b"w:rPrChange"
                ) =>
            {
                ignored = ignored.saturating_sub(1);
            }
            Event::Start(e) if e.name().as_ref() == b"w:style" => {
                let id = attribute(e, b"w:styleId").unwrap_or_default();
                let is_default = attribute(e, b"w:default")
                    .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "on"));
                if is_default && attribute(e, b"w:type").as_deref() == Some("paragraph") {
                    self.default_style = Some(id.clone());
                }
                current = Some((id, Style::default()));
            }
            Event::End(e) if e.name().as_ref() == b"w:style" => {
                if let Some((id, style)) = current.take() {
                    self.styles.insert(id, style);
                }
            }
            Event::Start(e) | Event::Empty(e) if ignored == 0 => match current.as_mut() {
                Some((_, style)) if e.name().as_ref() == b"w:basedOn" => {
                    style.based_on = attribute(e, b"w:val");
                }
                Some((_, style)) => {
                    style.paragraph.read(e);
                    style.run.read(e);
                }
                None => {
                    self.default_paragraph.read(e);
                    self.default_run.read(e);
                }
            },
            _ => {}
        });
    }

    fn read_theme(&mut self, xml: &[u8]) {
        let mut major = None;
        for_each_event(xml, |event| {
            if let Event::Start(e) | Event::Empty(e) = event {
                match e.name().as_ref() {
                    b"a:majorFont" => major = Some(true),
                    b"a:minorFont" => major = Some(false),
                    b"a:latin" => {
                        let face = attribute(e, b"typeface").filter(|name| !name.trim().is_empty());
                        match major {
                            Some(true) if self.major_font.is_none() => self.major_font = face,
                            Some(false) if self.minor_font.is_none() => self.minor_font = face,
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    fn read_numbering(&mut self, xml: &[u8]) {
        let mut abstract_id = None;
        let mut num_id = None;
        let mut level = 0usize;
        for_each_event(xml, |event| match event {
            Event::Start(e) | Event::Empty(e) => match e.name().as_ref() {
                b"w:abstractNum" => {
                    abstract_id = number(e, b"w:abstractNumId");
                    num_id = None;
                    if let Some(id) = abstract_id {
                        self.lists.levels.insert(id, vec![Level::default(); LEVELS]);
                    }
                }
                b"w:num" => {
                    abstract_id = None;
                    num_id = number(e, b"w:numId");
                    if let Some(id) = num_id {
                        self.lists.numbering.insert(id, Numbering::default());
                    }
                }
                b"w:lvl" | b"w:lvlOverride" => {
                    level = number(e, b"w:ilvl")
                        .unwrap_or(0)
                        .clamp(0, LEVELS as i32 - 1) as usize;
                }
                name => {
                    if let Some(numbering) = num_id.and_then(|id| self.lists.numbering.get_mut(&id))
                    {
                        if name == b"w:abstractNumId" {
                            numbering.abstract_id = number(e, b"w:val").unwrap_or(-1);
                        } else if name == b"w:startOverride" {
                            if let Some(start) = number(e, b"w:val") {
                                numbering.start_overrides.insert(level, start.max(0) as u32);
                            }
                        }
                        return;
                    }
                    let Some(target) = abstract_id
                        .and_then(|id| self.lists.levels.get_mut(&id))
                        .and_then(|levels| levels.get_mut(level))
                    else {
                        return;
                    };
                    match name {
                        b"w:start" => {
                            target.start = number(e, b"w:val").map(|value| value.max(0) as u32)
                        }
                        b"w:numFmt" => target.format = attribute(e, b"w:val").unwrap_or_default(),
                        b"w:lvlText" => target.text = attribute(e, b"w:val").unwrap_or_default(),
                        b"w:ind" => target.paragraph.read(e),
                        _ => {}
                    }
                }
            },
            _ => {}
        });
    }

    fn chain(&self, id: Option<&str>) -> Vec<&Style> {
        let mut chain = Vec::new();
        let mut next = id;
        while let Some(style) = next.and_then(|id| self.styles.get(id)) {
            if chain.len() == MAX_STYLE_DEPTH {
                break;
            }
            chain.push(style);
            next = style.based_on.as_deref();
        }
        chain.reverse();
        chain
    }

    fn paragraph_style<'a>(&'a self, direct: &'a ParaProps) -> Option<&'a str> {
        direct
            .style
            .as_deref()
            .filter(|id| self.styles.contains_key(*id))
            .or(self.default_style.as_deref())
    }

    fn font_name(&self, font: &FontRef) -> Option<String> {
        match font {
            FontRef::Name(name) => Some(name.clone()),
            FontRef::MajorTheme => self.major_font.clone(),
            FontRef::MinorTheme => self.minor_font.clone(),
        }
    }

    /// Effective run appearance. An explicit "off" on the run cancels a style.
    pub(crate) fn run_style(
        &self,
        paragraph: &ParaProps,
        direct: &RunProps,
        fonts: &mut Vec<String>,
    ) -> RunStyle {
        let mut run = self.default_run.clone();
        for style in self.chain(self.paragraph_style(paragraph)) {
            run.apply(&style.run);
        }
        for style in self.chain(direct.style.as_deref()) {
            run.apply(&style.run);
        }
        let inherited_size = run.size.or(self.present.then_some(20));
        run.apply(direct);
        let font = run
            .font
            .as_ref()
            .and_then(|font| self.font_name(font))
            .and_then(|name| {
                let index = fonts.iter().position(|known| *known == name);
                let index = index.unwrap_or_else(|| {
                    fonts.push(name);
                    fonts.len() - 1
                });
                u16::try_from(index).ok()
            });
        RunStyle {
            font,
            size: inherited_size,
            format: run.explicit_format(),
            color: run.color.flatten(),
        }
    }

    pub(crate) fn paragraph_layout(
        &self,
        direct: &ParaProps,
        mark: &RunProps,
        fonts: &mut Vec<String>,
    ) -> (ParagraphAlignment, ParagraphLayout, ContextualStyle) {
        let mut from_styles = ParaProps::default();
        for style in self.chain(self.paragraph_style(direct)) {
            from_styles.apply(&style.paragraph);
        }
        let num_id = direct.num_id.or(from_styles.num_id).filter(|id| *id != 0);
        let level_index = direct
            .level
            .or(from_styles.level)
            .unwrap_or(0)
            .clamp(0, LEVELS as i32 - 1) as usize;
        let level = num_id
            .and_then(|id| self.lists.numbering.get(&id))
            .and_then(|numbering| self.lists.levels.get(&numbering.abstract_id))
            .and_then(|levels| levels.get(level_index));
        let mut props = self.default_paragraph.clone();
        // Indents of a list applied directly win over the style; a list that
        // comes from the style itself yields to that style's own indents.
        if let (Some(level), None) = (level, direct.num_id) {
            props.apply(&level.paragraph);
        }
        props.apply(&from_styles);
        if let (Some(level), Some(_)) = (level, direct.num_id) {
            props.apply(&level.paragraph);
        }
        props.apply(direct);

        let mark_style = self.run_style(direct, mark, fonts);
        let layout = ParagraphLayout {
            left: props.left.unwrap_or(0),
            right: props.right.unwrap_or(0),
            first_line: props.first_line.unwrap_or(0),
            before: props.before.unwrap_or(0).max(0) as u32,
            after: match props.after {
                Some(after) => after.max(0) as u32,
                None if self.present => 0,
                None => UNSTYLED_PARAGRAPH_GAP,
            },
            line: props.line.unwrap_or(0).max(0) as u32,
            line_rule: props.line_rule.unwrap_or_default(),
            page_break_before: props.page_break_before.unwrap_or(false),
            label: None,
            list: num_id.map(|id| (id, level_index)),
            contextual: props.contextual.unwrap_or(false),
            tabs: props.tab_stops(),
            mark: RunStyle {
                size: mark.size.or(mark_style.size),
                ..mark_style
            },
        };
        let contextual = ContextualStyle {
            enabled: props.contextual.unwrap_or(false),
            style: self.paragraph_style(direct).map(str::to_owned),
        };
        (props.alignment.unwrap_or_default(), layout, contextual)
    }
}

impl Lists {
    pub(crate) fn is_empty(&self) -> bool {
        self.numbering.is_empty()
    }

    pub(crate) fn label(
        &self,
        num_id: i32,
        level: usize,
        counters: &mut ListCounters,
    ) -> Option<String> {
        let numbering = self.numbering.get(&num_id)?;
        let levels = self.levels.get(&numbering.abstract_id)?;
        let start = |index: usize| {
            numbering
                .start_overrides
                .get(&index)
                .copied()
                .or(levels[index].start)
                .unwrap_or(1)
        };
        let values = counters.values.entry(numbering.abstract_id).or_default();
        if counters.started.insert(num_id) {
            for index in numbering.start_overrides.keys() {
                values[*index] = None;
            }
        }
        values[level] = Some(match values[level] {
            Some(value) => value.saturating_add(1),
            None => start(level),
        });
        for deeper in &mut values[level + 1..] {
            *deeper = None;
        }
        let definition = &levels[level];
        if definition.format == "none" {
            return None;
        }
        if definition.format == "bullet" {
            // Symbol/Wingdings bullets live in the private use area and have no
            // glyph in ordinary fonts.
            let text = definition
                .text
                .chars()
                .map(|c| {
                    if ('\u{e000}'..='\u{f8ff}').contains(&c) || c == 'o' {
                        '•'
                    } else {
                        c
                    }
                })
                .collect::<String>();
            return (!text.is_empty()).then_some(text);
        }
        let mut label = String::new();
        let mut chars = definition.text.chars().peekable();
        while let Some(c) = chars.next() {
            let digit = chars.peek().and_then(|next| next.to_digit(10));
            match digit {
                Some(digit @ 1..=9) if c == '%' => {
                    chars.next();
                    let index = digit as usize - 1;
                    let value = values[index].unwrap_or_else(|| start(index));
                    label.push_str(&format_number(value, &levels[index].format));
                }
                _ => label.push(c),
            }
        }
        (!label.trim().is_empty()).then_some(label)
    }
}

#[derive(Debug, Default)]
pub(crate) struct ListCounters {
    values: HashMap<i32, [Option<u32>; LEVELS]>,
    started: HashSet<i32>,
}

/// `w:contextualSpacing`: no gap between neighbours of the same style.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ContextualStyle {
    pub(crate) enabled: bool,
    pub(crate) style: Option<String>,
}

fn format_number(value: u32, format: &str) -> String {
    fn letters(value: u32, alphabet: &[char]) -> String {
        let Some(index) = value.checked_sub(1) else {
            return "0".into();
        };
        let length = alphabet.len() as u32;
        // Word repeats the letter: z, aa, bb. The cap bounds hostile values.
        let repeat = (index / length + 1).min(16) as usize;
        std::iter::repeat_n(alphabet[(index % length) as usize], repeat).collect()
    }
    fn roman(mut value: u32) -> String {
        if value == 0 || value > 3_999 {
            return value.to_string();
        }
        let mut text = String::new();
        for (amount, digits) in [
            (1000, "m"),
            (900, "cm"),
            (500, "d"),
            (400, "cd"),
            (100, "c"),
            (90, "xc"),
            (50, "l"),
            (40, "xl"),
            (10, "x"),
            (9, "ix"),
            (5, "v"),
            (4, "iv"),
            (1, "i"),
        ] {
            while value >= amount {
                text.push_str(digits);
                value -= amount;
            }
        }
        text
    }
    let latin = || ('a'..='z').collect::<Vec<_>>();
    // Russian list letters skip ё, й, ъ, ы and ь.
    let russian = || "абвгдежзиклмнопрстуфхцчшщэюя".chars().collect::<Vec<_>>();
    match format {
        "lowerLetter" => letters(value, &latin()),
        "upperLetter" => letters(value, &latin()).to_uppercase(),
        "lowerRoman" => roman(value),
        "upperRoman" => roman(value).to_uppercase(),
        "russianLower" => letters(value, &russian()),
        "russianUpper" => letters(value, &russian()).to_uppercase(),
        "decimalZero" => format!("{value:02}"),
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_numbers_follow_word_formats() {
        assert_eq!(format_number(4, "decimal"), "4");
        assert_eq!(format_number(27, "lowerLetter"), "aa");
        assert_eq!(format_number(14, "upperRoman"), "XIV");
        assert_eq!(format_number(3, "russianLower"), "в");
        assert_eq!(format_number(0, "lowerLetter"), "0");
    }

    #[test]
    fn cyclic_styles_terminate() {
        let xml = br#"<w:styles><w:style w:type="paragraph" w:styleId="A"><w:basedOn w:val="B"/><w:rPr><w:b/></w:rPr></w:style><w:style w:type="paragraph" w:styleId="B"><w:basedOn w:val="A"/></w:style></w:styles>"#;
        let sheet = StyleSheet::from_parts(Some(xml), None, None);
        assert_eq!(sheet.chain(Some("A")).len(), MAX_STYLE_DEPTH);
    }

    #[test]
    fn multilevel_labels_count_and_restart() {
        let xml = br#"<w:numbering><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl><w:lvl w:ilvl="1"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1.%2."/></w:lvl></w:abstractNum><w:num w:numId="7"><w:abstractNumId w:val="0"/></w:num></w:numbering>"#;
        let sheet = StyleSheet::from_parts(None, None, Some(xml));
        let mut counters = ListCounters::default();
        let mut next = |level| sheet.lists.label(7, level, &mut counters).unwrap();
        assert_eq!(next(0), "1.");
        assert_eq!(next(1), "1.1.");
        assert_eq!(next(1), "1.2.");
        assert_eq!(next(0), "2.");
        assert_eq!(next(1), "2.1.");
    }
}
