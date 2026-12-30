//! Passive plain text, Markdown source and basic RTF text. No markup execution,
//! RichEdit/Office automation, embedded objects, URLs or document actions.
use crate::docx::{
    create_temporary_peer, paths_refer_to_same_file, replace_destination, source_fingerprint,
    DocxError, SourceFingerprint,
};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const LIMIT: usize = 8 * 1024 * 1024;
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TextKind {
    Txt,
    Markdown,
    Rtf,
}
impl TextKind {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Txt => "txt",
            Self::Markdown => "md",
            Self::Rtf => "rtf",
        }
    }
    fn of(path: &Path) -> Result<Self, DocxError> {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "txt" => Ok(Self::Txt),
            "md" => Ok(Self::Markdown),
            "rtf" => Ok(Self::Rtf),
            _ => Err(DocxError::UnsafeSave("choose TXT, MD or basic RTF".into())),
        }
    }
}
/// How the file stores its text. Kept from open to save, so that editing a
/// Windows-1251 file with CRLF line ends does not convert it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextFormat {
    encoding: &'static encoding_rs::Encoding,
    bom: bool,
    crlf: bool,
}

impl Default for TextFormat {
    fn default() -> Self {
        Self {
            encoding: encoding_rs::UTF_8,
            bom: false,
            crlf: false,
        }
    }
}

impl TextFormat {
    fn detect(bytes: &[u8]) -> Self {
        use encoding_rs::{Encoding, UTF_8};
        let (encoding, bom) = match Encoding::for_bom(bytes) {
            Some((encoding, _)) => (encoding, true),
            None if std::str::from_utf8(bytes).is_ok() => (UTF_8, false),
            None => (Self::guess_code_page(bytes), false),
        };
        let crlf = if encoding == encoding_rs::UTF_16LE || encoding == encoding_rs::UTF_16BE {
            encoding.decode(bytes).0.contains("\r\n")
        } else {
            // In a file with mixed line ends the prevailing kind wins.
            let pairs = bytes.windows(2).filter(|pair| *pair == b"\r\n").count();
            let feeds = bytes.iter().filter(|byte| **byte == b'\n').count();
            pairs > 0 && pairs * 2 >= feeds
        };
        Self {
            encoding,
            bom,
            crlf,
        }
    }

