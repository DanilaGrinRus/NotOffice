//! Parsing and saving run in short-lived copies of this program, so a damaged
//! file cannot take the window with it. One launcher serves all of them.
use liteoffice::doc::LegacyDocPackage;
use liteoffice::docx::{DocumentModel, DocxImage, DocxPackage};
use liteoffice::text_document::{TextDocument, TextKind};
use liteoffice::workbook_edit::{CellFormat, CellKey, WorkbookEditor};
use liteoffice::xls::XlsPackage;
use liteoffice::xlsx::{SpreadsheetModel, XlsxPackage};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const PARSE_XLSX: &str = "--xlsx-parse-worker";
const PARSE_DOCX: &str = "--docx-parse-worker";
const PARSE_XLS: &str = "--xls-parse-worker";
const PARSE_DOC: &str = "--doc-parse-worker";
const RESTORE: &str = "--recovery-restore-worker";
const SAVE_DOCX: &str = "--docx-save-worker";
const SAVE_XLSX: &str = "--xlsx-save-worker";
const SAVE_TEXT: &str = "--text-save-worker";
const CLEAN_COPY: &str = "--clean-copy-worker";
const CONVERT_DOC: &str = "--legacy-convert-worker";
const TIME_LIMIT: Duration = Duration::from_secs(60);

type Outcome<T> = Result<T, String>;

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

pub(crate) fn parser_isolation_disabled() -> bool {
    cfg!(test)
}

/// Exchange files of one worker. They hold document content and disappear on
/// every way out, including errors.
struct Exchange {
    prefix: String,
    files: Vec<PathBuf>,
}

