#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod docx_view;
mod legacy_layout;
mod pdf_view;
mod ui_shell;
mod ui_theme;
mod workers;
use docx_view::*;
use eframe::egui;
use liteoffice::clean_copy;
use liteoffice::clipboard;
use liteoffice::doc::LegacyDocPackage;
use liteoffice::docx::{DocPosition, DocumentModel, DocxPackage, FormatChange};
use liteoffice::file_ops::{self, DocumentKind};
use liteoffice::legacy_sidecar;
use liteoffice::preferences;
use liteoffice::preferences::DecimalSeparator;
use liteoffice::print;
use liteoffice::replace;
use liteoffice::search::{self, Hit as SearchHit, Target as SearchTarget};
use liteoffice::spreadsheet_ui::{
    column_name as spreadsheet_column_name, SearchView as SpreadsheetSearchView,
    SpreadsheetDocument, TableClipboard,
};
use liteoffice::theme::Theme;
use liteoffice::workbook_edit::{CellFormat, CellKey};
use liteoffice::xlsx::SpreadsheetModel;
use liteoffice::{tfm, tr};
use std::path::{Path, PathBuf};
use workers::*;

include!("main_helpers.inc.rs");
fn main() -> eframe::Result<()> {
    if let Some(code) = worker_mode() {
        std::process::exit(code);
    }
    liteoffice::app_paths::migrate_legacy_data();
    let raw_args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let start_blank_text = raw_args.iter().any(|argument| argument == BLANK_TEXT_FLAG);
    let document_args = raw_args
        .into_iter()
        .filter(|argument| argument != BLANK_TEXT_FLAG)
        .collect::<Vec<_>>();
    let startup_document = liteoffice::startup::document_path_from_args(document_args);
    // A calm light workspace by default; the document should be the brightest
    // surface on screen, so the shell never follows a dark system theme.
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 800.0])
            .with_min_inner_size([680.0, 480.0])
            .with_icon(app_icon()),
        ..Default::default()
    };
    eframe::run_native(
        concat!("NotOffice v", env!("CARGO_PKG_VERSION")),
        native_options,
        Box::new(move |cc| {
            // Fonts and the visual style must exist before the first frame:
            // egui applies ctx.set_fonts() at the start of the next frame.
            liteoffice::i18n::load();
            cc.egui_ctx.set_theme(egui::Theme::Light);
            install_windows_fonts(&cc.egui_ctx);
            ui_theme::install(&cc.egui_ctx, Theme::Light);
            ui_theme::mark_fonts_ready(&cc.egui_ctx);
            let mut app = if start_blank_text {
                NotOfficeApp::blank_text()
            } else {
                // No document argument: show the start screen with recent files
                // instead of filling the window with an empty monospace editor.
                NotOfficeApp::default()
            };
            app.fonts_initialized = true;
            match startup_document.clone() {
                Ok(Some(path)) => app.request_open_path(path),
                Ok(None) => {}
                Err(error) => {
                    app.status = tfm!(
                        "Не удалось открыть документ из командной строки: {error}",
                        "Cannot open command-line document: {error}"
                    )
                }
            }
            app.initialize_recovery(liteoffice::app_paths::data_dir().join("NotOffice-recovery"));
            Ok(Box::new(app))
        }),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingAction {
    Open(PathBuf),
    Close,
}

#[derive(Clone)]
struct CellEditDialog {
    row: usize,
    column: usize,
    text: String,
    focus: bool,
}

#[derive(Clone, PartialEq)]
struct WorkbookSnapshot {
    sheets: Vec<SpreadsheetModel>,
    formats: std::collections::BTreeMap<CellKey, CellFormat>,
    formulas: std::collections::BTreeMap<(usize, usize, usize), String>,
    highlights: liteoffice::spreadsheet_ui::CellHighlights,
}

/// The font size field from the moment it is entered.
struct DocxSizeEdit {
    field: egui::Id,
    selection: DocxSelection,
    first: String,
    typed: String,
}

struct NotOfficeApp {
    text: Option<liteoffice::text_document::TextDocument>,
    text_fallback_open: bool,
    text_focus_pending: bool,
    text_input_id: Option<egui::Id>,
    pdf_print_open: bool,
    pdf_print_settings: liteoffice::pdf_print::PdfPrintSettings,
    pdf: Option<pdf_view::PdfView>,
    docx: Option<DocxPackage>,
    spreadsheet: Option<SpreadsheetDocument>,
    cell_edit_dialog: Option<CellEditDialog>,
    legacy_doc: Option<LegacyDocPackage>,
    legacy_doc_textures: Vec<Option<egui::TextureHandle>>,
    docx_textures: Vec<Option<egui::TextureHandle>>,
    doc_image_anchors: Vec<Option<usize>>,
    doc_image_widths: Vec<f32>,
    opened_path: Option<PathBuf>,
    saved_docx_model: Option<DocumentModel>,
    undo_stack: Vec<DocumentModel>,
    redo_stack: Vec<DocumentModel>,
    workbook_undo: Vec<WorkbookSnapshot>,
    workbook_redo: Vec<WorkbookSnapshot>,
    workbook_edit_before: Option<WorkbookSnapshot>,
    text_undo: Vec<String>,
    text_redo: Vec<String>,
    suppress_text_history: bool,
    search_query: String,
    current_match: usize,
    search_results: search::Results,
    search_cached_query: String,
    search_cached_sheet: Option<usize>,
    search_dirty: bool,
    search_scroll_requested: bool,
    search_focus_requested: bool,
    replace_open: bool,
    replacement_text: String,
    replacement_input_id: Option<egui::Id>,
    replacement_focus_requested: bool,
    pending_action: Option<PendingAction>,
    conflict_destination: Option<PathBuf>,
    close_approved: bool,
    save_prompt_open: bool,
    save_prompt_copy: bool,
    save_prompt_reason: String,
    legacy_edit_prompt: bool,
    recovery_root: Option<PathBuf>,
    recovery_session: Option<liteoffice::recovery::Session>,
    recovery_candidates: Vec<liteoffice::recovery::Session>,
    recovered_document: bool,
    recovery_snapshot_model: Option<DocumentModel>,
    recovery_snapshot_text: Option<(liteoffice::text_document::TextKind, String)>,
    recovery_snapshot_workbook: Option<(
        Vec<SpreadsheetModel>,
        std::collections::BTreeMap<CellKey, CellFormat>,
    )>,
    recovery_last_attempt: Option<std::time::Instant>,
    recovery_notice: String,
    recovery_discard_confirmation: bool,
    open_diagnostics: Vec<String>,
    recent_paths: Vec<PathBuf>,
    zoom: f32,
    status: String,
    /// Window title already sent to the system.
    shown_title: String,
    docx_selection: Option<DocxSelection>,
    /// Anchor of a drag that started in a DOCX paragraph.
    docx_drag: Option<DocPosition>,
    /// Return the keyboard focus to the document after a toolbar action.
    docx_refocus: bool,
    /// Paragraph and caret right after the last typed letter: typing on
    /// continues the same undo step.
    docx_typing: Option<DocPosition>,
    text_typing: Option<usize>,
    size_drag_recorded: bool,
    /// A number being typed into the font size field.
    docx_size_edit: Option<DocxSizeEdit>,
    docx_editor_generation: u64,
    docx_focus_pending: bool,
    docx_view_clip_size: Option<egui::Vec2>,
    select_all_text: bool,
    search_input_id: Option<egui::Id>,
    font_input_id: Option<egui::Id>,
    fonts_initialized: bool,
    print_receiver: Option<std::sync::mpsc::Receiver<String>>,
    print_settings: print::PageSettings,
    /// The user replaced the margins of the open DOCX with their own.
    ignore_document_page: bool,
    theme: Theme,
    decimal_separator: DecimalSeparator,
    document_view_rect: Option<egui::Rect>,
    /// Compact "Page setup" popover rendered by the redesigned shell.
    page_setup_open: bool,
    /// Find/replace strip visibility; the query itself stays across documents.
    search_active: bool,
}

fn recent_store_path() -> Option<PathBuf> {
    Some(liteoffice::app_paths::file("NotOffice-recent.txt"))
}

fn load_recent_paths() -> Vec<PathBuf> {
    recent_store_path()
        .map(|path| liteoffice::recent::load_paths(&path))
        .unwrap_or_default()
}

// Portable per-user appearance and print preferences. The original documents are never changed.
fn preferences_path() -> Option<PathBuf> {
    Some(liteoffice::app_paths::file("NotOffice-settings.txt"))
}

fn load_preferences() -> (print::PageSettings, f32, Theme, DecimalSeparator) {
    preferences_path()
        .map(|path| preferences::load(&path))
        .unwrap_or((
            print::PageSettings::default(),
            DEFAULT_VIEW_ZOOM,
            Theme::Light,
            DecimalSeparator::Comma,
        ))
}

fn save_preferences(
    before: (print::PageSettings, f32, Theme, DecimalSeparator),
    settings: print::PageSettings,
    zoom: f32,
    theme: Theme,
    decimal_separator: DecimalSeparator,
) -> std::io::Result<()> {
    let Some(path) = preferences_path() else {
        return Ok(());
    };
    preferences::save_changes(&path, before, (settings, zoom, theme, decimal_separator))
}

impl Default for NotOfficeApp {
    fn default() -> Self {
        let (saved_print_settings, saved_zoom, saved_theme, saved_decimal_separator) =
            load_preferences();
        Self {
            pdf: None,
            text: None,
            text_fallback_open: false,
            text_focus_pending: false,
            text_input_id: None,
            pdf_print_open: false,
            pdf_print_settings: Default::default(),
            docx: None,
            spreadsheet: None,
            cell_edit_dialog: None,
            legacy_doc: None,
            legacy_doc_textures: Vec::new(),
            docx_textures: Vec::new(),
            doc_image_anchors: Vec::new(),
            doc_image_widths: Vec::new(),
            opened_path: None,
            saved_docx_model: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            workbook_undo: Vec::new(),
            workbook_redo: Vec::new(),
            workbook_edit_before: None,
            text_undo: Vec::new(),
            text_redo: Vec::new(),
            suppress_text_history: false,
            search_query: String::new(),
            current_match: 0,
            search_results: search::Results::default(),
            search_cached_query: String::new(),
            search_cached_sheet: None,
            search_dirty: true,
            search_scroll_requested: false,
            search_focus_requested: false,
            replace_open: true,
            replacement_text: String::new(),
            replacement_input_id: None,
            replacement_focus_requested: false,
            pending_action: None,
            conflict_destination: None,
            close_approved: false,
            save_prompt_open: false,
            save_prompt_copy: false,
            save_prompt_reason: String::new(),
            legacy_edit_prompt: false,
            recovery_root: None,
            recovery_session: None,
            recovery_candidates: Vec::new(),
            recovered_document: false,
            recovery_snapshot_model: None,
            recovery_snapshot_text: None,
            recovery_snapshot_workbook: None,
            recovery_last_attempt: None,
            recovery_notice: String::new(),
            recovery_discard_confirmation: false,
            open_diagnostics: Vec::new(),
            recent_paths: load_recent_paths(),
            zoom: saved_zoom,
            status: String::new(),
            shown_title: String::new(),
            docx_selection: None,
            docx_drag: None,
            docx_refocus: false,
            docx_typing: None,
            text_typing: None,
            size_drag_recorded: false,
            docx_size_edit: None,
            docx_editor_generation: 0,
            docx_focus_pending: false,
            docx_view_clip_size: None,
            select_all_text: false,
            search_input_id: None,
            font_input_id: None,
            fonts_initialized: false,
            print_receiver: None,
            print_settings: saved_print_settings,
            ignore_document_page: false,
            theme: saved_theme,
            decimal_separator: saved_decimal_separator,
            document_view_rect: None,
            page_setup_open: false,
            search_active: true,
        }
    }
}

fn staging_path(destination: &Path) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or_default();
    let file_name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("document");
    let (stem, extension) = file_name.rsplit_once('.').unwrap_or((file_name, "tmp"));
    destination.with_file_name(format!(
        ".{stem}.notoffice-tmp-{}-{nonce}.{extension}",
        std::process::id()
    ))
}