    /// Old files carry no mark of their code page. Russian text shows itself by
    /// neighbouring Cyrillic letters, Western text by single accented letters
    /// among Latin ones. Signs such as « or № say nothing.
    fn guess_code_page(bytes: &[u8]) -> &'static encoding_rs::Encoding {
        use encoding_rs::{IBM866, WINDOWS_1251, WINDOWS_1252};
        let cyrillic = |c: char| ('А'..='я').contains(&c) || matches!(c, 'Ё' | 'ё');
        // Pairs that occur in real words: the second letter is lower case, or
        // both are capitals.
        let words = |encoding: &'static encoding_rs::Encoding, bytes: &[u8]| {
            let text = encoding.decode_without_bom_handling(bytes).0;
            let next = text.chars().skip(1);
            text.chars()
                .zip(next)
                .filter(|(a, b)| {
                    cyrillic(*a)
                        && cyrillic(*b)
                        && (b.is_lowercase() || (a.is_uppercase() && a != b))
                })
                .count()
        };
        // Horizontal lines of a DOS table: "ННН" and "ДДД" on a Windows page.
        let frames = bytes
            .windows(3)
            .filter(|run| run == &[0xc4; 3] || run == &[0xcd; 3])
            .count();
        // With such lines, the other parts of the frame are no letters either.
        let unframed: Vec<u8> = bytes
            .iter()
            .map(|byte| match byte {
                0xb0..=0xdf if frames > 0 => b' ',
                byte => *byte,
            })
            .collect();
        // A dash or a number sign standing alone and a quote closing a word are
        // Windows typography; the DOS page has letters and lines there.
        let before = |index: usize| index.checked_sub(1).map_or(b' ', |at| bytes[at]);
        let after = |index: usize| bytes.get(index + 1).copied().unwrap_or(b' ');
        let signs = bytes
            .iter()
            .enumerate()
            .filter(|(index, byte)| match byte {
                0x96 | 0x97 | 0xb9 | 0x85 => {
                    before(*index) == b' ' && !after(*index).is_ascii_graphic()
                }
                0xbb => frames == 0 && before(*index) >= 0xc0,
                _ => false,
            })
            .count();
        let windows = words(WINDOWS_1251, &unframed) + 2 * signs;
        let dos = words(IBM866, bytes) + frames;
        let accented = bytes
            .windows(2)
            .filter(|pair| {
                (pair[0].is_ascii_alphabetic() && pair[1] >= 0xc0)
                    || (pair[0] >= 0xc0 && pair[1].is_ascii_lowercase())
            })
            .count();
        if accented > windows.max(dos) {
            WINDOWS_1252
        } else if dos > windows {
            IBM866
        } else {
            WINDOWS_1251
        }
    }

    pub fn encoding_name(self) -> &'static str {
        match self.encoding.name() {
            "IBM866" => "CP866",
            name => name,
        }
    }

    fn encode(&mut self, text: &str) -> Vec<u8> {
        let text = if self.crlf {
            std::borrow::Cow::Owned(text.replace('\n', "\r\n"))
        } else {
            std::borrow::Cow::Borrowed(text)
        };
        let utf16 = |unit: fn(u16) -> [u8; 2]| -> Vec<u8> {
            std::iter::once(0xfeff)
                .chain(text.encode_utf16())
                .flat_map(unit)
                .collect()
        };
        if self.encoding == encoding_rs::UTF_16LE {
            return utf16(u16::to_le_bytes);
        }
        if self.encoding == encoding_rs::UTF_16BE {
            return utf16(u16::to_be_bytes);
        }
        let (mut bytes, _, lossy) = self.encoding.encode(&text);
        if lossy {
            // A character the old code page lacks: UTF-8 keeps it.
            (self.encoding, self.bom) = (encoding_rs::UTF_8, false);
            bytes = std::borrow::Cow::Borrowed(text.as_bytes());
        }
        if self.bom {
            [b"\xef\xbb\xbf", bytes.as_ref()].concat()
        } else {
            bytes.into_owned()
        }
    }
}

pub struct TextDocument {
    pub text: String,
    pub kind: TextKind,
    pub format: TextFormat,
    path: Option<PathBuf>,
    protected_origin: Option<PathBuf>,
    fingerprint: Option<SourceFingerprint>,
    saved_text: String,
}
impl Default for TextDocument {
    fn default() -> Self {
        Self {
            text: String::new(),
            kind: TextKind::Txt,
            format: TextFormat::default(),
            path: None,
            protected_origin: None,
            fingerprint: None,
            saved_text: String::new(),
        }
    }
}
impl TextDocument {
    /// Recovery restores the passive text model directly, never reparses its
    /// contents as RTF/Markdown actions and never adopts the original path.
    pub fn recovered_copy(kind: TextKind, text: String, origin: Option<PathBuf>) -> Self {
        Self {
            text,
            kind,
            format: TextFormat::default(),
            path: None,
            protected_origin: origin,
            fingerprint: None,
            saved_text: String::new(),
        }
    }
    pub fn unicode_word_range(text: &str, index: usize) -> (usize, usize) {
        let chars = text.chars().collect::<Vec<_>>();
        if chars.is_empty() {
            return (0, 0);
        }
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let mut target = index.min(chars.len().saturating_sub(1));
        if !is_word(chars[target]) {
            if target > 0 && is_word(chars[target - 1]) {
                target -= 1;
            } else if target + 1 < chars.len() && is_word(chars[target + 1]) {
                target += 1;
            } else {
                return (index, index);
            }
        }
        let mut start = target;
        while start > 0 && is_word(chars[start - 1]) {
            start -= 1;
        }
        let mut end = target + 1;
        while end < chars.len() && is_word(chars[end]) {
            end += 1;
        }
        (start, end)
    }