impl Exchange {
    fn new(flag: &str) -> Outcome<Self> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(text)?
            .as_nanos();
        let name = flag.trim_start_matches('-');
        Ok(Self {
            prefix: format!("notoffice-{name}-{}-{nonce}", std::process::id()),
            files: Vec::new(),
        })
    }

    fn file(&mut self) -> PathBuf {
        let name = format!("{}-{}.tmp", self.prefix, self.files.len());
        let path = std::env::temp_dir().join(name);
        self.files.push(path.clone());
        path
    }

    fn put(&mut self, bytes: &[u8]) -> Outcome<PathBuf> {
        let path = self.file();
        std::fs::write(&path, bytes).map_err(text)?;
        Ok(path)
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        for path in &self.files {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Run this program as a worker. The last argument is the file it reports to:
/// the result on success, the error text otherwise.
fn run_worker(flag: &str, arguments: &[&Path], report: &Path) -> Outcome<Vec<u8>> {
    let mut command = std::process::Command::new(std::env::current_exe().map_err(text)?);
    command
        .arg(flag)
        .args(arguments)
        .arg(report)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(text)?;
    #[cfg(windows)]
    let _job = liteoffice::worker_job::Job::assign(&child);
    let started = Instant::now();
    let name = flag.trim_start_matches('-');
    let succeeded = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if started.elapsed() < TIME_LIMIT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            stopped => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match stopped {
                    Err(error) => format!("{name} failed: {error}"),
                    Ok(_) => format!("{name} timed out"),
                });
            }
        }
    };
    let bytes = std::fs::read(report).unwrap_or_default();
    if succeeded {
        Ok(bytes)
    } else if bytes.is_empty() {
        Err(format!("{name} failed"))
    } else {
        Err(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// Parse a file in a worker; on Windows inside the AppContainer sandbox.
fn parse<T: DeserializeOwned>(flag: &str, path: &Path) -> Outcome<T> {
    #[cfg(windows)]
    let bytes = liteoffice::worker_sandbox::run(path, flag)?;
    #[cfg(not(windows))]
    let bytes = {
        let mut exchange = Exchange::new(flag)?;
        let report = exchange.file();
        run_worker(flag, &[path], &report)?
    };
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} returned invalid data: {error}", &flag[2..]))
}

/// Hand data to a worker that writes a document.
fn write(flag: &str, paths: &[&Path], data: &impl Serialize) -> Outcome<()> {
    let bytes = serde_json::to_vec(data).map_err(text)?;
    let mut exchange = Exchange::new(flag)?;
    let input = exchange.put(&bytes)?;
    let report = exchange.file();
    let arguments: Vec<&Path> = paths.iter().copied().chain([input.as_path()]).collect();
    run_worker(flag, &arguments, &report).map(|_| ())
}

fn read_input<T: DeserializeOwned>(path: &Path) -> Outcome<T> {
    serde_json::from_slice(&std::fs::read(path).map_err(text)?).map_err(text)
}

fn json(value: &impl Serialize) -> Outcome<Vec<u8>> {
    serde_json::to_vec(value).map_err(text)
}

/// The worker side: returns the exit code if this process was started as one.
pub(crate) fn worker_mode() -> Option<i32> {
    let arguments: Vec<_> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let (flag, rest) = arguments.split_first()?;
    let (report, paths) = rest.split_last()?;
    let paths: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let result = match (flag.to_str()?, paths.as_slice()) {
        (PARSE_XLSX, [input]) => XlsxPackage::open(input).map_err(text).and_then(|package| {
            json(&IsolatedSpreadsheet {
                model: package.model,
                sheets: package.sheets,
                formats: package.formats.into_iter().collect(),
                formulas: package.formulas.into_iter().collect(),
            })
        }),
        (PARSE_XLS, [input]) => XlsPackage::open(input).map_err(text).and_then(|package| {
            json(&IsolatedSpreadsheet {
                model: package.model,
                sheets: package.sheets,
                formats: Vec::new(),
                formulas: Vec::new(),
            })
        }),
        (PARSE_DOCX, [input]) => DocxPackage::open(input).map_err(text).and_then(|package| {
            json(&IsolatedDocx {
                model: package.model,
                images: package.images,
            })
        }),
        (PARSE_DOC, [input]) => LegacyDocPackage::open(input)
            .map_err(text)
            .and_then(|package| json(&package)),
        (RESTORE, [root, directory]) => restore(root, directory).and_then(|data| json(&data)),
        (SAVE_DOCX, [destination, package, xml, input]) => {
            save_docx(destination, package, xml, input)
        }
        (SAVE_XLSX, [destination, input]) => save_xlsx(destination, input),
        (SAVE_TEXT, [destination, input]) => save_text(destination, input),
        (CLEAN_COPY, [source, destination, input]) => clean_copy(source, destination, input),
        (CONVERT_DOC, [source, destination, input]) => convert_doc(source, destination, input),
        (flag, _) if flag.starts_with("--") && flag.ends_with("-worker") => return Some(2),
        _ => return None,
    };
    let (bytes, code) = match result {
        Ok(bytes) => (bytes, 0),
        Err(error) => (error.into_bytes(), 1),
    };
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(report)
        .and_then(|mut file| std::io::Write::write_all(&mut file, &bytes));
    Some(if written.is_ok() { code } else { 1 })
}

#[derive(Serialize, Deserialize)]
struct IsolatedSpreadsheet {
    model: SpreadsheetModel,
    sheets: Vec<SpreadsheetModel>,
    formats: Vec<(CellKey, CellFormat)>,
    formulas: Vec<(CellKey, String)>,
}

pub(crate) fn open_xlsx_isolated(path: &Path) -> Outcome<XlsxPackage> {
    if parser_isolation_disabled() {
        return XlsxPackage::open(path).map_err(text);
    }
    let data: IsolatedSpreadsheet = parse(PARSE_XLSX, path)?;
    Ok(XlsxPackage {
        model: data.model,
        sheets: data.sheets,
        formats: data.formats.into_iter().collect(),
        formulas: data.formulas.into_iter().collect(),
    })
}

pub(crate) fn open_xls_isolated(path: &Path) -> Outcome<XlsPackage> {
    if parser_isolation_disabled() {
        return XlsPackage::open(path).map_err(text);
    }
    let data: IsolatedSpreadsheet = parse(PARSE_XLS, path)?;
    Ok(XlsPackage {
        model: data.model,
        sheets: data.sheets,
    })
}

pub(crate) fn open_doc_isolated(path: &Path) -> Outcome<LegacyDocPackage> {
    if parser_isolation_disabled() {
        return LegacyDocPackage::open(path).map_err(text);
    }
    parse(PARSE_DOC, path)
}

#[derive(Serialize, Deserialize)]
struct IsolatedDocx {
    model: DocumentModel,
    images: Vec<DocxImage>,
}

pub(crate) fn open_docx_isolated(path: &Path) -> Outcome<DocxPackage> {
    if parser_isolation_disabled() {
        return DocxPackage::open(path).map_err(text);
    }
    let data: IsolatedDocx = parse(PARSE_DOCX, path)?;
    DocxPackage::from_isolated_model(path.to_path_buf(), data.model, data.images).map_err(text)
}

pub(crate) fn open_text_isolated(path: &Path) -> Outcome<TextDocument> {
    TextDocument::open(path).map_err(text)
}

pub(crate) fn open_text_fallback_isolated(path: &Path) -> Outcome<TextDocument> {
    TextDocument::open_as_text(path).map_err(text)
}

pub(crate) fn open_csv_isolated(path: &Path) -> Outcome<SpreadsheetModel> {
    liteoffice::csv_import::open(path)
}

#[derive(Serialize, Deserialize)]
pub(crate) enum RecoveryPayload {
    Docx {
        source: PathBuf,
        model: DocumentModel,
        images: Vec<DocxImage>,
        fallback: bool,
    },
    Workbook {
        sheets: Vec<SpreadsheetModel>,
        formats: Vec<(CellKey, CellFormat)>,
        fallback: bool,
    },
    Text {
        kind: TextKind,
        text: String,
        fallback: bool,
    },
}

fn restore(root: &Path, directory: &Path) -> Outcome<RecoveryPayload> {
    let (sessions, _) = liteoffice::recovery::discover(root).map_err(text)?;
    let session = sessions
        .into_iter()
        .find(|session| session.directory() == directory)
        .ok_or("recovery session disappeared")?;
    Ok(if session.is_text() {
        let (document, fallback) = session.restore_text().map_err(text)?;
        RecoveryPayload::Text {
            kind: document.kind,
            text: document.text,
            fallback,
        }
    } else if session.is_workbook() {
        let (sheets, formats, fallback) = session.restore_workbook().map_err(text)?;
        RecoveryPayload::Workbook {
            sheets,
            formats: formats.into_iter().collect(),
            fallback,
        }
    } else {
        let (package, fallback) = session.restore().map_err(text)?;
        RecoveryPayload::Docx {
            source: package.source_path().to_path_buf(),
            model: package.model,
            images: package.images,
            fallback,
        }
    })
}

pub(crate) fn restore_recovery_isolated(
    root: &Path,
    directory: &Path,
) -> Outcome<(RecoveryPayload, bool)> {
    let mut exchange = Exchange::new(RESTORE)?;
    let report = exchange.file();
    let bytes = run_worker(RESTORE, &[root, directory], &report)?;
    let payload: RecoveryPayload = serde_json::from_slice(&bytes).map_err(text)?;
    let fallback = match &payload {
        RecoveryPayload::Docx { fallback, .. }
        | RecoveryPayload::Workbook { fallback, .. }
        | RecoveryPayload::Text { fallback, .. } => *fallback,
    };
    Ok((payload, fallback))
}

#[derive(Serialize, Deserialize)]
struct DocxSaveData {
    source: PathBuf,
    model: DocumentModel,
    imported_legacy: bool,
}

pub(crate) fn save_docx_isolated(package: &DocxPackage, destination: &Path) -> Outcome<()> {
    let (package_bytes, xml_bytes, imported_legacy) = package.worker_parts();
    let mut exchange = Exchange::new(SAVE_DOCX)?;
    let package_path = exchange.put(package_bytes)?;
    let xml_path = exchange.put(xml_bytes)?;
    write(
        SAVE_DOCX,
        &[destination, &package_path, &xml_path],
        &DocxSaveData {
            source: package.source_path().to_path_buf(),
            model: package.model.clone(),
            imported_legacy,
        },
    )
}

fn save_docx(destination: &Path, package: &Path, xml: &Path, input: &Path) -> Outcome<Vec<u8>> {
    let data: DocxSaveData = read_input(input)?;
    let package = std::fs::read(package).map_err(text)?;
    let xml = std::fs::read(xml).map_err(text)?;
    DocxPackage::from_worker_parts(data.source, package, xml, data.model, data.imported_legacy)
        .and_then(|document| document.save_as(destination))
        .map_err(text)?;
    Ok(Vec::new())
}

#[derive(Serialize, Deserialize)]
struct XlsxSaveData {
    origin: PathBuf,
    saved_path: Option<PathBuf>,
    sheets: Vec<SpreadsheetModel>,
    formats: Vec<(CellKey, CellFormat)>,
    formulas: Vec<(CellKey, String)>,
}

pub(crate) fn save_xlsx_isolated(
    origin: &Path,
    saved_path: Option<&Path>,
    destination: &Path,
    sheets: &[SpreadsheetModel],
    formats: &BTreeMap<CellKey, CellFormat>,
    formulas: &BTreeMap<CellKey, String>,
) -> Outcome<()> {
    let data = XlsxSaveData {
        origin: origin.to_path_buf(),
        saved_path: saved_path.map(Path::to_path_buf),
        sheets: sheets.to_vec(),
        formats: formats.iter().map(|(key, value)| (*key, *value)).collect(),
        formulas: formulas
            .iter()
            .map(|(key, value)| (*key, value.clone()))
            .collect(),
    };
    write(SAVE_XLSX, &[destination], &data)
}

fn save_xlsx(destination: &Path, input: &Path) -> Outcome<Vec<u8>> {
    let data: XlsxSaveData = read_input(input)?;
    let mut editor = WorkbookEditor::new(data.origin, &data.sheets);
    editor.formats = data.formats.into_iter().collect();
    editor.formulas = data.formulas.into_iter().collect();
    if let Some(saved_path) = data.saved_path.as_deref() {
        editor.mark_saved(saved_path, &data.sheets).map_err(text)?;
    }
    editor.save(destination, &data.sheets).map_err(text)?;
    Ok(Vec::new())
}

#[derive(Serialize, Deserialize)]
struct TextSaveData {
    kind: TextKind,
    text: String,
    source: Option<PathBuf>,
}

pub(crate) fn save_text_isolated(
    path: &Path,
    kind: TextKind,
    content: &str,
    source: Option<&Path>,
) -> Outcome<()> {
    let data = TextSaveData {
        kind,
        text: content.to_owned(),
        source: source.map(Path::to_path_buf),
    };
    write(SAVE_TEXT, &[path], &data)
}

fn save_text(destination: &Path, input: &Path) -> Outcome<Vec<u8>> {
    let data: TextSaveData = read_input(input)?;
    let mut document = match data.source.as_deref() {
        Some(source) => TextDocument::from_isolated(data.kind, data.text, source).map_err(text)?,
        None => TextDocument::recovered_copy(data.kind, data.text, None),
    };
    document.save(destination).map_err(text)?;
    Ok(Vec::new())
}

#[derive(Serialize, Deserialize)]
pub(crate) enum CleanCopyData {
    Docx {
        model: DocumentModel,
        images: Vec<DocxImage>,
    },
    Workbook {
        sheets: Vec<SpreadsheetModel>,
        formats: Vec<(CellKey, CellFormat)>,
    },
    Legacy {
        legacy: LegacyDocPackage,
        anchors: Vec<Option<usize>>,
        widths: Vec<f32>,
    },
}

pub(crate) fn clean_copy_isolated(
    source: &Path,
    destination: &Path,
    data: CleanCopyData,
) -> Outcome<()> {
    write(CLEAN_COPY, &[source, destination], &data)
}

fn clean_copy(source: &Path, destination: &Path, input: &Path) -> Outcome<Vec<u8>> {
    use liteoffice::clean_copy::{clean_docx, clean_docx_parts, clean_workbook};
    match read_input(input)? {
        CleanCopyData::Docx { model, images } => {
            clean_docx_parts(source, &model, &images, destination).map(|_| ())
        }
        CleanCopyData::Workbook { sheets, formats } => {
            let formats = formats.into_iter().collect();
            clean_workbook(source, &sheets, &formats, destination).map(|_| ())
        }
        CleanCopyData::Legacy {
            legacy,
            anchors,
            widths,
        } => DocxPackage::from_legacy(source, &legacy, &anchors, &widths)
            .and_then(|package| clean_docx(source, &package, destination))
            .map(|_| ()),
    }
    .map_err(text)?;
    Ok(Vec::new())
}

#[derive(Serialize, Deserialize)]
struct ConvertData {
    legacy: LegacyDocPackage,
    anchors: Vec<Option<usize>>,
    widths: Vec<f32>,
}

pub(crate) fn convert_legacy_isolated(
    source: &Path,
    destination: &Path,
    legacy: &LegacyDocPackage,
    anchors: &[Option<usize>],
    widths: &[f32],
) -> Outcome<()> {
    let data = ConvertData {
        legacy: legacy.clone(),
        anchors: anchors.to_vec(),
        widths: widths.to_vec(),
    };
    write(CONVERT_DOC, &[source, destination], &data)
}

fn convert_doc(source: &Path, destination: &Path, input: &Path) -> Outcome<Vec<u8>> {
    let data: ConvertData = read_input(input)?;
    DocxPackage::from_legacy(source, &data.legacy, &data.anchors, &data.widths)
        .and_then(|package| package.save_as(destination))
        .map_err(text)?;
    Ok(Vec::new())
}
