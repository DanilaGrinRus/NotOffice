//! The program starts copies of itself to parse and save. Unit tests bypass
//! that, so these run the real executable in each worker role.
use std::path::Path;
use std::process::Command;

fn run(flag: &str, arguments: &[&Path], report: &Path) -> (Option<i32>, String) {
    let status = Command::new(env!("CARGO_BIN_EXE_notoffice"))
        .arg(flag)
        .args(arguments)
        .arg(report)
        .status()
        .unwrap();
    (
        status.code(),
        std::fs::read_to_string(report).unwrap_or_default(),
    )
}

#[test]
fn parsing_workers_report_the_document_or_the_error() {
    let folder = tempfile::tempdir().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let (code, output) = run(
        "--docx-parse-worker",
        &[&fixtures.join("v03.docx")],
        &folder.path().join("docx.json"),
    );
    assert_eq!(code, Some(0), "{output}");
    let data: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert!(!data["model"]["paragraphs"].as_array().unwrap().is_empty());

    let (code, output) = run(
        "--xls-parse-worker",
        &[&fixtures.join("xlsb/date.xlsb")],
        &folder.path().join("xls.json"),
    );
    assert_eq!(code, Some(0), "{output}");
    let data: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert!(!data["sheets"].as_array().unwrap().is_empty());

    let broken = folder.path().join("broken");
    std::fs::write(&broken, "not a document").unwrap();
    for (index, flag) in [
        "--docx-parse-worker",
        "--xlsx-parse-worker",
        "--doc-parse-worker",
    ]
    .into_iter()
    .enumerate()
    {
        let report = folder.path().join(format!("{index}.txt"));
        let (code, output) = run(flag, &[&broken], &report);
        assert_eq!(code, Some(1), "{flag}");
        assert!(!output.is_empty(), "{flag} must explain the failure");
    }
    // A wrong number of arguments never opens a window.
    let (code, _) = run("--docx-save-worker", &[], &folder.path().join("none"));
    assert_eq!(code, Some(2));
}

#[test]
fn saving_workers_write_the_destination() {
    let folder = tempfile::tempdir().unwrap();
    let at = |name: &str| folder.path().join(name);
    std::fs::write(
        at("text.json"),
        r#"{"kind":"Txt","text":"Привет\n","source":null}"#,
    )
    .unwrap();
    let (code, output) = run(
        "--text-save-worker",
        &[&at("note.txt"), &at("text.json")],
        &at("text.report"),
    );
    assert_eq!(code, Some(0), "{output}");
    assert_eq!(std::fs::read_to_string(at("note.txt")).unwrap(), "Привет\n");

    let origin = serde_json::to_string(&at("origin.xls")).unwrap();
    std::fs::write(
        at("sheet.json"),
        format!(
            r#"{{"origin":{origin},"saved_path":null,"sheets":[{{"sheet_name":"S","cells":[{{"row":0,"column":0,"value":"2.5"}}],"row_count":1,"column_count":1}}],"formats":[[[0,0,0],{{"size":20,"bold":true,"fill":null}}]],"formulas":[]}}"#
        ),
    )
    .unwrap();
    std::fs::write(at("origin.xls"), "").unwrap();
    let (code, output) = run(
        "--xlsx-save-worker",
        &[&at("sheet.xlsx"), &at("sheet.json")],
        &at("sheet.report"),
    );
    assert_eq!(code, Some(0), "{output}");
    let saved = liteoffice::xlsx::XlsxPackage::open(at("sheet.xlsx")).unwrap();
    assert_eq!(saved.model.cell_value(0, 0), "2.5");
    assert!(saved.formats[&(0, 0, 0)].bold);
}

#[test]
fn new_paragraphs_are_saved_by_the_real_process() {
    use liteoffice::docx::{DocPosition, DocxPackage};
    let folder = tempfile::tempdir().unwrap();
    let at = |name: &str| folder.path().join(name);
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v03.docx");
    let mut package = DocxPackage::open(&source).unwrap();
    let count = package.model.paragraphs.len();
    let index = package
        .model
        .paragraphs
        .iter()
        .position(|paragraph| paragraph.len_chars() > 4)
        .unwrap();
    let position = |offset| DocPosition {
        paragraph: index,
        offset,
    };
    package
        .model
        .insert_paragraphs(position(2), position(2), "один\nдва\n");
    // An empty paragraph gets typed text, which has no node in the source.
    if let Some(empty) = package
        .model
        .paragraphs
        .iter()
        .position(|p| p.fragments.is_empty())
    {
        let start = DocPosition {
            paragraph: empty,
            offset: 0,
        };
        package.model.replace_range(start, start, "вписано");
    }
    let (package_bytes, xml, _) = package.worker_parts();
    std::fs::write(at("package"), package_bytes).unwrap();
    std::fs::write(at("xml"), xml).unwrap();
    let data = serde_json::json!({
        "source": source,
        "model": package.model,
        "imported_legacy": false,
    });
    std::fs::write(at("data"), data.to_string()).unwrap();
    let (code, output) = run(
        "--docx-save-worker",
        &[&at("saved.docx"), &at("package"), &at("xml"), &at("data")],
        &at("report"),
    );
    assert_eq!(code, Some(0), "{output}");
    let saved = DocxPackage::open(at("saved.docx")).unwrap();
    assert_eq!(saved.model.paragraphs.len(), count + 2);
    assert!(saved.model.same_content(&package.model));
}