    pub fn from_isolated(kind: TextKind, text: String, path: &Path) -> Result<Self, DocxError> {
        let fingerprint = source_fingerprint(path)?;
        let format = if kind == TextKind::Rtf {
            TextFormat::default()
        } else {
            let mut bytes = Vec::new();
            std::fs::File::open(path)?
                .take(LIMIT as u64)
                .read_to_end(&mut bytes)?;
            TextFormat::detect(&bytes)
        };
        Ok(Self {
            saved_text: text.clone(),
            text,
            kind,
            format,
            path: Some(path.to_path_buf()),
            protected_origin: (kind == TextKind::Rtf).then(|| path.to_path_buf()),
            fingerprint: Some(fingerprint),
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
    pub fn requires_save_as(&self) -> bool {
        self.path.is_none() || self.protected_origin.is_some()
    }
    pub fn is_dirty(&self) -> bool {
        self.text != self.saved_text
    }
    /// Open any UTF-8/UTF-16 file as literal text even when its extension
    /// belongs to a binary format. The source stays protected; Save As is
    /// required so a mismatched original cannot be overwritten as text.
    pub fn open_as_text(path: &Path) -> Result<Self, DocxError> {
        let before = source_fingerprint(path)?;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take((LIMIT + 1) as u64)
            .read_to_end(&mut bytes)?;
        let text = decode_unicode(&bytes)?;
        if source_fingerprint(path)? != before {
            return Err(DocxError::SourceChanged);
        }
        Ok(Self {
            text: text.clone(),
            kind: TextKind::Txt,
            format: TextFormat::default(),
            path: None,
            protected_origin: Some(path.to_path_buf()),
            fingerprint: None,
            saved_text: text,
        })
    }

    pub fn from_fallback_isolated(text: String, path: &Path) -> Result<Self, DocxError> {
        Ok(Self {
            text: text.clone(),
            kind: TextKind::Txt,
            format: TextFormat::default(),
            path: None,
            protected_origin: Some(path.to_path_buf()),
            fingerprint: None,
            saved_text: text,
        })
    }

    pub fn open(path: &Path) -> Result<Self, DocxError> {
        let before = source_fingerprint(path)?;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take((LIMIT + 1) as u64)
            .read_to_end(&mut bytes)?;
        let kind = TextKind::of(path)?;
        let text = decode(kind, &bytes)?;
        if source_fingerprint(path)? != before {
            return Err(DocxError::SourceChanged);
        }
        Ok(Self {
            saved_text: text.clone(),
            text,
            kind,
            format: if kind == TextKind::Rtf {
                TextFormat::default()
            } else {
                TextFormat::detect(&bytes)
            },
            path: Some(path.to_path_buf()),
            protected_origin: (kind == TextKind::Rtf).then(|| path.to_path_buf()),
            fingerprint: Some(before),
        })
    }
    pub fn destination_is_source(&self, destination: &Path) -> Result<bool, DocxError> {
        let source = self.protected_origin.as_ref().or(self.path.as_ref());
        match source {
            Some(source) => paths_refer_to_same_file(source, destination),
            None => Ok(false),
        }
    }

    pub fn destination_is_protected(&self, destination: &Path) -> Result<bool, DocxError> {
        match self.protected_origin.as_ref() {
            Some(origin) => paths_refer_to_same_file(origin, destination),
            None => Ok(false),
        }
    }

    pub fn source_changed(&self) -> Result<bool, DocxError> {
        let (Some(path), Some(fingerprint)) = (self.path.as_ref(), self.fingerprint.as_ref())
        else {
            return Ok(false);
        };
        Ok(source_fingerprint(path)? != *fingerprint)
    }

    pub fn save(&mut self, path: &Path) -> Result<(), DocxError> {
        let kind = TextKind::of(path)?;
        if let Some(origin) = &self.protected_origin {
            if paths_refer_to_same_file(origin, path)? {
                return Err(DocxError::UnsafeSave(
                    "original RTF is protected; save a separate basic RTF/TXT/MD copy".into(),
                ));
            }
        }
        if self.text.len() > LIMIT {
            return Err(DocxError::ResourceLimit("text exceeds 8 MiB".into()));
        }
        let replaces = self
            .path
            .as_deref()
            .map(|p| paths_refer_to_same_file(p, path))
            .transpose()?
            .unwrap_or(false);
        let check = || -> Result<(), DocxError> {
            if replaces && self.fingerprint.as_ref() != Some(&source_fingerprint(path)?) {
                return Err(DocxError::SourceChanged);
            }
            Ok(())
        };
        check()?;
        if self.text.contains('\r') {
            // Pasted line ends; the file keeps its own kind.
            self.text = self.text.replace("\r\n", "\n").replace('\r', "\n");
        }
        let bytes = if kind == TextKind::Rtf {
            encode_rtf(&self.text).into_bytes()
        } else {
            let bytes = self.format.encode(&self.text);
            if decode(kind, &bytes).is_ok_and(|text| text == self.text) {
                bytes
            } else {
                // Too little text to tell one old code page from another when
                // the file is opened again. UTF-8 is never mistaken.
                self.format.encoding = encoding_rs::UTF_8;
                self.format.bom = false;
                self.format.encode(&self.text)
            }
        };
        if bytes.len() > LIMIT {
            return Err(DocxError::ResourceLimit(
                "encoded text exceeds 8 MiB".into(),
            ));
        }
        if decode(kind, &bytes)? != self.text {
            return Err(DocxError::UnsafeSave("text did not round-trip".into()));
        }
        let (temp, mut file) = create_temporary_peer(path)?;
        let result = (|| -> Result<(), DocxError> {
            file.write_all(&bytes)?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            if std::fs::read(&temp)? != bytes {
                return Err(DocxError::UnsafeSave(
                    "temporary text verification failed".into(),
                ));
            }
            check()?;
            replace_destination(&temp, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result?;
        self.path = Some(path.to_path_buf());
        self.kind = kind;
        self.protected_origin = None;
        self.fingerprint = Some(source_fingerprint(path)?);
        self.saved_text = self.text.clone();
        Ok(())
    }
}
fn decode(kind: TextKind, bytes: &[u8]) -> Result<String, DocxError> {
    if bytes.len() > LIMIT {
        return Err(DocxError::ResourceLimit("text exceeds 8 MiB".into()));
    }
    if kind == TextKind::Rtf {
        return decode_rtf(bytes);
    }
    let format = TextFormat::detect(bytes);
    let text = if format.bom || format.encoding == encoding_rs::UTF_8 {
        decode_unicode(bytes)?
    } else {
        let (text, _) = format.encoding.decode_without_bom_handling(bytes);
        if text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\u{c}'))
        {
            return Err(DocxError::InvalidPackage("binary data, not text".into()));
        }
        text.into_owned()
    };
    // The editor works with one line end; `TextFormat` restores the original.
    Ok(if format.crlf {
        text.replace("\r\n", "\n")
    } else {
        text
    })
}

/// UTF-8, or UTF-16 with a byte order mark; nothing is guessed.
fn decode_unicode(bytes: &[u8]) -> Result<String, DocxError> {
    if bytes.len() > LIMIT {
        return Err(DocxError::ResourceLimit("text exceeds 8 MiB".into()));
    }
    let encoding = encoding_rs::Encoding::for_bom(bytes).map_or(encoding_rs::UTF_8, |(e, _)| e);
    let (text, errors) = encoding.decode_with_bom_removal(bytes);
    if errors {
        return Err(DocxError::InvalidPackage(
            "text must be UTF-8 or UTF-16 with BOM".into(),
        ));
    }
    if text.contains('\0') {
        return Err(DocxError::InvalidPackage("binary NUL in text".into()));
    }
    Ok(text.into_owned())
}

#[derive(Clone, Copy)]
struct RtfState {
    skip: bool,
    uc: usize,
    page: u16,
    /// Inside the font table.
    fonts: bool,
    font: Option<i32>,
}
fn decode_rtf(bytes: &[u8]) -> Result<String, DocxError> {
    let invalid = || DocxError::InvalidPackage("invalid or unsupported basic RTF".into());
    if !bytes.starts_with(b"{\\rtf") {
        return Err(invalid());
    }
    // The character set of the font in use wins over the code page: a document
    // may be declared Western and still be written in a Russian font.
    let mut charsets = std::collections::HashMap::<i32, i32>::new();
    let mut default_font = 0;
    let mut state = RtfState {
        skip: false,
        uc: 1,
        page: 1252,
        fonts: false,
        font: None,
    };
    let page_of =
        |state: RtfState, charsets: &std::collections::HashMap<i32, i32>, default| match charsets
            .get(&state.font.unwrap_or(default))
        {
            Some(204) => 1251,
            Some(238) => 1250,
            Some(161) => 1253,
            Some(162) => 1254,
            Some(186) => 1257,
            _ => state.page,
        };
    let encoding_of = |page: u16| match page {
        1251 => encoding_rs::WINDOWS_1251,
        866 => encoding_rs::IBM866,
        1250 => encoding_rs::WINDOWS_1250,
        1253 => encoding_rs::WINDOWS_1253,
        1254 => encoding_rs::WINDOWS_1254,
        1257 => encoding_rs::WINDOWS_1257,
        _ => encoding_rs::WINDOWS_1252,
    };
    let mut stack = Vec::new();
    let mut out = Vec::<u16>::new();
    let mut at = 0;
    let mut fallback = 0;
    fn emit(out: &mut Vec<u16>, state: RtfState, fallback: &mut usize, text: &str) {
        if *fallback > 0 {
            *fallback -= 1;
        } else if !state.skip {
            out.extend(text.encode_utf16());
        }
    }
    while at < bytes.len() {
        let ch = bytes[at];
        at += 1;
        match ch {
            b'{' => {
                if stack.len() >= 128 {
                    return Err(invalid());
                }
                stack.push(state);
            }
            b'}' => {
                state = stack.pop().ok_or_else(invalid)?;
                if stack.is_empty() && bytes[at..].iter().any(|b| !b.is_ascii_whitespace()) {
                    return Err(invalid());
                }
            }
            b'\r' | b'\n' => {}
            b'\\' => {
                let next = *bytes.get(at).ok_or_else(invalid)?;
                at += 1;
                if next == b'*' {
                    state.skip = true;
                    continue;
                }
                if next == b'\'' {
                    let hex = bytes.get(at..at + 2).ok_or_else(invalid)?;
                    let s = std::str::from_utf8(hex).map_err(|_| invalid())?;
                    let value = u8::from_str_radix(s, 16).map_err(|_| invalid())?;
                    at += 2;
                    let data = [value];
                    let (s, _) = encoding_of(page_of(state, &charsets, default_font))
                        .decode_without_bom_handling(&data);
                    emit(&mut out, state, &mut fallback, &s);
                    continue;
                }
                if !next.is_ascii_alphabetic() {
                    let value = match next {
                        b'\\' => "\\",
                        b'{' => "{",
                        b'}' => "}",
                        b'~' => "\u{a0}",
                        b'_' => "\u{2011}",
                        b'-' => "\u{ad}",
                        // The same as a paragraph mark.
                        b'\r' | b'\n' => "\n",
                        _ => "",
                    };
                    if !value.is_empty() {
                        emit(&mut out, state, &mut fallback, value);
                    }
                    continue;
                }
                let start = at - 1;
                while at < bytes.len() && bytes[at].is_ascii_alphabetic() {
                    at += 1;
                }
                let word = std::str::from_utf8(&bytes[start..at]).map_err(|_| invalid())?;
                let number_start = at;
                if bytes.get(at) == Some(&b'-') {
                    at += 1;
                }
                while at < bytes.len() && bytes[at].is_ascii_digit() {
                    at += 1;
                }
                let number = if number_start != at {
                    Some(
                        std::str::from_utf8(&bytes[number_start..at])
                            .map_err(|_| invalid())?
                            .parse::<i32>()
                            .map_err(|_| invalid())?,
                    )
                } else {
                    None
                };
                if bytes.get(at) == Some(&b' ') {
                    at += 1;
                }
                match word {
                    "fonttbl" | "colortbl" | "stylesheet" | "info" | "pict" | "object"
                    | "objdata" | "datastore" | "themedata" | "fldinst" | "header" | "footer"
                    | "filetbl" | "revtbl" | "listtable" | "listoverridetable" | "generator" => {
                        state.skip = true;
                        state.fonts = word == "fonttbl";
                    }
                    "f" if number.is_some() => state.font = number,
                    "deff" => default_font = number.unwrap_or(0),
                    "plain" => state.font = None,
                    "fcharset" if state.fonts => {
                        if let (Some(font), Some(charset)) = (state.font, number) {
                            charsets.insert(font, charset);
                        }
                    }
                    "ansicpg" => {
                        let n = number.ok_or_else(invalid)?;
                        if !matches!(n, 866 | 1250..=1254 | 1257) {
                            return Err(invalid());
                        }
                        state.page = n as u16;
                    }
                    "uc" => {
                        let n = number.ok_or_else(invalid)?;
                        if !(0..=16).contains(&n) {
                            return Err(invalid());
                        }
                        state.uc = n as usize;
                    }
                    "u" => {
                        let n = number.ok_or_else(invalid)?;
                        if !(-32768..=65535).contains(&n) {
                            return Err(invalid());
                        }
                        if !state.skip {
                            out.push(n as u16);
                        }
                        fallback = state.uc;
                    }
                    "bin" => {
                        let n =
                            usize::try_from(number.ok_or_else(invalid)?).map_err(|_| invalid())?;
                        at = at
                            .checked_add(n)
                            .filter(|v| *v <= bytes.len())
                            .ok_or_else(invalid)?;
                    }
                    "par" | "line" => emit(&mut out, state, &mut fallback, "\n"),
                    "page" | "sect" | "row" | "nestrow" => {
                        emit(&mut out, state, &mut fallback, "\n")
                    }
                    "tab" | "cell" | "nestcell" => emit(&mut out, state, &mut fallback, "\t"),
                    "emdash" => emit(&mut out, state, &mut fallback, "—"),
                    "endash" => emit(&mut out, state, &mut fallback, "–"),
                    "lquote" => emit(&mut out, state, &mut fallback, "‘"),
                    "rquote" => emit(&mut out, state, &mut fallback, "’"),
                    "ldblquote" => emit(&mut out, state, &mut fallback, "“"),
                    "rdblquote" => emit(&mut out, state, &mut fallback, "”"),
                    "bullet" => emit(&mut out, state, &mut fallback, "•"),
                    "emspace" | "enspace" | "qmspace" => emit(&mut out, state, &mut fallback, " "),
                    _ => {}
                }
            }
            value => {
                if stack.is_empty() {
                    if !value.is_ascii_whitespace() {
                        return Err(invalid());
                    }
                    continue;
                }
                let data = [value];
                let (s, _) = encoding_of(page_of(state, &charsets, default_font))
                    .decode_without_bom_handling(&data);
                emit(&mut out, state, &mut fallback, &s);
            }
        }
        if out.len() > LIMIT {
            return Err(invalid());
        }
    }
    if !stack.is_empty() {
        return Err(invalid());
    }
    Ok(String::from_utf16_lossy(&out))
}
fn encode_rtf(text: &str) -> String {
    let mut out = String::from("{\\rtf1\\ansi\\ansicpg1252\\uc1 ");
    for unit in text.encode_utf16() {
        match unit {
            92 | 123 | 125 => {
                out.push('\\');
                out.push(char::from_u32(unit as u32).unwrap());
            }
            10 => out.push_str("\\par\n"),
            9 => out.push_str("\\tab "),
            32..=126 => out.push(char::from_u32(unit as u32).unwrap()),
            _ => out.push_str(&format!("\\u{}?", unit as i16)),
        }
    }
    out.push('}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn basic_rtf_roundtrips_cyrillic_surrogates_tabs_and_literal_controls() {
        let text = "Ёжик 🙂\nText {braces} \\ \t русский\r\n";
        assert_eq!(decode_rtf(encode_rtf(text).as_bytes()).unwrap(), text);
        assert_eq!(
            decode_rtf(br"{\rtf1\ansi\ansicpg1251 \'c5\'e6\'e8\'ea}").unwrap(),
            "Ежик"
        );
        assert_eq!(
            decode_rtf(br"{\rtf1\uc1 \u1046?\u1080?\u1074?}").unwrap(),
            "Жив"
        );
    }
    #[test]
    fn rtf_ignores_objects_instructions_and_unknown_destinations_without_running_them() {
        let text=decode_rtf(br"{\rtf1 Visible{\object\objclass Package{\*\objdata 001122 powershell.exe}}{\field{\*\fldinst DDEAUTO cmd.exe}{\fldrslt Result}}{\*\unknown scripts} End}").unwrap();
        assert_eq!(text, "VisibleResult End");
        for bytes in [
            b"not rtf".as_slice(),
            br"{\rtf1 unfinished",
            br"{\rtf1\bin999 data}",
            br"{\rtf1\uc99 bad}",
            br"{\rtf1\ansicpg999 bad}",
        ] {
            assert!(decode_rtf(bytes).is_err());
        }
        let deep = format!("{{\\rtf1 {}{} }}", "{".repeat(128), "}".repeat(128));
        assert!(decode_rtf(deep.as_bytes()).is_err());
    }
    #[test]
    fn plain_utf8_utf16_markdown_are_literal_and_invalid_binary_is_rejected() {
        let md = "# Заголовок\n<script>do_not_run()</script>\n[link](javascript:do_not_run())";
        assert_eq!(decode(TextKind::Markdown, md.as_bytes()).unwrap(), md);
        let mut utf16 = vec![0xff, 0xfe];
        utf16.extend("Ёжик".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode(TextKind::Txt, &utf16).unwrap(), "Ёжик");
        assert!(decode(TextKind::Txt, b"binary\0data").is_err());
        assert!(decode_unicode(&[0xff, 0x42]).is_err());
        assert!(decode(TextKind::Txt, &[0xc0, 0x01, 0xc1]).is_err());
    }
    #[test]
    fn encoding_and_line_ends_survive_editing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        let text = "Привет, мир\r\nвторая строка\r\n";
        let utf16 = |unit: fn(u16) -> [u8; 2]| -> Vec<u8> {
            std::iter::once(0xfeff)
                .chain(text.encode_utf16())
                .flat_map(unit)
                .collect()
        };
        let edited = |bytes: Vec<u8>, name: &str| {
            std::fs::write(&path, &bytes).unwrap();
            for isolated in [false, true] {
                let mut document = TextDocument::open(&path).unwrap();
                if isolated {
                    document =
                        TextDocument::from_isolated(document.kind, document.text, &path).unwrap();
                }
                assert_eq!(document.text, "Привет, мир\nвторая строка\n", "{name}");
                assert_eq!(document.format.encoding_name(), name);
                document.text.push('Ё');
                document.save(&path).unwrap();
                document.text.pop();
                document.save(&path).unwrap();
                assert_eq!(std::fs::read(&path).unwrap(), bytes, "{name}");
            }
        };
        edited(text.into(), "UTF-8");
        edited([b"\xef\xbb\xbf", text.as_bytes()].concat(), "UTF-8");
        edited(
            encoding_rs::WINDOWS_1251.encode(text).0.into(),
            "windows-1251",
        );
        edited(encoding_rs::IBM866.encode(text).0.into(), "CP866");
        edited(utf16(u16::to_le_bytes), "UTF-16LE");
        edited(utf16(u16::to_be_bytes), "UTF-16BE");

        // Western text, and Russian text with more signs than letters.
        let named = |bytes: &[u8]| TextFormat::detect(bytes).encoding_name();
        for table in [
            "╔═══════╦══════╗\r\n║ Товар ║ Цена ║\r\n╚═══════╩══════╝",
            "├───┼───┤\r\n│ 1 │ 2 │\r\n├───┼───┤",
        ] {
            assert_eq!(
                named(&encoding_rs::IBM866.encode(table).0),
                "CP866",
                "{table}"
            );
        }
        let shout = "УРАННН! Привет всем, это обычный текст";
        assert_eq!(
            named(&encoding_rs::WINDOWS_1251.encode(shout).0),
            "windows-1251"
        );
        assert_eq!(
            named(&encoding_rs::WINDOWS_1252.encode("Un café crème, déjà vu").0),
            "windows-1252"
        );
        let signs = "«» — № … «» — 1\u{a0}000 «да»";
        assert_eq!(
            named(&encoding_rs::WINDOWS_1251.encode(signs).0),
            "windows-1251"
        );
        assert_eq!(named(&encoding_rs::IBM866.encode("ПРИВЕТ, Мир").0), "CP866");
        assert!(!TextFormat::detect("а\nб\nв\r\n".as_bytes()).crlf);

        // One letter fits several code pages; it must still be saved safely.
        std::fs::write(&path, encoding_rs::WINDOWS_1251.encode("Текст").0).unwrap();
        let mut document = TextDocument::open(&path).unwrap();
        document.text = "Ё".into();
        document.save(&path).unwrap();
        assert_eq!(TextDocument::open(&path).unwrap().text, "Ё");
        document.text = "а\r\nб\rв".into();
        document.save(&path).unwrap();
        assert_eq!(TextDocument::open(&path).unwrap().text, "а\nб\nв");

        std::fs::write(&path, encoding_rs::WINDOWS_1251.encode("Текст").0).unwrap();
        let mut document = TextDocument::open(&path).unwrap();
        document.text.push('🙂');
        document.save(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "Текст🙂");
    }

    #[test]
    fn rtf_with_a_russian_font_ignores_the_western_code_page() {
        let bytes = br"{\rtf1\ansi\ansicpg1252{\fonttbl{\f0\fcharset204 Arial;}}\f0 \'cf\'f0\'e8}";
        assert_eq!(decode_rtf(bytes).unwrap(), "При");
        // Word lists Cyrillic variants in the font table of every document.
        let western = br"{\rtf1\ansi\ansicpg1252\deff0{\fonttbl{\f0\fcharset0 Times;}{\f7\fcharset204 Times Cyr;}}caf\'e9 {\f7 \'e4\'e0} \'e9}";
        assert_eq!(decode_rtf(western).unwrap(), "café да é");
        let signs = b"{\\rtf1 He said \\ldblquote yes\\rdblquote \\emdash it\\rquote s 5\\endash 6\\\na\\cell b\\cell\\row}";
        assert_eq!(
            decode_rtf(signs).unwrap(),
            "He said “yes”—it’s 5–6\na\tb\t\n"
        );
    }

    #[test]
    fn text_save_as_backups_and_conflict_keep_unsaved_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        let mut text = TextDocument {
            text: "Первое".into(),
            ..Default::default()
        };
        text.save(&path).unwrap();
        assert!(!text.is_dirty());
        assert!(!text.requires_save_as());
        let mut second = TextDocument::open(&path).unwrap();
        text.text = "Внешнее изменение".into();
        text.save(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(path.with_extension("txt.bak")).unwrap(),
            "Первое"
        );
        second.text = "Не терять".into();
        assert!(matches!(second.save(&path), Err(DocxError::SourceChanged)));
        assert!(second.is_dirty());
        assert_eq!(second.text, "Не терять");
        let copy = dir.path().join("copy.md");
        second.save(&copy).unwrap();
        assert_eq!(TextDocument::open(&copy).unwrap().text, "Не терять");
        assert!(second.save(&dir.path().join("missing/bad.txt")).is_err());
    }
    #[test]
    fn mismatched_extension_opens_as_protected_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("actually-text.docx");
        std::fs::write(&path, "Привет, это обычный текст").unwrap();
        let document = TextDocument::open_as_text(&path).unwrap();
        assert_eq!(document.text, "Привет, это обычный текст");
        assert_eq!(document.kind, TextKind::Txt);
        assert!(document.path().is_none());
        assert!(document.requires_save_as());
    }

    #[test]
    fn rtf_original_and_alias_are_protected_and_basic_copy_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("source.rtf");
        let bytes = br"{\rtf1{\b Bold} Text{\object hidden}}";
        std::fs::write(&origin, bytes).unwrap();
        let mut doc = TextDocument::open(&origin).unwrap();
        assert_eq!(doc.text, "Bold Text");
        doc.text.push_str(" Ёжик");
        assert!(doc.requires_save_as());
        assert!(doc.save(&origin).is_err());
        let alias = dir.path().join("alias.rtf");
        std::fs::hard_link(&origin, &alias).unwrap();
        assert!(doc.save(&alias).is_err());
        let copy = dir.path().join("copy.rtf");
        doc.save(&copy).unwrap();
        assert_eq!(TextDocument::open(&copy).unwrap().text, doc.text);
        assert_eq!(std::fs::read(origin).unwrap(), bytes);
        assert!(!String::from_utf8(std::fs::read(copy).unwrap())
            .unwrap()
            .contains("object"));
    }
    #[test]
    #[ignore = "explicit export of new TXT/MD/RTF manual fixtures"]
    fn export_manual_text_fixtures() {
        let folder =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("manual_phase4_artifacts/text-rc11");
        std::fs::create_dir(&folder).unwrap();
        let text = "Ёжик: русский текст.\nSecond line\n";
        std::fs::write(folder.join("text-test.txt"), text).unwrap();
        std::fs::write(folder.join("markdown-test.md"),"# Заголовок\n\n**Текст** и [ссылка](https://example.invalid).\n<script>literal_only()</script>\n").unwrap();
        std::fs::write(folder.join("rtf-test.rtf"), encode_rtf(text)).unwrap();
        println!("Created {}", folder.display());
    }
}