impl NotOfficeApp {
    fn blank_text() -> Self {
        Self {
            text: Some(Default::default()),
            text_focus_pending: true,
            ..Default::default()
        }
    }
    fn refresh_search(&mut self) {
        let query_changed = self.search_query != self.search_cached_query;
        let sheet_changed = self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| self.search_cached_sheet != Some(book.selected_sheet));
        if !self.search_dirty && !query_changed && !sheet_changed {
            return;
        }
        self.search_results = if let Some(document) = &self.text {
            search::text(&document.text, &self.search_query)
        } else if let Some(package) = &self.docx {
            search::docx(&package.model, &self.search_query)
        } else if let Some(package) = &self.legacy_doc {
            search::legacy(&package.paragraphs, &self.search_query)
        } else if let Some(book) = &self.spreadsheet {
            let selected = book.selected_sheet;
            let mut results = search::sheets(&book.sheets, &self.search_query);
            results.hits.retain(|hit| match hit.target {
                SearchTarget::Cell { sheet, .. } => sheet == selected,
                _ => true,
            });
            results
        } else {
            search::Results::default()
        };
        self.search_cached_sheet = self.spreadsheet.as_ref().map(|book| book.selected_sheet);
        if query_changed {
            self.current_match = 0;
        }
        self.current_match = self
            .current_match
            .min(self.search_results.hits.len().saturating_sub(1));
        self.search_cached_query = self.search_query.clone();
        self.search_dirty = false;
        if query_changed || self.search_scroll_requested {
            self.activate_search_hit();
        }
    }

    fn activate_search_hit(&mut self) {
        self.search_scroll_requested = !self.search_results.hits.is_empty();
        if let Some(SearchHit {
            target: SearchTarget::Cell { sheet, row, column },
            ..
        }) = self.search_results.hits.get(self.current_match)
        {
            if let Some(book) = self.spreadsheet.as_mut() {
                book.selected_sheet = *sheet;
                book.selected_cell = Some((*row, *column));
                book.preview_anchor = Some((*row, *column));
            }
        }
    }

    fn navigate_search(&mut self, backwards: bool) {
        self.refresh_search();
        self.current_match = search::next_index(
            self.current_match,
            self.search_results.hits.len(),
            backwards,
        );
        self.activate_search_hit();
    }

    fn search_context(&self) -> String {
        let Some(hit) = self.search_results.hits.get(self.current_match) else {
            return String::new();
        };
        let (label, text) = match hit.target {
            SearchTarget::Text => (
                tr!("Текст", "Text").to_string(),
                self.text
                    .as_ref()
                    .map(|document| document.text.clone())
                    .unwrap_or_default(),
            ),
            SearchTarget::DocxParagraph(index) => (
                tfm!("Абзац {}", "Paragraph {}", index + 1),
                self.docx
                    .as_ref()
                    .and_then(|package| package.model.paragraphs.get(index))
                    .map(|paragraph| {
                        paragraph
                            .fragments
                            .iter()
                            .map(|fragment| fragment.text.as_str())
                            .collect::<String>()
                    })
                    .unwrap_or_default(),
            ),
            SearchTarget::DocParagraph(index) => (
                tfm!("Абзац DOC {}", "DOC paragraph {}", index + 1),
                self.legacy_doc
                    .as_ref()
                    .and_then(|package| package.paragraphs.get(index))
                    .cloned()
                    .unwrap_or_default(),
            ),
            SearchTarget::Cell { sheet, row, column } => {
                let sheet = self
                    .spreadsheet
                    .as_ref()
                    .and_then(|book| book.sheets.get(sheet));
                (
                    format!(
                        "{}!{}{}",
                        sheet
                            .map(|sheet| sheet.sheet_name.as_str())
                            .unwrap_or(tr!("Лист", "Sheet")),
                        spreadsheet_column_name(column),
                        row + 1
                    ),
                    sheet
                        .map(|sheet| sheet.cell_value(row, column).to_owned())
                        .unwrap_or_default(),
                )
            }
        };
        let Some(matched) = text.get(hit.bytes.clone()) else {
            return label;
        };
        let before = text[..hit.bytes.start]
            .chars()
            .rev()
            .take(24)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();
        let after = text[hit.bytes.end..].chars().take(32).collect::<String>();
        let context = format!(
            "{label}: …{before}[{}]{after}…",
            matched.chars().take(64).collect::<String>()
        );
        // The status bar has a single line.
        context.replace(['\n', '\r', '\t'], " ")
    }

    fn show_search_bar(&mut self, ui: &mut egui::Ui) {
        self.replacement_input_id = None;
        // Open can finish in the chrome above. Remove stale Find focus before
        // that field can consume this document's first Text event.
        self.prepare_docx_focus(ui.ctx());
        if !self.search_visible() {
            self.search_input_id = None;
            return;
        }
        if self.pdf.is_some() {
            self.search_input_id = None;
            ui.label(
                egui::RichText::new(tr!(
                    "PDF: только растр, поиск по тексту недоступен",
                    "PDF: raster only, no text search"
                ))
                .size(11.0)
                .color(ui_theme::faint()),
            );
            return;
        }
        if !self.has_document() {
            self.search_input_id = None;
            return;
        }
        ui.label(
            egui::RichText::new(tr!("Найти", "Find"))
                .size(11.0)
                .color(ui_theme::faint()),
        );
        let id = egui::Id::new("liteoffice-global-search");
        let had_focus = ui.memory(|memory| memory.has_focus(id));
        if ui.is_enabled()
            && had_focus
            && ui.input(|input| {
                input.key_pressed(egui::Key::Tab)
                    && !input.modifiers.shift
                    && !input.modifiers.command
                    && !input.modifiers.alt
            })
        {
            // Render the replacement input directly after Find in focus order,
            // before navigation/Clear buttons; standard Tab picks it up.
            self.replace_open = true;
        }
        let response = ui.add(
            egui::TextEdit::singleline(&mut self.search_query)
                .id(id)
                .desired_width(190.0)
                .hint_text(
                    egui::RichText::new(tr!("Поиск по документу", "Search this document"))
                        .color(ui_theme::faint()),
                ),
        );
        self.search_input_id = Some(response.id);
        if self.search_focus_requested && ui.is_enabled() {
            self.docx_focus_pending = false;
            response.request_focus();
            self.search_focus_requested = false;
        }
        if response.clicked() {
            self.docx_focus_pending = false;
        }
        self.refresh_search();
        if ui.is_enabled()
            && (response.has_focus() || response.lost_focus())
            && ui.input(|input| input.key_pressed(egui::Key::Enter))
        {
            self.navigate_search(ui.input(|input| input.modifiers.shift));
            response.request_focus();
        }
        if ui.is_enabled()
            && (had_focus || response.lost_focus())
            && ui.input(|input| input.key_pressed(egui::Key::Escape))
        {
            self.search_query.clear();
            self.refresh_search();
            response.surrender_focus();
            self.search_active = false;
            self.replace_open = false;
        }
        self.replace_open = true;
        self.show_replacement_input(ui);
        let count = self.search_results.hits.len();
        if ui
            .add_enabled(
                count > 0,
                ui_theme::IconButton::new(
                    ui_theme::Icon::ChevronLeft,
                    tr!(
                        "Предыдущее совпадение (Shift+Enter)",
                        "Previous match (Shift+Enter)"
                    ),
                )
                .small(),
            )
            .clicked()
        {
            self.navigate_search(true);
        }
        if ui
            .add_enabled(
                count > 0,
                ui_theme::IconButton::new(
                    ui_theme::Icon::ChevronRight,
                    tr!("Следующее совпадение (Enter)", "Next match (Enter)"),
                )
                .small(),
            )
            .clicked()
        {
            self.navigate_search(false);
        }
        ui.label(
            egui::RichText::new(tfm!(
                "{} из {count}{} совпадений",
                "{} / {count}{} matches",
                if count == 0 {
                    0
                } else {
                    self.current_match + 1
                },
                if self.search_results.limited {
                    tr!("+ (лимит)", "+ (limit)")
                } else {
                    ""
                }
            ))
            .size(10.5)
            .color(ui_theme::muted()),
        );
        if ui
            .add(
                egui::Button::new(
                    egui::RichText::new(tr!("Очистить замену", "Clear replacement"))
                        .size(11.0)
                        .color(ui_theme::muted()),
                )
                .frame(false),
            )
            .on_hover_text(tr!(
                "Очистить только поле «Заменить на»; поисковый запрос не меняется",
                "Clear only the replacement field; the search query is unchanged"
            ))
            .clicked()
        {
            self.replacement_text.clear();
            self.replacement_focus_requested = true;
        }
        if ui
            .add(
                ui_theme::IconButton::new(
                    ui_theme::Icon::Close,
                    tr!("Закрыть поиск", "Close find"),
                )
                .small(),
            )
            .clicked()
        {
            self.search_query.clear();
            self.refresh_search();
            self.search_active = false;
            self.replace_open = false;
        }
    }

    fn show_replacement_input(&mut self, ui: &mut egui::Ui) {
        ui.label(tr!("Заменить на", "Replace with"));
        let id = egui::Id::new("liteoffice-replacement-text");
        let had_focus = ui.memory(|memory| memory.has_focus(id));
        let response = ui.add(
            egui::TextEdit::singleline(&mut self.replacement_text)
                .id(id)
                .desired_width(220.0),
        );
        self.replacement_input_id = Some(response.id);
        if self.replacement_focus_requested {
            response.request_focus();
            self.replacement_focus_requested = false;
        }
        if response.clicked() {
            self.docx_focus_pending = false;
        }
        let replace_enter = ui.is_enabled()
            && (response.has_focus() || response.lost_focus())
            && ui.input(|input| input.key_pressed(egui::Key::Enter));
        if replace_enter && !self.decision_pending() && !self.search_results.hits.is_empty() {
            if self.docx.is_some() {
                self.replace_docx(false);
            } else if self.text.is_some() {
                self.replace_text(false);
            } else {
                self.replace_spreadsheet(false);
            }
            response.request_focus();
        }
        if ui.is_enabled()
            && (had_focus || response.lost_focus())
            && ui.input(|input| input.key_pressed(egui::Key::Escape))
        {
            self.search_active = false;
            self.replace_open = false;
            self.replacement_input_id = None;
            self.replacement_focus_requested = false;
            self.search_query.clear();
            self.refresh_search();
            response.surrender_focus();
        }
        if had_focus && ui.input(|input| input.key_pressed(egui::Key::Tab)) {
            // egui applies reverse focus order on the following frame.
            ui.ctx().request_repaint();
        }
    }

    fn show_replace_bar(&mut self, ui: &mut egui::Ui) {
        if !self.replace_open || !self.has_document() || self.pdf.is_some() {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            let editable = !self.decision_pending()
                && (self.docx.is_some()
                    || self.text.is_some()
                    || self
                        .spreadsheet
                        .as_ref()
                        .is_some_and(|book| book.editor.is_some()));
            let can_replace = editable && !self.search_results.hits.is_empty();
            if ui
                .add_enabled(
                    can_replace,
                    egui::Button::new(egui::RichText::new(tr!("Заменить", "Replace")).size(11.0)),
                )
                .on_hover_text(tr!("Заменить выбранное совпадение; Enter в поле замены", "Replace selected Find occurrence; Enter in replacement field"))
                .clicked()
            {
                if self.docx.is_some() {
                    self.replace_docx(false);
                } else if self.text.is_some() {
                    self.replace_text(false);
                } else {
                    self.replace_spreadsheet(false);
                }
                self.replacement_focus_requested = true;
            }
            if ui
                .add_enabled(
                    can_replace && !self.search_results.limited,
                    egui::Button::new(egui::RichText::new(tr!("Заменить всё", "Replace all")).size(11.0)),
                )
                .on_hover_text(tr!("Одна транзакция отмены; при более 10 000 совпадений замена блокируется целиком", "One Undo transaction; blocked above 10,000 matches, never partial"))
                .clicked()
            {
                if self.docx.is_some() {
                    self.replace_docx(true);
                } else if self.text.is_some() {
                    self.replace_text(true);
                } else {
                    self.replace_spreadsheet(true);
                }
                self.replacement_focus_requested = true;
            }
            if !editable && !self.decision_pending() {
                ui.label(
                    egui::RichText::new(tr!(
                        "Для замены сначала откройте документ на редактирование",
                        "To replace text, open the document for editing first"
                    ))
                    .size(10.5)
                    .color(ui_theme::faint()),
                );
            } else if self.search_results.limited {
                ui.label(
                    egui::RichText::new(tr!("Уточните запрос (лимит 10 000 совпадений)", "Narrow the query (10,000 match limit)"))
                        .size(10.5)
                        .color(ui_theme::warn()),
                );
            }
            // "Done" is intentionally omitted: the Find row already has a close
            // button, and keeping the action row to two aligned buttons avoids
            // the long hint/Done tail wrapping under itself in narrow windows.
        });
    }

    fn replace_text(&mut self, all: bool) {
        if self.decision_pending() {
            return;
        }
        self.refresh_search();
        if all && self.search_results.limited {
            self.status = tr!(
                "Замена всё заблокирована: уточните запрос (лимит 10 000 совпадений)",
                "Replace all blocked: narrow the query (10,000 match limit)"
            )
            .into();
            return;
        }
        let hits = if all {
            self.search_results.hits.clone()
        } else {
            self.search_results
                .hits
                .get(self.current_match)
                .cloned()
                .into_iter()
                .collect()
        };
        let mut ranges = hits
            .into_iter()
            .filter_map(|hit| match hit.target {
                SearchTarget::Text => Some(hit.bytes),
                _ => None,
            })
            .collect::<Vec<_>>();
        if ranges.is_empty() {
            return;
        }
        ranges.sort_by_key(|range| std::cmp::Reverse(range.start));
        let Some(document) = self.text.as_ref() else {
            return;
        };
        let before = document.text.clone();
        let mut updated = before.clone();
        let mut replaced = 0usize;
        for range in ranges {
            if range.end > updated.len() {
                continue;
            }
            let mut candidate = updated.clone();
            candidate.replace_range(range, &self.replacement_text);
            if candidate != updated {
                updated = candidate;
                replaced += 1;
            }
        }
        if replaced == 0 {
            return;
        }
        if let Some(document) = self.text.as_mut() {
            document.text = updated;
        }
        self.record_text_edit(Some(before));
        self.suppress_text_history = true;
        self.search_dirty = true;
        self.current_match = 0;
        self.refresh_search();
        self.status = tfm!(
            "Заменено в тексте: {replaced}; доступна отмена",
            "Replaced in text: {replaced}; Undo available"
        );
    }

    fn replace_spreadsheet(&mut self, all: bool) {
        if self.decision_pending() {
            return;
        }
        self.refresh_search();
        let editable = self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| book.editor.is_some());
        if !editable {
            self.status = tr!(
                "Замена недоступна: книга не редактируется",
                "Replacement unavailable: the workbook is read-only"
            )
            .into();
            return;
        }
        if all && self.search_results.limited {
            self.status = tr!(
                "Замена всё заблокирована: уточните запрос (лимит 10 000 совпадений)",
                "Replace all blocked: narrow the query (10,000 match limit)"
            )
            .into();
            return;
        }
        let hits = if all {
            self.search_results.hits.clone()
        } else {
            self.search_results
                .hits
                .get(self.current_match)
                .cloned()
                .into_iter()
                .collect()
        };
        let mut per_cell: std::collections::BTreeMap<
            (usize, usize, usize),
            Vec<std::ops::Range<usize>>,
        > = std::collections::BTreeMap::new();
        for hit in hits {
            let SearchTarget::Cell { sheet, row, column } = hit.target else {
                continue;
            };
            per_cell
                .entry((sheet, row, column))
                .or_default()
                .push(hit.bytes);
        }
        if per_cell.is_empty() {
            return;
        }
        let before = self.workbook_snapshot();
        let mut replaced = 0usize;
        if let Some(book) = self.spreadsheet.as_mut() {
            for ((sheet, row, column), mut ranges) in per_cell {
                let Some(model) = book.sheets.get_mut(sheet) else {
                    continue;
                };
                let Some(cell) = model
                    .cells
                    .iter_mut()
                    .find(|cell| cell.row == row && cell.column == column)
                else {
                    continue;
                };
                ranges.sort_by_key(|range| std::cmp::Reverse(range.start));
                for range in ranges {
                    if range.end > cell.value.len() {
                        continue;
                    }
                    let mut value = cell.value.clone();
                    value.replace_range(range, &self.replacement_text);
                    if value != cell.value {
                        cell.value = value;
                        replaced += 1;
                    }
                }
            }
        }
        if replaced == 0 {
            self.status = tr!(
                "Совпадений для замены не осталось; книга не изменена",
                "No matches left to replace; workbook unchanged"
            )
            .into();
            return;
        }
        self.record_workbook_edit(before);
        self.search_dirty = true;
        self.current_match = 0;
        self.refresh_search();
        self.status = tfm!(
            "Заменено в книге: {replaced}; доступна отмена",
            "Replaced in workbook: {replaced}; Undo available"
        );
    }

    fn replace_docx(&mut self, all: bool) {
        if self.decision_pending() {
            return;
        }
        self.refresh_search();
        let Some(package) = self.docx.as_ref() else {
            self.status = tr!(
                "Замена сейчас доступна только для DOCX; документ не изменён",
                "Replacement is currently available for DOCX only; document unchanged"
            )
            .into();
            return;
        };
        let selection = if all {
            replace::Selection::All
        } else {
            replace::Selection::Current(self.current_match)
        };
        match replace::docx(
            &package.model,
            &self.search_query,
            &self.replacement_text,
            selection,
        ) {
            Ok(edit) => {
                let before = std::mem::replace(&mut self.docx.as_mut().unwrap().model, edit.model);
                let changed = self.docx.as_ref().unwrap().model != before;
                self.record_docx_edit(before);
                self.refresh_search();
                self.current_match = edit
                    .resume_from
                    .and_then(|(paragraph, offset)| {
                        self.search_results
                            .hits
                            .iter()
                            .position(|hit| match hit.target {
                                SearchTarget::DocxParagraph(index) => {
                                    index > paragraph
                                        || (index == paragraph && hit.bytes.start >= offset)
                                }
                                _ => false,
                            })
                    })
                    .unwrap_or(0);
                self.activate_search_hit();
                self.status = if changed {
                    tfm!(
                        "Заменено: {}; несохранённые правки DOCX — доступна отмена",
                        "Replaced {} occurrence(s); unsaved DOCX edits — Undo available",
                        edit.count
                    )
                } else {
                    tfm!(
                        "Совпадений: {}; документ не изменён",
                        "{} occurrence(s) matched; document unchanged",
                        edit.count
                    )
                };
            }
            Err(error) => {
                self.status = tfm!(
                    "Замена отменена: {error}; правки сохранены",
                    "Replacement cancelled: {error}; edits kept"
                )
            }
        }
    }

    fn show_cell_edit_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.cell_edit_dialog.take() else {
            return;
        };
        let mut apply = false;
        let mut cancel = false;
        let mut open = true;
        let id = egui::Id::new("workbook-cell-edit-dialog");
        let read_only = self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| book.editor.is_none());
        egui::Window::new(tr!("Изменить данные", "Edit data"))
            .id(id)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(tfm!(
                        "Ячейка {}{}",
                        "Cell {}{}",
                        spreadsheet_column_name(dialog.column),
                        dialog.row + 1
                    ))
                    .strong()
                    .size(14.0),
                );
                if read_only {
                    ui.label(tr!(
                        "Изменение создаст редактируемую копию книги; исходный файл не изменится.",
                        "Editing will create an editable workbook copy; the original file is not changed."
                    ));
                }
                let text_id = id.with("text");
                let enter_before = ui.memory(|memory| memory.has_focus(text_id))
                    && ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                    });
                let response = ui.add(
                    egui::TextEdit::singleline(&mut dialog.text)
                        .id_salt(text_id)
                        .desired_width(320.0)
                        .char_limit(32767),
                );
                if dialog.focus {
                    response.request_focus();
                    dialog.focus = false;
                }
                let enter_after = response.lost_focus()
                    && ui.input(|input| input.key_pressed(egui::Key::Enter));
                if enter_before || enter_after {
                    apply = true;
                }
                if ui.input_mut(|input| {
                    input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                }) {
                    cancel = true;
                }
                ui.horizontal(|ui| {
                    if ui.button(tr!("Сохранить", "Save")).clicked() {
                        apply = true;
                    }
                    if ui.button(tr!("Отмена", "Cancel")).clicked() {
                        cancel = true;
                    }
                });
            });
        if apply {
            self.apply_cell_edit_dialog(dialog);
        } else if !cancel && open {
            self.cell_edit_dialog = Some(dialog);
        }
    }

    fn apply_cell_edit_dialog(&mut self, dialog: CellEditDialog) {
        if self.decision_pending() {
            return;
        }
        let before = self.workbook_snapshot();
        let read_only = self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| book.editor.is_none());
        if read_only {
            if self.opened_path.is_none() {
                self.status = tr!(
                    "Нельзя изменить данные: у книги нет пути для редактируемой копии",
                    "Cannot edit data: workbook has no path for an editable copy"
                )
                .into();
                return;
            }
            self.edit_workbook_copy();
        }
        let Some(book) = self.spreadsheet.as_mut() else {
            return;
        };
        book.selected_cell = Some((dialog.row, dialog.column));
        book.set_cell_text(dialog.row, dialog.column, dialog.text);
        book.focus_pending = false;
        self.record_workbook_edit(before);
        self.search_dirty = true;
        self.status = tfm!(
            "Ячейка {}{} изменена; Ctrl+Z отменяет",
            "Cell {}{} changed; Ctrl+Z undoes",
            spreadsheet_column_name(dialog.column),
            dialog.row + 1
        );
    }

    fn handle_search_shortcuts(&mut self, ctx: &egui::Context) {
        if self.decision_pending() || !self.has_document() || self.pdf.is_some() {
            return;
        }
        if ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::F)) {
            self.docx_focus_pending = false;
            self.search_active = true;
            self.search_focus_requested = true;
        }
        if ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::H)) {
            self.docx_focus_pending = false;
            self.search_active = true;
            self.replace_open = true;
            // With something to find, the replacement comes next.
            self.search_focus_requested = self.search_query.is_empty();
            self.replacement_focus_requested = !self.search_focus_requested;
        }
        let backwards = ctx.input(|input| input.modifiers.shift);
        let modifiers = if backwards {
            egui::Modifiers::SHIFT
        } else {
            egui::Modifiers::NONE
        };
        if ctx.input_mut(|input| input.consume_key(modifiers, egui::Key::F3)) {
            self.navigate_search(backwards);
        }
    }

    fn handle_table_clipboard_shortcuts(&mut self, ctx: &egui::Context) {
        if self.decision_pending() {
            return;
        }
        let focused = ctx.memory(|memory| memory.focused());
        let cell_editor_focused = self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| focused.is_some() && book.input_id == focused);
        let (has_row_or_column, has_range) = self
            .spreadsheet
            .as_ref()
            .map(|book| {
                (
                    book.selection.row.is_some() || book.selection.column.is_some(),
                    match (book.selection.range_start, book.selection.range_end) {
                        (Some(start), Some(end)) => start != end,
                        _ => false,
                    },
                )
            })
            .unwrap_or((false, false));
        // A range/row/column selection owns Ctrl+C/V even if a cell editor
        // still has keyboard focus from the previous single-cell click. Copy
        // stays with the cell editor for a single cell, but a block copied in
        // this window must still paste there: otherwise the whole block lands
        // inside one cell.
        let range_copy = has_row_or_column || has_range;
        let table_clipboard_available = self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| book.table_clipboard.is_some());
        if !range_copy && !table_clipboard_available {
            return;
        }
        if ctx.wants_keyboard_input() && !cell_editor_focused {
            return;
        }
        let pasted_text = ctx.input(|input| {
            input.events.iter().find_map(|event| {
                if let egui::Event::Paste(text) = event {
                    Some(text.clone())
                } else {
                    None
                }
            })
        });
        let paste_event = pasted_text.is_some();
        if range_copy {
            let copy_event = ctx.input(|input| {
                input
                    .events
                    .iter()
                    .any(|event| matches!(event, egui::Event::Copy))
            });
            let copy_key = !copy_event
                && ctx.input_mut(|input| {
                    input.consume_key(egui::Modifiers::CTRL, egui::Key::C)
                        || input.consume_key(egui::Modifiers::COMMAND, egui::Key::C)
                });
            if copy_event {
                ctx.input_mut(|input| {
                    input
                        .events
                        .retain(|event| !matches!(event, egui::Event::Copy))
                });
            }
            if copy_key || copy_event {
                let copied = self.spreadsheet.as_mut().and_then(|book| {
                    if has_row_or_column {
                        book.copy_selected_row_or_column()
                    } else {
                        book.copy_selected_range()
                    }
                });
                if let Some(text) = copied {
                    ctx.copy_text(text);
                    self.status = tr!(
                        "Строка/столбец/диапазон скопированы; выберите место и нажмите Ctrl+V",
                        "Row/column/range copied; select a destination and press Ctrl+V"
                    )
                    .into();
                }
                return;
            }
        }
        if !paste_event
            && !ctx.input_mut(|input| {
                input.consume_key(egui::Modifiers::CTRL, egui::Key::V)
                    || input.consume_key(egui::Modifiers::COMMAND, egui::Key::V)
            })
        {
            return;
        }
        if paste_event {
            ctx.input_mut(|input| {
                input
                    .events
                    .retain(|event| !matches!(event, egui::Event::Paste(_)))
            });
        }
        if !self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| book.editor.is_some())
        {
            return;
        }
        if let Some(text) = pasted_text {
            // Prefer the internal copy when the platform paste event carries
            // the same text (or an empty string). Windows/egui can deliver an
            // empty Paste for an in-app Ctrl+C, which must not erase the range.
            // A non-empty, different text is an external clipboard and wins.
            let internal = self.spreadsheet.as_ref().and_then(|book| {
                book.table_clipboard
                    .as_ref()
                    .map(|clipboard| match clipboard {
                        TableClipboard::Row(values) => values.join("\t"),
                        TableClipboard::Column(values) => values.join("\n"),
                        TableClipboard::Range(rows) => rows
                            .iter()
                            .map(|row| row.join("\t"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    })
            });
            let normalize = |value: &str| value.replace("\r\n", "\n").replace('\r', "\n");
            let same_as_internal = internal
                .as_deref()
                .is_some_and(|internal| normalize(internal) == normalize(&text));
            if !text.is_empty() && !same_as_internal {
                if let Some(book) = self.spreadsheet.as_mut() {
                    let lines = text.lines().collect::<Vec<_>>();
                    let table = if has_row_or_column {
                        if book.selection.row.is_some() {
                            TableClipboard::Row(
                                lines
                                    .first()
                                    .map(|line| line.split('\t').map(str::to_owned).collect())
                                    .unwrap_or_default(),
                            )
                        } else {
                            TableClipboard::Column(
                                lines.iter().map(|line| (*line).to_owned()).collect(),
                            )
                        }
                    } else {
                        TableClipboard::Range(
                            lines
                                .iter()
                                .map(|line| line.split('\t').map(str::to_owned).collect())
                                .collect(),
                        )
                    };
                    book.table_clipboard = Some(table);
                    book.clipboard_formats = None;
                }
            }
        }
        let before = self.workbook_snapshot();
        if self
            .spreadsheet
            .as_mut()
            .is_some_and(SpreadsheetDocument::paste_selected_row_or_column)
        {
            self.record_workbook_edit(before);
            self.search_dirty = true;
            self.status = tr!(
                "Строка/столбец/диапазон вставлены; Ctrl+Z отменяет",
                "Row/column/range pasted; Ctrl+Z undoes"
            )
            .into();
        }
    }

    fn handle_spreadsheet_undo_shortcut(&mut self, ctx: &egui::Context) {
        if self.decision_pending() {
            return;
        }
        let (editable, selection_active) = self
            .spreadsheet
            .as_ref()
            .map(|book| {
                (
                    book.editor.is_some(),
                    book.selection.row.is_some() || book.selection.column.is_some(),
                )
            })
            .unwrap_or((false, false));
        if !editable || !self.can_undo() || (!selection_active && ctx.wants_keyboard_input()) {
            return;
        }
        let shift = ctx.input(|input| input.modifiers.shift);
        if shift {
            return;
        }
        if ctx.input_mut(|input| {
            input.consume_key(egui::Modifiers::CTRL, egui::Key::Z)
                || input.consume_key(egui::Modifiers::COMMAND, egui::Key::Z)
        }) {
            // The grid header selection can leave no text field focused. Handle
            // this before toolbar/search code so Ctrl+Z always reaches the app
            // history after a row/column Delete.
            self.undo_workbook();
        }
    }

    fn handle_spreadsheet_delete_shortcut(&mut self, ctx: &egui::Context) {
        if self.decision_pending() {
            return;
        }
        let (has_selection, has_range, has_active_cell) = self
            .spreadsheet
            .as_ref()
            .map(|book| {
                (
                    book.selection.row.is_some() || book.selection.column.is_some(),
                    book.selection.range_start.is_some()
                        && book.selection.range_end.is_some()
                        && book.selection.range_start != book.selection.range_end,
                    book.selected_cell.is_some(),
                )
            })
            .unwrap_or((false, false, false));
        if !(has_selection || has_range || has_active_cell) {
            return;
        }
        let text_control_focused = self.spreadsheet.as_ref().is_some_and(|book| {
            ctx.memory(|memory| {
                memory.focused().is_some_and(|focused| {
                    book.value_input_id == Some(focused) || book.formula_input_id == Some(focused)
                })
            })
        });
        if text_control_focused {
            return;
        }
        if !ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Delete)) {
            return;
        }
        let before = self.workbook_snapshot();
        let changed = self.spreadsheet.as_mut().is_some_and(|book| {
            if has_selection {
                book.delete_selected_row_or_column()
            } else if has_range {
                book.clear_selected_range()
            } else {
                book.clear_active_cell()
            }
        });
        if changed {
            // This handler runs before the grid is drawn, so the snapshot is
            // guaranteed to be the state before Delete. The old in-grid delete
            // path mutated the workbook after the app snapshot and could leave
            // Ctrl+Z with no matching history entry.
            self.record_workbook_edit(before);
            self.search_dirty = true;
            self.status = tr!(
                "Строка/столбец очищены; Ctrl+Z вернёт ячейки",
                "Row/column cleared; Ctrl+Z restores the cells"
            )
            .into();
        }
    }

    fn select_all_cells(&mut self) {
        if let Some(book) = self.spreadsheet.as_mut() {
            book.select_all();
            self.status = tr!(
                "Выделена вся таблица; кегль, жирный и цвет применяются ко всем ячейкам",
                "Whole sheet selected; size, bold and colour apply to every cell"
            )
            .into();
        }
    }

    fn handle_spreadsheet_select_all(&mut self, ctx: &egui::Context) {
        let Some(book) = self.spreadsheet.as_ref() else {
            return;
        };
        let focused = ctx.memory(|memory| memory.focused());
        // The value, formula and search fields keep Ctrl+A for their own text.
        if self.decision_pending() || (focused.is_some() && focused != book.input_id) {
            return;
        }
        if ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::A)) {
            self.select_all_cells();
        }
    }

    fn handle_edit_shortcuts(&mut self, ctx: &egui::Context) {
        let editable_workbook = self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| book.editor.is_some());
        let editable_text = self.text.is_some();
        if self.decision_pending()
            || (self.docx.is_none() && !editable_workbook && !editable_text)
            || self.search_focus_requested
        {
            return;
        }
        let focused = ctx.memory(|memory| memory.focused());
        let toolbar_focused = focused.is_some_and(|id| {
            self.search_input_id == Some(id)
                || self.replacement_input_id == Some(id)
                || self.font_input_id == Some(id)
        });
        if toolbar_focused {
            // Ctrl+Z in the Replace field must undo the last document/table/text
            // replacement. Keeping it local to egui's field editor was the
            // reported bug, so route this explicit shortcut to the app history.
            if self.replacement_input_id == focused
                && self.can_undo()
                && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::Z))
            {
                self.undo();
            }
            return;
        }
        let redo_modifiers = egui::Modifiers {
            shift: true,
            ..egui::Modifiers::COMMAND
        };
        if ctx.input_mut(|input| {
            input.consume_key(redo_modifiers, egui::Key::Z)
                || input.consume_key(egui::Modifiers::COMMAND, egui::Key::Y)
        }) {
            self.redo();
        } else if ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::Z)) {
            // Consume before the fragment editor: one app transaction, not a
            // second independent TextEdit undo of a stale per-run buffer.
            self.undo();
        }
    }

    fn handle_docx_selection_shortcuts(&mut self, ctx: &egui::Context) {
        if self.decision_pending() || self.search_focus_requested {
            return;
        }
        // Any other field, such as zoom or margins, keeps its own keys: a
        // selected document must not be replaced by a number typed there.
        let Some(package) = self.docx.as_ref() else {
            return;
        };
        if let Some(focused) = ctx.memory(|memory| memory.focused()) {
            let generation = self.docx_editor_generation;
            let mut paragraphs = package.model.paragraphs.iter();
            if !paragraphs.any(|paragraph| docx_editor_id(generation, paragraph.key) == focused) {
                return;
            }
        }
        if ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::A)) {
            self.select_all_docx();
        }
        let (Some(package), Some(selection)) = (self.docx.as_ref(), self.docx_selection) else {
            return;
        };
        let model = &package.model;
        let selection = selection.clamped(model);
        let spans = selection.spans && !selection.is_empty();
        let in_editor = model
            .paragraphs
            .get(selection.head.paragraph)
            .is_some_and(|paragraph| {
                let id = docx_editor_id(self.docx_editor_generation, paragraph.key);
                ctx.memory(|memory| memory.has_focus(id))
            });
        // Nothing has the focus after a click on an empty part of the toolbar:
        // typing goes on in the document.
        let resumes = !in_editor
            && ctx.memory(|memory| memory.focused()).is_none()
            && !egui::Popup::is_any_open(ctx)
            && ctx.input(|input| {
                input.events.iter().any(|event| match event {
                    egui::Event::Text(_) | egui::Event::Paste(_) => true,
                    egui::Event::Key { key, pressed, .. } => {
                        *pressed && !matches!(key, egui::Key::Tab | egui::Key::Escape)
                    }
                    _ => false,
                })
            });
        if resumes {
            self.docx_refocus = true;
        }
        if !spans && !in_editor && !resumes {
            return;
        }
        // One paragraph is edited by its own editor. What touches a paragraph
        // border happens here, together with everything else typed in the same
        // frame so that the order of keys is kept.
        let needed = spans
            || ctx.input(|input| {
                input
                    .events
                    .iter()
                    .any(|event| crosses_paragraph(event, model, &selection))
            });
        if !needed {
            return;
        }
        let events = ctx.input_mut(|input| {
            let (taken, kept) = std::mem::take(&mut input.events)
                .into_iter()
                .partition::<Vec<_>, _>(is_editing_event);
            input.events = kept;
            taken
        });
        if events.is_empty() {
            return;
        }
        let before = model.clone();
        let mut selection = selection;
        let mut copied = None;
        let package = self.docx.as_mut().expect("checked above");
        for event in &events {
            selection = edit_docx(&mut package.model, selection, event, &mut copied);
        }
        if let Some(text) = copied {
            ctx.copy_text(text);
        }
        let changed = package.model != before;
        self.docx_selection = Some(selection);
        self.docx_refocus = !(selection.spans && !selection.is_empty());
        if changed {
            self.record_docx_edit(before);
            self.docx_typing = None;
        }
    }

    fn select_all_docx(&mut self) {
        let Some(package) = self.docx.as_ref() else {
            return;
        };
        self.docx_selection = Some(DocxSelection::all(&package.model));
        self.status = tr!(
            "Выделен весь текст DOCX (включая таблицы); Delete удаляет выделенный текст",
            "All DOCX text selected (including tables); Delete removes selected text"
        )
        .into();
    }

    fn all_docx_selected(&self) -> bool {
        self.docx.as_ref().is_some_and(|package| {
            self.docx_selection.is_some_and(|selection| {
                selection.range() == DocxSelection::all(&package.model).range()
            })
        })
    }

    /// Join the paragraph editors after they were drawn: selection by dragging
    /// across them and arrow keys that leave one of them.
    fn connect_docx_paragraphs(
        &mut self,
        ctx: &egui::Context,
        hits: &[ParagraphHit],
        leave: Option<Leave>,
    ) {
        let Some(model) = self.docx.as_ref().map(|package| &package.model) else {
            return;
        };
        let (pressed, down, pointer) = ctx.input(|input| {
            let pointer = &input.pointer;
            (
                pointer.primary_pressed(),
                pointer.primary_down(),
                pointer.interact_pos(),
            )
        });
        if pressed {
            let on_text = pointer.is_some_and(|pointer| {
                hits.iter().any(|hit| hit.rect.contains(pointer))
                    && ctx.layer_id_at(pointer) == Some(egui::LayerId::background())
            });
            self.docx_drag = self
                .docx_selection
                .filter(|_| on_text)
                .map(|selection| selection.anchor);
        } else if !down {
            self.docx_drag = None;
        }
        if let (Some(anchor), Some(pointer)) = (self.docx_drag.filter(|_| !pressed), pointer) {
            if let Some(head) = hit_test(hits, pointer) {
                if head.paragraph != anchor.paragraph {
                    self.docx_selection = Some(DocxSelection {
                        anchor,
                        head,
                        spans: true,
                    });
                    ctx.request_repaint();
                }
            }
        }
        if let Some(leave) = leave {
            if let Some(position) = enter_neighbour(model, hits, leave) {
                let previous = self.docx_selection;
                if let Some(selection) = previous.filter(|_| leave.extend) {
                    self.docx_selection = Some(DocxSelection {
                        anchor: selection.anchor,
                        head: position,
                        spans: true,
                    });
                } else {
                    self.docx_selection = Some(DocxSelection::caret(position));
                    self.docx_refocus = true;
                }
                ctx.request_repaint();
            }
        }
    }

    /// Give the caret back to the document after a toolbar action or a jump.
    fn refocus_docx(&mut self, ctx: &egui::Context) {
        if !self.docx_refocus {
            return;
        }
        // Text fields drop the focus in the frame of a click elsewhere, so a
        // toolbar button can give it back only in the next one.
        if ctx.input(|input| input.pointer.any_click()) {
            ctx.request_repaint();
            return;
        }
        self.docx_refocus = false;
        if self.decision_pending() {
            return;
        }
        let (Some(package), Some(selection)) = (self.docx.as_ref(), self.docx_selection) else {
            return;
        };
        let same_paragraph = selection.anchor.paragraph == selection.head.paragraph;
        let anchor = if same_paragraph {
            selection.anchor.offset
        } else {
            selection.head.offset
        };
        place_caret(
            ctx,
            &package.model,
            self.docx_editor_generation,
            anchor,
            selection.head,
        );
        // Show the caret even when it moved to a paragraph below the view.
        self.docx_view_clip_size = None;
    }

    /// Preview, print and PDF export use the page box stored in the DOCX unless
    /// the user chose their own. Preferences keep only the user's values.
    fn sync_document_page(&mut self) {
        self.print_settings.document = self
            .docx
            .as_ref()
            .and_then(|package| package.model.page)
            .filter(|_| !self.ignore_document_page)
            .map(print::DocumentBox::new);
    }

    fn prepare_docx_focus(&self, ctx: &egui::Context) {
        if !self.docx_focus_pending || self.decision_pending() || !ctx.input(|input| input.focused)
        {
            return;
        }
        if let Some(package) = self.docx.as_ref() {
            let first = package.model.reading_order().first().copied().unwrap_or(0);
            if let Some(paragraph) = package.model.paragraphs.get(first) {
                let id = docx_editor_id(self.docx_editor_generation, paragraph.key);
                ctx.memory_mut(|memory| memory.request_focus(id));
            }
        }
    }

    fn initialize_recovery(&mut self, root: PathBuf) {
        match liteoffice::recovery::discover(&root) {
            Ok((sessions, warnings)) => {
                self.recovery_candidates = sessions;
                self.recovery_notice = warnings.join("; ");
            }
            Err(error) => {
                self.recovery_notice = tfm!(
                    "Не удалось найти файлы восстановления; файлы сохранены: {error}",
                    "Recovery discovery failed; files kept: {error}"
                )
            }
        }
        self.recovery_root = Some(root);
    }

    fn sync_recovery(&mut self, force: bool) {
        if self.close_approved || self.recovery_root.is_none() {
            return;
        }
        if self.text.is_some() {
            self.sync_text_recovery(force);
            return;
        }
        if self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| book.editor.is_some())
        {
            self.sync_workbook_recovery(force);
            return;
        }
        let Some(package) = self.docx.as_ref() else {
            return;
        };
        if !self.is_dirty() && self.recovery_session.is_none() {
            return;
        }
        if self.recovery_snapshot_model.as_ref() == Some(&package.model) {
            if recovery_notice_pending(&self.recovery_notice)
                || recovery_notice_failed(&self.recovery_notice)
            {
                self.recovery_notice = tr!(
                    "Резервная копия соответствует текущим правкам; оригинал не изменён",
                    "Recovery copy matches current edits; original unchanged"
                )
                .into();
            }
            return;
        }
        let interval = std::time::Duration::from_secs(2);
        if !force
            && self
                .recovery_last_attempt
                .is_some_and(|last| last.elapsed() < interval)
        {
            if !recovery_notice_failed(&self.recovery_notice) {
                self.recovery_notice = tr!(
                    "Ожидание восстановления: последние правки ещё не записаны",
                    "Recovery pending: latest edits not checkpointed yet"
                )
                .into();
            }
            return;
        }
        self.recovery_last_attempt = Some(std::time::Instant::now());
        let result = (|| {
            if self.recovery_session.is_none() {
                self.recovery_session = Some(liteoffice::recovery::Session::create(
                    self.recovery_root.as_ref().unwrap(),
                    self.opened_path
                        .as_deref()
                        .unwrap_or_else(|| package.source_path()),
                )?);
            }
            self.recovery_session.as_mut().unwrap().checkpoint(package)
        })();
        match result {
            Ok(()) => {
                self.recovery_snapshot_model = Some(package.model.clone());
                self.recovery_notice = tr!("Резервная копия создана; оригинал не изменён", "Recovery copy created; original unchanged").into();
            }
            Err(error) => self.recovery_notice = tfm!("ОШИБКА записи восстановления; правки только в памяти, предыдущая точка сохранена: {error}", "Recovery write FAILED; current edits are only in memory, earlier checkpoint kept: {error}"),
        }
    }

    fn clear_current_recovery(&mut self) -> bool {
        if let Some(session) = self.recovery_session.as_ref() {
            if let Err(error) = session.discard() {
                self.recovery_notice = tfm!(
                    "Не удалось очистить восстановление; файлы сохранены: {error}",
                    "Recovery cleanup failed; files kept: {error}"
                );
                return false;
            }
        }
        self.recovery_session = None;
        self.recovery_snapshot_model = None;
        self.recovery_snapshot_text = None;
        self.recovery_snapshot_workbook = None;
        self.recovery_last_attempt = None;
        self.recovery_notice.clear();
        if let Some(root) = self.recovery_root.as_deref() {
            let _ = liteoffice::recovery::prune_empty_sessions(root);
        }
        true
    }

    fn restore_first_recovery(&mut self) -> bool {
        let Some(session) = self.recovery_candidates.first() else {
            return false;
        };
        if session.is_text() {
            return self.restore_first_text_recovery();
        }
        if session.is_workbook() {
            return self.restore_first_workbook_recovery();
        }
        let restored = if parser_isolation_disabled() {
            session.restore().map_err(|error| error.to_string())
        } else {
            let Some(root) = self.recovery_root.as_deref() else {
                self.recovery_notice = tr!(
                    "Восстановление недоступно: каталог recovery не инициализирован",
                    "Recovery unavailable: recovery root is not initialized"
                )
                .into();
                return false;
            };
            restore_recovery_isolated(root, session.directory()).and_then(|(payload, fallback)| {
                match payload {
                    RecoveryPayload::Docx {
                        source,
                        model,
                        images,
                        ..
                    } => DocxPackage::from_isolated_model(source, model, images)
                        .map(|package| (package, fallback))
                        .map_err(|error| error.to_string()),
                    _ => Err("Recovery worker returned the wrong document kind".into()),
                }
            })
        };
        match restored {
            Ok((package, fallback)) => {
                // Startup choices are modal; no unsaved active document may be
                // silently replaced. Other candidates remain on disk, unlocked
                // for another independent window or the next launch.
                if self.is_dirty() {
                    return false;
                }
                self.opened_path = Some(PathBuf::from(&session.origin));
                self.text = None;
                self.text_input_id = None;
                self.text_focus_pending = false;
                self.pdf_print_open = false;
                self.saved_docx_model = Some(package.model.clone());
                self.recovery_snapshot_model = Some(package.model.clone());
                self.recovery_snapshot_text = None;
                self.docx = Some(package);
                self.pdf = None;
                self.spreadsheet = None;
                self.legacy_doc = None;
                self.docx_textures.clear();
                self.legacy_doc_textures.clear();
                self.doc_image_anchors.clear();
                self.doc_image_widths.clear();
                self.undo_stack.clear();
                self.workbook_undo.clear();
                self.workbook_edit_before = None;
                self.workbook_redo.clear();
                self.redo_stack.clear();
                self.docx_selection = None;
                self.docx_editor_generation = self.docx_editor_generation.wrapping_add(1);
                self.docx_focus_pending = true;
                self.docx_view_clip_size = None;
                self.replace_open = false;
                self.replacement_input_id = None;
                self.current_match = 0;
                self.search_results = search::Results::default();
                self.search_dirty = true;
                self.search_scroll_requested = !self.search_query.trim().is_empty();
                self.recovery_session = Some(self.recovery_candidates.remove(0));
                self.recovery_candidates.clear();
                self.recovered_document = true;
                self.recovery_discard_confirmation = false;
                self.recovery_notice = if fallback {
                    tr!("Восстановлена ПРЕДЫДУЩАЯ корректная резервная копия (новая повреждена). Требуется «Сохранить как»; оригинал не изменён", "Recovered PREVIOUS valid recovery copy (newest was damaged). Save As required; original unchanged")
                } else {
                    tr!("Восстановлен несохранённый DOCX. Требуется «Сохранить как»; оригинал не изменён", "Recovered unsaved DOCX. Save As required; original unchanged")
                }.into();
                self.status = self.recovery_notice.clone();
                true
            }
            Err(error) => {
                self.recovery_notice = tfm!(
                    "Восстановление не удалось; файлы сохранены: {error}",
                    "Recovery failed; files kept: {error}"
                );
                false
            }
        }
    }

    fn discard_first_recovery(&mut self) -> bool {
        let Some(session) = self.recovery_candidates.first() else {
            return false;
        };
        if let Err(error) = session.discard() {
            self.recovery_notice = tfm!(
                "Не удалось удалить восстановление: {error}",
                "Recovery discard failed: {error}"
            );
            return false;
        }
        self.recovery_candidates.remove(0);
        if let Some(root) = self.recovery_root.as_deref() {
            let _ = liteoffice::recovery::prune_empty_sessions(root);
        }
        self.recovery_discard_confirmation = false;
        self.recovery_notice = tr!(
            "Выбранное восстановление удалено по вашему решению; оригинал не изменён",
            "Selected recovery discarded by your explicit choice; original unchanged"
        )
        .into();
        true
    }

    fn sync_workbook_recovery(&mut self, force: bool) {
        let Some(book) = self.spreadsheet.as_ref() else {
            return;
        };
        if book.editor.is_none() {
            return;
        }
        let sheets = book.sheets.clone();
        let formats = book.formats.clone();
        if !self.is_dirty() && self.recovery_session.is_none() {
            return;
        }
        if self.recovery_snapshot_workbook.as_ref().is_some_and(
            |(snapshot_sheets, snapshot_formats)| {
                *snapshot_sheets == sheets && *snapshot_formats == formats
            },
        ) {
            if recovery_notice_pending(&self.recovery_notice)
                || recovery_notice_failed(&self.recovery_notice)
            {
                self.recovery_notice = tr!(
                    "Резервная копия соответствует текущим правкам; оригинал не изменён",
                    "Recovery copy matches current edits; original unchanged"
                )
                .into();
            }
            return;
        }
        if !force
            && self
                .recovery_last_attempt
                .is_some_and(|last| last.elapsed() < std::time::Duration::from_secs(2))
        {
            if !recovery_notice_failed(&self.recovery_notice) {
                self.recovery_notice = tr!(
                    "Ожидание восстановления: правки книги ещё не записаны",
                    "Recovery pending: workbook edits not checkpointed yet"
                )
                .into();
            }
            return;
        }
        let Some(origin) = self.opened_path.clone() else {
            self.recovery_notice = tr!(
                "Восстановление книги недоступно: у документа нет пути",
                "Workbook recovery unavailable: the document has no path"
            )
            .into();
            return;
        };
        self.recovery_last_attempt = Some(std::time::Instant::now());
        let result = (|| {
            if self.recovery_session.is_none() {
                self.recovery_session = Some(liteoffice::recovery::Session::create_workbook(
                    self.recovery_root.as_ref().unwrap(),
                    &origin,
                )?);
            }
            self.recovery_session
                .as_mut()
                .unwrap()
                .checkpoint_workbook(&sheets, &formats)
        })();
        match result {
            Ok(()) => {
                self.recovery_snapshot_workbook = Some((sheets, formats));
                self.recovery_notice = tr!(
                    "Резервная копия книги создана; оригинал не изменён",
                    "Workbook recovery copy created; original unchanged"
                )
                .into();
            }
            Err(error) => {
                self.recovery_notice = tfm!(
                    "ОШИБКА записи восстановления книги; правки только в памяти, предыдущая точка сохранена: {error}",
                    "Workbook recovery write FAILED; edits are only in memory, earlier checkpoint kept: {error}"
                )
            }
        }
    }

    fn restore_first_workbook_recovery(&mut self) -> bool {
        if self.is_dirty() {
            return false;
        }
        let session = &self.recovery_candidates[0];
        let origin = PathBuf::from(&session.origin);
        let restored = if parser_isolation_disabled() {
            session
                .restore_workbook()
                .map_err(|error| error.to_string())
        } else {
            let Some(root) = self.recovery_root.as_deref() else {
                self.recovery_notice = tr!(
                    "Восстановление книги недоступно: каталог recovery не инициализирован",
                    "Workbook recovery unavailable: recovery root is not initialized"
                )
                .into();
                return false;
            };
            restore_recovery_isolated(root, session.directory()).and_then(|(payload, fallback)| {
                match payload {
                    RecoveryPayload::Workbook {
                        sheets, formats, ..
                    } => Ok((
                        sheets,
                        formats
                            .into_iter()
                            .collect::<std::collections::BTreeMap<_, _>>(),
                        fallback,
                    )),
                    _ => Err("Recovery worker returned the wrong document kind".into()),
                }
            })
        };
        let (sheets, formats, fallback) = match restored {
            Ok(value) => value,
            Err(error) => {
                self.recovery_notice = tfm!(
                    "Восстановление книги не удалось; файлы сохранены: {error}",
                    "Workbook recovery failed; files kept: {error}"
                );
                return false;
            }
        };
        let mut book = SpreadsheetDocument::from_sheets(sheets.clone());
        book.formats = formats;
        book.selected_sheet = 0;
        book.selected_cell = None;
        book.preview_anchor = None;
        book.input_id = None;
        book.focus_pending = false;
        book.editor = Some(liteoffice::workbook_edit::WorkbookEditor::new(
            origin.clone(),
            &sheets,
        ));
        self.opened_path = origin.is_absolute().then_some(origin);
        self.spreadsheet = Some(book);
        self.text = None;
        self.docx = None;
        self.pdf = None;
        self.legacy_doc = None;
        self.saved_docx_model = None;
        self.recovery_snapshot_model = None;
        self.recovery_snapshot_text = None;
        self.recovery_snapshot_workbook =
            Some((sheets, self.spreadsheet.as_ref().unwrap().formats.clone()));
        self.docx_textures.clear();
        self.legacy_doc_textures.clear();
        self.doc_image_anchors.clear();
        self.doc_image_widths.clear();
        self.undo_stack.clear();
        self.workbook_undo.clear();
        self.workbook_edit_before = None;
        self.workbook_redo.clear();
        self.text_undo.clear();
        self.text_redo.clear();
        self.redo_stack.clear();
        self.docx_selection = None;
        self.docx_editor_generation = self.docx_editor_generation.wrapping_add(1);
        self.docx_focus_pending = false;
        self.docx_view_clip_size = None;
        self.text_focus_pending = false;
        self.text_input_id = None;
        self.search_results = search::Results::default();
        self.search_dirty = true;
        self.current_match = 0;
        self.search_focus_requested = false;
        self.replace_open = false;
        self.replacement_input_id = None;
        self.pdf_print_open = false;
        self.pending_action = None;
        self.conflict_destination = None;
        self.close_approved = false;
        self.recovery_session = Some(self.recovery_candidates.remove(0));
        self.recovery_candidates.clear();
        self.recovery_last_attempt = None;
        self.recovered_document = true;
        self.recovery_discard_confirmation = false;
        self.recovery_notice = if fallback {
            tr!(
                "Восстановлена ПРЕДЫДУЩАЯ корректная резервная копия книги (новая повреждена). Требуется «Сохранить как XLSX»; оригинал не изменён",
                "Recovered PREVIOUS valid workbook checkpoint (newest damaged). Save As XLSX required; original unchanged"
            )
        } else {
            tr!(
                "Восстановлена несохранённая книга. Требуется «Сохранить как XLSX»; оригинал не изменён",
                "Recovered unsaved workbook. Save As XLSX required; original unchanged"
            )
        }
        .into();
        self.status = self.recovery_notice.clone();
        true
    }

    fn sync_text_recovery(&mut self, force: bool) {
        let Some(document) = self.text.as_ref() else {
            return;
        };
        if !self.is_dirty() && self.recovery_session.is_none() {
            return;
        }
        if self
            .recovery_snapshot_text
            .as_ref()
            .is_some_and(|(kind, text)| *kind == document.kind && *text == document.text)
        {
            if recovery_notice_pending(&self.recovery_notice)
                || recovery_notice_failed(&self.recovery_notice)
            {
                self.recovery_notice = tr!(
                    "Резервная копия соответствует текущим правкам; оригинал не изменён",
                    "Recovery copy matches current edits; original unchanged"
                )
                .into();
            }
            return;
        }
        if !force
            && self
                .recovery_last_attempt
                .is_some_and(|last| last.elapsed() < std::time::Duration::from_secs(2))
        {
            if !recovery_notice_failed(&self.recovery_notice) {
                self.recovery_notice = tr!(
                    "Ожидание восстановления: последний текст ещё не записан",
                    "Recovery pending: latest text not checkpointed yet"
                )
                .into();
            }
            return;
        }
        self.recovery_last_attempt = Some(std::time::Instant::now());
        let result = (|| {
            if self.recovery_session.is_none() {
                self.recovery_session = Some(liteoffice::recovery::Session::create_text(
                    self.recovery_root.as_ref().unwrap(),
                    document.path(),
                )?);
            }
            self.recovery_session
                .as_mut()
                .unwrap()
                .checkpoint_text(document)
        })();
        match result {
            Ok(())=>{self.recovery_snapshot_text=Some((document.kind,document.text.clone()));self.recovery_notice=tr!("Резервная копия создана; оригинал не изменён", "Recovery copy created; original unchanged").into();}
            Err(error)=>self.recovery_notice=tfm!("ОШИБКА записи восстановления; текст остаётся в окне, предыдущая точка сохранена: {error}", "Recovery write FAILED; latest text remains in this window, previous checkpoint kept: {error}"),
        }
    }

    fn restore_first_text_recovery(&mut self) -> bool {
        if self.is_dirty() {
            return false;
        }
        let session = &self.recovery_candidates[0];
        let origin = PathBuf::from(&session.origin);
        let recovered_text = if parser_isolation_disabled() {
            session.restore_text().map_err(|error| error.to_string())
        } else {
            let Some(root) = self.recovery_root.as_deref() else {
                self.recovery_notice = tr!(
                    "Восстановление текста недоступно: каталог recovery не инициализирован",
                    "Text recovery unavailable: recovery root is not initialized"
                )
                .into();
                return false;
            };
            restore_recovery_isolated(root, session.directory()).and_then(|(payload, fallback)| {
                match payload {
                    RecoveryPayload::Text { kind, text, .. } => Ok((
                        liteoffice::text_document::TextDocument::recovered_copy(
                            kind,
                            text,
                            Some(origin.clone()),
                        ),
                        fallback,
                    )),
                    _ => Err("Recovery worker returned the wrong document kind".into()),
                }
            })
        };
        let (document, fallback) = match recovered_text {
            Ok(value) => value,
            Err(error) => {
                self.recovery_notice = tfm!(
                    "Восстановление текста не удалось; файлы сохранены: {error}",
                    "Text recovery failed; files kept: {error}"
                );
                return false;
            }
        };
        self.opened_path = origin.is_absolute().then_some(origin);
        self.recovery_snapshot_text = Some((document.kind, document.text.clone()));
        self.text = Some(document);
        self.docx = None;
        self.pdf = None;
        self.spreadsheet = None;
        self.legacy_doc = None;
        self.saved_docx_model = None;
        self.recovery_snapshot_model = None;
        self.docx_textures.clear();
        self.legacy_doc_textures.clear();
        self.doc_image_anchors.clear();
        self.doc_image_widths.clear();
        self.undo_stack.clear();
        self.workbook_undo.clear();
        self.workbook_edit_before = None;
        self.workbook_redo.clear();
        self.text_undo.clear();
        self.text_redo.clear();
        self.redo_stack.clear();
        self.docx_selection = None;
        self.docx_editor_generation = self.docx_editor_generation.wrapping_add(1);
        self.docx_focus_pending = false;
        self.docx_view_clip_size = None;
        self.text_focus_pending = true;
        self.text_input_id = None;
        self.search_results = search::Results::default();
        self.search_dirty = true;
        self.current_match = 0;
        self.search_focus_requested = false;
        self.replace_open = false;
        self.replacement_input_id = None;
        self.pdf_print_open = false;
        self.pending_action = None;
        self.conflict_destination = None;
        self.close_approved = false;
        self.recovery_session = Some(self.recovery_candidates.remove(0));
        self.recovery_candidates.clear();
        self.recovery_last_attempt = None;
        self.recovered_document = true;
        self.recovery_discard_confirmation = false;
        self.recovery_notice=if fallback {tr!("Восстановлена ПРЕДЫДУЩАЯ корректная текстовая резервная копия (новая повреждена). Требуется «Сохранить как»; оригинал не изменён", "Recovered PREVIOUS valid text recovery copy (newest damaged). Save As copy required; original unchanged")}
            else {tr!("Восстановлен несохранённый текст. Требуется «Сохранить как»; оригинал не изменён", "Recovered unsaved text. Save As copy required; original unchanged")}.into();
        self.status = self.recovery_notice.clone();
        true
    }

    fn open_new_blank_window(&mut self) {
        match spawn_blank_text_window() {
            Ok(()) => {
                self.status = tr!(
                    "Открыто новое независимое окно NotOffice",
                    "Opened a new independent NotOffice window"
                )
                .into()
            }
            Err(error) => {
                self.status = tfm!(
                    "Не удалось открыть новое окно: {error}",
                    "New window failed: {error}"
                )
            }
        }
    }

    fn open_path_in_new_window(&mut self, path: PathBuf) {
        match spawn_liteoffice_window(Some(&path)) {
            Ok(()) => {
                self.status = tfm!(
                    "Файл {} открыт в новом независимом окне",
                    "Opened {} in a new independent window",
                    path.display()
                )
            }
            Err(error) => {
                self.status = tfm!(
                    "Не удалось открыть в новом окне: {error}",
                    "Open in new window failed: {error}"
                )
            }
        }
    }

    fn open_document_in_new_window(&mut self) {
        let path = rfd::FileDialog::new()
            .add_filter(
                tr!("Документ", "Document"),
                &[
                    "docx", "doc", "xlsx", "xls", "xlsb", "ods", "csv", "tsv", "pdf", "txt", "md",
                    "rtf",
                ],
            )
            .pick_file();
        match path {
            Some(path) => match spawn_liteoffice_window(Some(&path)) {
                Ok(()) => {
                    self.status = tfm!(
                        "Файл {} открыт в новом независимом окне",
                        "Opened {} in a new independent window",
                        path.display()
                    )
                }
                Err(error) => {
                    self.status = tfm!(
                        "Не удалось открыть в новом окне: {error}",
                        "Open in new window failed: {error}"
                    )
                }
            },
            None => {
                self.status = tr!(
                    "Открытие в новом окне отменено: файл не выбран",
                    "Open in new window cancelled: no file was selected"
                )
                .into()
            }
        }
    }

    fn window_title(&self) -> String {
        let document_name = self
            .opened_path
            .as_deref()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                if self.text.is_some() {
                    "Untitled.txt".into()
                } else {
                    tr!("Новый документ", "New document").into()
                }
            });
        let dirty = if self.is_dirty() { "* " } else { "" };
        format!(
            "{dirty}{document_name} — NotOffice v{}",
            env!("CARGO_PKG_VERSION")
        )
    }

    fn toolbar_text_field_is_focused(&self, ctx: &egui::Context) -> bool {
        let focused = ctx.memory(|memory| memory.focused());
        focused.is_some_and(|id| {
            self.search_input_id == Some(id)
                || self.replacement_input_id == Some(id)
                || self.font_input_id == Some(id)
        })
    }

    fn apply_ctrl_wheel_document_zoom(&mut self, ctx: &egui::Context) {
        let pointer_over_document = ctx.input(|input| {
            input
                .pointer
                .hover_pos()
                .zip(self.document_view_rect)
                .is_some_and(|(pointer, rect)| rect.contains(pointer))
        });
        let (ctrl_held, zoom_factor) =
            ctx.input(|input| (input.modifiers.command, input.zoom_delta()));
        let text_input_or_dialog_active = ctx.wants_keyboard_input() || self.decision_pending();
        let Some(next_zoom) = ctrl_wheel_document_zoom(
            self.zoom,
            ctrl_held,
            self.has_document() && pointer_over_document,
            text_input_or_dialog_active,
            zoom_factor,
        ) else {
            return;
        };

        if (next_zoom - self.zoom).abs() >= f32::EPSILON {
            self.zoom = next_zoom;
            self.status = tfm!(
                "Масштаб: {}%",
                "Document zoom: {}%",
                (self.zoom * 100.0).round() as u32
            );
        }
    }

    fn open_document(&mut self) {
        let path = rfd::FileDialog::new()
            .add_filter(
                tr!("Документ", "Document"),
                &[
                    "docx", "doc", "xlsx", "xls", "xlsb", "ods", "csv", "tsv", "pdf", "txt", "md",
                    "rtf",
                ],
            )
            .pick_file();
        match path {
            Some(path) => self.request_open_path(path),
            None => {
                self.open_diagnostics.clear();
                self.record_open_stage(
                    tr!(
                        "Открытие отменено: файл не выбран",
                        "Open cancelled: no file was selected"
                    )
                    .into(),
                );
            }
        };
    }

    fn has_document(&self) -> bool {
        self.text.is_some()
            || self.docx.is_some()
            || self.spreadsheet.is_some()
            || self.legacy_doc.is_some()
            || self.pdf.is_some()
    }

    fn is_dirty(&self) -> bool {
        self.text.as_ref().is_some_and(|d| d.is_dirty())
            || self.recovered_document
            || self
                .spreadsheet
                .as_ref()
                .is_some_and(SpreadsheetDocument::is_dirty)
            || self
                .docx
                .as_ref()
                .is_some_and(DocxPackage::requires_save_as)
            || self
                .docx
                .as_ref()
                .zip(self.saved_docx_model.as_ref())
                .is_some_and(|(package, saved)| package.model != *saved)
    }

    fn remember_recent(&mut self, path: PathBuf) {
        liteoffice::recent::remember_path(&mut self.recent_paths, path);
        if let Some(store_path) = recent_store_path() {
            let _ = liteoffice::recent::save_paths(&store_path, &self.recent_paths);
        }
    }

    fn record_open_stage(&mut self, message: String) {
        const OPEN_DIAGNOSTIC_LIMIT: usize = 8;
        self.status = message.clone();
        self.open_diagnostics.push(message);
        if self.open_diagnostics.len() > OPEN_DIAGNOSTIC_LIMIT {
            let excess = self.open_diagnostics.len() - OPEN_DIAGNOSTIC_LIMIT;
            self.open_diagnostics.drain(..excess);
        }
    }

    fn open_failed(&mut self, stage: &str, error: impl std::fmt::Display) {
        self.record_open_stage(tfm!(
            "Не удалось открыть на этапе «{stage}»: {error}",
            "Open failed during {stage}: {error}"
        ));
    }

    fn text_fallback_allowed(path: &Path) -> bool {
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        !matches!(
            extension.as_str(),
            "docm"
                | "dotm"
                | "xlsm"
                | "xlam"
                | "xltm"
                | "js"
                | "mjs"
                | "cjs"
                | "vbs"
                | "vbe"
                | "wsf"
                | "wsh"
                | "ps1"
                | "psm1"
                | "bat"
                | "cmd"
                | "exe"
                | "dll"
                | "scr"
                | "msi"
                | "com"
                | "lnk"
                | "reg"
                | "hta"
                | "html"
                | "htm"
        )
    }

    fn open_failed_or_text(&mut self, path: &Path, stage: &str, error: impl std::fmt::Display) {
        if Self::text_fallback_allowed(path) {
            match open_text_fallback_isolated(path) {
                Ok(document) => {
                    self.text = Some(document);
                    self.opened_path = Some(path.to_path_buf());
                    self.docx = None;
                    self.pdf = None;
                    self.spreadsheet = None;
                    self.legacy_doc = None;
                    self.docx_textures.clear();
                    self.legacy_doc_textures.clear();
                    self.saved_docx_model = None;
                    self.text_fallback_open = true;
                    self.finish_open(
                        path,
                        tr!(
                            "открыто как текст: расширение/формат не совпали с содержимым",
                            "opened as text: extension/format does not match content"
                        ),
                    );
                    return;
                }
                Err(fallback_error) => {
                    self.open_failed(
                        stage,
                        format!("{error}; text fallback failed: {fallback_error}"),
                    );
                    return;
                }
            }
        }
        self.open_failed(stage, error);
    }

    fn finish_open(&mut self, path: &Path, description: &str) {
        self.docx_size_edit = None;
        self.docx_typing = None;
        self.text_typing = None;
        if !self.text_fallback_open
            && !matches!(
                file_ops::document_kind(path),
                Ok(DocumentKind::Txt | DocumentKind::Markdown | DocumentKind::Rtf)
            )
        {
            self.text = None;
        }
        self.text_fallback_open = false;
        self.text_focus_pending = self.text.is_some();
        self.text_input_id = None;
        self.pdf_print_open = false;
        self.pdf_print_settings = liteoffice::pdf_print::PdfPrintSettings {
            first: 1,
            last: self.pdf.as_ref().map(|v| v.page_count()).unwrap_or(1),
            percent: None,
        };
        if file_ops::document_kind(path) != Ok(DocumentKind::Pdf) {
            self.pdf = None;
        }
        // Reached only after a successful replacement-open (including explicit
        // Don't save / Reload). Failed opens leave the previous recovery intact.
        if !self.clear_current_recovery() {
            // Keep the old files for later discovery, but never checkpoint a
            // different document into that old document's session.
            self.recovery_session = None;
            self.recovery_snapshot_model = None;
            self.recovery_snapshot_text = None;
            self.recovery_snapshot_workbook = None;
            self.recovery_last_attempt = None;
        }
        self.recovered_document = false;
        // These fields only belong to the currently displayed document.  They
        // are reset after, never before, a new package has loaded successfully.
        self.docx_selection = None;
        self.docx_editor_generation = self.docx_editor_generation.wrapping_add(1);
        self.docx_focus_pending = self.docx.is_some();
        self.docx_view_clip_size = None;
        self.replace_open = false;
        self.replacement_input_id = None;
        self.current_match = 0;
        self.search_results = search::Results::default();
        self.search_dirty = true;
        self.search_scroll_requested = !self.search_query.trim().is_empty();
        self.undo_stack.clear();
        self.workbook_undo.clear();
        self.workbook_edit_before = None;
        self.workbook_redo.clear();
        self.text_undo.clear();
        self.text_redo.clear();
        self.redo_stack.clear();
        self.pending_action = None;
        self.conflict_destination = None;
        self.close_approved = false;
        self.remember_recent(path.to_path_buf());
        self.record_open_stage(tfm!(
            "Открыто: {description} — {}",
            "Opened: {description} — {}",
            path.display()
        ));
    }

    fn request_open_path(&mut self, path: PathBuf) {
        if self.decision_pending() {
            return;
        }
        self.open_diagnostics.clear();
        self.record_open_stage(tfm!(
            "Открытие: выбран файл {}",
            "Open: file selected: {}",
            path.display()
        ));
        if self.is_dirty() {
            self.pending_action = Some(PendingAction::Open(path));
            self.record_open_stage(
                tr!("Открытие: обнаружены несохранённые правки DOCX; ждём выбора перед загрузкой нового файла", "Open: unsaved DOCX edits detected; waiting for your choice before loading the new file")
                    .into(),
            );
        } else {
            self.record_open_stage(
                tr!(
                    "Открытие: несохранённых правок DOCX нет; проверяем тип документа",
                    "Open: no unsaved DOCX edits; checking document type"
                )
                .into(),
            );
            self.open_path(path);
        }
    }

    fn decision_pending(&self) -> bool {
        self.pdf_print_open
            || self.pending_action.is_some()
            || self.conflict_destination.is_some()
            || !self.recovery_candidates.is_empty()
    }

    fn request_close(&mut self) -> bool {
        if self.close_approved || !self.is_dirty() {
            if self.text.is_some() {
                let _ = self.clear_current_recovery();
            }
            return true;
        }
        self.pending_action = Some(PendingAction::Close);
        self.status = tr!(
            "Несохранённые правки: сохраните, откажитесь или отмените закрытие",
            "Unsaved document edits: save, discard, or cancel closing"
        )
        .into();
        false
    }

    fn cancel_pending_action(&mut self) {
        self.pending_action = None;
        self.conflict_destination = None;
        self.close_approved = false;
        self.status = tr!(
            "Отменено: документ и несохранённые правки сохранены",
            "Cancelled: document and unsaved edits were kept"
        )
        .into();
    }

    fn resume_pending_action(&mut self, ctx: &egui::Context) {
        match self.pending_action.take() {
            Some(PendingAction::Open(path)) => self.open_path(path),
            Some(PendingAction::Close) => {
                if !self.clear_current_recovery() {
                    self.pending_action = Some(PendingAction::Close);
                    return;
                }
                self.close_approved = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            None => {}
        }
    }

    fn open_path(&mut self, path: PathBuf) {
        let kind = match file_ops::document_kind(&path) {
            Ok(kind) => kind,
            Err(error) => {
                self.open_failed_or_text(
                    &path,
                    tr!("проверка типа документа", "document-type check"),
                    error,
                );
                return;
            }
        };
        match kind {
            DocumentKind::Txt | DocumentKind::Markdown | DocumentKind::Rtf => {
                match open_text_isolated(&path) {
                    Ok(document) => {
                        self.text = Some(document);
                        self.opened_path = Some(path.clone());
                        self.docx = None;
                        self.pdf = None;
                        self.spreadsheet = None;
                        self.legacy_doc = None;
                        self.docx_textures.clear();
                        self.legacy_doc_textures.clear();
                        self.saved_docx_model = None;
                        self.finish_open(
                            &path,
                            tr!(
                                "текст загружен; Markdown — исходник, RTF — только текст",
                                "text loaded; Markdown is literal source, RTF is text-only"
                            ),
                        );
                    }
                    Err(error) => self.open_failed_or_text(
                        &path,
                        tr!("загрузка текста", "text loading"),
                        error,
                    ),
                }
            }
            DocumentKind::Pdf => match pdf_view::PdfView::open(&path) {
                Ok(view) => {
                    self.pdf = Some(view);
                    self.opened_path = Some(path.clone());
                    self.docx = None;
                    self.spreadsheet = None;
                    self.legacy_doc = None;
                    self.docx_textures.clear();
                    self.legacy_doc_textures.clear();
                    self.saved_docx_model = None;
                    self.finish_open(
                        &path,
                        tr!(
                            "PDF загружен только для чтения; действия документа не выполняются",
                            "PDF loaded read-only; document actions are not executed"
                        ),
                    );
                }
                Err(error) => {
                    self.open_failed_or_text(&path, tr!("загрузка PDF", "PDF loading"), error)
                }
            },
            DocumentKind::Docx => {
                self.record_open_stage(
                    tr!(
                        "Открытие: загрузка пакета DOCX",
                        "Open: loading DOCX package"
                    )
                    .into(),
                );
                match open_docx_isolated(&path) {
                    Ok(package) => {
                        self.record_open_stage(
                            tr!(
                                "Открытие: DOCX загружен; заменяем активную модель",
                                "Open: DOCX loaded; replacing active model"
                            )
                            .into(),
                        );
                        self.opened_path = Some(path.clone());
                        self.docx = Some(package);
                        self.docx_textures.clear();
                        self.spreadsheet = None;
                        self.legacy_doc = None;
                        self.legacy_doc_textures.clear();
                        self.doc_image_anchors.clear();
                        self.doc_image_widths.clear();
                        self.saved_docx_model =
                            self.docx.as_ref().map(|package| package.model.clone());
                        self.finish_open(&path, tr!("DOCX загружен", "DOCX loaded"));
                    }
                    Err(error) => {
                        self.open_failed_or_text(&path, tr!("загрузка DOCX", "DOCX loading"), error)
                    }
                }
            }
            DocumentKind::Xlsx => {
                self.record_open_stage(
                    tr!(
                        "Открытие: загрузка пакета XLSX",
                        "Open: loading XLSX package"
                    )
                    .into(),
                );
                match open_xlsx_isolated(&path) {
                    Ok(package) => {
                        self.record_open_stage(
                            tr!(
                                "Открытие: XLSX загружен; заменяем активную модель",
                                "Open: XLSX loaded; replacing active model"
                            )
                            .into(),
                        );
                        self.opened_path = Some(path.clone());
                        let mut book = SpreadsheetDocument::from_sheets(package.sheets);
                        book.formats = package.formats;
                        book.formulas = package.formulas;
                        self.spreadsheet = Some(book);
                        self.docx = None;
                        self.legacy_doc = None;
                        self.legacy_doc_textures.clear();
                        self.doc_image_anchors.clear();
                        self.doc_image_widths.clear();
                        self.saved_docx_model = None;
                        self.finish_open(
                            &path,
                            tr!(
                                "XLSX: загружен просмотр первого листа",
                                "XLSX first-worksheet preview loaded"
                            ),
                        );
                    }
                    Err(error) => {
                        self.open_failed_or_text(&path, tr!("загрузка XLSX", "XLSX loading"), error)
                    }
                }
            }
            DocumentKind::Xls | DocumentKind::Xlsb | DocumentKind::Ods => {
                self.record_open_stage(
                    tr!("Открытие: загрузка таблицы", "Open: loading spreadsheet").into(),
                );
                match open_xls_isolated(&path) {
                    Ok(package) => {
                        self.record_open_stage(
                            tr!(
                                "Открытие: таблица загружена; заменяем активную модель",
                                "Open: spreadsheet loaded; replacing active model"
                            )
                            .into(),
                        );
                        self.opened_path = Some(path.clone());
                        self.spreadsheet = Some(SpreadsheetDocument::from_sheets(package.sheets));
                        self.docx = None;
                        self.legacy_doc = None;
                        self.legacy_doc_textures.clear();
                        self.doc_image_anchors.clear();
                        self.doc_image_widths.clear();
                        self.saved_docx_model = None;
                        self.finish_open(
                            &path,
                            tr!(
                                "Таблица: загружен просмотр первого листа",
                                "Spreadsheet first-worksheet preview loaded"
                            ),
                        );
                    }
                    Err(error) => self.open_failed_or_text(
                        &path,
                        tr!("загрузка таблицы", "spreadsheet loading"),
                        error,
                    ),
                }
            }
            DocumentKind::Csv => match open_csv_isolated(&path) {
                Ok(model) => {
                    self.opened_path = Some(path.clone());
                    self.spreadsheet = Some(SpreadsheetDocument::from_sheets(vec![model]));
                    self.docx = None;
                    self.legacy_doc = None;
                    self.legacy_doc_textures.clear();
                    self.doc_image_anchors.clear();
                    self.doc_image_widths.clear();
                    self.saved_docx_model = None;
                    self.finish_open(
                        &path,
                        tr!(
                            "CSV/TSV: загружен просмотр таблицы",
                            "CSV/TSV table preview loaded"
                        ),
                    );
                }
                Err(error) => self.open_failed_or_text(
                    &path,
                    tr!("загрузка CSV/TSV", "CSV/TSV loading"),
                    error,
                ),
            },
            DocumentKind::Doc => {
                self.record_open_stage(
                    tr!(
                        "Открытие: загрузка старого пакета DOC",
                        "Open: loading legacy DOC package"
                    )
                    .into(),
                );
                match open_doc_isolated(&path) {
                    Ok(package) => {
                        let paragraph_count = package.paragraphs.len();
                        self.record_open_stage(tfm!(
                        "Открытие: DOC загружен ({paragraph_count} восстановленных абзацев); заменяем активную модель", "Open: DOC loaded ({paragraph_count} recovered text paragraphs); replacing active model"
                    ));
                        self.opened_path = Some(path.clone());
                        let image_count = package.images.len();
                        self.legacy_doc_textures.clear();
                        self.doc_image_anchors = vec![None; image_count];
                        self.doc_image_widths = vec![85.0; image_count];
                        match legacy_sidecar::load(&path, paragraph_count, image_count) {
                            Ok(Some((anchors, widths))) => {
                                self.doc_image_anchors = anchors;
                                self.doc_image_widths = widths;
                                self.record_open_stage(
                                    tr!("Открытие: сохранённая разметка изображений DOC восстановлена", "Open: saved DOC image layout restored").into(),
                                );
                            }
                            Ok(None) => {}
                            Err(reason) => self.record_open_stage(tfm!(
                                "Предупреждение: сохранённая разметка изображений DOC не загружена: {reason}", "Open warning: saved DOC image layout was not loaded: {reason}"
                            )),
                        }
                        self.legacy_doc = Some(package);
                        self.docx = None;
                        self.spreadsheet = None;
                        self.saved_docx_model = None;
                        self.finish_open(&path, tr!("старый DOC загружен", "legacy DOC loaded"));
                    }
                    Err(error) => self.open_failed_or_text(
                        &path,
                        tr!("загрузка старого DOC", "legacy DOC loading"),
                        error,
                    ),
                }
            }
        }
    }

    fn plain_text(&self) -> Option<String> {
        if let Some(document) = &self.text {
            return Some(document.text.clone());
        }
        if let Some(package) = &self.docx {
            return Some(
                package
                    .model
                    .paragraphs
                    .iter()
                    .map(|paragraph| {
                        paragraph
                            .fragments
                            .iter()
                            .map(|fragment| fragment.text.as_str())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        if let Some(sheet) = self
            .spreadsheet
            .as_ref()
            .and_then(SpreadsheetDocument::selected_sheet)
        {
            return Some(
                sheet
                    .cells
                    .iter()
                    .map(|cell| {
                        format!(
                            "{}{}\t{}",
                            spreadsheet_column_name(cell.column),
                            cell.row + 1,
                            cell.value
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        self.legacy_doc
            .as_ref()
            .map(|package| package.paragraphs.join("\n"))
    }

    fn record_docx_edit(&mut self, before: DocumentModel) {
        let Some(package) = self.docx.as_ref() else {
            return;
        };
        if package.model == before {
            return;
        }
        self.search_dirty = true;
        self.redo_stack.clear();
        let typed = typed_letter(&before, &package.model);
        self.docx_structure_changed();
        let continues = typed.is_some() && typed == self.docx_typing;
        self.docx_typing = typed.map(|position| DocPosition {
            offset: position.offset + 1,
            ..position
        });
        if !continues {
            push_bounded(&mut self.undo_stack, before);
        }
    }

    /// Images and the selection refer to paragraphs by number.
    fn docx_structure_changed(&mut self) {
        if let Some(package) = self.docx.as_mut() {
            package.sync_images();
            let model = &package.model;
            self.docx_selection = self
                .docx_selection
                .map(|selection| selection.clamped(model));
        }
    }

    /// Paragraphs touched by the selection become list items, or stop being
    /// list items when all of them already are.
    fn toggle_docx_list(&mut self, numbered: bool) {
        let (Some(package), Some(selection)) = (self.docx.as_mut(), self.docx_selection) else {
            return;
        };
        let before = package.model.clone();
        let (start, end) = selection.range();
        let last = end.paragraph.min(package.model.paragraphs.len() - 1);
        let start = DocPosition {
            paragraph: start.paragraph.min(last),
            ..start
        };
        let paragraphs = &mut package.model.paragraphs[start.paragraph..=last];
        let several = paragraphs.len() > 1;
        let texts: Vec<Option<String>> = paragraphs
            .iter()
            .map(|paragraph| {
                let text = paragraph.text();
                let skip = paragraph.fragments.is_empty() || (several && text.trim().is_empty());
                (!skip).then_some(text)
            })
            .collect();
        let mut shifts = Vec::new();
        let is_wanted = |text: &String| {
            list_prefix(text)
                .is_some_and(|(prefix, is_number)| !prefix.is_empty() && is_number == numbered)
        };
        let remove = texts.iter().flatten().all(is_wanted);
        let mut number = 0;
        for (index, (paragraph, text)) in paragraphs.iter_mut().zip(texts).enumerate() {
            let Some(text) = text else { continue };
            let body = &text[list_prefix(&text).map_or(0, |(prefix, _)| prefix.len())..];
            number += 1;
            let new = if remove {
                body.to_owned()
            } else if numbered {
                format!("{number}. {body}")
            } else {
                format!("• {body}")
            };
            shifts.push((
                start.paragraph + index,
                text.chars().count(),
                new.chars().count(),
            ));
            paragraph.set_text(&new);
        }
        // The caret and the selection stay on the same letters.
        if let Some(selection) = self.docx_selection.as_mut() {
            for position in [&mut selection.anchor, &mut selection.head] {
                let shift = shifts.iter().find(|shift| shift.0 == position.paragraph);
                if let Some((_, old, new)) = shift {
                    position.offset = (position.offset + new).saturating_sub(*old);
                }
            }
        }
        self.record_docx_edit(before);
        self.docx_typing = None;
        self.status = tr!(
            "Список DOCX изменён; Enter продолжает список; доступна отмена",
            "DOCX list changed; Enter continues it; Undo available"
        )
        .into();
    }

    /// Format the selection, or the word at the caret. `continues` joins the
    /// change to the previous undo step.
    fn format_docx_selection(&mut self, change: FormatChange, continues: bool) {
        if let Some(selection) = self.docx_selection {
            self.format_docx_range(selection, change, continues);
        }
    }

    fn format_docx_range(
        &mut self,
        selection: DocxSelection,
        change: FormatChange,
        continues: bool,
    ) {
        let Some(package) = self.docx.as_mut() else {
            return;
        };
        let Some((start, end)) = selection.target(&package.model) else {
            return;
        };
        let before = package.model.clone();
        if !package.model.format_range(start, end, change) {
            return;
        }
        self.docx_typing = None;
        self.redo_stack.clear();
        if !continues {
            push_bounded(&mut self.undo_stack, before);
        }
        self.status = tr!(
            "Форматирование DOCX изменено; доступна отмена",
            "DOCX formatting changed; Undo available"
        )
        .into();
    }

    fn workbook_snapshot(&self) -> Option<WorkbookSnapshot> {
        self.spreadsheet.as_ref().map(|book| WorkbookSnapshot {
            sheets: book.sheets.clone(),
            formats: book.formats.clone(),
            formulas: book.formulas.clone(),
            highlights: book.highlights.clone(),
        })
    }

    fn flush_workbook_edit(&mut self) {
        if let Some(before) = self.workbook_edit_before.take() {
            self.record_workbook_edit(Some(before));
        }
    }

    fn record_workbook_edit(&mut self, before: Option<WorkbookSnapshot>) {
        let Some(before) = before else {
            return;
        };
        // Typing in a cell that has not been closed yet is an earlier step.
        if let Some(typing) = self.workbook_edit_before.take() {
            if typing != before {
                push_bounded(&mut self.workbook_undo, typing);
                self.workbook_redo.clear();
            }
        }
        let Some(after) = self.workbook_snapshot() else {
            return;
        };
        if before == after {
            return;
        }
        push_bounded(&mut self.workbook_undo, before);
        self.workbook_redo.clear();
    }

    fn apply_workbook_snapshot(&mut self, snapshot: WorkbookSnapshot) {
        let Some(book) = self.spreadsheet.as_mut() else {
            return;
        };
        book.sheets = snapshot.sheets;
        book.formats = snapshot.formats.clone();
        book.formulas = snapshot.formulas.clone();
        book.highlights = snapshot.highlights.clone();
        if let Some(editor) = book.editor.as_mut() {
            editor.formats = snapshot.formats;
            editor.formulas = snapshot.formulas;
        }
        if book.selected_cell.is_some_and(|(row, column)| {
            book.selected_sheet()
                .is_none_or(|sheet| row >= sheet.row_count || column >= sheet.column_count)
        }) {
            book.selected_cell = None;
        }
        book.refresh_active_inputs();
        self.search_dirty = true;
    }

    fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty() || !self.workbook_undo.is_empty() || !self.text_undo.is_empty()
    }

    fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty() || !self.workbook_redo.is_empty() || !self.text_redo.is_empty()
    }

    fn undo(&mut self) {
        self.flush_workbook_edit();
        self.docx_typing = None;
        self.text_typing = None;
        if self.docx.is_some() {
            let Some(previous) = self.undo_stack.pop() else {
                return;
            };
            if let Some(package) = self.docx.as_mut() {
                self.redo_stack.push(package.model.clone());
                package.model = previous;
                self.docx_structure_changed();
                self.docx_refocus = self.docx_selection.is_some_and(|s| !s.spans);
                self.search_dirty = true;
                self.status = tr!("Последняя правка DOCX отменена", "Undid last DOCX edit").into();
            }
        } else if self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| book.editor.is_some())
        {
            self.undo_workbook();
        } else if self.text.is_some() {
            self.undo_text();
        }
    }

    fn undo_workbook(&mut self) {
        let Some(previous) = self.workbook_undo.pop() else {
            return;
        };
        if let Some(current) = self.workbook_snapshot() {
            self.workbook_redo.push(current);
        }
        self.apply_workbook_snapshot(previous);
        self.status = tr!(
            "Последняя правка таблицы отменена",
            "Undid last workbook edit"
        )
        .into();
    }

    fn redo(&mut self) {
        self.flush_workbook_edit();
        self.docx_typing = None;
        self.text_typing = None;
        if self.docx.is_some() {
            let Some(next) = self.redo_stack.pop() else {
                return;
            };
            if let Some(package) = self.docx.as_mut() {
                self.undo_stack.push(package.model.clone());
                package.model = next;
                self.docx_structure_changed();
                self.docx_refocus = self.docx_selection.is_some_and(|s| !s.spans);
                self.search_dirty = true;
                self.status = tr!("Правка DOCX повторена", "Redid DOCX edit").into();
            }
        } else if self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| book.editor.is_some())
        {
            self.redo_workbook();
        } else if self.text.is_some() {
            self.redo_text();
        }
    }

    fn redo_workbook(&mut self) {
        let Some(next) = self.workbook_redo.pop() else {
            return;
        };
        if let Some(current) = self.workbook_snapshot() {
            self.workbook_undo.push(current);
        }
        self.apply_workbook_snapshot(next);
        self.status = tr!("Правка таблицы повторена", "Redid workbook edit").into();
    }

    fn record_text_edit(&mut self, before: Option<String>) {
        if self.suppress_text_history {
            self.suppress_text_history = false;
            return;
        }
        let (Some(before), Some(document)) = (before, self.text.as_ref()) else {
            return;
        };
        if before == document.text {
            return;
        }
        let typed = typed_character(&before, &document.text);
        let continues = typed.is_some() && typed == self.text_typing;
        self.text_typing = typed.map(|position| position + 1);
        if !continues {
            push_bounded(&mut self.text_undo, before);
        }
        self.text_redo.clear();
    }

    fn undo_text(&mut self) {
        let Some(previous) = self.text_undo.pop() else {
            return;
        };
        self.suppress_text_history = true;
        if let Some(document) = self.text.as_mut() {
            self.text_redo.push(document.text.clone());
            document.text = previous;
        }
        self.search_dirty = true;
        self.status = tr!("Последняя правка текста отменена", "Undid last text edit").into();
    }

    fn redo_text(&mut self) {
        let Some(next) = self.text_redo.pop() else {
            return;
        };
        self.suppress_text_history = true;
        if let Some(document) = self.text.as_mut() {
            self.text_undo.push(document.text.clone());
            document.text = next;
        }
        self.search_dirty = true;
        self.status = tr!("Правка текста повторена", "Redid text edit").into();
    }

    fn csv_text(&self) -> Option<String> {
        let sheet = self
            .spreadsheet
            .as_ref()
            .and_then(SpreadsheetDocument::selected_sheet)?;
        const MAX_EXPORT_COLUMNS: usize = 256;
        const MAX_EXPORT_ROWS: usize = 10_000;
        let column_count = sheet.column_count.min(MAX_EXPORT_COLUMNS);
        let row_count = sheet.row_count.min(MAX_EXPORT_ROWS);
        let mut lines = Vec::with_capacity(row_count);
        for row in 0..row_count {
            let values = (0..column_count)
                .map(|column| {
                    let value = sheet.cell_value(row, column);
                    if value.contains([',', '"', '\n', '\r']) {
                        format!("\"{}\"", value.replace('"', "\"\""))
                    } else {
                        value.to_owned()
                    }
                })
                .collect::<Vec<_>>();
            lines.push(values.join(","));
        }
        Some(lines.join("\n"))
    }

    #[cfg(windows)]
    fn export_pdf(&mut self) {
        if self.print_receiver.is_some() {
            self.status = tr!(
                "Дождитесь завершения текущей печати",
                "Wait for the current print job to finish"
            )
            .into();
            return;
        }
        let settings = self.print_settings.sanitized();
        let blocks = if let Some(package) = &self.docx {
            docx_print_blocks(&package.model, &package.images, settings)
        } else if let Some(book) = &self.spreadsheet {
            spreadsheet_print_blocks(book, settings)
        } else {
            self.status = tr!(
                "Экспорт PDF доступен для DOCX и таблиц",
                "PDF export is available for DOCX and workbooks"
            )
            .into();
            return;
        };
        if blocks.is_empty() {
            self.status = tr!("Нечего экспортировать в PDF", "Nothing to export to PDF").into();
            return;
        }
        let suggested = self
            .opened_path
            .as_ref()
            .and_then(|path| path.file_stem())
            .map(|stem| format!("{}.pdf", stem.to_string_lossy()))
            .unwrap_or_else(|| "NotOffice.pdf".into());
        let Some(path) = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .set_file_name(suggested)
            .save_file()
        else {
            return;
        };
        if !path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
        {
            self.status = tr!(
                "Выберите файл с расширением .pdf",
                "Choose a .pdf destination"
            )
            .into();
            return;
        }
        let manifest = match print::spool_manifest(&blocks, settings) {
            Ok(manifest) => manifest,
            Err(error) => {
                self.status = tfm!(
                    "Не удалось подготовить PDF: {error}",
                    "PDF preparation failed: {error}"
                );
                return;
            }
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        self.print_receiver = Some(receiver);
        self.status = tr!(
            "Экспорт PDF: печать во временный файл…",
            "Exporting PDF: printing to a file…"
        )
        .into();
        std::thread::spawn(move || {
            let result = print::run_windows_print_helper(&manifest, Some(&path));
            let message = match result {
                Ok(print::PrintOutcome::Printed) => {
                    tfm!("PDF сохранён: {}", "PDF saved: {}", path.display())
                }
                Ok(print::PrintOutcome::Cancelled) => {
                    tr!("Экспорт PDF отменён", "PDF export cancelled").to_string()
                }
                Err(error) => {
                    tfm!(
                        "Не удалось создать PDF: {error}",
                        "PDF export failed: {error}"
                    )
                }
            };
            let _ = sender.send(message);
        });
    }

    #[cfg(not(windows))]
    fn export_pdf(&mut self) {
        self.status = tr!(
            "Экспорт PDF доступен только в Windows-сборке",
            "PDF export is available in the Windows build only"
        )
        .into();
    }

    fn export_html(&mut self) {
        let title = self
            .opened_path
            .as_ref()
            .and_then(|path| path.file_stem())
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "NotOffice".into());
        let html = if let Some(package) = &self.docx {
            liteoffice::html_export::document(&title, &package.model)
        } else if let Some(book) = &self.spreadsheet {
            let Some(sheet) = book.sheets.get(book.selected_sheet) else {
                self.status = tr!(
                    "В книге нет листа для экспорта",
                    "The workbook has no sheet to export"
                )
                .into();
                return;
            };
            liteoffice::html_export::spreadsheet(&sheet.sheet_name, sheet)
        } else {
            self.status = tr!(
                "Экспорт HTML доступен для DOCX и таблиц",
                "HTML export is available for DOCX and workbooks"
            )
            .into();
            return;
        };
        let suggested = format!("{title}.html");
        let Some(path) = rfd::FileDialog::new()
            .add_filter("HTML", &["html", "htm"])
            .set_file_name(suggested)
            .save_file()
        else {
            return;
        };
        if !path.extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
        }) {
            self.status = tr!("Выберите файл .html", "Choose an .html destination").into();
            return;
        }
        match std::fs::write(&path, html.as_bytes()) {
            Ok(()) => {
                self.status = tfm!("HTML сохранён: {}", "HTML saved: {}", path.display());
            }
            Err(error) => {
                self.status = tfm!(
                    "Не удалось сохранить HTML: {error}",
                    "HTML export failed: {error}"
                );
            }
        }
    }

    fn export_csv(&mut self) {
        let Some(text) = self.csv_text() else {
            return;
        };
        let suggested = self
            .opened_path
            .as_ref()
            .and_then(|path| path.file_stem())
            .and_then(|stem| stem.to_str())
            .map(|stem| format!("{stem}.csv"))
            .unwrap_or_else(|| "worksheet.csv".into());
        let Some(path) = rfd::FileDialog::new()
            .set_file_name(suggested)
            .add_filter("CSV", &["csv"])
            .save_file()
        else {
            return;
        };
        match std::fs::write(&path, text) {
            Ok(()) => self.status = tfm!("Экспортировано: {}", "Exported {}", path.display()),
            Err(error) => {
                self.status = tfm!(
                    "Не удалось экспортировать CSV: {error}",
                    "CSV export failed: {error}"
                )
            }
        }
    }

    fn print_document(&mut self) {
        if self.pdf.is_some() {
            if self.print_receiver.is_none() {
                self.pdf_print_open = true;
            }
            return;
        }
        if self.print_receiver.is_some() {
            self.status = tr!(
                "Диалог печати уже открыт",
                "A print dialog is already active"
            )
            .into();
            return;
        }
        let mut blocks = Vec::<print::PrintBlock>::new();
        if let Some(doc) = &self.legacy_doc {
            let rasters = doc
                .images
                .iter()
                .map(|asset| {
                    match image::ImageReader::new(std::io::Cursor::new(&asset.bytes))
                        .with_guessed_format()
                        .ok()
                        .and_then(|reader| reader.into_dimensions().ok())
                    {
                        Some((w, h)) => legacy_layout::RasterInfo {
                            width_px: w,
                            height_px: h,
                            dpi_x: 96.0,
                        },
                        None => legacy_layout::RasterInfo {
                            width_px: 0,
                            height_px: 0,
                            dpi_x: 96.0,
                        },
                    }
                })
                .collect::<Vec<_>>();
            let pages = legacy_layout::paginate(
                &doc.paragraphs,
                &self.doc_image_anchors,
                &self.doc_image_widths,
                &rasters,
                self.print_settings,
            );
            for (page_index, page) in pages.iter().enumerate() {
                if page_index > 0 {
                    blocks.push(print::PrintBlock::PageBreak);
                }
                if page.is_empty() {
                    blocks.push(print::PrintBlock::Text(String::new()));
                    continue;
                }
                for item in page {
                    match item {
                        legacy_layout::Item::Paragraph(i) => {
                            blocks.push(print::PrintBlock::Text(doc.paragraphs[*i].clone()))
                        }
                        legacy_layout::Item::Image(i) => {
                            if let Some(asset) = doc.images.get(*i) {
                                blocks.push(print::PrintBlock::Image {
                                    bytes: asset.bytes.clone(),
                                    width_percent: *self.doc_image_widths.get(*i).unwrap_or(&85.0),
                                });
                            }
                        }
                        legacy_layout::Item::UnplacedHeading => {
                            blocks.push(print::PrintBlock::Text(
                                tr!("Восстановленные изображения (без позиций, не оригинальная разметка Word)", "Recovered images (unplaced, not original Word layout)").into(),
                            ))
                        }
                    }
                }
            }
        } else if let Some(package) = &self.docx {
            blocks = docx_print_blocks(&package.model, &package.images, self.print_settings);
        } else if let Some(book) = &self.spreadsheet {
            blocks = spreadsheet_print_blocks(book, self.print_settings);
        } else if let Some(text) = self.plain_text() {
            if text.is_empty() {
                blocks.push(print::PrintBlock::Text(String::new()));
            } else {
                blocks.extend(
                    text.lines()
                        .map(|line| print::PrintBlock::Text(line.into())),
                );
            }
        }
        if blocks.is_empty() {
            self.status = tr!("Нечего печатать", "Nothing to print").into();
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        self.print_receiver = Some(receiver);
        self.status =
            tr!("Открываем предпросмотр печати — приблизительная разметка; оригинальная разметка Word не воспроизводится", "Opening print preview — approximate layout; original Word layout is not reproduced")
                .into();
        let page_settings = self.print_settings.sanitized();
        std::thread::spawn(move || {
            let result = print::print_blocks(blocks, page_settings);
            let report = match result {
                Ok(print::PrintOutcome::Printed) => tr!(
                    "Задание отправлено на выбранный принтер",
                    "Print job sent to the selected printer"
                )
                .to_owned(),
                Ok(print::PrintOutcome::Cancelled) => tr!(
                    "Печать отменена пользователем",
                    "Printing cancelled by the user"
                )
                .to_owned(),
                Err(error) => tfm!("Не удалось напечатать: {error}", "Print failed: {error}"),
            };
            let _ = sender.send(report);
        });
    }

    fn clear_recent_files(&mut self) {
        if self.recent_paths.is_empty() {
            return;
        }
        let answer = rfd::MessageDialog::new()
            .set_title(tr!(
                "Очистить список недавних файлов?",
                "Clear recent files?"
            ))
            .set_description(tr!(
                "Список будет очищен. Сами документы на диске не удаляются.",
                "The list will be cleared. Documents on disk will not be deleted."
            ))
            .set_buttons(rfd::MessageButtons::YesNo)
            .show();
        if answer != rfd::MessageDialogResult::Yes {
            return;
        }
        self.recent_paths.clear();
        let result = recent_store_path()
            .map(|path| liteoffice::recent::save_paths(&path, &self.recent_paths))
            .unwrap_or(Ok(()));
        self.status = match result {
            Ok(()) => tr!("Список недавних файлов очищен", "Recent files cleared").into(),
            Err(error) => tfm!(
                "Список очищен в памяти, но не сохранён: {error}",
                "Recent list cleared in memory, but not saved: {error}"
            ),
        };
    }

    fn delete_recovery_folders(&mut self) {
        let root = self
            .recovery_root
            .clone()
            .unwrap_or_else(|| liteoffice::app_paths::data_dir().join("NotOffice-recovery"));
        let answer = rfd::MessageDialog::new()
            .set_title(tr!(
                "Удалить папки восстановления?",
                "Delete recovery folders?"
            ))
            .set_description(tr!(
                "Будут удалены все закрытые папки восстановления, включая несохранённые копии. Открытые документы и их несохранённые правки не изменятся. Активные окна не затрагиваются. Продолжить?",
                "All closed recovery folders will be deleted, including unsaved copies. Open documents and their unsaved edits will not change. Active windows are not affected. Continue?"
            ))
            .set_buttons(rfd::MessageButtons::YesNo)
            .show();
        if answer != rfd::MessageDialogResult::Yes {
            return;
        }
        // Release this window's claimed sessions so its own folders can be
        // removed by the explicit cleanup too.
        self.recovery_session = None;
        self.recovery_candidates.clear();
        self.recovery_snapshot_model = None;
        self.recovery_snapshot_text = None;
        self.recovery_snapshot_workbook = None;
        self.recovery_last_attempt = None;
        match liteoffice::recovery::clear_closed_sessions(&root) {
            Ok(report) => {
                self.status = tfm!(
                    "Папки восстановления удалены: {}; активных окон пропущено: {}{}",
                    "Recovery folders deleted: {}; live windows skipped: {}{}",
                    report.removed,
                    report.skipped_live,
                    if report.failed.is_empty() {
                        String::new()
                    } else {
                        format!("; {}", report.failed.join("; "))
                    }
                );
            }
            Err(error) => {
                self.status = tfm!(
                    "Не удалось удалить папки восстановления: {error}",
                    "Could not delete recovery folders: {error}"
                );
            }
        }
    }

    fn open_recovery_folder(&mut self) {
        let root = self
            .recovery_root
            .clone()
            .unwrap_or_else(|| liteoffice::app_paths::data_dir().join("NotOffice-recovery"));
        if let Err(error) = std::fs::create_dir_all(&root) {
            self.status = tfm!(
                "Не удалось открыть папку восстановления: {error}",
                "Could not open the recovery folder: {error}"
            );
            return;
        }
        #[cfg(windows)]
        let result = std::process::Command::new("explorer").arg(&root).spawn();
        #[cfg(target_os = "macos")]
        let result = std::process::Command::new("open").arg(&root).spawn();
        #[cfg(all(not(windows), not(target_os = "macos")))]
        let result = std::process::Command::new("xdg-open").arg(&root).spawn();
        self.status = match result {
            Ok(_) => tfm!(
                "Открыта папка восстановления: {}",
                "Opened recovery folder: {}",
                root.display()
            ),
            Err(error) => tfm!(
                "Не удалось открыть папку восстановления: {error}",
                "Could not open the recovery folder: {error}"
            ),
        };
    }

    fn paste_range_text(
        &mut self,
        text: &str,
    ) -> Result<(usize, usize), liteoffice::range_paste::RangePasteError> {
        if !self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| book.editor.is_some())
        {
            return Err(liteoffice::range_paste::RangePasteError::ReadOnly);
        }
        let before = self.workbook_snapshot();
        let result = self
            .spreadsheet
            .as_mut()
            .expect("spreadsheet checked above")
            .paste_grid(text);
        if result.is_ok() {
            self.record_workbook_edit(before);
            self.search_dirty = true;
        }
        result
    }

    fn paste_range_from_clipboard(&mut self) {
        if !self
            .spreadsheet
            .as_ref()
            .is_some_and(|book| book.editor.is_some())
        {
            self.status = tr!(
                "Диапазон можно вставить только в редактируемую XLSX-копию",
                "A range can be pasted only into an editable XLSX copy"
            )
            .into();
            return;
        }
        let text = match clipboard::read_text() {
            Ok(text) => text,
            Err(error) => {
                self.status = tfm!("Буфер обмена: {error}", "Clipboard: {error}");
                return;
            }
        };
        match self.paste_range_text(&text) {
            Ok((rows, columns)) => {
                self.status = tfm!(
                    "Вставлен диапазон {} × {} (только значения; формулы не выполняются)",
                    "Pasted {} × {} range (values only; formulas are not executed)",
                    rows,
                    columns
                );
            }
            Err(error) => {
                self.status = tfm!(
                    "Диапазон не вставлен: {error}",
                    "Range was not pasted: {error}"
                );
            }
        }
    }

    fn set_theme(&mut self, theme: Theme) {
        if self.theme == theme {
            return;
        }
        let before = (
            self.print_settings,
            self.zoom,
            self.theme,
            self.decimal_separator,
        );
        self.theme = theme;
        if let Err(error) = save_preferences(
            before,
            self.print_settings,
            self.zoom,
            self.theme,
            self.decimal_separator,
        ) {
            self.status = tfm!(
                "Тема применена, но настройка не сохранена: {error}",
                "Theme applied, but the preference was not saved: {error}"
            );
        }
    }

    fn set_decimal_separator(&mut self, separator: DecimalSeparator) {
        if self.decimal_separator == separator {
            return;
        }
        let before = (
            self.print_settings,
            self.zoom,
            self.theme,
            self.decimal_separator,
        );
        self.decimal_separator = separator;
        if let Err(error) = save_preferences(
            before,
            self.print_settings,
            self.zoom,
            self.theme,
            self.decimal_separator,
        ) {
            self.status = tfm!(
                "Разделитель не сохранён: {error}",
                "Decimal separator was not saved: {error}"
            );
        } else if separator == DecimalSeparator::Dot {
            self.status = tr!("Разделитель чисел: точка", "Decimal separator: dot").into();
        } else {
            self.status = tr!("Разделитель чисел: запятая", "Decimal separator: comma").into();
        }
    }

    fn export_text(&mut self) {
        let Some(text) = self.plain_text() else {
            return;
        };
        let suggested = self
            .opened_path
            .as_ref()
            .and_then(|path| path.file_stem())
            .and_then(|stem| stem.to_str())
            .map(|stem| format!("{stem}.txt"))
            .unwrap_or_else(|| "document.txt".into());
        let Some(path) = rfd::FileDialog::new()
            .set_file_name(suggested)
            .add_filter(tr!("Обычный текст", "Plain text"), &["txt"])
            .save_file()
        else {
            return;
        };
        match std::fs::write(&path, text) {
            Ok(()) => self.status = tfm!("Экспортировано: {}", "Exported {}", path.display()),
            Err(error) => {
                self.status = tfm!(
                    "Не удалось экспортировать текст: {error}",
                    "Text export failed: {error}"
                )
            }
        }
    }

    fn create_clean_copy(&mut self) {
        let Some(source) = self.opened_path.clone() else {
            self.status = tr!("Сначала откройте документ", "Open a document first").into();
            return;
        };
        let docx_source = self.docx.is_some();
        let legacy_source = self.legacy_doc.is_some();
        let workbook_source = self.spreadsheet.is_some();
        if !docx_source && !legacy_source && !workbook_source {
            self.status = tr!(
                "Копия без активного содержимого доступна для DOC/DOCX и XLS/XLSX",
                "Clean copy is available for DOC/DOCX and XLS/XLSX"
            )
            .into();
            return;
        }
        let extension = if workbook_source { "xlsx" } else { "docx" };
        let stem = source
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("document");
        let warning = tr!(
            "Будет создана отдельная копия. Переносятся только текст, таблицы, значения ячеек и растровые изображения. Формулы, макросы, VBA, ActiveX/OLE, вложения, внешние подключения, поля и часть оформления будут потеряны. Кеш значений формул может быть устаревшим. Это не антивирус и не гарантия отсутствия всех угроз. Оригинал не изменится.",
            "A separate copy will be created. Only text, tables, cell values and raster images are transferred. Formulas, macros, VBA, ActiveX/OLE, attachments, external connections, fields and some formatting will be lost. Cached formula values may be stale. This is not an antivirus and does not guarantee the absence of every threat. The original will not change."
        );
        let answer = rfd::MessageDialog::new()
            .set_title(tr!(
                "Создать копию без активного содержимого?",
                "Create a passive-only copy?"
            ))
            .set_description(warning)
            .set_buttons(rfd::MessageButtons::YesNo)
            .show();
        if answer != rfd::MessageDialogResult::Yes {
            self.status = tr!("Создание копии отменено", "Clean copy cancelled").into();
            return;
        }
        let mut dialog = rfd::FileDialog::new()
            .set_file_name(format!("{stem}-clean.{extension}"))
            .add_filter(
                if workbook_source {
                    tr!("Книга Excel", "Excel workbook")
                } else {
                    tr!("Документ Word", "Word document")
                },
                &[extension],
            );
        if let Some(parent) = source.parent() {
            dialog = dialog.set_directory(parent);
        }
        let Some(destination) = dialog.save_file() else {
            self.status = tr!("Создание копии отменено", "Clean copy cancelled").into();
            return;
        };
        if !parser_isolation_disabled() {
            let data = if workbook_source {
                self.spreadsheet
                    .as_ref()
                    .map(|book| CleanCopyData::Workbook {
                        sheets: book.sheets.clone(),
                        formats: book
                            .formats
                            .iter()
                            .map(|(key, value)| (*key, *value))
                            .collect(),
                    })
            } else if legacy_source {
                self.legacy_doc
                    .as_ref()
                    .map(|legacy| CleanCopyData::Legacy {
                        legacy: legacy.clone(),
                        anchors: self.doc_image_anchors.clone(),
                        widths: self.doc_image_widths.clone(),
                    })
            } else {
                self.docx.as_ref().map(|package| CleanCopyData::Docx {
                    model: package.model.clone(),
                    images: package.images.clone(),
                })
            };
            let Some(data) = data else {
                return;
            };
            let temporary = staging_path(&destination);
            match clean_copy_isolated(&source, &temporary, data) {
                Ok(()) => {
                    if let Err(error) =
                        liteoffice::docx::replace_destination(&temporary, &destination)
                    {
                        let _ = std::fs::remove_file(&temporary);
                        self.status = tfm!(
                            "Копия создана, но не установлена: {error}",
                            "Copy was created but could not be installed: {error}"
                        );
                        return;
                    }
                    self.status = tfm!(
                        "Копия без активного содержимого создана: {}",
                        "Passive-only copy created: {}",
                        destination.display()
                    );
                    self.recovery_notice.clear();
                }
                Err(error) => {
                    let _ = std::fs::remove_file(&temporary);
                    self.status = tfm!("Копия не создана: {error}", "Clean copy failed: {error}");
                }
            }
            return;
        }
        let result = if workbook_source {
            self.spreadsheet.as_ref().map_or_else(
                || {
                    Err(liteoffice::docx::DocxError::UnsafeSave(
                        "no workbook".into(),
                    ))
                },
                |book| {
                    clean_copy::clean_workbook(&source, &book.sheets, &book.formats, &destination)
                },
            )
        } else if legacy_source {
            let Some(legacy) = self.legacy_doc.as_ref() else {
                return;
            };
            match liteoffice::docx::DocxPackage::from_legacy(
                &source,
                legacy,
                &self.doc_image_anchors,
                &self.doc_image_widths,
            ) {
                Ok(package) => clean_copy::clean_docx(&source, &package, &destination),
                Err(error) => Err(error),
            }
        } else {
            let Some(package) = self.docx.as_ref() else {
                return;
            };
            clean_copy::clean_docx(&source, package, &destination)
        };
        match result {
            Ok(report) => {
                self.status = tfm!(
                    "Копия без активного содержимого создана: {}",
                    "Passive-only copy created: {}",
                    destination.display()
                );
                let _ = rfd::MessageDialog::new()
                    .set_title(tr!("Копия создана", "Copy created"))
                    .set_description(format!(
                        "{}\n\nОригинал не изменён.\n{}",
                        report.summary(),
                        tr!(
                            "Функция исключает перечисленные категории активного содержимого, но не является антивирусом и не гарантирует отсутствие любых возможных угроз.",
                            "This function excludes the listed categories of active content, but it is not an antivirus and does not guarantee the absence of every possible threat."
                        )
                    ))
                    .set_buttons(rfd::MessageButtons::Ok)
                    .show();
            }
            Err(error) => {
                self.status = tfm!("Копия не создана: {error}", "Clean copy failed: {error}")
            }
        }
    }

    fn save_legacy_layout(&mut self) {
        let (Some(path), Some(package)) = (&self.opened_path, &self.legacy_doc) else {
            return;
        };
        match legacy_sidecar::save(
            path,
            package.paragraphs.len(),
            package.images.len(),
            &self.doc_image_anchors,
            &self.doc_image_widths,
        ) {
            Ok(sidecar) => {
                self.status = tfm!(
                    "Разметка изображений сохранена: {} (оригинал DOC не изменён)",
                    "Image layout saved to {} (original DOC unchanged)",
                    sidecar.display()
                )
            }
            Err(reason) => {
                self.status = tfm!(
                    "Не удалось сохранить разметку изображений: {reason}",
                    "Saving image layout failed: {reason}"
                )
            }
        }
    }

    fn save_needs_explanation(&self) -> Option<(bool, String)> {
        if self.recovered_document {
            return Some((
                true,
                tr!(
                    "Восстановленный документ нельзя сохранить поверх исходного. Будет создана отдельная копия; оригинал не изменится.",
                    "A recovered document cannot overwrite its source. A separate copy will be created; the original stays unchanged."
                )
                .into(),
            ));
        }
        if let Some(document) = &self.text {
            if document.requires_save_as() {
                let reason = if document.path().is_none() {
                    tr!(
                        "Документ ещё не сохранён на диск. Сейчас будет предложено выбрать файл и формат.",
                        "This document has not been saved to disk yet. You will be asked to choose a file and format."
                    )
                } else {
                    tr!(
                        "Оригинальный RTF защищён от перезаписи. Будет создана отдельная копия; оригинал не изменится.",
                        "The original RTF is protected from overwriting. A separate copy will be created; the original stays unchanged."
                    )
                };
                let copy = document.path().is_some();
                return Some((copy, reason.into()));
            }
        }
        if let Some(book) = &self.spreadsheet {
            if book.editor.is_some()
                && book
                    .editor
                    .as_ref()
                    .and_then(|editor| editor.saved_path())
                    .is_none()
            {
                return Some((
                    false,
                    tr!(
                        "Книга ещё не сохранена в XLSX. Сейчас будет предложено выбрать файл; исходная книга не изменится.",
                        "This workbook has not been saved as XLSX yet. You will be asked to choose a file; the source workbook stays unchanged."
                    )
                    .into(),
                ));
            }
        }
        if self
            .docx
            .as_ref()
            .is_some_and(DocxPackage::requires_save_as)
        {
            return Some((
                true,
                tr!(
                    "Это преобразованная или восстановленная копия. Сохранить её поверх исходного файла нельзя; будет предложена отдельная копия DOCX. Оригинал не изменится.",
                    "This is a converted or recovered copy. It cannot overwrite the source; a separate DOCX copy will be offered. The original stays unchanged."
                )
                .into(),
            ));
        }
        None
    }

    fn request_save(&mut self) -> bool {
        if self.save_prompt_open || self.decision_pending() {
            return false;
        }
        if let Some((copy, reason)) = self.save_needs_explanation() {
            self.save_prompt_reason = reason;
            self.save_prompt_copy = copy;
            self.save_prompt_open = true;
            return false;
        }
        self.save_document()
    }

    fn request_legacy_edit(&mut self) {
        if self.legacy_doc.is_some() && !self.decision_pending() {
            self.legacy_edit_prompt = true;
        }
    }

    fn save_document(&mut self) -> bool {
        if let Some(document) = &self.text {
            if document.requires_save_as() || self.recovered_document {
                return self.save_document_as(self.recovered_document);
            }
            let path = document.path().unwrap().to_path_buf();
            return self.save_text_to(path);
        }
        if let Some(book) = self.spreadsheet.as_ref() {
            let path = book
                .editor
                .as_ref()
                .and_then(|e| e.saved_path())
                .map(Path::to_path_buf);
            return match path {
                Some(path) => {
                    let path = Self::with_default_extension(path, "xlsx");
                    self.save_workbook_to(path)
                }
                None => self.save_document_as(false),
            };
        }
        if self.recovered_document
            || self
                .docx
                .as_ref()
                .is_some_and(DocxPackage::requires_save_as)
        {
            return self.save_document_as(true);
        }
        let Some(path) = self
            .docx
            .as_ref()
            .map(|package| package.source_path().to_path_buf())
        else {
            return false;
        };
        self.save_document_to(path)
    }

    fn with_default_extension(path: PathBuf, extension: &str) -> PathBuf {
        if path.extension().is_none() {
            path.with_extension(extension)
        } else {
            path
        }
    }

    fn save_document_as(&mut self, copy: bool) -> bool {
        if let Some(document) = &self.text {
            let stem = self
                .opened_path
                .as_deref()
                .and_then(Path::file_stem)
                .unwrap_or_else(|| std::ffi::OsStr::new("document"))
                .to_string_lossy();
            let suffix = if copy
                || self.recovered_document
                || document.kind == liteoffice::text_document::TextKind::Rtf
            {
                "-copy"
            } else {
                ""
            };
            let suggested = format!("{stem}{suffix}.{}", document.kind.extension());
            let mut dialog = rfd::FileDialog::new().set_file_name(suggested).add_filter(
                tr!(
                    "Текст / Markdown / простой RTF",
                    "Text / Markdown / basic RTF"
                ),
                &["txt", "md", "rtf"],
            );
            if let Some(parent) = self.opened_path.as_deref().and_then(Path::parent) {
                dialog = dialog.set_directory(parent);
            }
            return match dialog.save_file() {
                Some(path) => {
                    let path = Self::with_default_extension(path, document.kind.extension());
                    self.save_text_to(path)
                }
                None => {
                    self.status = tr!(
                        "«Сохранить как» отменено: текст сохранён",
                        "Save As cancelled: text kept"
                    )
                    .into();
                    false
                }
            };
        }
        if self
            .spreadsheet
            .as_ref()
            .is_some_and(|b| b.editor.is_some())
        {
            let stem = self
                .opened_path
                .as_deref()
                .and_then(Path::file_stem)
                .unwrap_or_default()
                .to_string_lossy();
            let mut dialog = rfd::FileDialog::new()
                .set_file_name(format!("{stem}-copy.xlsx"))
                .add_filter(tr!("Книга Excel", "Excel workbook"), &["xlsx"]);
            if let Some(parent) = self.opened_path.as_deref().and_then(Path::parent) {
                dialog = dialog.set_directory(parent);
            }
            return match dialog.save_file() {
                Some(path) => self.save_workbook_to(path),
                None => {
                    self.status = tr!(
                        "«Сохранить как» отменено: правки книги сохранены",
                        "Save As cancelled: workbook edits kept"
                    )
                    .into();
                    false
                }
            };
        }
        if self.docx.is_none() {
            return false;
        }
        let suggested = self
            .opened_path
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or("edited.docx");
        let suggested = if copy
            || self.recovered_document
            || self
                .docx
                .as_ref()
                .is_some_and(DocxPackage::requires_save_as)
        {
            format!(
                "{}-copy.docx",
                Path::new(suggested)
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
            )
        } else {
            suggested.to_owned()
        };
        let mut dialog = rfd::FileDialog::new().set_file_name(suggested);
        if let Some(parent) = self.opened_path.as_deref().and_then(Path::parent) {
            dialog = dialog.set_directory(parent);
        }
        let Some(path) = dialog
            .add_filter(tr!("Документ Word", "Word document"), &["docx"])
            .save_file()
        else {
            self.status = tr!(
                "«Сохранить как» отменено: документ и несохранённые правки сохранены",
                "Save As cancelled: document and unsaved edits were kept"
            )
            .into();
            return false;
        };
        self.save_document_to(Self::with_default_extension(path, "docx"))
    }

    fn save_document_to(&mut self, path: PathBuf) -> bool {
        if self.text.is_some() {
            return self.save_text_to(path);
        }
        if self.spreadsheet.is_some() {
            return self.save_workbook_to(path);
        }
        if !path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("docx"))
        {
            self.status = tr!(
                "Сохранение отклонено: выберите путь .docx; правки сохранены",
                "Save rejected: choose a .docx destination; edits kept"
            )
            .into();
            return false;
        }
        if let Some(root) = &self.recovery_root {
            if path
                .parent()
                .and_then(|parent| parent.canonicalize().ok())
                .zip(root.canonicalize().ok())
                .is_some_and(|(parent, root)| parent.starts_with(root))
            {
                self.status = tr!("Сохранение отклонено: выберите место вне NotOffice-recovery; правки сохранены", "Save rejected: choose a document location outside NotOffice-recovery; edits kept").into();
                return false;
            }
        }
        let Some(package) = self.docx.as_ref() else {
            return false;
        };
        let source = package.source_path().to_path_buf();
        let replaced_existing_file = path.exists();
        let isolated = !parser_isolation_disabled()
            && source
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("docx"));
        let staging = isolated.then(|| staging_path(&path));
        if isolated {
            let replaces_source = package.destination_is_source(&path).unwrap_or(true);
            if replaces_source && package.source_changed().unwrap_or(true) {
                self.conflict_destination = Some(path);
                self.status = tr!(
                    "Документ изменён на диске: запись заблокирована; правки сохранены",
                    "Document changed on disk: overwrite blocked; edits kept"
                )
                .into();
                return false;
            }
        }
        let write_path = staging.as_deref().unwrap_or(&path);
        let result = if isolated {
            save_docx_isolated(package, write_path)
        } else {
            self.docx
                .as_mut()
                .unwrap()
                .save(&path)
                .map_err(|error| error.to_string())
        };
        match result {
            Ok(()) => {
                if let Some(temporary) = &staging {
                    let changed = self
                        .docx
                        .as_ref()
                        .and_then(|package| package.source_changed().ok())
                        .unwrap_or(true);
                    if changed {
                        let _ = std::fs::remove_file(temporary);
                        self.conflict_destination = Some(path);
                        self.status = tr!(
                            "Документ изменён на диске: запись заблокирована; правки сохранены",
                            "Document changed on disk: overwrite blocked; edits kept"
                        )
                        .into();
                        return false;
                    }
                    if let Err(error) = liteoffice::docx::replace_destination(temporary, &path) {
                        let _ = std::fs::remove_file(temporary);
                        self.status = tfm!(
                            "Не удалось установить сохранённый документ: {error}",
                            "Could not install the saved document: {error}"
                        );
                        return false;
                    }
                }
                if isolated {
                    match open_docx_isolated(&path) {
                        Ok(reloaded) => {
                            let package = self.docx.as_mut().expect("saved above");
                            if !package.adopt_saved(reloaded) {
                                self.status = tr!(
                                    "Файл сохранён, но его содержимое отличается от открытого документа; проверьте файл",
                                    "File was saved, but its content differs from the open document; check the file"
                                )
                                .into();
                                return false;
                            }
                        }
                        Err(error) => {
                            self.status = tfm!(
                                "Файл сохранён, но повторное открытие не удалось: {error}",
                                "File was saved, but reopening failed: {error}"
                            );
                            return true;
                        }
                    }
                }
                if !self.clear_current_recovery() {
                    self.recovery_session = None;
                    self.recovery_snapshot_model = None;
                    self.recovery_snapshot_workbook = None;
                    self.recovery_last_attempt = None;
                }
                self.recovered_document = false;
                self.opened_path = Some(path.clone());
                self.saved_docx_model = self.docx.as_ref().map(|package| package.model.clone());
                self.docx_textures.clear();
                self.conflict_destination = None;
                self.remember_recent(path.clone());
                self.status = if replaced_existing_file {
                    tfm!(
                        "Сохранено: {} (предыдущий файл сохранён как отдельная резервная копия)",
                        "Saved {} (previous destination retained as a separate backup)",
                        path.display()
                    )
                } else {
                    tfm!(
                        "Надёжно сохранено: {}",
                        "Saved safely to {}",
                        path.display()
                    )
                };
                true
            }
            Err(error)
                if error.contains("changed on disk") || error.contains("changed outside") =>
            {
                if let Some(temporary) = &staging {
                    let _ = std::fs::remove_file(temporary);
                }
                self.conflict_destination = Some(path.clone());
                self.status = tfm!("Конфликт сохранения: {} изменён на диске. Несохранённые правки сохранены; перезагрузите, сохраните копию или отмените.", "Save conflict: {} changed on disk. Your unsaved edits are kept; reload, save a copy, or cancel.", path.display());
                false
            }
            Err(error) => {
                if let Some(temporary) = &staging {
                    let _ = std::fs::remove_file(temporary);
                }
                self.status = tfm!(
                    "Не удалось сохранить {}; правки сохранены: {error}",
                    "Save failed for {}; unsaved edits were kept: {error}",
                    path.display()
                );
                false
            }
        }
    }

    fn edit_legacy_as_docx(&mut self) {
        if self.decision_pending() {
            return;
        }
        let (Some(path), Some(legacy)) = (self.opened_path.clone(), self.legacy_doc.as_ref())
        else {
            return;
        };
        let converted = if parser_isolation_disabled() {
            DocxPackage::from_legacy(
                &path,
                legacy,
                &self.doc_image_anchors,
                &self.doc_image_widths,
            )
            .map_err(|error| error.to_string())
        } else {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or_default();
            let temporary = std::env::temp_dir().join(format!(
                "notoffice-legacy-{}-{nonce}.docx",
                std::process::id()
            ));
            convert_legacy_isolated(
                &path,
                &temporary,
                legacy,
                &self.doc_image_anchors,
                &self.doc_image_widths,
            )
            .and_then(|()| open_docx_isolated(&temporary))
            .map_err(|error| error.to_string())
        };
        match converted {
            Ok(package) => {
                self.saved_docx_model = Some(package.model.clone());
                self.docx = Some(package);
                self.legacy_doc = None;
                self.docx_textures.clear();
                self.legacy_doc_textures.clear();
                self.finish_open(
                    &path,
                    tr!("DOC преобразован в редактируемое содержимое; требуется «Сохранить как DOCX»", "DOC converted to editable recovered content; Save As DOCX required"),
                );
            }
            Err(error) => {
                self.status = tfm!(
                    "Не удалось преобразовать DOC; исходный просмотр сохранён: {error}",
                    "DOC conversion failed; original preview kept: {error}"
                )
            }
        }
    }

    fn edit_workbook_copy(&mut self) {
        if self.decision_pending() {
            return;
        }
        let (Some(path), Some(book)) = (&self.opened_path, self.spreadsheet.as_mut()) else {
            return;
        };
        // A delimited file has only text: with a decimal comma its "1,5" is a
        // number too, and Excel must get it as one.
        let extension = path.extension().and_then(|extension| extension.to_str());
        let delimited = extension.is_some_and(|extension| {
            ["csv", "tsv", "tab"].contains(&extension.to_ascii_lowercase().as_str())
        });
        if delimited {
            book.read_decimal_numbers();
        }
        book.editor = Some(liteoffice::workbook_edit::WorkbookEditor::new(
            path.clone(),
            &book.sheets,
        ));
        book.editor.as_mut().unwrap().formats = book.formats.clone();
        book.editor
            .as_mut()
            .unwrap()
            .set_initial_formulas(book.formulas.clone());
        book.selected_cell = Some((0, 0));
        book.focus_pending = true;
        self.status = tr!("Копия со значениями: текст и поддерживаемое форматирование; требуется «Сохранить как XLSX»", "Editable values copy: literal text and supported font formatting; Save As XLSX required").into();
    }

    fn save_workbook_to(&mut self, path: PathBuf) -> bool {
        self.flush_workbook_edit();
        let Some(book) = self.spreadsheet.as_mut() else {
            return false;
        };
        let Some(editor) = book.editor.as_ref() else {
            return false;
        };
        let origin = editor.origin().to_path_buf();
        let saved_path = editor.saved_path().map(Path::to_path_buf);
        let sheets = book.sheets.clone();
        let formats = book.formats.clone();
        let formulas = book.formulas.clone();
        let isolated = !parser_isolation_disabled();
        let staging = isolated.then(|| staging_path(&path));
        if isolated {
            if editor.destination_is_origin(&path).unwrap_or(true) {
                self.status = tr!(
                    "Сохранение отклонено: исходная книга защищена; выберите другое имя",
                    "Save rejected: the original workbook is protected; choose another name"
                )
                .into();
                return false;
            }
            let replaces_saved = editor.destination_is_saved(&path).unwrap_or(true);
            if replaces_saved && editor.saved_changed().unwrap_or(true) {
                self.conflict_destination = Some(path);
                self.status = tr!(
                    "Книга изменена на диске: запись заблокирована; правки сохранены",
                    "Workbook changed on disk: overwrite blocked; edits kept"
                )
                .into();
                return false;
            }
        }
        let write_path = staging.as_deref().unwrap_or(&path);
        let result = if isolated {
            save_xlsx_isolated(
                &origin,
                saved_path.as_deref(),
                write_path,
                &sheets,
                &formats,
                &formulas,
            )
        } else {
            let Some(editor) = self
                .spreadsheet
                .as_mut()
                .and_then(|book| book.editor.as_mut())
            else {
                return false;
            };
            editor.formulas = formulas.clone();
            editor
                .save(&path, &sheets)
                .map_err(|error| error.to_string())
        };
        match result {
            Ok(()) => {
                if let Some(temporary) = &staging {
                    let changed = self
                        .spreadsheet
                        .as_ref()
                        .and_then(|book| book.editor.as_ref())
                        .and_then(|editor| editor.saved_changed().ok())
                        .unwrap_or(true);
                    if changed {
                        let _ = std::fs::remove_file(temporary);
                        self.conflict_destination = Some(path);
                        self.status = tr!(
                            "Книга изменена на диске: запись заблокирована; правки сохранены",
                            "Workbook changed on disk: overwrite blocked; edits kept"
                        )
                        .into();
                        return false;
                    }
                    if let Err(error) = liteoffice::docx::replace_destination(temporary, &path) {
                        let _ = std::fs::remove_file(temporary);
                        self.status = tfm!(
                            "Не удалось установить сохранённую книгу: {error}",
                            "Could not install the saved workbook: {error}"
                        );
                        return false;
                    }
                }
                if isolated {
                    match open_xlsx_isolated(&path) {
                        Ok(package) => {
                            if let Some(book) = self.spreadsheet.as_mut() {
                                book.sheets = package.sheets;
                                book.formats = package.formats;
                                book.formulas = package.formulas;
                                let mut editor = liteoffice::workbook_edit::WorkbookEditor::new(
                                    origin,
                                    &book.sheets,
                                );
                                editor.formats = book.formats.clone();
                                editor.formulas = book.formulas.clone();
                                if let Err(error) = editor.mark_saved(&path, &book.sheets) {
                                    self.status = tfm!(
                                        "Файл сохранён, но состояние редактора не восстановлено: {error}",
                                        "File was saved, but editor state could not be restored: {error}"
                                    );
                                }
                                book.editor = Some(editor);
                            }
                        }
                        Err(error) => {
                            self.status = tfm!(
                                "Файл сохранён, но повторное открытие не удалось: {error}",
                                "File was saved, but reopening failed: {error}"
                            );
                            return true;
                        }
                    }
                }
                if !self.clear_current_recovery() {
                    self.recovery_session = None;
                    self.recovery_snapshot_model = None;
                    self.recovery_snapshot_text = None;
                    self.recovery_snapshot_workbook = None;
                    self.recovery_last_attempt = None;
                }
                self.recovered_document = false;
                self.opened_path = Some(path.clone());
                self.conflict_destination = None;
                self.remember_recent(path.clone());
                self.status = tfm!(
                    "XLSX надёжно сохранён: {}; числа, логические значения и даты сохранены как типы",
                    "Saved XLSX safely to {}; numbers, booleans and dates kept as typed cells",
                    path.display()
                );
                true
            }
            Err(error)
                if error.contains("changed on disk")
                    || error.contains("changed outside")
                    || error.contains("SourceChanged") =>
            {
                if let Some(temporary) = &staging {
                    let _ = std::fs::remove_file(temporary);
                }
                self.conflict_destination = Some(path);
                self.status = tr!(
                    "Книга изменена на диске: запись заблокирована; правки сохранены",
                    "Workbook changed on disk: overwrite blocked; edits kept"
                )
                .into();
                false
            }
            Err(error) => {
                if let Some(temporary) = &staging {
                    let _ = std::fs::remove_file(temporary);
                }
                self.status = tfm!(
                    "Не удалось сохранить книгу; правки сохранены: {error}",
                    "Workbook save failed; edits kept: {error}"
                );
                false
            }
        }
    }

    fn save_text_to(&mut self, path: PathBuf) -> bool {
        if self.recovery_root.as_ref().is_some_and(|root| {
            path.parent()
                .and_then(|p| p.canonicalize().ok())
                .zip(root.canonicalize().ok())
                .is_some_and(|(parent, root)| parent.starts_with(root))
        }) {
            self.status = tr!(
                "Сохранение отклонено: выберите место вне NotOffice-recovery; текст сохранён",
                "Save rejected: choose a location outside NotOffice-recovery; text kept"
            )
            .into();
            return false;
        }
        let Some(document) = self.text.as_ref() else {
            return false;
        };
        let kind = document.kind;
        let text = document.text.clone();
        let source = document.path().map(Path::to_path_buf);
        let isolated = !parser_isolation_disabled();
        let staging = isolated.then(|| staging_path(&path));
        if isolated {
            if document.destination_is_protected(&path).unwrap_or(true) {
                self.status = tr!(
                    "Сохранение отклонено: исходный файл защищён; выберите другое имя",
                    "Save rejected: the original file is protected; choose another name"
                )
                .into();
                return false;
            }
            let replaces_source = document.destination_is_source(&path).unwrap_or(true);
            if replaces_source && document.source_changed().unwrap_or(true) {
                self.conflict_destination = Some(path);
                self.status = tr!(
                    "Текст изменён на диске: запись заблокирована; правки сохранены",
                    "Text changed on disk: overwrite blocked; edits kept"
                )
                .into();
                return false;
            }
        }
        let write_path = staging.as_deref().unwrap_or(&path);
        let result = if isolated {
            save_text_isolated(write_path, kind, &text, source.as_deref())
        } else {
            self.text
                .as_mut()
                .unwrap()
                .save(&path)
                .map_err(|error| error.to_string())
        };
        match result {
            Ok(()) => {
                if let Some(temporary) = &staging {
                    let changed = self
                        .text
                        .as_ref()
                        .and_then(|document| document.source_changed().ok())
                        .unwrap_or(true);
                    if changed {
                        let _ = std::fs::remove_file(temporary);
                        self.conflict_destination = Some(path);
                        self.status = tr!(
                            "Текст изменён на диске: запись заблокирована; правки сохранены",
                            "Text changed on disk: overwrite blocked; edits kept"
                        )
                        .into();
                        return false;
                    }
                    if let Err(error) = liteoffice::docx::replace_destination(temporary, &path) {
                        let _ = std::fs::remove_file(temporary);
                        self.status = tfm!(
                            "Не удалось установить сохранённый текст: {error}",
                            "Could not install the saved text: {error}"
                        );
                        return false;
                    }
                }
                if isolated {
                    match open_text_isolated(&path) {
                        Ok(document) => {
                            self.text = Some(document);
                        }
                        Err(error) => {
                            self.status = tfm!(
                                "Файл сохранён, но повторное открытие не удалось: {error}",
                                "File was saved, but reopening failed: {error}"
                            );
                            return true;
                        }
                    }
                }
                if !self.clear_current_recovery() {
                    self.recovery_session = None;
                    self.recovery_snapshot_model = None;
                    self.recovery_snapshot_text = None;
                    self.recovery_snapshot_workbook = None;
                    self.recovery_last_attempt = None;
                }
                self.recovered_document = false;
                self.opened_path = Some(path.clone());
                self.conflict_destination = None;
                self.remember_recent(path.clone());
                self.status = tfm!(
                    "Текст надёжно сохранён: {}",
                    "Saved text safely to {}",
                    path.display()
                );
                true
            }
            Err(error)
                if error.contains("changed on disk")
                    || error.contains("changed outside")
                    || error.contains("SourceChanged") =>
            {
                if let Some(temporary) = &staging {
                    let _ = std::fs::remove_file(temporary);
                }
                self.conflict_destination = Some(path);
                self.status = tr!(
                    "Текст изменён на диске: запись заблокирована; правки сохранены",
                    "Text changed on disk: overwrite blocked; edits kept"
                )
                .into();
                false
            }
            Err(error) => {
                if let Some(temporary) = &staging {
                    let _ = std::fs::remove_file(temporary);
                }
                self.status = tfm!(
                    "Не удалось сохранить текст; правки сохранены: {error}",
                    "Text save failed; edits kept: {error}"
                );
                false
            }
        }
    }

    fn start_pdf_print(&mut self) {
        let Some(view) = &self.pdf else {
            return;
        };
        if self.print_receiver.is_some() {
            return;
        }
        if let Err(error) = self.pdf_print_settings.validate(view.page_count()) {
            self.status = error;
            return;
        }
        let snapshot = view.snapshot();
        let settings = self.pdf_print_settings;
        let (sender, receiver) = std::sync::mpsc::channel();
        self.print_receiver = Some(receiver);
        self.pdf_print_open = false;
        self.status = tr!(
            "Подготовка растров страниц PDF; далее выбор системного принтера",
            "Preparing PDF page rasters; system printer selection will follow"
        )
        .into();
        std::thread::spawn(move || {
            let result = match liteoffice::pdf_print::print_pdf_isolated(snapshot, settings) {
                Ok(print::PrintOutcome::Printed) => {
                    tr!("Задание печати PDF отправлено", "PDF print job sent").into()
                }
                Ok(print::PrintOutcome::Cancelled) => {
                    tr!("Печать PDF отменена", "PDF printing cancelled").into()
                }
                Err(error) => tfm!(
                    "Не удалось напечатать PDF: {error}",
                    "PDF print failed: {error}"
                ),
            };
            let _ = sender.send(result);
        });
    }
}

impl eframe::App for NotOfficeApp {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.show(ctx);
    }
}

