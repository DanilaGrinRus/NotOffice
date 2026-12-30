//! Legacy XLS, built here record by record: there is no other writer of the
//! format in the project.
use liteoffice::xls::XlsPackage;
use std::io::Write;

fn record(out: &mut Vec<u8>, kind: u16, parts: &[&[u8]]) {
    let length: usize = parts.iter().map(|part| part.len()).sum();
    out.extend(kind.to_le_bytes());
    out.extend((length as u16).to_le_bytes());
    parts.iter().for_each(|part| out.extend(*part));
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn begin(out: &mut Vec<u8>, kind: u16) {
    let version = [0x0600_u16, kind, 0x0dbb, 0x07cc].map(u16::to_le_bytes);
    record(out, 0x0809, &[&version.concat(), &[0; 8]]);
}

fn cell(row: u16, column: u16, format: u16) -> Vec<u8> {
    [row, column, format].map(u16::to_le_bytes).concat()
}

fn workbook() -> Vec<u8> {
    let texts = ["Товар", "Ёжик & «Ко»"];
    let mut globals = Vec::new();
    begin(&mut globals, 5);
    record(&mut globals, 0x0042, &[&1200_u16.to_le_bytes()]);
    // Two cell formats: general and the built-in date.
    for format in [0_u16, 14] {
        let head = [0_u16, format].map(u16::to_le_bytes).concat();
        record(&mut globals, 0x00e0, &[&head, &[0; 16]]);
    }
    let mut positions = Vec::new();
    for name in ["Лист1", "Second"] {
        let name = utf16(name);
        positions.push(globals.len() + 4);
        let head = [0, 0, 0, 0, 0, 0, (name.len() / 2) as u8, 1];
        record(&mut globals, 0x0085, &[&head, &name]);
    }
    let mut strings = [2_u32, 2].map(u32::to_le_bytes).concat();
    for text in texts {
        let text = utf16(text);
        strings.extend(((text.len() / 2) as u16).to_le_bytes());
        strings.push(1);
        strings.extend(text);
    }
    record(&mut globals, 0x00fc, &[&strings]);
    record(&mut globals, 0x000a, &[]);

    let start = (globals.len() as u32).to_le_bytes();
    globals[positions[0]..positions[0] + 4].copy_from_slice(&start);
    begin(&mut globals, 0x10);
    record(
        &mut globals,
        0x00fd,
        &[&cell(0, 0, 0), &0_u32.to_le_bytes()],
    );
    record(
        &mut globals,
        0x00fd,
        &[&cell(1, 0, 0), &1_u32.to_le_bytes()],
    );
    record(
        &mut globals,
        0x0203,
        &[&cell(1, 1, 0), &2.5_f64.to_le_bytes()],
    );
    record(
        &mut globals,
        0x0203,
        &[&cell(2, 1, 1), &45_000.0_f64.to_le_bytes()],
    );
    // A whole number in the short form and a boolean.
    record(
        &mut globals,
        0x027e,
        &[&cell(3, 1, 0), &(42_u32 << 2 | 2).to_le_bytes()],
    );
    record(&mut globals, 0x0205, &[&cell(4, 1, 0), &[1, 0]]);
    record(&mut globals, 0x000a, &[]);

    let start = (globals.len() as u32).to_le_bytes();
    globals[positions[1]..positions[1] + 4].copy_from_slice(&start);
    begin(&mut globals, 0x10);
    record(
        &mut globals,
        0x0203,
        &[&cell(0, 2, 0), &7.0_f64.to_le_bytes()],
    );
    record(&mut globals, 0x000a, &[]);
    globals
}

#[test]
fn xls_opens_with_russian_text_numbers_dates_and_all_sheets() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("старый.xls");
    let mut file = cfb::create(&path).unwrap();
    let mut stream = file.create_stream("/Workbook").unwrap();
    stream.write_all(&workbook()).unwrap();
    drop(stream);
    file.flush().unwrap();
    drop(file);
    let before = std::fs::read(&path).unwrap();

    let package = XlsPackage::open(&path).unwrap();
    let names: Vec<_> = package
        .sheets
        .iter()
        .map(|sheet| sheet.sheet_name.as_str())
        .collect();
    assert_eq!(names, ["Лист1", "Second"]);
    let first = &package.sheets[0];
    assert_eq!(first.cell_value(0, 0), "Товар");
    assert_eq!(first.cell_value(1, 0), "Ёжик & «Ко»");
    assert_eq!(first.cell_value(1, 1), "2.5");
    assert_eq!(first.cell_value(2, 1), "2023-03-15");
    assert_eq!(first.cell_value(3, 1), "42");
    assert_eq!(first.cell_value(4, 1), "true");
    assert_eq!(package.sheets[1].cell_value(0, 2), "7");
    assert_eq!(std::fs::read(&path).unwrap(), before);

    // An editable copy is an XLSX with the same values.
    let copy = folder.path().join("copy.xlsx");
    let mut editor = liteoffice::workbook_edit::WorkbookEditor::new(path, &package.sheets);
    editor.save(&copy, &package.sheets).unwrap();
    let saved = XlsPackage::open(&copy).unwrap();
    for (old, new) in package.sheets.iter().zip(&saved.sheets) {
        assert_eq!(old.sheet_name, new.sheet_name);
        for cell in &old.cells {
            assert_eq!(new.cell_value(cell.row, cell.column), cell.value);
        }
    }
    if let Some(target) = std::env::var_os("NOTOFFICE_XLS_SAMPLE") {
        std::fs::write(target, before).unwrap();
    }
}
