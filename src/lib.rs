//! DOCX model and A4 geometry used by the NotOffice desktop shell.

pub mod a4;
pub mod app_paths;
pub mod base64_bytes;
pub mod clean_copy;
pub mod clipboard;
pub mod csv_import;
pub mod doc;
mod doc_export;
pub mod docx;
mod docx_edit;
mod docx_style;
pub mod file_ops;
pub mod html_export;
pub mod i18n;
pub mod legacy_sidecar;
pub mod pdf;
pub mod pdf_print;
pub mod preferences;
pub mod print;
pub mod range_paste;
pub mod recent;
pub mod recovery;
pub mod replace;
pub mod search;
pub mod spreadsheet_ui;
pub mod startup;
pub mod table_formula;
pub mod text_document;
pub mod theme;
pub mod workbook_edit;
#[cfg(windows)]
pub mod worker_job;
#[cfg(windows)]
pub mod worker_sandbox;
pub mod xls;
pub mod xlsx;
mod xml_text;