impl NotOfficeApp {
    // Also exercised by headless tests with the real toolbar and preview.
    fn show(&mut self, ctx: &egui::Context) {
        self.handle_spreadsheet_undo_shortcut(ctx);
        self.handle_search_shortcuts(ctx);
        self.prepare_docx_focus(ctx);
        self.handle_edit_shortcuts(ctx);
        self.handle_spreadsheet_delete_shortcut(ctx);
        self.handle_table_clipboard_shortcuts(ctx);
        if let Some(receiver) = self.print_receiver.as_ref() {
            match receiver.try_recv() {
                Ok(message) => {
                    self.status = message;
                    self.print_receiver = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.status = tr!(
                        "Процесс печати завершился неожиданно",
                        "Print worker ended unexpectedly"
                    )
                    .into();
                    self.print_receiver = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(200));
                }
            }
        }
        ui_theme::apply(ctx, self.theme);
        if !self.fonts_initialized {
            install_windows_fonts(ctx);
            ui_theme::install(ctx, self.theme);
            self.fonts_initialized = true;
        } else if !ui_theme::fonts_ready(ctx) {
            // A full frame has passed: egui applied the new definitions while
            // beginning this one, so the semibold family can be used safely.
            ui_theme::mark_fonts_ready(ctx);
        }
        if self.zoom == 0.0 {
            self.zoom = 1.0;
        }
        if !self.decision_pending()
            && self.has_document()
            && ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::P))
        {
            self.print_document();
        }
        let save_pressed =
            ctx.input(|input| input.modifiers.command && input.key_pressed(egui::Key::S));
        if !self.decision_pending()
            && ctrl_s_save_requested(
                ctx.input(|input| input.modifiers.command),
                save_pressed,
                self.text.is_some()
                    || self.docx.is_some()
                    || self
                        .spreadsheet
                        .as_ref()
                        .is_some_and(|b| b.editor.is_some()),
                self.toolbar_text_field_is_focused(ctx),
            )
        {
            if ctx.input(|input| input.modifiers.shift) {
                self.save_document_as(false);
            } else {
                self.request_save();
            }
        }
        if !self.decision_pending()
            && ctx.input(|input| input.modifiers.command && input.key_pressed(egui::Key::O))
        {
            self.open_document();
        }
        let new_window_pressed =
            ctx.input(|input| input.modifiers.command && input.key_pressed(egui::Key::N));
        if !self.decision_pending()
            && new_window_pressed
            && !self.toolbar_text_field_is_focused(ctx)
        {
            self.open_new_blank_window();
        }
        if !self.decision_pending() {
            if let Some((path, open_in_new_window)) = ctx.input(|input| {
                input
                    .raw
                    .dropped_files
                    .iter()
                    .find_map(|file| file.path.clone())
                    .map(|path| (path, input.modifiers.shift))
            }) {
                if open_in_new_window {
                    match spawn_liteoffice_window(Some(&path)) {
                        Ok(()) => {
                            self.status = tfm!(
                                "Перетащенный файл {} открыт в новом независимом окне",
                                "Opened dropped file {} in a new independent window",
                                path.display()
                            )
                        }
                        Err(error) => {
                            self.status = tfm!(
                                "Не удалось открыть перетащенный файл в новом окне: {error}",
                                "Open dropped file in new window failed: {error}"
                            )
                        }
                    }
                } else {
                    self.request_open_path(path);
                }
            }
        }
        self.sync_document_page();
        let previous_page_settings = self.print_settings;
        let previous_zoom = self.zoom;
        let previous_theme = self.theme;
        self.handle_docx_selection_shortcuts(ctx);
        self.handle_spreadsheet_select_all(ctx);
        self.apply_ctrl_wheel_document_zoom(ctx);
        self.shell_command_bar(ctx);
        self.shell_document_strip(ctx);
        let notice = self
            .spreadsheet
            .as_mut()
            .and_then(|book| book.notice.take());
        if let Some(notice) = notice {
            self.status = notice;
        }
        if self
            .spreadsheet
            .as_mut()
            .is_some_and(|book| book.take_range_paste_request())
        {
            self.paste_range_from_clipboard();
        }
        if self.print_settings != previous_page_settings
            || (self.zoom - previous_zoom).abs() > 0.0001
        {
            if let Err(err) = save_preferences(
                (
                    previous_page_settings,
                    previous_zoom,
                    previous_theme,
                    self.decimal_separator,
                ),
                self.print_settings,
                self.zoom,
                self.theme,
                self.decimal_separator,
            ) {
                self.status = tfm!(
                    "Не удалось сохранить настройки просмотра: {err}",
                    "Could not save view preferences: {err}"
                );
            }
        }
        self.refresh_search();
        let current_match = self.search_results.hits.get(self.current_match).cloned();
        let search_query = self.search_query.clone();
        let before_edit = self.docx.as_ref().map(|package| package.model.clone());
        let before_text_edit = self.text.as_ref().map(|document| document.text.clone());
        if self.docx_focus_pending {
            // A fresh editable document starts at its first text field; an old
            // Find query must not scroll the newly focused caret out of view.
            self.search_scroll_requested = false;
        }
        // This plan is deliberately calculated after the toolbar. Opening a
        // second document is synchronous and may replace the model in that
        // toolbar interaction; using a plan made before it caused stale ranges
        // to index the new model and could crash the process.
        let page_settings = self.print_settings.sanitized();
        let points_per_mm = PIXELS_PER_POINT * 72.0 / 25.4;
        let (page_width_mm, page_height_mm) = page_settings.page_size_mm();
        let page_width = page_width_mm * points_per_mm * self.zoom;
        let page_height = page_height_mm * points_per_mm * self.zoom;
        let margins = page_settings.margins();
        let margin_left = margins.left * points_per_mm * self.zoom;
        let margin_right = margins.right * points_per_mm * self.zoom;
        let margin_top = margins.top * points_per_mm * self.zoom;
        let margin_bottom = margins.bottom * points_per_mm * self.zoom;
        let content_width = page_width - margin_left - margin_right;
        let content_height = page_height - margin_top - margin_bottom;
        let (flow_blocks, page_ranges) = self
            .docx
            .as_ref()
            .map(|package| {
                docx_preview_plan(&package.model, &package.images, page_settings, self.zoom)
            })
            .unwrap_or_default();

        self.shell_status_bar(ctx);
        let document_fonts = self.docx.as_ref().map_or_else(Vec::new, |package| {
            ensure_document_fonts(ctx, &package.model);
            package.model.fonts.clone()
        });

        self.refocus_docx(ctx);
        let mut docx_hits = Vec::new();
        let mut docx_leave = None;
        let document_panel = egui::CentralPanel::default().show(ctx, |ui| {
            if self.decision_pending() {
                ui.disable();
            }
            if let Some(document) = self.text.as_mut() {
                egui::ScrollArea::vertical()
                    .id_salt(("plain-text-scroll", self.docx_editor_generation))
                    .show(ui, |ui| {
                        ui.visuals_mut().extreme_bg_color = ui_theme::text_bg();
                        ui.visuals_mut().selection.bg_fill = ui_theme::selection();
                        ui.visuals_mut().text_cursor.stroke =
                            egui::Stroke::new(2.0_f32, ui_theme::text_ink());
                        let id = egui::Id::new(("plain-text", self.docx_editor_generation));
                        if self.text_focus_pending && ui.is_enabled() && ui.input(|i| i.focused) {
                            ui.memory_mut(|m| m.request_focus(id));
                            self.text_focus_pending = false;
                        }
                        if self.select_all_text {
                            let mut state = egui::text_edit::TextEditState::load(ui.ctx(), id)
                                .unwrap_or_default();
                            let end = document.text.chars().count();
                            state
                                .cursor
                                .set_char_range(Some(egui::text::CCursorRange::two(
                                    egui::text::CCursor::new(0),
                                    egui::text::CCursor::new(end),
                                )));
                            state.store(ui.ctx(), id);
                            ui.memory_mut(|m| m.request_focus(id));
                            self.select_all_text = false;
                        }
                        let size = ui.available_size().max(egui::vec2(100.0, 300.0));
                        let font = egui::FontId::monospace(14.0 * self.zoom);
                        let row_height = ui.fonts_mut(|fonts| fonts.row_height(&font));
                        let editor_rows = ((size.y / row_height) as usize).max(4);
                        let output = ui
                            .allocate_ui_with_layout(
                                size,
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    ui.set_min_height(size.y);
                                    egui::TextEdit::multiline(&mut document.text)
                                        .id(id)
                                        .font(font)
                                        .text_color(ui_theme::text_ink())
                                        .desired_width(size.x)
                                        .desired_rows(editor_rows)
                                        .char_limit(8 * 1024 * 1024)
                                        .show(ui)
                                },
                            )
                            .inner;
                        if output.response.double_clicked() {
                            if let Some(pointer) = output.response.interact_pointer_pos() {
                                let cursor =
                                    output.galley.cursor_from_pos(pointer - output.galley_pos);
                                let (start, end) =
                                    liteoffice::text_document::TextDocument::unicode_word_range(
                                        &document.text,
                                        cursor.index,
                                    );
                                let mut state = output.state.clone();
                                state
                                    .cursor
                                    .set_char_range(Some(egui::text::CCursorRange::two(
                                        egui::text::CCursor::new(start),
                                        egui::text::CCursor::new(end),
                                    )));
                                state.store(ui.ctx(), id);
                            }
                        }
                        self.text_input_id = Some(output.response.id);
                    });
            } else if let Some(pdf) = self.pdf.as_mut() {
                pdf.show(ui, self.zoom);
            } else if self.spreadsheet.is_some() {
                let before_edit = self.workbook_snapshot();
                let selected_before = self
                    .spreadsheet
                    .as_ref()
                    .and_then(|book| book.selected_cell);
                let changed = {
                    let book = self.spreadsheet.as_mut().unwrap();
                    book.decimal_separator = self.decimal_separator;
                    let formats = book.formats.clone();
                    let highlights = book.highlights.clone();
                    let view = SpreadsheetSearchView {
                        query: &search_query,
                        target: current_match.as_ref().and_then(|hit| match hit.target {
                            SearchTarget::Cell { sheet, row, column }
                                if sheet == book.selected_sheet =>
                            {
                                Some((row, column))
                            }
                            _ => None,
                        }),
                        anchor: book.preview_anchor,
                        scroll: self.search_scroll_requested,
                        formats: Some((&formats, book.selected_sheet)),
                        editable: book.editor.is_some(),
                        decimals: book.decimal_places,
                        freeze_top_row: book.freeze_top_row,
                        freeze_left_column: book.freeze_left_column,
                        highlights: Some(&highlights),
                        decimal_separator: book.decimal_separator,
                        paste_highlight: book.paste_highlight.and_then(
                            |(sheet, r1, c1, r2, c2)| {
                                (sheet == book.selected_sheet).then_some((r1, c1, r2, c2))
                            },
                        ),
                    };
                    book.show_grid(ui, self.zoom, &view, self.docx_editor_generation)
                };
                let selection_changed_after = self
                    .spreadsheet
                    .as_ref()
                    .and_then(|book| book.selected_cell)
                    != selected_before;
                if changed {
                    let still_editing = self.spreadsheet.as_ref().is_some_and(|book| {
                        book.input_id
                            .is_some_and(|id| ui.ctx().memory(|memory| memory.has_focus(id)))
                    });
                    if still_editing && !selection_changed_after {
                        if self.workbook_edit_before.is_none() {
                            self.workbook_edit_before = before_edit;
                        }
                    } else {
                        let before = self.workbook_edit_before.take().or(before_edit);
                        self.record_workbook_edit(before);
                    }
                    self.search_dirty = true;
                } else if selection_changed_after && self.workbook_edit_before.is_some() {
                    self.flush_workbook_edit();
                }
                if let Some((row, column, text)) = self
                    .spreadsheet
                    .as_mut()
                    .and_then(SpreadsheetDocument::take_cell_edit_request)
                {
                    self.cell_edit_dialog = Some(CellEditDialog {
                        row,
                        column,
                        text,
                        focus: true,
                    });
                }
            } else {
                egui::ScrollArea::both()
                    .id_salt(("document-scroll", self.docx_editor_generation))
                    .show(ui, |ui| {
                        let clip_size = ui.clip_rect().size();
                        let viewport_changed = self.docx_view_clip_size != Some(clip_size);
                        self.docx_view_clip_size = Some(clip_size);
                        // Center only if the entire page fits. Centering an
                        // oversized page puts its left edge at negative x, beyond
                        // the scroll area's non-negative offsets and hit targets.
                        let align = if page_width + 16.0 <= ui.available_width() {
                            egui::Align::Center
                        } else {
                            egui::Align::Min
                        };
                        ui.with_layout(egui::Layout::top_down(align), |ui| {
                            if let Some(package) = self.docx.as_mut() {
                                if self.docx_textures.len() != package.images.len() {
                                    self.docx_textures = package
                                        .images
                                        .iter()
                                        .enumerate()
                                        .map(|(index, image)| {
                                            decode_document_image(
                                                ui.ctx(),
                                                &image.bytes,
                                                format!("docx-raster-{index}"),
                                            )
                                        })
                                        .collect();
                                }
                                let page_count = page_ranges.len();
                                // Jumping to a match or to the first field needs
                                // the exact position of everything above it.
                                let show_all_pages =
                                    self.search_scroll_requested || self.docx_focus_pending;
                                let focused = ui.memory(|memory| memory.focused());
                                // One spare screen on each side keeps scrolling and
                                // Tab navigation continuous.
                                let near_view = ui
                                    .clip_rect()
                                    .expand2(egui::vec2(f32::INFINITY, clip_size.y));
                                for (page_index, block_range) in page_ranges.iter().enumerate() {
                                    if page_index > 0 {
                                        ui.add_space(24.0 * self.zoom);
                                    }
                                    let page_key = egui::Id::new((
                                        "docx-page-height",
                                        self.docx_editor_generation,
                                        page_index,
                                        block_range,
                                        page_width.to_bits(),
                                        page_height.to_bits(),
                                    ));
                                    let known_height =
                                        ui.data(|data| data.get_temp::<f32>(page_key));
                                    if let Some(height) = known_height.filter(|_| !show_all_pages) {
                                        let size = egui::vec2(page_width, height);
                                        let area = egui::Rect::from_min_size(ui.cursor().min, size);
                                        // egui drops the focus of an editor that is
                                        // not shown, so its page always stays.
                                        let has_focus = focused.is_some_and(|focused| {
                                            flow_blocks[block_range.clone()].iter().any(|block| {
                                                block_has_editor(
                                                    block,
                                                    &package.model,
                                                    self.docx_editor_generation,
                                                    focused,
                                                )
                                            })
                                        });
                                        if !has_focus && !near_view.intersects(area) {
                                            ui.allocate_space(size);
                                            continue;
                                        }
                                    }
                                    let page = egui::Frame::NONE
                                        .fill(ui_theme::page())
                                        .stroke(egui::Stroke::new(
                                            1.0_f32,
                                            egui::Color32::from_rgb(0xD8, 0xD1, 0xC3),
                                        ))
                                        .shadow(egui::epaint::Shadow {
                                            offset: [0, 5],
                                            blur: 18,
                                            spread: 0,
                                            color: egui::Color32::from_black_alpha(34),
                                        })
                                        .show(ui, |ui| {
                                            // Without an explicit maximum the frame
                                            // stretches to the whole scroll viewport
                                            // instead of keeping A4 geometry. Only the
                                            // width is clamped: a max height makes the
                                            // horizontal content row centre itself
                                            // vertically inside the page.
                                            ui.set_max_width(page_width);
                                            ui.set_min_size(egui::vec2(page_width, page_height));
                                            ui.add_space(margin_top);
                                            ui.horizontal(|ui| {
                                                ui.add_space(margin_left);
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(content_width, content_height),
                                                    egui::Layout::top_down(egui::Align::Min),
                                                    |ui| {
                                                        // Gaps come from the document only.
                                                        ui.spacing_mut().item_spacing.y = 0.0;
                                                        let mut previous_after = 0.0_f32;
                                                        let mut paragraph_options =
                                                            ParagraphRenderOptions {
                                                                content_width,
                                                                zoom: self.zoom,
                                                                fonts: &document_fonts,
                                                                query: &search_query,
                                                                current_match: current_match
                                                                    .clone(),
                                                                scroll_to_match: self
                                                                    .search_scroll_requested,
                                                                selection: &mut self.docx_selection,
                                                                hits: &mut docx_hits,
                                                                leave: &mut docx_leave,
                                                                editor_generation: self
                                                                    .docx_editor_generation,
                                                                focus_pending: &mut self
                                                                    .docx_focus_pending,
                                                                reveal_focused: viewport_changed,
                                                            };
                                                        for block_index in block_range.clone() {
                                                            let (before, after) = block_spacing(
                                                                &flow_blocks[block_index],
                                                                &package.model,
                                                                self.zoom,
                                                            );
                                                            ui.add_space(
                                                                before.max(previous_after),
                                                            );
                                                            previous_after = after;
                                                            match &flow_blocks[block_index] {
                                                                FlowBlock::Image {
                                                                    index,
                                                                    size_pt,
                                                                    ..
                                                                } => {
                                                                    render_docx_image(
                                                                        ui,
                                                                        self.docx_textures
                                                                            .get(*index)
                                                                            .and_then(
                                                                                Option::as_ref,
                                                                            ),
                                                                        *size_pt,
                                                                        self.zoom,
                                                                    );
                                                                }
                                                                FlowBlock::Paragraph(
                                                                    paragraph_index,
                                                                ) => {
                                                                    render_paragraph(
                                                                        ui,
                                                                        &mut package
                                                                            .model
                                                                            .paragraphs
                                                                            [*paragraph_index],
                                                                        *paragraph_index,
                                                                        &mut paragraph_options,
                                                                    );
                                                                }
                                                                FlowBlock::TableRow {
                                                                    row,
                                                                    grid_widths,
                                                                    column_count,
                                                                } => {
                                                                    render_table_row(
                                                                        ui,
                                                                        &mut package.model,
                                                                        row,
                                                                        grid_widths,
                                                                        *column_count,
                                                                        &mut paragraph_options,
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    },
                                                );
                                                ui.add_space(margin_right);
                                            });
                                            ui.add_space(margin_bottom);
                                        });
                                    // Inside the bottom margin, so that the sheet
                                    // keeps its paper size.
                                    let sheet = page.response.rect;
                                    let corner = sheet.right_bottom()
                                        - egui::vec2(margin_right, margin_bottom / 2.0);
                                    ui.painter().text(
                                        corner,
                                        egui::Align2::RIGHT_CENTER,
                                        tfm!(
                                            "Страница {} из {}",
                                            "Page {} of {}",
                                            page_index + 1,
                                            page_count
                                        ),
                                        egui::FontId::proportional(
                                            (12.0 * self.zoom).clamp(7.0, 20.0),
                                        ),
                                        egui::Color32::from_gray(130),
                                    );
                                    let height = page.response.rect.height();
                                    ui.data_mut(|data| data.insert_temp(page_key, height));
                                }
                            } else if let Some(package) = self.legacy_doc.as_ref() {
                                if self.legacy_doc_textures.is_empty() && !package.images.is_empty()
                                {
                                    self.legacy_doc_textures =
                                        decode_doc_gallery(ui.ctx(), package);
                                }
                                render_legacy_doc(
                                    ui,
                                    package,
                                    &self.legacy_doc_textures,
                                    &mut self.doc_image_anchors,
                                    &mut self.doc_image_widths,
                                    &LegacyViewOptions {
                                        zoom: self.zoom,
                                        page_settings: self.print_settings,
                                        query: &search_query,
                                        current_hit: current_match.as_ref(),
                                        scroll_to_hit: self.search_scroll_requested,
                                    },
                                );
                                let edit_click = ui
                                    .interact(
                                        ui.min_rect(),
                                        ui.id().with("legacy-doc-edit-double-click"),
                                        egui::Sense::click(),
                                    )
                                    .double_clicked();
                                if edit_click {
                                    self.request_legacy_edit();
                                }
                            } else {
                                self.shell_empty_state(ui);
                            }
                        });
                    });
            }
        });
        self.document_view_rect = Some(document_panel.response.rect);
        self.connect_docx_paragraphs(ctx, &docx_hits, docx_leave);
        self.search_scroll_requested = false;
        if let Some(before_edit) = before_edit {
            self.record_docx_edit(before_edit);
        }
        self.record_text_edit(before_text_edit);
        self.sync_recovery(false);
        if self.is_dirty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
        // Inspect dirty state after this frame's editor input. A final keypress
        // and the native close request can arrive in the same frame.
        if ctx.input(|input| input.viewport().close_requested()) && !self.request_close() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if self.pdf_print_open {
            let count = self.pdf.as_ref().map(|p| p.page_count()).unwrap_or(1);
            egui::Window::new(tr!("Печать PDF", "Print PDF")).collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO).resizable(false).show(ctx,|ui| {
                ui.label(tfm!("Страниц: {count}. В следующем диалоге выбирается принтер. Ориентация страниц источника определяется автоматически.", "{count} pages. The next dialog selects the printer. Source page orientation is automatic."));
                ui.horizontal(|ui| {
                    ui.label(tr!("С", "From"));ui.add(egui::DragValue::new(&mut self.pdf_print_settings.first).range(1..=count));
                    ui.label(tr!("По", "To"));ui.add(egui::DragValue::new(&mut self.pdf_print_settings.last).range(1..=count));
                });
                let mut fit=self.pdf_print_settings.percent.is_none();
                if ui.checkbox(&mut fit,tr!("Вписать в область печати", "Fit to printable area")).changed() {self.pdf_print_settings.percent=if fit {None} else {Some(100)};}
                if let Some(percent)=self.pdf_print_settings.percent.as_mut() {
                    ui.horizontal(|ui| {ui.label(tr!("Масштаб, % (100 = реальный размер)", "Scale % (100 = actual size)"));ui.add(egui::DragValue::new(percent).range(10..=400));});
                    ui.weak(tr!("Слишком крупное содержимое может обрезаться принтером при реальном или заданном масштабе.", "Oversized content may be clipped by the printer at actual/custom size."));
                }
                let valid=self.pdf_print_settings.validate(count).is_ok();
                if !valid {ui.colored_label(egui::Color32::YELLOW,tr!("Укажите корректный диапазон страниц.", "Choose a valid first/last page range."));}
                ui.horizontal(|ui| {
                    if ui.add_enabled(valid,egui::Button::new(tr!("Выбрать принтер и печатать…", "Choose printer and print…"))).clicked() {self.start_pdf_print();}
                    if ui.button(tr!("Отмена", "Cancel")).clicked() {self.pdf_print_open=false;self.status=tr!("Печать PDF отменена", "PDF printing cancelled").into();}
                });
            });
        } else if !self.recovery_candidates.is_empty() {
            egui::Window::new(tr!("Восстановление после прерванного сеанса", "Recover unsaved documents after an interrupted session"))
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO).resizable(true).show(ctx, |ui| {
                    ui.label(tfm!("Прерванных сеансов: {}. Активные окна исключены.", "{} interrupted session(s). Active windows are excluded.", self.recovery_candidates.len()));
                    let session = &self.recovery_candidates[0];
                    ui.label(tfm!("Оригинал: {}", "Original: {}", session.origin));
                    ui.label(tfm!("Восстановление: {}", "Recovery: {}", session.directory().display()));
                    ui.label(tr!("Оригинал не изменится. Для восстановления потребуется «Сохранить как». Остальные сеансы останутся доступны для другого окна или запуска.", "The original will not be changed. Restoring requires Save As. Other sessions stay available for another window or launch."));
                    if self.recovery_discard_confirmation {
                        ui.colored_label(egui::Color32::YELLOW, tr!("Удалить файлы восстановления этого сеанса безвозвратно?", "Permanently discard this session's recovery files?"));
                        if ui.button(tr!("Да — удалить выбранное восстановление", "Yes — discard selected recovery")).clicked() { self.discard_first_recovery(); }
                        if ui.button(tr!("Нет — сохранить восстановление", "No — keep recovery")).clicked() { self.recovery_discard_confirmation = false; }
                    } else {
                        if ui.button(tr!("Восстановить несохранённую копию", "Restore unsaved copy")).clicked() { self.restore_first_recovery(); }
                        if ui.button(tr!("Удалить выбранное восстановление…", "Discard selected recovery…")).clicked() { self.recovery_discard_confirmation = true; }
                        if ui.button(tr!("Позже — сохранить все файлы восстановления", "Later — keep all recovery files")).clicked() { self.recovery_candidates.clear(); }
                    }
                });
        } else if self.conflict_destination.is_some() {
            egui::Window::new(tr!("Документ изменён на диске", "Document changed on disk"))
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(tr!(
                        "Файл изменён вне этого окна. Запись поверх него заблокирована.",
                        "The file changed outside this window. Saving over it was blocked."
                    ));
                    ui.label(tr!(
                        "Ваш несохранённый текст остаётся в этом окне.",
                        "Your unsaved text is still in this window."
                    ));
                    if let Some(path) = &self.conflict_destination {
                        ui.label(path.display().to_string());
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ui.button(tr!("Сохранить копию…", "Save a copy…")).clicked()
                            && self.save_document_as(true)
                        {
                            self.resume_pending_action(ctx);
                        }
                        if ui
                            .button(tr!(
                                "Перезагрузить с диска (отбросить мои правки)",
                                "Reload from disk (discard my edits)"
                            ))
                            .clicked()
                        {
                            if let Some(path) = self.conflict_destination.clone() {
                                self.open_path(path);
                            }
                        }
                        if ui
                            .button(tr!(
                                "Отмена — оставить мои правки",
                                "Cancel — keep my edits"
                            ))
                            .clicked()
                        {
                            self.cancel_pending_action();
                        }
                    });
                });
        } else if let Some(action) = self.pending_action.clone() {
            egui::Window::new(tr!(
                "Несохранённые правки документа",
                "Unsaved document edits"
            ))
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(tr!(
                    "В текущем документе есть несохранённые изменения.",
                    "The current document has unsaved changes."
                ));
                ui.label(match action {
                    PendingAction::Open(_) => tr!(
                        "Сохранить перед открытием другого документа?",
                        "Save before opening another document?"
                    ),
                    PendingAction::Close => tr!(
                        "Сохранить перед закрытием окна?",
                        "Save before closing this window?"
                    ),
                });
                ui.horizontal(|ui| {
                    if ui.button(tr!("Сохранить", "Save")).clicked() && self.save_document()
                    {
                        self.resume_pending_action(ctx);
                    }
                    if ui.button(tr!("Не сохранять", "Don't save")).clicked() {
                        self.resume_pending_action(ctx);
                    }
                    if ui.button(tr!("Отмена", "Cancel")).clicked() {
                        self.cancel_pending_action();
                    }
                });
            });
        }
        self.show_cell_edit_dialog(ctx);
        // Every command makes egui draw another frame, so an unchanged title sent
        // each time would keep the processor busy forever.
        let title = self.window_title();
        if self.shown_title != title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.shown_title = title;
        }
    }
}

#[cfg(test)]
mod app_tests;

#[cfg(test)]
mod preferences_tests {
    use super::*;
    #[test]
    fn default_preferences_are_within_limits() {
        let (settings, zoom, _theme, _separator) = load_preferences();
        assert!((5.0..=40.0).contains(&settings.margin_mm));
        assert!((MIN_VIEW_ZOOM..=MAX_VIEW_ZOOM).contains(&zoom));
    }

    #[test]
    fn reading_zoom_supports_large_values_and_rejects_invalid_values() {
        assert_eq!(sanitize_view_zoom(3.0), 3.0);
        assert_eq!(sanitize_view_zoom(9.0), MAX_VIEW_ZOOM);
        assert_eq!(sanitize_view_zoom(0.1), MIN_VIEW_ZOOM);
        assert_eq!(sanitize_view_zoom(f32::NAN), DEFAULT_VIEW_ZOOM);
        assert_eq!(sanitize_view_zoom(f32::INFINITY), DEFAULT_VIEW_ZOOM);
    }
}
